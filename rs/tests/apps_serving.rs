//! Apps from a Go install served after the upgrade, and the binary's startup with and without
//! Docker (Go's `cmd/dockfly/main.go`).

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use common::fake_docker::{self, FakeDocker};
use common::fake_git::{self, FakeGit};
use dockfly::docker::{ContainerSpec, Docker, SelfInfo};
use dockfly::proxy::table::Step;
use dockfly::store::{AppDeployment, DEPLOY_FAILED, Store};
use reqwest::Method;
use sea_orm::ConnectionTrait;
use serde_json::{Value, json};

const SITES_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/go-v0.9.0-sites");
const TOKEN: &str = "dfy_c2c2d35cf82f11e2b68a18bd5a71cf0a6437cbd7bbaa06af";
const LIVE: &str = "dockfly-app-shop-1";
/// A deployment Go was running when it stopped.
const CUT_SHORT: &str = "dockfly-app-shop-2";

/// The sites fixture with the app `shop` added as Go writes it: `shop.example.com` on port 80
/// behind access list 1, its live deployment and one that was running when Go stopped.
async fn seeded() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    common::copy_dir(Path::new(SITES_FIXTURE), dir.path());
    let st = Store::open(&dir.path().join("dockfly.db")).await.unwrap();
    let t = "'2026-12-01 10:00:00.5+00:00'";
    let app = "(SELECT id FROM apps WHERE name = 'shop')";
    for sql in [
        format!(
            "INSERT INTO apps (name, source, image, domains, port, access_list_id, created_at, updated_at)
             VALUES ('shop', 'image', 'nginx', '[\"shop.example.com\"]', 80, 1, {t}, {t})"
        ),
        format!(
            "INSERT INTO app_deployments (app_id, status, trigger, container, created_at) VALUES
             ({app}, 'live', 'manual', '{LIVE}', {t}), ({app}, 'running', 'manual', '{CUT_SHORT}', {t})"
        ),
        format!("UPDATE apps SET current_deployment_id = (SELECT id FROM app_deployments WHERE container = '{LIVE}') WHERE name = 'shop'"),
    ] {
        st.db().execute_unprepared(&sql).await.unwrap();
    }
    st.db().clone().close().await.unwrap();
    dir
}

/// The deployment of `shop` whose container is `container`.
async fn deployment(st: &Store, container: &str) -> AppDeployment {
    let app = st.list_apps().await.unwrap().into_iter().find(|a| a.name == "shop").expect("shop");
    st.list_app_deployments(app.id, 20).await.unwrap().into_iter().find(|d| d.container == container).expect(container)
}

async fn call(base: &str, m: Method, path: &str, body: Value) -> (u16, Value) {
    let mut r = reqwest::Client::new().request(m, format!("{base}/api{path}")).bearer_auth(TOKEN);
    if !body.is_null() {
        r = r.json(&body);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

/// Polls until `check` gives a value (30 s).
async fn eventually<T, F: Future<Output = Option<T>>>(what: &str, mut check: impl FnMut() -> F) -> T {
    for _ in 0..600 {
        if let Some(v) = check().await {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn upgrade_routes_go_apps() {
    let fake = fake_docker::start().await;
    fake.add_image("nginx");
    let dc = Docker::connect(&fake.socket()).unwrap();
    for name in [LIVE, CUT_SHORT] {
        dc.create_container(&ContainerSpec { name: name.into(), image: "nginx".into(), ..Default::default() }).await.unwrap();
    }
    dc.start_container(LIVE).await.unwrap();
    let seed = seeded().await;
    let socket = fake.socket();
    let app = common::start_from_dir(seed.path(), |c| c.docker_socket = socket).await;
    // The deploy queue, as main starts it.
    let hooks: Arc<dyn dockfly::apps::Hooks> = Arc::new(app.state.clone());
    tokio::spawn(app.state.apps.clone().run(hooks));

    // The proxy sends the app's domain to its container, behind its access list.
    let table = app.state.shared.table.load_full();
    let router = table.find(false, "shop.example.com", "/").expect("a route for the app");
    let upstream = router.upstream.as_ref().expect("an upstream");
    assert_eq!((upstream.scheme.as_str(), upstream.host.as_str(), upstream.port), ("http", LIVE, 80));
    assert!(router.steps.iter().any(|s| matches!(s, Step::IpAllow(_) | Step::BasicAuth(_))), "{:?}", router.steps);

    // The deployment Go was running is marked failed and its container removed; the live one runs.
    let st = &app.state.store;
    let cut = eventually("the interrupted deployment", || async {
        Some(deployment(st, CUT_SHORT).await).filter(|d| d.status == DEPLOY_FAILED)
    })
    .await;
    assert_eq!(cut.error, "interrupted by a Dockfly restart");
    // Marked failed before its container is removed, as in Go.
    eventually("the cut-short container removed", || async { (!fake.containers().contains(&CUT_SHORT.to_string())).then_some(()) }).await;
    assert!(fake.is_running(LIVE));

    let (code, apps) = call(&app.base, Method::GET, "/apps", Value::Null).await;
    assert_eq!(code, 200, "{apps}");
    let shop = apps.as_array().unwrap().iter().find(|a| a["name"] == "shop").expect("shop is listed");
    assert_eq!(shop["state"], "running", "{shop}");
    assert_eq!(shop["domains"], json!(["shop.example.com"]));
}

/// The real binary, killed on drop. The Docker socket is a missing one unless `env` sets it.
struct Binary {
    child: Child,
    base: String,
    /// Reads the log while it runs, so a full pipe never blocks the child.
    log: Option<std::thread::JoinHandle<String>>,
}

impl Binary {
    async fn start(data: &Path, env: &[(&str, &str)]) -> Binary {
        let (panel, sites) = (common::free_port(), common::free_port());
        let mut child = Command::new(env!("CARGO_BIN_EXE_dockfly"))
            .env_clear()
            .env("DOCKFLY_DATA_DIR", data)
            .env("DOCKFLY_LISTEN", format!("127.0.0.1:{panel}"))
            .env("DOCKFLY_STATIC_ADDR", format!("127.0.0.1:{sites}"))
            .env("DOCKFLY_PROXY", "off")
            .env("DOCKFLY_DOCKER_SOCKET", common::docker_socket(data))
            .envs(env.iter().copied())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let base = format!("http://127.0.0.1:{panel}");
        let stdout = child.stdout.take().unwrap();
        let log = Some(std::thread::spawn(move || std::io::read_to_string(stdout).unwrap_or_default()));
        let b = Binary { child, base, log };
        eventually("the panel", || async { tokio::net::TcpStream::connect(("127.0.0.1", panel)).await.ok() }).await;
        b
    }

    /// Stops it with SIGTERM; the exit code and the log.
    async fn stop(mut self) -> (Option<i32>, String) {
        // SAFETY: a plain signal to a child that has not been waited for.
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) }, 0);
        for _ in 0..300 {
            if let Some(status) = self.child.try_wait().unwrap() {
                let log = self.log.take().unwrap().join().unwrap();
                return (status.code(), log);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("dockfly is still running");
    }
}

impl Drop for Binary {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Creates the site `name` linked to `oswa/web` on `git` with `build_command`, builds it and
/// returns the finished build.
async fn build(base: &str, git: &FakeGit, name: &str, build_command: &str) -> Value {
    let conn = json!({"provider": "github", "base_url": git.url(), "token": "good"});
    let (code, conn) = call(base, Method::POST, "/git/connections", conn).await;
    assert_eq!(code, 201, "{conn}");
    let (code, site) = call(base, Method::POST, "/sites", json!({"name": name, "domains": [format!("{name}.test")]})).await;
    assert_eq!(code, 201, "{site}");
    let link = json!({"connection_id": conn["id"], "repo": "oswa/web", "branch": "main", "build_command": build_command});
    let (code, res) = call(base, Method::PUT, &format!("/sites/{}/git", site["id"]), link).await;
    assert_eq!(code, 200, "{res}");
    let (code, b) = call(base, Method::POST, &format!("/sites/{}/builds", site["id"]), Value::Null).await;
    assert_eq!(code, 202, "{b}");
    let path = format!("/builds/{}", b["id"]);
    eventually("the build", || async { Some(call(base, Method::GET, &path, Value::Null).await.1).filter(|b| b["finished_at"].is_string()) }).await
}

#[tokio::test]
async fn startup_without_docker() {
    dockfly::install_crypto_provider();
    let data = seeded().await;
    let git = fake_git::start().await;
    // Missing even with DOCKFLY_DOCKER_TESTS=1.
    let missing = data.path().join("no-docker.sock").display().to_string();
    let dockfly = Binary::start(data.path(), &[("DOCKFLY_DOCKER_SOCKET", &missing)]).await;
    let base = dockfly.base.clone();

    // The apps are listed, with no state.
    let (code, apps) = call(&base, Method::GET, "/apps", Value::Null).await;
    assert_eq!(code, 200, "{apps}");
    let shop = apps.as_array().unwrap().iter().find(|a| a["name"] == "shop").expect("shop is listed").clone();
    assert_eq!(shop["state"], "");
    // A deploy fails with Go's text.
    let (code, res) = call(&base, Method::POST, &format!("/apps/{}/deploy", shop["id"]), Value::Null).await;
    let detail = "Docker is not available: mount /var/run/docker.sock";
    assert_eq!(code, 503, "{res}");
    assert_eq!(res, json!({"error": detail, "code": "unexpected_error", "params": {"detail": detail}}));
    assert_eq!(call(&base, Method::GET, "/docker/containers", Value::Null).await, (200, json!({"available": false, "containers": []})));
    let (_, status) = call(&base, Method::GET, "/status", Value::Null).await;
    assert_eq!(status["docker_available"], false);
    // A build without commands needs no Docker.
    let b = build(&base, &git, "plain", "").await;
    assert_eq!(b["status"], "success", "{b}");

    let (code, log) = dockfly.stop().await;
    assert_eq!(code, Some(0), "{log}");
    assert!(log.contains("Docker socket not available: containers cannot be listed"), "{log}");
    // Even without Docker the interrupted deployment is closed.
    let st = Store::open(&data.path().join("dockfly.db")).await.unwrap();
    let cut = deployment(&st, CUT_SHORT).await;
    assert_eq!((cut.status.as_str(), cut.error.as_str()), (DEPLOY_FAILED, "interrupted by a Dockfly restart"));
}

/// The body of the request that created the container `name`.
fn created(fake: &FakeDocker, name: &str) -> Value {
    let creates = fake.requests_to("/containers/create");
    creates.iter().find(|r| r.query.contains(&format!("name={name}"))).expect(name).json()
}

/// The networks Dockfly asked Docker to create.
fn networks_created(fake: &FakeDocker) -> Vec<String> {
    fake.requests_to("/networks/create").iter().map(|r| r.json()["Name"].as_str().unwrap_or_default().to_string()).collect()
}

#[tokio::test]
async fn egress_off_or_missing() {
    dockfly::install_crypto_provider();
    const WARNING: &str = "builds will have unrestricted network access";
    // DOCKFLY_BUILD_EGRESS=open, inside a container: no proxy and, as in Go, no warning. Filtered
    // but outside a container: no proxy, and the warning says why.
    for (open, in_docker) in [(true, true), (false, false)] {
        let fake = fake_docker::start().await;
        if in_docker {
            fake.set_self(SelfInfo { image: "ghcr.io/dockfly/dockfly:1".into(), ips: BTreeMap::from([("bridge".to_string(), "172.17.0.2".to_string())]), ..Default::default() });
        }
        let (git, data) = (fake_git::start().await, seeded().await);
        let socket = fake.socket();
        let mut env = vec![("DOCKFLY_DOCKER_SOCKET", socket.as_str())];
        if open {
            env.push(("DOCKFLY_BUILD_EGRESS", "open"));
        }
        let dockfly = Binary::start(data.path(), &env).await;
        let b = build(&dockfly.base, &git, "built", "npm run build").await;
        let (code, log) = dockfly.stop().await;
        assert_eq!(code, Some(0), "{log}");

        let body = created(&fake, &format!("dockfly-build-{}", b["id"]));
        assert_eq!(body["HostConfig"]["NetworkMode"], Value::Null, "{body}");
        let env: Vec<&str> = body["Env"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(!env.iter().any(|e| e.to_lowercase().starts_with("http_proxy=") || e.to_lowercase().starts_with("https_proxy=")), "{env:?}");
        let nets = networks_created(&fake);
        assert!(!nets.iter().any(|n| n == "dockfly-build" || n == "dockfly-egress"), "{nets:?}");
        assert!(!fake.containers().contains(&"dockfly-egress".to_string()));
        assert_eq!(log.contains(WARNING), !open, "{log}");
        if !open {
            assert!(log.contains("Dockfly is not running in a container"), "{log}");
            assert!(log.contains("Dockfly is not running in Docker: Compose apps will have full access to Docker"), "{log}");
        } else {
            assert!(log.contains("Docker proxy for Compose active"), "{log}");
        }
        // DOCKFLY_NETWORK exists either way.
        assert!(fake.network_exists("dockfly"));
    }
}
