//! Compose apps against `FakeDocker` (through `docker_shim` when the proxy is on, so that Dockfly's
//! IP on the run's network is a loopback address the test can listen on); `compose_app` needs a
//! real Docker and runs only with `DOCKFLY_DOCKER_TESTS=1`.

mod common;
mod docker_shim;

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use common::fake_docker::{self, FakeDocker, Recorded, frame};
use common::fake_git::{self, FakeGit};
use dockfly::apps::compose::{COMPOSE_IMAGE, override_json};
use dockfly::apps::{Config, Hooks, Manager};
use dockfly::docker::{ContainerSpec, Docker, SelfInfo};
use dockfly::dockerproxy::{PROJECT_LABEL, Proxy};
use dockfly::gitauth::Resolver;
use dockfly::gitprovider::Commit;
use dockfly::secrets::SecretBox;
use dockfly::store::{self, App, AppDeployment, AppJob, Store};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const NETWORK: &str = "dockfly";
const COMPOSE: &str = "services:\n  web:\n    image: whoami\n    volumes:\n      - ./uploads:/app/uploads\n";
const RELATIVE_WARNING: &str =
    "⚠ the service web mounts \"./uploads\", a relative path: that will not work in Dockfly. Use a named volume (e.g. data:/path).";

#[derive(Default)]
struct TestHooks {
    applied: AtomicUsize,
}

#[async_trait]
impl Hooks for TestHooks {
    async fn apply(&self) -> anyhow::Result<()> {
        self.applied.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn on_finish(&self, _deployment_id: i64) {}
    async fn on_job_failed(&self, _app: &App, _job: &AppJob, _exit_code: i64) {}
}

struct Env {
    fake: FakeDocker,
    /// A client of the fake, to set the scene.
    dc: Docker,
    st: Arc<Store>,
    m: Arc<Manager>,
    hooks: Arc<TestHooks>,
    conn_id: i64,
    _git: FakeGit,
    _shim: Option<docker_shim::Shim>,
    _dir: tempfile::TempDir,
}

/// A loopback address of its own per test (they run at once, all on port 2375).
fn loopback(n: u32) -> String {
    format!("127.0.{}.{n}", std::process::id() % 250 + 1)
}

/// The running manager. With `proxy_ip`, the Docker proxy is on and Dockfly's container (`dockfly`)
/// gets that IP on every helper network.
async fn setup(proxy_ip: Option<String>) -> Env {
    dockfly::install_crypto_provider();
    let fake = fake_docker::start().await;
    let dc = Docker::connect(&fake.socket()).unwrap();
    dc.create_network(NETWORK).await.unwrap();
    let shim = match &proxy_ip {
        Some(ip) => Some(docker_shim::start(fake.socket_path(), Some(ip.clone())).await),
        None => None,
    };
    let socket = shim.as_ref().map_or(fake.socket(), |s| s.socket.clone());
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("builds")).unwrap();
    let st = Arc::new(Store::open(&dir.path().join("t.db")).await.unwrap());
    let secrets = Arc::new(SecretBox::new(&[7; 32]).unwrap());
    let m = Arc::new(Manager::new(Config {
        store: st.clone(),
        docker: Some(Docker::connect(&socket).unwrap()),
        secrets: secrets.clone(),
        providers: Arc::new(Resolver::new(st.clone(), secrets.clone())),
        log_dir: dir.path().join("builds"),
        network: NETWORK.into(),
        compose_proxy: None,
        self_container: String::new(),
        host_docker_socket: "/var/run/docker.sock".into(),
        remote: None,
    }));
    if proxy_ip.is_some() {
        fake.set_self(SelfInfo { ips: BTreeMap::from([(NETWORK.to_string(), "172.18.0.250".to_string())]), ..Default::default() });
        m.set_compose_proxy(Arc::new(Proxy::new(dc.clone(), Vec::new(), NETWORK.into())), "dockfly".into());
    }
    let hooks = Arc::new(TestHooks::default());
    tokio::spawn(m.clone().run(hooks.clone()));

    let git = fake_git::start().await;
    git.set_repo("oswa/stack", &["main"]);
    git.set_sha("c1");
    git.set_tarball(fake_git::make_tarball("oswa-stack-c1", &[("docker-compose.yml", COMPOSE)]));
    let mut conn = store::GitConnection {
        provider: "github".into(),
        base_url: git.url().into(),
        username: "oswa".into(),
        token_enc: secrets.seal(b"t"),
        ..Default::default()
    };
    st.create_git_connection(&mut conn).await.unwrap();

    // The web service's container, as Compose leaves it, and another app's with the same service.
    fake.add_image("whoami");
    for (name, project) in [("dockfly-other-web-1", "dockfly-other"), ("dockfly-stack-web-1", "dockfly-stack")] {
        let labels = HashMap::from([
            (PROJECT_LABEL.to_string(), project.to_string()),
            ("com.docker.compose.service".to_string(), "web".to_string()),
        ]);
        let id = dc.create_container(&ContainerSpec { name: name.into(), image: "whoami".into(), labels, ..Default::default() }).await.unwrap();
        dc.start_container(&id).await.unwrap();
    }
    Env { fake, dc, st, m, hooks, conn_id: conn.id, _git: git, _shim: shim, _dir: dir }
}

impl Env {
    async fn create(&self, name: &str, service: &str) -> App {
        let mut a = App {
            name: name.into(),
            source: store::APP_SOURCE_COMPOSE.into(),
            git_connection_id: Some(self.conn_id),
            repo: "oswa/stack".into(),
            branch: "main".into(),
            compose_service: service.into(),
            port: 80,
            ..Default::default()
        };
        self.st.create_app(&mut a).await.unwrap();
        self.st.get_app(a.id).await.unwrap().unwrap()
    }

    async fn deploy(&self, app: &App) -> (AppDeployment, String) {
        let d = self.m.enqueue(app.id, store::TRIGGER_MANUAL, Commit::default(), "").await.unwrap();
        let log = wait_log(&self.m, d.id).await;
        (self.st.get_app_deployment(d.id).await.unwrap().unwrap(), log)
    }

    /// The helpers' create requests, in order.
    fn helpers(&self) -> Vec<Recorded> {
        self.fake.requests_to("/containers/create").into_iter().filter(|r| r.query.contains("name=dockfly-compose-")).collect()
    }

    fn helper_left(&self) -> bool {
        self.fake.containers().iter().any(|c| c.starts_with("dockfly-compose-"))
    }
}

/// Waits for the deploy log's last line, which marks the real end.
async fn wait_log(m: &Manager, id: i64) -> String {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(60) {
        let log = std::fs::read_to_string(m.log_path(id)).unwrap_or_default();
        if log.contains("\n✔ ") || log.contains("\n✘ ") {
            return log;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("deployment {id} did not finish");
}

/// Polls until `check` holds, for at most `limit`.
async fn within<F: Future<Output = bool>>(limit: Duration, what: &str, mut check: impl FnMut() -> F) {
    let start = Instant::now();
    while start.elapsed() < limit {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("not within {limit:?}: {what}");
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|s| s.as_str().map(String::from)).collect()
}

fn up_cmd() -> Vec<String> {
    "docker compose -p dockfly-stack -f docker-compose.yml -f .dockfly.override.yml up -d --build --remove-orphans --wait --wait-timeout 180"
        .split(' ')
        .map(String::from)
        .collect()
}

#[tokio::test]
async fn compose_steps_match_go() {
    let e = setup(None).await;
    e.fake.set_exec_output(frame(1, b"compose says hi\n"));
    let app = e.create("stack", "web").await;
    let (d, log) = e.deploy(&app).await;
    assert_eq!(d.status, store::DEPLOY_LIVE, "{}\n{log}", d.error);
    assert_eq!(d.container, "dockfly-stack-web-1", "the web container takes the traffic, not another app's");
    assert_eq!(d.image, "compose: docker-compose.yml");
    assert_eq!(e.st.get_app(app.id).await.unwrap().unwrap().current_deployment_id, Some(d.id));
    assert!(e.hooks.applied.load(Ordering::SeqCst) >= 1);

    // docker:cli pulled because it was missing, then the command line, the helper's output and the
    // relative-bind warning after the run.
    let pulled = log.find(&format!("▶ Pulling {COMPOSE_IMAGE}…")).expect("pulled");
    let command = log.find("▶ docker compose -f docker-compose.yml up -d --build --wait").expect("the command line");
    let output = log.find("compose says hi").expect("the helper's output");
    let warning = log.find(RELATIVE_WARNING).expect("the relative-bind warning");
    assert!(pulled < command && command < output && output < warning, "{log}");

    let helper = e.helpers().pop().expect("a helper");
    let body = helper.json();
    assert_eq!(strs(&body["Cmd"]), up_cmd());
    assert_eq!(body["Image"], COMPOSE_IMAGE);
    assert_eq!(body["WorkingDir"], "/project");
    assert_eq!(body["Labels"], json!({"dockfly.app.helper": "stack"}));
    assert!(!e.helper_left(), "the helper is removed after the run");

    // The project went in with the override.
    let put = e.fake.requests_to("/archive").pop().expect("the project was copied");
    assert!(put.query.contains("path=/"), "{}", put.query);
    let mut files = BTreeMap::new();
    for entry in tar::Archive::new(&put.body[..]).entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().display().to_string();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        files.insert(name, data);
    }
    assert_eq!(files.get("project/docker-compose.yml").map(Vec::as_slice), Some(COMPOSE.as_bytes()));
    assert_eq!(files.get("project/.dockfly.override.yml"), Some(&override_json(NETWORK, "web")));

    // docker:cli is pulled only when missing.
    let (d2, log2) = e.deploy(&app).await;
    assert_eq!(d2.status, store::DEPLOY_LIVE, "{}\n{log2}", d2.error);
    assert!(!log2.contains("▶ Pulling"), "{log2}");
    assert_eq!(e.fake.requests_to("/images/create").len(), 1);

    // A web service with no running container.
    let mut app = e.st.get_app(app.id).await.unwrap().unwrap();
    app.compose_service = "api".into();
    e.st.update_app(&app).await.unwrap();
    let (d3, log3) = e.deploy(&app).await;
    assert_eq!(d3.status, store::DEPLOY_FAILED, "{log3}");
    assert_eq!(d3.error, "no running container for the service \"api\": check the name of the web service");

    // remove: `down` only when a deployment exists; --volumes with the data.
    let fresh = e.create("fresh", "web").await;
    let before = e.helpers().len();
    e.m.remove(&fresh, true).await.unwrap();
    assert_eq!(e.helpers().len(), before, "no deployment: no helper");
    let app = e.st.get_app(app.id).await.unwrap().unwrap();
    e.m.remove(&app, false).await.unwrap();
    let down = "docker compose -p dockfly-stack down --remove-orphans";
    assert_eq!(strs(&e.helpers().pop().unwrap().json()["Cmd"]).join(" "), down);
    e.m.remove(&app, true).await.unwrap();
    assert_eq!(strs(&e.helpers().pop().unwrap().json()["Cmd"]).join(" "), format!("{down} --volumes"));
    assert!(!e.helper_left());
}

#[tokio::test]
async fn compose_helper_gets_the_proxy_not_the_socket() {
    let ip = loopback(10);
    let e = setup(Some(ip.clone())).await;
    let app = e.create("stack", "web").await;
    let (d, log) = e.deploy(&app).await;
    assert_eq!(d.status, store::DEPLOY_LIVE, "{}\n{log}", d.error);
    let body = e.helpers().pop().unwrap().json();
    let host = &body["HostConfig"];
    assert!(host["Binds"].is_null(), "no socket with the proxy: {host}");
    assert_eq!(strs(&host["CapDrop"]), ["ALL"]);
    let network = host["NetworkMode"].as_str().unwrap().to_string();
    assert!(network.starts_with("dockfly-compose-stack-"), "{network}");
    let created = e.fake.requests_to("/networks/create").into_iter().find(|r| r.json()["Name"] == network.as_str()).expect("the run's network");
    assert_eq!(created.json()["Internal"], true);
    assert_eq!(created.json()["Labels"], json!({"dockfly.app.helper": "stack"}));
    assert!(strs(&body["Env"]).contains(&format!("DOCKER_HOST=tcp://{ip}:2375")), "{}", body["Env"]);
    assert!(strs(&body["Env"]).contains(&"DOCKER_BUILDKIT=0".to_string()), "BuildKit does not go through the proxy: {}", body["Env"]);
    assert!(!e.fake.network_exists(&network), "the run's network is removed afterwards");
    assert!(!e.fake.networks_of("dockfly").contains(&network));

    // Without the proxy (Go's fallback): the host's socket and the default capabilities.
    let e = setup(None).await;
    let app = e.create("stack", "web").await;
    let (d, log) = e.deploy(&app).await;
    assert_eq!(d.status, store::DEPLOY_LIVE, "{}\n{log}", d.error);
    let body = e.helpers().pop().unwrap().json();
    assert_eq!(strs(&body["HostConfig"]["Binds"]), ["/var/run/docker.sock:/var/run/docker.sock"]);
    assert!(body["HostConfig"]["CapDrop"].is_null(), "KeepCaps: {}", body["HostConfig"]);
    assert!(body["HostConfig"]["NetworkMode"].is_null());
    assert!(!strs(&body["Env"]).iter().any(|v| v.starts_with("DOCKER_HOST=") || v.starts_with("DOCKER_BUILDKIT=")));
}

/// A deploy whose helper never finishes (its wait stalls): the deployment, the run's network and
/// the proxy's address.
async fn stalled(e: &Env) -> (AppDeployment, String, String) {
    e.fake.stall("/wait");
    let app = e.create("stack", "web").await;
    let d = e.m.enqueue(app.id, store::TRIGGER_MANUAL, Commit::default(), "").await.unwrap();
    within(Duration::from_secs(30), "the helper's wait", || async move { !e.fake.requests_to("/wait").is_empty() }).await;
    let body = e.helpers().pop().unwrap().json();
    let network = body["HostConfig"]["NetworkMode"].as_str().unwrap().to_string();
    let host = strs(&body["Env"]).into_iter().find_map(|v| v.strip_prefix("DOCKER_HOST=tcp://").map(String::from)).unwrap();
    (d, network, host)
}

#[tokio::test]
async fn proxy_listens_only_on_the_run_network() {
    let ip = loopback(11);
    let e = setup(Some(ip.clone())).await;
    let (d, _, addr) = stalled(&e).await;
    assert_eq!(addr, format!("{ip}:2375"), "the IP Docker gave Dockfly on the run's network, never 0.0.0.0");
    let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
    s.write_all(b"GET /v1.44/_ping HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    assert!(out.starts_with("HTTP/1.1 200") && out.ends_with("OK"), "{out}");
    // Another address of this machine: nothing listens there.
    assert!(tokio::net::TcpStream::connect(format!("{}:2375", loopback(111))).await.is_err());
    e.m.cancel(d.id).await.unwrap();
}

#[tokio::test]
async fn cancel_removes_the_helper_and_its_network() {
    let e = setup(Some(loopback(12))).await;
    let (d, network, addr) = stalled(&e).await;
    assert!(e.helper_left() && e.fake.network_exists(&network));
    e.m.cancel(d.id).await.unwrap();
    let (env, net) = (&e, &network);
    within(Duration::from_secs(2), "the helper, Dockfly's endpoint and the network removed", || async move {
        !env.helper_left() && !env.fake.networks_of("dockfly").contains(net) && !env.fake.network_exists(net)
    })
    .await;
    assert!(tokio::net::TcpStream::connect(&addr).await.is_err(), "the proxy stopped listening");
    let log = wait_log(&e.m, d.id).await;
    assert!(log.ends_with("\n✘ canceled\n"), "{log}");
    assert_eq!(e.st.get_app_deployment(d.id).await.unwrap().unwrap().status, store::DEPLOY_CANCELED);
}

#[tokio::test]
async fn cleanup_removes_leftover_helper_networks() {
    let e = setup(Some(loopback(13))).await;
    let helper = HashMap::from([("dockfly.app.helper".to_string(), "stack".to_string())]);
    e.dc.create_internal_network("dockfly-compose-stack-1", helper).await.unwrap();
    e.dc.connect_network("dockfly-compose-stack-1", "dockfly").await.unwrap();
    e.dc.create_network("keep-me").await.unwrap();
    e.m.cleanup_proxy_networks().await;
    assert!(!e.fake.network_exists("dockfly-compose-stack-1"));
    assert!(e.fake.network_exists("keep-me"));

    // Without the proxy there is nothing to clean (Go returns at once).
    let e = setup(None).await;
    let helper = HashMap::from([("dockfly.app.helper".to_string(), "stack".to_string())]);
    e.dc.create_internal_network("dockfly-compose-stack-2", helper).await.unwrap();
    e.m.cleanup_proxy_networks().await;
    assert!(e.fake.network_exists("dockfly-compose-stack-2"));
}

// --- With a real Docker ---

/// Go's `TestComposeApp`.
#[tokio::test]
async fn compose_app() {
    if std::env::var("DOCKFLY_DOCKER_TESTS").as_deref() != Ok("1") {
        return; // set DOCKFLY_DOCKER_TESTS=1 to run it against a real Docker
    }
    const TEST_NETWORK: &str = "dockfly-apps-test";
    dockfly::install_crypto_provider();
    let dc = Docker::connect("/var/run/docker.sock").unwrap();
    if !dc.available().await {
        return;
    }
    dc.create_network(TEST_NETWORK).await.unwrap();
    let compose = "services:\n  web:\n    image: traefik/whoami\n  cache:\n    image: redis:7-alpine\n    volumes:\n      - data:/data\nvolumes:\n  data: {}\n";
    let git = fake_git::start().await;
    git.set_repo("oswa/stack", &["main"]);
    git.set_sha("c1");
    git.set_tarball(fake_git::make_tarball("oswa-stack-c1", &[("docker-compose.yml", compose)]));
    let dir = tempfile::tempdir().unwrap();
    let st = Arc::new(Store::open(&dir.path().join("t.db")).await.unwrap());
    let secrets = Arc::new(SecretBox::new(&[9; 32]).unwrap());
    let m = Arc::new(Manager::new(Config {
        store: st.clone(),
        docker: Some(dc.clone()),
        secrets: secrets.clone(),
        providers: Arc::new(Resolver::new(st.clone(), secrets.clone())),
        log_dir: dir.path().join("builds"),
        network: TEST_NETWORK.into(),
        compose_proxy: None,
        self_container: String::new(),
        host_docker_socket: "/var/run/docker.sock".into(),
        remote: None,
    }));
    tokio::spawn(m.clone().run(Arc::new(TestHooks::default())));
    let mut conn = store::GitConnection {
        provider: "github".into(),
        base_url: git.url().into(),
        username: "oswa".into(),
        token_enc: secrets.seal(b"t"),
        ..Default::default()
    };
    st.create_git_connection(&mut conn).await.unwrap();
    let mut app = App {
        name: "stack".into(),
        source: store::APP_SOURCE_COMPOSE.into(),
        git_connection_id: Some(conn.id),
        repo: "oswa/stack".into(),
        branch: "main".into(),
        compose_service: "web".into(),
        port: 80,
        ..Default::default()
    };
    st.create_app(&mut app).await.unwrap();

    let d = m.enqueue(app.id, store::TRIGGER_MANUAL, Commit::default(), "").await.unwrap();
    let log = wait_log(&m, d.id).await;
    let d = st.get_app_deployment(d.id).await.unwrap().unwrap();
    assert_eq!(d.status, store::DEPLOY_LIVE, "deploy with Compose: {}\n{log}", d.error);
    assert_eq!(d.container, "dockfly-stack-web-1", "the web container must be the one that takes traffic");
    let info = dc.inspect_container(&d.container).await.unwrap();
    assert!(info.ips.get(TEST_NETWORK).is_some_and(|ip| !ip.is_empty()), "the web service must be on Dockfly's network: {:?}", info.ips);
    let project = format!("{PROJECT_LABEL}=dockfly-stack");
    assert_eq!(dc.containers_with_label(&project).await.unwrap().len(), 2, "the project must have 2 containers");
    let got = st.get_app(app.id).await.unwrap().unwrap();
    m.remove(&got, true).await.unwrap();
    assert!(dc.containers_with_label(&project).await.unwrap().is_empty(), "compose down must delete the containers");
    assert!(!dc.volume_exists("dockfly-stack_data").await.unwrap(), "with data, compose down must delete the volumes");
}
