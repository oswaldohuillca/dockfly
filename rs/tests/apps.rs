//! The apps manager: deploys, lifecycle, console and scheduled jobs, against `FakeDocker`; the
//! tests at the end need a real Docker and run only with `DOCKFLY_DOCKER_TESTS=1`.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use common::fake_docker::{self, CtrState, FakeDocker, Recorded, frame};
use dockfly::apps::{self, Config, ExecError, ExecResult, Hooks, Manager};
use dockfly::docker::{AppSpec, Docker};
use dockfly::gitauth::Resolver;
use dockfly::gitprovider::Commit;
use dockfly::secrets::SecretBox;
use dockfly::store::{self, App, AppDeployment, AppJob, AppVolume, Store};
use futures_util::StreamExt;
use serde_json::json;

const NETWORK: &str = "dockfly";

#[derive(Default)]
struct TestHooks {
    applied: AtomicUsize,
    finished: Mutex<Vec<i64>>,
    failed_jobs: Mutex<Vec<(i64, i64)>>,
}

#[async_trait]
impl Hooks for TestHooks {
    async fn apply(&self) -> anyhow::Result<()> {
        self.applied.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn on_finish(&self, deployment_id: i64) {
        self.finished.lock().unwrap().push(deployment_id);
    }

    async fn on_job_failed(&self, _app: &App, job: &AppJob, exit_code: i64) {
        self.failed_jobs.lock().unwrap().push((job.id, exit_code));
    }
}

struct Env {
    fake: FakeDocker,
    /// A client of the same fake, to set the scene.
    dc: Docker,
    st: Arc<Store>,
    secrets: Arc<SecretBox>,
    m: Arc<Manager>,
    hooks: Arc<TestHooks>,
    _dir: tempfile::TempDir,
}

fn manager(st: &Arc<Store>, secrets: &Arc<SecretBox>, docker: Option<Docker>, dir: &std::path::Path, network: &str) -> Arc<Manager> {
    Arc::new(Manager::new(Config {
        store: st.clone(),
        docker,
        secrets: secrets.clone(),
        providers: Arc::new(Resolver::new(st.clone(), secrets.clone())),
        log_dir: dir.join("builds"),
        network: network.into(),
        compose_proxy: None,
        self_container: String::new(),
        host_docker_socket: "/var/run/docker.sock".into(),
        remote: None,
    }))
}

/// Everything but the running queue; the hooks are set.
async fn setup() -> Env {
    dockfly::install_crypto_provider();
    let fake = fake_docker::start().await;
    let dc = Docker::connect(&fake.socket()).unwrap();
    dc.create_network(NETWORK).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let st = Arc::new(Store::open(&dir.path().join("t.db")).await.unwrap());
    let secrets = Arc::new(SecretBox::new(&[7; 32]).unwrap());
    let m = manager(&st, &secrets, Some(dc.clone()), dir.path(), NETWORK);
    let hooks = Arc::new(TestHooks::default());
    m.set_hooks(hooks.clone());
    std::fs::create_dir_all(dir.path().join("builds")).unwrap();
    Env { fake, dc, st, secrets, m, hooks, _dir: dir }
}

async fn running() -> Env {
    let e = setup().await;
    tokio::spawn(e.m.clone().run(e.hooks.clone()));
    e
}

fn image_app(name: &str) -> App {
    App { name: name.into(), source: store::APP_SOURCE_IMAGE.into(), image: "nginx".into(), ..Default::default() }
}

/// Waits for the deploy log's last line, which marks the real end.
async fn wait_log(m: &Manager, id: i64) -> String {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(300) {
        let log = std::fs::read_to_string(m.log_path(id)).unwrap_or_default();
        if log.contains("\n✔ ") || log.contains("\n✘ ") {
            return log;
        }
        // Short: under a paused clock, time moves on by this much at a time.
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("deployment {id} did not finish");
}

/// Polls until `check` holds.
async fn eventually<F: Future<Output = bool>>(what: &str, mut check: impl FnMut() -> F) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(60) {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

fn position(reqs: &[Recorded], what: &str, f: impl Fn(&Recorded) -> bool) -> usize {
    reqs.iter().position(f).unwrap_or_else(|| panic!("no request {what}: {reqs:#?}"))
}

fn last_line(log: &str) -> &str {
    log.trim_end().lines().last().unwrap_or("")
}

impl Env {
    async fn create(&self, mut a: App) -> App {
        self.st.create_app(&mut a).await.unwrap();
        self.st.get_app(a.id).await.unwrap().unwrap()
    }

    async fn app(&self, id: i64) -> App {
        self.st.get_app(id).await.unwrap().unwrap()
    }

    async fn deployment(&self, id: i64) -> AppDeployment {
        self.st.get_app_deployment(id).await.unwrap().unwrap()
    }

    /// The id the next deployment gets (SQLite's next rowid).
    async fn next_id(&self) -> i64 {
        let mut max = 0;
        for a in self.st.list_apps().await.unwrap() {
            if let Some(d) = self.st.list_app_deployments(a.id, 1).await.unwrap().first() {
                max = max.max(d.id);
            }
        }
        max + 1
    }

    /// Deploys and waits for the end. `healthy`: the new container's HEALTHCHECK passes at once.
    async fn deploy(&self, app: &App, image: &str, healthy: bool) -> (AppDeployment, String) {
        let next = self.next_id().await;
        if healthy {
            self.fake.set_state(&apps::container_name(app, next), CtrState { health: Some("healthy".into()), ..Default::default() });
        }
        let d = self.m.enqueue(app.id, store::TRIGGER_MANUAL, Commit::default(), image).await.unwrap();
        assert_eq!(d.id, next, "the deployment id was predicted");
        let log = wait_log(&self.m, d.id).await;
        (self.deployment(d.id).await, log)
    }

    /// An app already live in a running container, as a deploy leaves it.
    async fn live(&self, name: &str) -> App {
        let app = self.create(image_app(name)).await;
        let mut d = AppDeployment {
            app_id: app.id,
            status: store::DEPLOY_RUNNING.into(),
            trigger: store::TRIGGER_MANUAL.into(),
            image: "nginx:latest".into(),
            ..Default::default()
        };
        self.st.create_app_deployment(&mut d).await.unwrap();
        d.container = apps::container_name(&app, d.id);
        self.st.update_app_deployment(&d).await.unwrap();
        self.fake.add_image("nginx:latest");
        let spec = AppSpec { name: d.container.clone(), image: "nginx:latest".into(), network: NETWORK.into(), ..Default::default() };
        let id = self.dc.create_app_container(&spec).await.unwrap();
        self.dc.start_container(&id).await.unwrap();
        self.st.go_live(app.id, d.id).await.unwrap();
        self.app(app.id).await
    }

    fn execs(&self) -> Vec<Recorded> {
        self.fake.requests_to("/exec")
    }
}

#[tokio::test]
async fn deploy_steps_match_go() {
    let e = running().await;
    let env = e.secrets.seal(br#"{"API_KEY":"s3cret"}"#);
    let app = e.create(App { env_enc: env, ..image_app("web") }).await;

    let (d1, log) = e.deploy(&app, "", true).await;
    assert_eq!(d1.status, store::DEPLOY_LIVE, "{log}");
    assert_eq!((d1.image.as_str(), d1.container.as_str()), ("nginx:latest", "dockfly-app-web-1"));
    assert!(log.starts_with("▶ Pulling nginx:latest…\n"), "{log}");
    for line in ["\n▶ Starting dockfly-app-web-1\n", "\n▶ Waiting until it is ready (the container stays up)…\n", "\n▶ Ready\n"] {
        assert!(log.contains(line), "{line:?} in\n{log}");
    }
    assert!(last_line(&log).starts_with("✔ Deployed in "), "{log}");
    assert!(!log.contains("s3cret"), "the environment never reaches the log");

    // Go's steps, in Go's order.
    let reqs = e.fake.requests();
    let pull = position(&reqs, "pull", |r| r.path == "/images/create" && r.query.contains("fromImage=nginx:latest"));
    let create = position(&reqs, "create", |r| r.path == "/containers/create" && r.query.contains("name=dockfly-app-web-1"));
    let start = position(&reqs, "start", |r| r.method == "POST" && r.path.ends_with("/start"));
    let inspect = position(&reqs, "inspect", |r| r.method == "GET" && r.path.starts_with("/containers/") && r.path.ends_with("/json") && r.path != "/containers/json");
    let update = position(&reqs, "update", |r| r.path.ends_with("/update"));
    assert!(pull < create && create < start && start < inspect && inspect < update, "{pull} {create} {start} {inspect} {update}");
    let body = reqs[create].json();
    assert_eq!(body["Labels"], json!({"dockfly.app": app.id.to_string(), "dockfly.app.deployment": d1.id.to_string()}));
    assert_eq!(body["NetworkingConfig"]["EndpointsConfig"][NETWORK]["Aliases"], json!(["web"]));
    assert_eq!(body["Env"], json!(["API_KEY=s3cret"]));
    assert_eq!(body["HostConfig"]["RestartPolicy"], json!({"Name": "no"}));
    assert_eq!(reqs[update].json()["RestartPolicy"], json!({"Name": "unless-stopped"}));
    assert_eq!(e.app(app.id).await.current_deployment_id, Some(d1.id));
    assert!(e.hooks.applied.load(Ordering::SeqCst) >= 1);
    eventually("on_finish", || async { e.hooks.finished.lock().unwrap().contains(&d1.id) }).await;

    // The next one hands the traffic over and retires the old container 3 s later.
    let before = e.fake.requests().len();
    let started = Instant::now();
    let (d2, log) = e.deploy(&app, "", true).await;
    assert_eq!(d2.status, store::DEPLOY_LIVE, "{log}");
    assert!(started.elapsed() >= Duration::from_secs(3), "{:?}", started.elapsed());
    assert!(log.contains("\n▶ Previous version (dockfly-app-web-1) retired\n"), "{log}");
    assert!(!e.fake.containers().contains(&d1.container));
    assert_eq!(e.deployment(d1.id).await.status, store::DEPLOY_REPLACED);
    let all = e.fake.requests();
    let reqs = &all[before..];
    let update = position(reqs, "update", |r| r.path.ends_with("/update"));
    let stop_old = position(reqs, "stop", |r| r.path == "/containers/dockfly-app-web-1/stop");
    let delete_old = position(reqs, "delete", |r| r.method == "DELETE" && r.path == "/containers/dockfly-app-web-1");
    assert!(update < stop_old && stop_old < delete_old);

    // A git app keeps the images of its 5 newest deployments (and the live one).
    let api = e.create(App { name: "api".into(), source: store::APP_SOURCE_GIT.into(), ..Default::default() }).await;
    for n in 1..=6 {
        let image = format!("dockfly/api:{n}");
        e.fake.add_image(&image);
        let mut d = AppDeployment { app_id: api.id, status: store::DEPLOY_REPLACED.into(), trigger: "manual".into(), image, ..Default::default() };
        e.st.create_app_deployment(&mut d).await.unwrap();
    }
    e.fake.add_image("dockfly/api:rollback");
    let (d, log) = e.deploy(&api, "dockfly/api:rollback", true).await;
    assert_eq!(d.status, store::DEPLOY_LIVE, "{log}");
    assert!(log.starts_with("▶ Reusing the image dockfly/api:rollback\n"), "{log}");
    assert!(e.fake.has_image("dockfly/api:rollback"));
    for n in 3..=6 {
        assert!(e.fake.has_image(&format!("dockfly/api:{n}")), "{n} is among the 5 newest");
    }
    for n in 1..=2 {
        assert!(!e.fake.has_image(&format!("dockfly/api:{n}")), "{n} is pruned");
    }
}

#[tokio::test]
async fn recreate_stops_first_and_restores() {
    let e = running().await;
    let app = e.create(App { volumes: vec![AppVolume { name: "data".into(), path: "/data".into() }], ..image_app("db") }).await;
    let (d1, _) = e.deploy(&app, "", true).await;
    assert_eq!(d1.status, store::DEPLOY_LIVE);

    // With volumes the old one is stopped before the new one is created, and there is no wait.
    let before = e.fake.requests().len();
    let started = Instant::now();
    let (d2, log) = e.deploy(&app, "", true).await;
    assert_eq!(d2.status, store::DEPLOY_LIVE, "{log}");
    assert!(log.contains("▶ The app has volumes: the current version is stopped before starting the new one (brief downtime)\n"), "{log}");
    assert!(started.elapsed() < Duration::from_secs(3), "no hand-over wait with volumes");
    let all = e.fake.requests();
    let reqs = &all[before..];
    let stop_old = position(reqs, "stop", |r| r.path == "/containers/dockfly-app-db-1/stop");
    let create = position(reqs, "create", |r| r.path == "/containers/create");
    assert!(stop_old < create);
    let body = reqs[create].json();
    assert_eq!(body["HostConfig"]["Mounts"], json!([{"Type": "volume", "Source": "dockfly-app-db-data", "Target": "/data"}]));
    assert!(!e.fake.containers().contains(&d1.container));

    // A new version that does not start: the previous one is started back up.
    let next = e.next_id().await;
    e.fake.fail_start(&format!("dockfly-app-db-{next}"), "OCI runtime create failed");
    let (d3, log) = e.deploy(&app, "", true).await;
    assert_eq!(d3.status, store::DEPLOY_FAILED, "{log}");
    assert_eq!(d3.error, "starting the container: docker: 500 OCI runtime create failed");
    assert!(log.contains("\n▶ Starting the previous version back up\n"), "{log}");
    assert!(log.contains("\n── Last lines of the container ──\n"), "{log}");
    assert_eq!(last_line(&log), "✘ starting the container: docker: 500 OCI runtime create failed");
    assert!(e.fake.is_running(&d2.container), "the previous version runs again");
    assert!(!e.fake.containers().contains(&d3.container), "the failed container is removed");
    assert_eq!(e.app(app.id).await.current_deployment_id, Some(d2.id));
}

#[tokio::test]
async fn health_rules() {
    let e = running().await;
    // Each case: the state the new container reports, and the deploy's error.
    let crashed = CtrState { restarting: true, exit_code: Some(3), ..Default::default() };
    let cases = [
        ("crash", crashed.clone(), "the container exited with code 3"),
        ("oom", CtrState { oom_killed: true, ..crashed }, "the container exited with code 3 (out of memory: raise the memory limit)"),
        ("sick", CtrState { health: Some("unhealthy".into()), ..Default::default() }, "the image's HEALTHCHECK reports it is not healthy"),
    ];
    e.fake.set_exec_output(frame(1, b"DATABASE_URL is missing\n"));
    for (name, state, want) in cases {
        let app = e.create(image_app(name)).await;
        let next = e.next_id().await;
        e.fake.set_state(&format!("dockfly-app-{name}-{next}"), state);
        let (d, log) = e.deploy(&app, "", false).await;
        assert_eq!((d.status.as_str(), d.error.as_str()), (store::DEPLOY_FAILED, want), "{log}");
        assert!(log.contains("\n── Last lines of the container ──\nDATABASE_URL is missing\n─────────────────────────────────\n"), "{log}");
        assert!(!e.fake.containers().contains(&d.container));
    }

    // A start time that changes during the wait is a crash too.
    let app = e.create(image_app("flappy")).await;
    let name = format!("dockfly-app-flappy-{}", e.next_id().await);
    let inspections = || e.fake.requests().iter().filter(|r| r.method == "GET" && r.path.starts_with("/containers/") && r.path.ends_with("/json") && r.path != "/containers/json").count();
    let seen = inspections();
    let restart = async {
        eventually("the first health check", || async { inspections() > seen }).await;
        e.fake.set_state(&name, CtrState { started_at: Some("2026-12-21T10:05:00Z".into()), ..Default::default() });
    };
    let ((d, log), ()) = tokio::join!(e.deploy(&app, "", false), restart);
    assert_eq!((d.status.as_str(), d.error.as_str()), (store::DEPLOY_FAILED, "the container exited with code 0"), "{log}");

    // With no port and no HEALTHCHECK, it is ready once it has run for 5 s.
    let app = e.create(image_app("steady")).await;
    let started = Instant::now();
    let (d, log) = e.deploy(&app, "", false).await;
    assert_eq!(d.status, store::DEPLOY_LIVE, "{log}");
    assert!(started.elapsed() >= Duration::from_secs(5), "{:?}", started.elapsed());
}

#[tokio::test]
async fn deploy_times_out_waiting_for_health() {
    let e = running().await;
    let app = e.create(image_app("api")).await;
    let (d1, _) = e.deploy(&app, "", true).await;
    assert_eq!(d1.status, store::DEPLOY_LIVE);
    let mut app = e.app(app.id).await;
    app.port = 3000;
    e.st.update_app(&app).await.unwrap();

    // Nothing listens on the fake container's port 3000.
    let next = e.next_id().await;
    let d = e.m.enqueue(app.id, store::TRIGGER_MANUAL, Commit::default(), "").await.unwrap();
    assert_eq!(d.id, next);
    tokio::time::pause();
    let log = wait_log(&e.m, d.id).await;
    tokio::time::resume();
    let d = e.deployment(d.id).await;
    let want = "it was not ready within 2m0s (check: port 3000 accepts connections)";
    assert_eq!((d.status.as_str(), d.error.as_str()), (store::DEPLOY_FAILED, want), "{log}");
    assert!(log.contains("\n▶ Waiting until it is ready (port 3000 accepts connections)…\n"), "{log}");
    assert!(!e.fake.containers().contains(&d.container), "the new container is removed");
    assert!(e.fake.is_running(&d1.container), "the previous version is untouched");
    assert_eq!(e.app(app.id).await.current_deployment_id, Some(d1.id));
}

#[tokio::test]
async fn cancel_restores_the_previous_version() {
    let e = running().await;
    let app = e.create(App { volumes: vec![AppVolume { name: "data".into(), path: "/data".into() }], ..image_app("db") }).await;
    let (d1, _) = e.deploy(&app, "", true).await;
    assert_eq!(d1.status, store::DEPLOY_LIVE);

    // Canceled while pulling: nothing was touched yet.
    e.fake.stall("/images/create");
    let pulls = e.fake.requests_to("/images/create").len();
    let d = e.m.enqueue(app.id, store::TRIGGER_MANUAL, Commit::default(), "").await.unwrap();
    eventually("the pull", || async { e.fake.requests_to("/images/create").len() > pulls }).await;
    e.m.cancel(d.id).await.unwrap();
    let log = wait_log(&e.m, d.id).await;
    let d = e.deployment(d.id).await;
    assert_eq!((d.status.as_str(), d.error.as_str()), (store::DEPLOY_CANCELED, "canceled"), "{log}");
    assert!(log.ends_with("\n✘ canceled\n"), "{log}");
    assert!(e.fake.is_running(&d1.container));

    // Canceled in the health check, with the old one stopped and the new one started (the image
    // is reused: pulls stay stalled).
    e.fake.stall("/json");
    let next = e.next_id().await;
    let name = format!("dockfly-app-db-{next}");
    let d = e.m.enqueue(app.id, store::TRIGGER_MANUAL, Commit::default(), "nginx:latest").await.unwrap();
    assert_eq!(d.id, next);
    eventually("the new container", || async { e.fake.is_running(&name) }).await;
    assert!(!e.fake.is_running(&d1.container), "stopped first: the app has volumes");
    e.m.cancel(d.id).await.unwrap();
    let log = wait_log(&e.m, d.id).await;
    let d = e.deployment(d.id).await;
    assert_eq!((d.status.as_str(), d.error.as_str()), (store::DEPLOY_CANCELED, "canceled"), "{log}");
    assert!(log.contains("\n▶ Starting the previous version back up\n"), "{log}");
    assert!(log.ends_with("\n✘ canceled\n"), "{log}");
    assert!(!e.fake.containers().contains(&name), "the half-made container is removed");
    assert!(e.fake.is_running(&d1.container), "the previous version runs again");
    assert_eq!(e.app(app.id).await.current_deployment_id, Some(d1.id));
    // Canceling what already ended (once the worker has let it go).
    eventually("the worker", || async { e.m.cancel(d.id).await.is_err() }).await;
    assert_eq!(e.m.cancel(d.id).await.unwrap_err().to_string(), "the deployment has already finished");
}

#[tokio::test]
async fn shutdown_cuts_the_deployment_as_failed() {
    let e = running().await;
    let app = e.create(image_app("web")).await;
    e.fake.stall("/images/create");
    let d = e.m.enqueue(app.id, store::TRIGGER_MANUAL, Commit::default(), "").await.unwrap();
    eventually("the pull", || async { !e.fake.requests_to("/images/create").is_empty() }).await;
    tokio::time::timeout(Duration::from_secs(30), e.m.shutdown()).await.expect("shutdown waits for the deployment");
    // Recorded, log included, before `shutdown` returns; failed like Go's cancelled context, not canceled.
    let got = e.deployment(d.id).await;
    assert_eq!(got.status, store::DEPLOY_FAILED, "{got:?}");
    assert_eq!(got.error, "pulling nginx:latest: canceled");
    let log = std::fs::read_to_string(e.m.log_path(d.id)).unwrap();
    assert!(log.ends_with("\n✘ pulling nginx:latest: canceled\n"), "{log}");
    // Nothing starts after it: the next one stays queued for the next start.
    let next = e.m.enqueue(app.id, store::TRIGGER_MANUAL, Commit::default(), "").await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(e.deployment(next.id).await.status, store::DEPLOY_QUEUED);
}

#[tokio::test]
async fn recover_after_restart() {
    let e = setup().await;
    // A deploy with volumes stopped the current version and was cut short by a restart.
    let web = e.live("web").await;
    let current = web.current.clone().unwrap().container;
    e.dc.stop_container(&current, Duration::ZERO).await.unwrap();
    let mut cut = AppDeployment { app_id: web.id, status: store::DEPLOY_RUNNING.into(), trigger: "manual".into(), image: "nginx:latest".into(), ..Default::default() };
    e.st.create_app_deployment(&mut cut).await.unwrap();
    cut.container = apps::container_name(&web, cut.id);
    e.st.update_app_deployment(&cut).await.unwrap();
    e.dc.create_app_container(&AppSpec { name: cut.container.clone(), image: "nginx:latest".into(), ..Default::default() }).await.unwrap();
    // Another app's deployment was waiting.
    let other = e.create(image_app("other")).await;
    let mut queued = AppDeployment { app_id: other.id, status: store::DEPLOY_QUEUED.into(), trigger: "manual".into(), ..Default::default() };
    e.st.create_app_deployment(&mut queued).await.unwrap();
    e.fake.set_state(&apps::container_name(&other, queued.id), CtrState { health: Some("healthy".into()), ..Default::default() });

    tokio::spawn(e.m.clone().run(e.hooks.clone()));
    let log = wait_log(&e.m, queued.id).await;
    assert_eq!(e.deployment(queued.id).await.status, store::DEPLOY_LIVE, "{log}");
    let cut = e.deployment(cut.id).await;
    assert_eq!((cut.status.as_str(), cut.error.as_str()), (store::DEPLOY_FAILED, "interrupted by a Dockfly restart"));
    assert!(!e.fake.containers().contains(&cut.container), "its half-made container is removed");
    assert!(e.fake.is_running(&current), "the current version is started again");
}

#[tokio::test]
async fn remove_needs_docker_only_for_what_it_deletes() {
    let e = setup().await;
    let dir = tempfile::tempdir().unwrap();
    let no_docker = manager(&e.st, &e.secrets, None, dir.path(), NETWORK);
    const NO_DOCKER: &str = "Docker is not available: mount /var/run/docker.sock";
    let vol = vec![AppVolume { name: "data".into(), path: "/data".into() }];
    let app = e.create(App { volumes: vol, ..image_app("web") }).await;

    // Never deployed: nothing to delete but its data.
    no_docker.remove(&app, false).await.unwrap();
    assert_eq!(no_docker.remove(&app, true).await.unwrap_err().to_string(), NO_DOCKER);

    // A deployment that never got a container leaves only its image, which is skipped.
    let mut d = AppDeployment { app_id: app.id, status: store::DEPLOY_FAILED.into(), trigger: "manual".into(), ..Default::default() };
    e.st.create_app_deployment(&mut d).await.unwrap();
    d.image = format!("dockfly/web:{}", d.id);
    e.st.update_app_deployment(&d).await.unwrap();
    no_docker.remove(&app, false).await.unwrap();

    // A container to delete needs Docker.
    d.container = apps::container_name(&app, d.id);
    e.st.update_app_deployment(&d).await.unwrap();
    assert_eq!(no_docker.remove(&app, false).await.unwrap_err().to_string(), NO_DOCKER);
}

#[tokio::test]
async fn enqueue_rules() {
    // Without Docker nothing is queued.
    let e = setup().await;
    let app = e.create(image_app("web")).await;
    let dir = tempfile::tempdir().unwrap();
    let no_docker = manager(&e.st, &e.secrets, None, dir.path(), NETWORK);
    let err = no_docker.enqueue(app.id, "manual", Commit::default(), "").await.unwrap_err();
    assert_eq!(err.to_string(), "Docker is not available: mount /var/run/docker.sock");
    assert!(e.st.list_app_deployments(app.id, 10).await.unwrap().is_empty());

    // A newer deployment supersedes the one waiting (the queue is not running here).
    let first = e.m.enqueue(app.id, "manual", Commit::default(), "").await.unwrap();
    let second = e.m.enqueue(app.id, "push", Commit { sha: "abc".into(), message: "Fix".into() }, "").await.unwrap();
    let first = e.deployment(first.id).await;
    assert_eq!((first.status.as_str(), first.error.as_str()), (store::DEPLOY_CANCELED, "superseded by a more recent deployment"));
    let second = e.deployment(second.id).await;
    assert_eq!((second.status.as_str(), second.commit_sha.as_str()), (store::DEPLOY_QUEUED, "abc"));

    // The queue holds 256.
    for _ in 2..256 {
        e.m.enqueue(app.id, "manual", Commit::default(), "").await.unwrap();
    }
    let err = e.m.enqueue(app.id, "manual", Commit::default(), "").await.unwrap_err();
    assert_eq!(err.to_string(), "the deployment queue is full");
    let newest = e.st.list_app_deployments(app.id, 1).await.unwrap().remove(0);
    assert_eq!((newest.status.as_str(), newest.error.as_str()), (store::DEPLOY_FAILED, "the deployment queue is full"));
}

#[tokio::test]
async fn exec_limits() {
    let e = setup().await;
    let app = e.live("web").await;
    let current = app.current.clone().unwrap().container;

    // sh -c, in the current container.
    e.fake.set_exec_output(frame(1, b"HELLO\n"));
    let res = e.m.exec(&app, "echo hello | tr a-z A-Z", Duration::from_secs(120), 256 << 10).await.unwrap();
    assert_eq!(res, ExecResult { exit_code: 0, output: "HELLO\n".into(), truncated: false, no_shell: false });
    let execs = e.execs();
    assert_eq!(execs.len(), 1);
    assert_eq!(execs[0].path, format!("/containers/{current}/exec"));
    assert_eq!(execs[0].json()["Cmd"], json!(["sh", "-c", "echo hello | tr a-z A-Z"]));

    // Not deployed.
    let fresh = e.create(image_app("fresh")).await;
    assert!(matches!(e.m.exec(&fresh, "ls", Duration::from_secs(120), 256 << 10).await, Err(ExecError::NotDeployed)));

    // Output over the limit is cut.
    e.fake.set_exec_output(frame(1, &vec![b'x'; 300_000]));
    let res = e.m.exec(&app, "cat big", Duration::from_secs(120), 256 << 10).await.unwrap();
    assert_eq!((res.output.len(), res.truncated), (262_144, true));

    // An image with no sh: run again, split on spaces.
    let missing = "OCI runtime exec failed: exec failed: unable to start container process: exec: \"sh\": executable file not found in $PATH\r\n";
    e.fake.set_exit_code(127);
    e.fake.set_exec_output(frame(2, missing.as_bytes()));
    let before = e.execs().len();
    let res = e.m.exec(&app, "ls  -la /tmp", Duration::from_secs(120), 256 << 10).await.unwrap();
    assert!(res.no_shell && res.exit_code == 127, "{res:?}");
    let all = e.execs();
    let execs = &all[before..];
    assert_eq!(execs.len(), 2);
    assert_eq!(execs[1].json()["Cmd"], json!(["ls", "-la", "/tmp"]));

    // A command that never ends: the time limit (the API passes Go's 2 min), with what it printed
    // so far. A real clock: paused, auto-advance would fire bollard's 15 s request timeout.
    e.fake.set_exit_code(0);
    e.fake.set_exec_output(frame(1, b"partial"));
    e.fake.hold_streams();
    let started = Instant::now();
    let r = e.m.exec(&app, "sleep 1000", Duration::from_millis(300), 256 << 10).await;
    let waited = started.elapsed();
    e.fake.release_streams();
    assert!(waited >= Duration::from_millis(300) && waited < Duration::from_secs(5), "{waited:?}");
    match r {
        Err(ExecError::Timeout(res)) => assert_eq!(res.output, "partial"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn jobs_run_once_and_save() {
    let e = setup().await;
    let app = e.live("web").await;
    let new_job = |app_id, schedule: &str, enabled| AppJob { app_id, command: "echo hi".into(), schedule: schedule.into(), enabled, ..Default::default() };
    let mut job = new_job(app.id, "* * * * *", true);
    e.st.create_app_job(&mut job).await.unwrap();

    // The result is saved.
    e.fake.set_exec_output(frame(1, b"hi\n"));
    e.m.clone().run_job(job.clone()).await;
    let saved = e.st.get_app_job(job.id).await.unwrap().unwrap();
    assert_eq!((saved.last_exit_code, saved.last_output.as_str()), (Some(0), "hi\n"));
    assert!(saved.last_run_at.is_some());

    // Output over 64 KiB gets Go's note.
    e.fake.set_exec_output(frame(1, &vec![b'y'; 70_000]));
    e.m.clone().run_job(job.clone()).await;
    let saved = e.st.get_app_job(job.id).await.unwrap().unwrap();
    assert_eq!(saved.last_output, "y".repeat(64 << 10) + "\n… output truncated: it was too long\n");

    // A running job is not started twice; its result is saved even when its caller is gone.
    e.fake.set_exec_output(frame(1, b"slow\n"));
    e.fake.hold_streams();
    let execs = e.execs().len();
    let first = tokio::spawn(e.m.clone().run_job(job.clone()));
    eventually("the exec", || async { e.execs().len() > execs }).await;
    e.m.clone().run_job(job.clone()).await; // returns at once
    assert_eq!(e.execs().len(), execs + 1);
    first.abort();
    e.fake.set_exit_code(2);
    e.fake.release_streams();
    eventually("the saved result", || async { e.st.get_app_job(job.id).await.unwrap().unwrap().last_exit_code == Some(2) }).await;
    assert_eq!(e.st.get_app_job(job.id).await.unwrap().unwrap().last_output, "slow\n");
    eventually("on_job_failed", || async { e.hooks.failed_jobs.lock().unwrap().contains(&(job.id, 2)) }).await;

    // The scheduler skips stopped and undeployed apps, other minutes and disabled jobs.
    let idle = e.live("idle").await;
    e.st.set_app_stopped(idle.id, true).await.unwrap();
    let fresh = e.create(image_app("fresh")).await;
    for (app_id, schedule, enabled) in [(idle.id, "* * * * *", true), (fresh.id, "* * * * *", true), (app.id, "0 3 * * *", true), (app.id, "* * * * *", false)] {
        let mut j = new_job(app_id, schedule, enabled);
        e.st.create_app_job(&mut j).await.unwrap();
    }
    let minute: DateTime<Utc> = "2026-11-12T08:31:00Z".parse().unwrap();
    assert_eq!(e.m.run_due_jobs(minute).await, vec![job.id]);
}

// --- With a real Docker ---

const TEST_NETWORK: &str = "dockfly-apps-test";

struct Real {
    dc: Docker,
    st: Arc<Store>,
    secrets: Arc<SecretBox>,
    m: Arc<Manager>,
    hooks: Arc<TestHooks>,
    _dir: tempfile::TempDir,
}

async fn real() -> Option<Real> {
    if std::env::var("DOCKFLY_DOCKER_TESTS").as_deref() != Ok("1") {
        return None; // set DOCKFLY_DOCKER_TESTS=1 to run the deployments against a real Docker
    }
    dockfly::install_crypto_provider();
    let dc = Docker::connect("/var/run/docker.sock").unwrap();
    if !dc.available().await {
        return None;
    }
    if let Err(e) = dc.create_network(TEST_NETWORK).await
        && e.status() != Some(409)
    {
        panic!("{e}");
    }
    let dir = tempfile::tempdir().unwrap();
    let st = Arc::new(Store::open(&dir.path().join("t.db")).await.unwrap());
    let secrets = Arc::new(SecretBox::new(&[9; 32]).unwrap());
    let m = manager(&st, &secrets, Some(dc.clone()), dir.path(), TEST_NETWORK);
    let hooks = Arc::new(TestHooks::default());
    tokio::spawn(m.clone().run(hooks.clone()));
    Some(Real { dc, st, secrets, m, hooks, _dir: dir })
}

impl Real {
    async fn create(&self, mut a: App) -> App {
        self.st.create_app(&mut a).await.unwrap();
        a
    }

    async fn deploy(&self, app_id: i64) -> (AppDeployment, String) {
        let d = self.m.enqueue(app_id, "manual", Commit::default(), "").await.unwrap();
        let log = wait_log(&self.m, d.id).await;
        (self.st.get_app_deployment(d.id).await.unwrap().unwrap(), log)
    }

    async fn running(&self, app_id: i64) -> Vec<String> {
        let mut names = Vec::new();
        for id in self.dc.containers_with_label(&format!("dockfly.app={app_id}")).await.unwrap() {
            if let Ok(info) = self.dc.inspect_container(&id).await
                && info.running
            {
                names.push(info.name);
            }
        }
        names
    }

    async fn exec(&self, container: &str, cmd: &[&str]) -> String {
        let cmd: Vec<String> = cmd.iter().map(|s| s.to_string()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        self.dc.exec_stream(container, &cmd, None::<tokio::io::Empty>, &mut out, &mut err).await.unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    async fn logs_of(&self, container: &str) -> String {
        let mut out = Vec::new();
        let mut stream = std::pin::pin!(self.dc.logs(container));
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(Ok(chunk)) = stream.next().await {
                out.extend_from_slice(&chunk);
            }
        })
        .await;
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Go's `t.Cleanup`: the containers and the data go.
    async fn clean(&self, app_id: i64) {
        if let Ok(Some(app)) = self.st.get_app(app_id).await {
            let _ = self.m.remove(&app, true).await;
        }
    }
}

#[tokio::test]
async fn rolling_deploy_has_no_downtime() {
    let Some(e) = real().await else { return };
    let app = e.create(App { image: "traefik/whoami".into(), port: 80, health_path: "/".into(), ..image_app("web-rolling") }).await;
    let (d1, log) = e.deploy(app.id).await;
    assert_eq!(d1.status, store::DEPLOY_LIVE, "first deployment: {}\n{log}", d1.error);
    assert!(log.contains("HTTP response on port 80/"), "the health path must be checked:\n{log}");

    // A container a cut-short deploy left behind: the next successful deploy removes it.
    let orphan = dockfly::docker::ContainerSpec {
        name: "dockfly-app-web-rolling-orphan".into(),
        image: "traefik/whoami".into(),
        labels: std::collections::HashMap::from([("dockfly.app".to_string(), app.id.to_string())]),
        ..Default::default()
    };
    e.dc.create_container(&orphan).await.unwrap();

    // During the second deploy there are always one or two containers running: never zero.
    let saw_zero = std::sync::atomic::AtomicBool::new(false);
    let done = std::sync::atomic::AtomicBool::new(false);
    let watch = async {
        while !done.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if e.running(app.id).await.is_empty() {
                saw_zero.store(true, Ordering::SeqCst);
            }
        }
    };
    let deploy = async {
        let r = e.deploy(app.id).await;
        done.store(true, Ordering::SeqCst);
        r
    };
    let ((d2, log), ()) = tokio::join!(deploy, watch);
    assert_eq!(d2.status, store::DEPLOY_LIVE, "second deployment: {}\n{log}", d2.error);
    assert!(!saw_zero.load(Ordering::SeqCst), "there was a moment with no container running");
    assert_eq!(e.running(app.id).await, vec![apps::container_name(&app, d2.id)], "{log}");
    let left = e.dc.containers_with_label(&format!("dockfly.app={}", app.id)).await.unwrap();
    assert_eq!(left.len(), 1, "only the live container must be left: {left:?}\n{log}");
    let old = e.st.get_app_deployment(d1.id).await.unwrap().unwrap();
    let got = e.st.get_app(app.id).await.unwrap().unwrap();
    assert_eq!(old.status, store::DEPLOY_REPLACED);
    assert_eq!(got.current_deployment_id, Some(d2.id));
    assert!(e.hooks.applied.load(Ordering::SeqCst) >= 2);
    e.clean(app.id).await;
}

#[tokio::test]
async fn volumes_survive_and_recreate() {
    let Some(e) = real().await else { return };
    let app = e
        .create(App {
            image: "alpine:3.20".into(),
            command: "sh -c 'date +%s%N >> /data/starts; sleep 3600'".into(),
            volumes: vec![AppVolume { name: "data".into(), path: "/data".into() }],
            ..image_app("db-recreate")
        })
        .await;
    for i in 0..2 {
        let (d, log) = e.deploy(app.id).await;
        assert_eq!(d.status, store::DEPLOY_LIVE, "deployment {}: {}\n{log}", i + 1, d.error);
        if i == 1 {
            assert!(log.contains("is stopped before starting the new one"), "with volumes the recreate strategy must be used:\n{log}");
        }
    }
    // Both starts wrote to the same volume: the data persists.
    let got = e.st.get_app(app.id).await.unwrap().unwrap();
    let out = e.exec(&got.current.unwrap().container, &["wc", "-l", "/data/starts"]).await;
    assert!(out.trim().starts_with('2'), "the volume must keep the data across deployments: {out:?}");
    assert_eq!(e.running(app.id).await.len(), 1, "with volumes there must never be two instances");
    e.clean(app.id).await;
}

#[tokio::test]
async fn failed_deploy_keeps_previous_version() {
    let Some(e) = real().await else { return };
    let mut app = e.create(App { image: "alpine:3.20".into(), command: "sleep 3600".into(), ..image_app("api-fails") }).await;
    let (good, _) = e.deploy(app.id).await;
    assert_eq!(good.status, store::DEPLOY_LIVE, "good deployment: {}", good.error);

    app.command = r#"sh -c 'echo "DATABASE_URL is missing"; exit 3'"#.into();
    e.st.update_app(&app).await.unwrap();
    let (bad, log) = e.deploy(app.id).await;
    assert!(bad.status == store::DEPLOY_FAILED && bad.error.contains("code 3"), "{} {:?}", bad.status, bad.error);
    assert!(log.contains("DATABASE_URL is missing"), "the log must include the failed container's output:\n{log}");
    assert_eq!(e.running(app.id).await, vec![apps::container_name(&app, good.id)], "the previous version must keep serving");
    assert_eq!(e.st.get_app(app.id).await.unwrap().unwrap().current_deployment_id, Some(good.id));
    e.clean(app.id).await;
}

#[tokio::test]
async fn deploy_from_dockerfile() {
    let Some(e) = real().await else { return };
    let git = common::fake_git::start().await;
    git.set_repo("oswa/api", &["main"]);
    git.set_sha("c1");
    let dockerfile = "FROM alpine:3.20\nRUN echo 'built by dockfly' > /message\nCMD [\"sh\", \"-c\", \"cat /message; sleep 3600\"]\n";
    git.set_tarball(common::fake_git::make_tarball("oswa-api-c1", &[("service/Dockerfile", dockerfile)]));
    let mut conn = store::GitConnection {
        provider: "github".into(),
        base_url: git.url().into(),
        username: "oswa".into(),
        token_enc: e.secrets.seal(b"t"),
        ..Default::default()
    };
    e.st.create_git_connection(&mut conn).await.unwrap();
    let app = e
        .create(App {
            source: store::APP_SOURCE_GIT.into(),
            git_connection_id: Some(conn.id),
            repo: "oswa/api".into(),
            branch: "main".into(),
            root_dir: "service".into(),
            ..image_app("api-git")
        })
        .await;
    let (d, log) = e.deploy(app.id).await;
    assert!(
        d.status == store::DEPLOY_LIVE && d.image == format!("dockfly/api-git:{}", d.id) && d.commit_sha == "c1",
        "deploy from a Dockerfile: {d:?}\n{log}"
    );
    assert!(e.logs_of(&d.container).await.contains("built by dockfly"), "the container must run the image that was built");
    e.clean(app.id).await;
}

#[tokio::test]
async fn stop_start_remove() {
    let Some(e) = real().await else { return };
    let app = e
        .create(App {
            image: "alpine:3.20".into(),
            command: "sleep 3600".into(),
            volumes: vec![AppVolume { name: "data".into(), path: "/data".into() }],
            ..image_app("lifecycle")
        })
        .await;
    e.deploy(app.id).await;
    let got = e.st.get_app(app.id).await.unwrap().unwrap();
    e.m.stop(&got).await.unwrap();
    assert!(e.running(app.id).await.is_empty(), "stop must stop the container");
    let got = e.st.get_app(app.id).await.unwrap().unwrap();
    assert!(got.stopped, "the app must be left marked as stopped");
    e.m.start(&got).await.unwrap();
    assert_eq!(e.running(app.id).await.len(), 1);
    e.m.remove(&got, true).await.unwrap();
    assert!(!e.dc.volume_exists(&apps::volume_name(&got, &got.volumes[0])).await.unwrap(), "remove with data must delete the volumes");
    assert!(e.dc.containers_with_label(&format!("dockfly.app={}", app.id)).await.unwrap().is_empty());

    // Without data, the volume stays.
    let keep = e
        .create(App {
            image: "alpine:3.20".into(),
            command: "sleep 3600".into(),
            volumes: vec![AppVolume { name: "data".into(), path: "/data".into() }],
            ..image_app("lifecycle-keep")
        })
        .await;
    e.deploy(keep.id).await;
    let got = e.st.get_app(keep.id).await.unwrap().unwrap();
    e.m.remove(&got, false).await.unwrap();
    let volume = apps::volume_name(&got, &got.volumes[0]);
    assert!(e.dc.volume_exists(&volume).await.unwrap(), "remove without data keeps the volumes");
    e.dc.remove_volume(&volume).await.unwrap();
}
