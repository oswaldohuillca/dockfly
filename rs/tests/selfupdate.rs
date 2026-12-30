//! The self-update against a scripted Docker that plays the containers of an update. Nothing here
//! pulls from or contacts a real registry: the GitHub API is a local server too.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use dockfly::docker::Docker;
use dockfly::docker::client::hostname;
use dockfly::selfupdate::{self, StartError, Updater};
use dockfly::store::Store;
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};

const SOCK: &str = "/var/run/docker.sock";
const LATEST: &str = "oswaldohuillca/dockfly:latest";
const NEW_IMAGE: &str = "oswaldohuillca/dockfly:0.2.0";

// ---- The scripted Docker ----

/// What the new container does once started.
#[derive(Clone, Copy, Default, PartialEq)]
enum Outcome {
    /// Running, with no healthcheck.
    #[default]
    Plain,
    Healthy,
    Unhealthy,
    Starting,
    Exits(i64),
}

#[derive(Clone)]
struct Ctr {
    id: String,
    name: String,
    /// `Config`, `HostConfig`, `Mounts` and `NetworkSettings` as inspected.
    base: Value,
    running: bool,
    started: bool,
    /// Created through the API during the test.
    is_new: bool,
    exit_code: i64,
}

#[derive(Clone, Debug)]
struct Req {
    method: String,
    path: String,
    query: String,
    body: Value,
}

#[derive(Default)]
struct Script {
    reqs: Vec<Req>,
    ctrs: Vec<Ctr>,
    /// `stop`, `rename`, `create`, `start-new`, `start-old`, `pull`.
    fail: HashSet<&'static str>,
    hold_pull: bool,
    outcome: Outcome,
    logs: Vec<u8>,
    next: u64,
}

type Shared = Arc<Mutex<Script>>;

struct Fake {
    _dir: tempfile::TempDir,
    socket: String,
    inner: Shared,
}

/// A multiplexed log frame: kind 1 is stdout, 2 stderr.
fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut out = vec![kind, 0, 0, 0];
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
    out
}

impl Fake {
    async fn start() -> Fake {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docker.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let inner: Shared = Arc::default();
        let app = Router::new().fallback(handle).with_state(inner.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Fake { _dir: dir, socket: path.display().to_string(), inner }
    }

    fn docker(&self) -> Docker {
        Docker::connect(&self.socket).unwrap()
    }

    fn requests(&self) -> Vec<Req> {
        self.inner.lock().unwrap().reqs.clone()
    }

    /// The requests that end with `suffix`, like `/rename`.
    fn requests_to(&self, suffix: &str) -> Vec<Req> {
        self.requests().into_iter().filter(|r| r.path.ends_with(suffix)).collect()
    }

    fn fail(&self, what: &'static str) {
        self.inner.lock().unwrap().fail.insert(what);
    }

    fn hold_pull(&self, hold: bool) {
        self.inner.lock().unwrap().hold_pull = hold;
    }

    fn outcome(&self, outcome: Outcome) {
        self.inner.lock().unwrap().outcome = outcome;
    }

    fn container(&self, name: &str) -> Option<Ctr> {
        self.inner.lock().unwrap().ctrs.iter().find(|c| c.name == name).cloned()
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.inner.lock().unwrap().ctrs.iter().map(|c| c.name.clone()).collect();
        names.sort();
        names
    }

    /// A running container like Dockfly's, with a 64-character `id`. Returns the ID.
    fn add_old(&self, name: &str, id: &str, image: &str, socket_mount: bool) -> String {
        let short = &id[..12];
        let mut mounts = vec![json!({"Type": "volume", "Name": "anon", "Source": "/v/anon", "Destination": "/data"})];
        if socket_mount {
            mounts.push(json!({"Type": "bind", "Source": "/host/docker.sock", "Destination": SOCK}));
        }
        let base = json!({
            "Config": {
                "Hostname": short,
                "Image": image,
                "Env": ["A=b"],
                "Labels": {"org.opencontainers.image.version": "0.1.0", "mine": "yes"},
                "Healthcheck": {"Test": ["CMD", "/usr/local/bin/dockfly", "healthcheck"]},
                "Volumes": {"/data": {}},
                "ExposedPorts": {"81/tcp": {}}
            },
            "HostConfig": {
                "Binds": [format!("/host/docker.sock:{SOCK}")],
                "PortBindings": {"81/tcp": [{"HostIp": "", "HostPort": "8081"}]},
                "RestartPolicy": {"Name": "unless-stopped", "MaximumRetryCount": 0}
            },
            "Mounts": mounts,
            "NetworkSettings": {"Networks": {"dockfly": {
                "Aliases": [short, name], "IPAMConfig": {"IPv4Address": "172.18.0.9"}, "IPAddress": "172.18.0.9"
            }}}
        });
        let mut g = self.inner.lock().unwrap();
        g.ctrs.retain(|c| c.name != name);
        g.ctrs.push(Ctr { id: id.into(), name: name.into(), base, running: true, started: true, is_new: false, exit_code: 0 });
        id.into()
    }

    /// Dockfly's own container: its ID starts with the hostname, as in Docker.
    fn add_self(&self, image: &str, socket_mount: bool) -> String {
        let host = hostname().expect("a hostname");
        let id = format!("{host}{}", "0".repeat(64usize.saturating_sub(host.len())));
        self.add_old("dockfly", &id, image, socket_mount)
    }

    /// A finished helper, with what it logged.
    fn add_helper(&self, exit_code: i64, logs: &[u8]) {
        let mut g = self.inner.lock().unwrap();
        g.logs = logs.to_vec();
        g.ctrs.push(Ctr {
            id: format!("{:064x}", 0xabc0_u64),
            name: "dockfly-updater".into(),
            base: json!({}),
            running: false,
            started: true,
            is_new: false,
            exit_code,
        });
    }
}

fn inspect(c: &Ctr, outcome: Outcome) -> Value {
    let mut v = c.base.clone();
    v["Id"] = json!(c.id);
    v["Name"] = json!(format!("/{}", c.name));
    let running = |health: Option<&str>| {
        let mut s = json!({"Status": "running", "Running": true, "ExitCode": 0});
        if let Some(h) = health {
            s["Health"] = json!({"Status": h, "FailingStreak": 0, "Log": []});
        }
        s
    };
    v["State"] = match (c.is_new, c.started) {
        (true, false) => json!({"Status": "created", "Running": false, "ExitCode": 0}),
        (true, true) => match outcome {
            Outcome::Plain => running(None),
            Outcome::Healthy => running(Some("healthy")),
            Outcome::Unhealthy => running(Some("unhealthy")),
            Outcome::Starting => running(Some("starting")),
            Outcome::Exits(code) => json!({"Status": "exited", "Running": false, "ExitCode": code}),
        },
        (false, _) => json!({"Status": if c.running { "running" } else { "exited" }, "Running": c.running, "ExitCode": c.exit_code}),
    };
    v
}

fn message(status: StatusCode, text: impl Into<String>) -> Response {
    (status, axum::Json(json!({"message": text.into()}))).into_response()
}

fn no_such(key: &str) -> Response {
    message(StatusCode::NOT_FOUND, format!("No such container: {key}"))
}

fn find(g: &Script, key: &str) -> Option<usize> {
    let key = key.trim_start_matches('/');
    g.ctrs.iter().position(|c| c.name == key || (!key.is_empty() && c.id.starts_with(key)))
}

async fn handle(State(s): State<Shared>, req: Request) -> Response {
    let method = req.method().to_string();
    let raw = req.uri().path().to_string();
    // Without the API version (`/v1.44`).
    let path = match raw.strip_prefix("/v1.") {
        Some(rest) => rest.find('/').map_or(String::new(), |i| rest[i..].to_string()),
        None => raw,
    };
    let path = percent_decode_str(&path).decode_utf8_lossy().into_owned();
    let query = req.uri().query().unwrap_or("").to_string();
    let bytes = to_bytes(req.into_body(), usize::MAX).await.unwrap_or_default();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let param = |key: &str| url::form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == key).map(|(_, v)| v.into_owned());
    let decoded = percent_decode_str(&query).decode_utf8_lossy().into_owned();
    s.lock().unwrap().reqs.push(Req { method: method.clone(), path: path.clone(), query: decoded, body: body.clone() });
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();

    if method == "POST" && segs == ["images", "create"] {
        while s.lock().unwrap().hold_pull {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let line = match s.lock().unwrap().fail.contains("pull") {
            true => json!({"errorDetail": {"message": "manifest unknown"}, "error": "manifest unknown"}),
            false => json!({"status": "Pull complete", "id": "abc"}),
        };
        return ([(header::CONTENT_TYPE, "application/json")], format!("{line}\r\n")).into_response();
    }

    let mut g = s.lock().unwrap();
    let outcome = g.outcome;
    match (method.as_str(), segs.as_slice()) {
        ("GET", ["containers", key, "json"]) => match find(&g, key) {
            Some(i) => axum::Json(inspect(&g.ctrs[i], outcome)).into_response(),
            None => no_such(key),
        },
        ("POST", ["containers", key, "stop"]) => {
            let Some(i) = find(&g, key) else { return no_such(key) };
            if g.fail.contains("stop") {
                return message(StatusCode::INTERNAL_SERVER_ERROR, "cannot stop the container");
            }
            g.ctrs[i].running = false;
            StatusCode::NO_CONTENT.into_response()
        }
        ("POST", ["containers", key, "rename"]) => {
            let Some(i) = find(&g, key) else { return no_such(key) };
            if g.fail.contains("rename") {
                return message(StatusCode::INTERNAL_SERVER_ERROR, "cannot rename the container");
            }
            let new = param("name").unwrap_or_default();
            if g.ctrs.iter().any(|c| c.name == new) {
                return message(StatusCode::CONFLICT, format!("Conflict. The container name \"/{new}\" is already in use"));
            }
            g.ctrs[i].name = new;
            StatusCode::NO_CONTENT.into_response()
        }
        ("POST", ["containers", "create"]) => {
            let name = param("name").unwrap_or_default();
            if g.fail.contains("create") {
                return message(StatusCode::INTERNAL_SERVER_ERROR, "cannot create the container");
            }
            if g.ctrs.iter().any(|c| c.name == name) {
                return message(StatusCode::CONFLICT, format!("Conflict. The container name \"/{name}\" is already in use"));
            }
            g.next += 1;
            let id = format!("{:064x}", 0xfeed_0000_u64 + g.next);
            let base = json!({"Config": {"Image": body["Image"]}});
            g.ctrs.push(Ctr { id: id.clone(), name, base, running: false, started: false, is_new: true, exit_code: 0 });
            (StatusCode::CREATED, axum::Json(json!({"Id": id, "Warnings": []}))).into_response()
        }
        ("POST", ["containers", key, "start"]) => {
            let Some(i) = find(&g, key) else { return no_such(key) };
            let new = g.ctrs[i].is_new;
            if (new && g.fail.contains("start-new")) || (!new && g.fail.contains("start-old")) {
                return message(StatusCode::INTERNAL_SERVER_ERROR, "cannot start the container");
            }
            if g.ctrs[i].running {
                return StatusCode::NOT_MODIFIED.into_response();
            }
            g.ctrs[i].running = true;
            g.ctrs[i].started = true;
            StatusCode::NO_CONTENT.into_response()
        }
        ("DELETE", ["containers", key]) => {
            let Some(i) = find(&g, key) else { return no_such(key) };
            g.ctrs.remove(i);
            StatusCode::NO_CONTENT.into_response()
        }
        ("GET", ["containers", key, "logs"]) => match find(&g, key) {
            Some(_) => ([(header::CONTENT_TYPE, "application/vnd.docker.multiplexed-stream")], Body::from(g.logs.clone())).into_response(),
            None => no_such(key),
        },
        _ => message(StatusCode::NOT_FOUND, "page not found"),
    }
}

// ---- GitHub, the store and the updater ----

/// A GitHub API whose latest release is `tag`; returns its base URL.
async fn github(tag: &str) -> String {
    let body = json!({"tag_name": tag, "html_url": "https://example.test/release", "body": "notes"}).to_string();
    let app = Router::new().route(
        &format!("/repos/{}/releases/latest", selfupdate::REPO),
        get(move || {
            let body = body.clone();
            async move { ([(header::CONTENT_TYPE, "application/json")], body) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

struct Env {
    dir: tempfile::TempDir,
    store: Arc<Store>,
    gh: String,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("dockfly.db")).await.unwrap());
    Env { dir, store, gh: github("v0.2.0").await }
}

impl Env {
    fn updater(&self, docker: Option<Docker>, version: &str, socket: &str) -> Updater {
        Updater::new(docker, self.store.clone(), self.dir.path().to_path_buf(), version, socket.into()).with_api(self.gh.clone())
    }
}

async fn wait_for<F: Future<Output = bool>>(what: &str, mut check: impl FnMut() -> F) {
    for _ in 0..250 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never happened: {what}");
}

async fn wait_state(u: &Updater, want: &str) {
    wait_for(&format!("state {want}"), || async { u.info().await.state == want }).await;
}

// ---- Planning ----

#[tokio::test]
async fn plan_reasons() {
    let env = env().await;
    let fake = Fake::start().await;
    fake.add_self(LATEST, true);

    let info = env.updater(Some(fake.docker()), "dev", SOCK).info().await;
    assert_eq!((info.reason.as_str(), info.can_update), ("dev_version", false));

    let info = env.updater(None, "0.1.0", SOCK).info().await;
    assert_eq!((info.reason.as_str(), info.can_update, info.available), ("not_in_docker", false, true));

    // Docker does not know this container: not running in Docker.
    let other = Fake::start().await;
    assert_eq!(env.updater(Some(other.docker()), "0.1.0", SOCK).info().await.reason, "not_in_docker");

    fake.add_self("oswaldohuillca/dockfly:edge", true);
    assert_eq!(env.updater(Some(fake.docker()), "0.1.0", SOCK).info().await.reason, "pinned_tag");
    fake.add_self("oswaldohuillca/dockfly@sha256:abc", true);
    assert_eq!(env.updater(Some(fake.docker()), "0.1.0", SOCK).info().await.reason, "pinned_tag");

    // The socket is not mounted: the helper could not be given Docker.
    fake.add_self(LATEST, false);
    assert_eq!(env.updater(Some(fake.docker()), "0.1.0", SOCK).info().await.reason, "no_socket");
    // Behind a socket proxy there is nothing to mount.
    let info = env.updater(Some(fake.docker()), "0.1.0", "tcp://socket-proxy:2375").info().await;
    assert_eq!((info.reason.as_str(), info.can_update), ("", true));

    fake.add_self(LATEST, true);
    let info = env.updater(Some(fake.docker()), "0.1.0", SOCK).info().await;
    assert_eq!((info.reason.as_str(), info.available, info.can_update), ("", true, true));
    assert_eq!(info.latest.as_ref().map(|l| l.version.as_str()), Some("0.2.0"));
    // The latest version is already running: nothing to do.
    let info = env.updater(Some(fake.docker()), "0.2.0", SOCK).info().await;
    assert_eq!((info.available, info.can_update), (false, false));
    // A running version tag follows the release.
    fake.add_self("oswaldohuillca/dockfly:0.1.0", true);
    let u = env.updater(Some(fake.docker()), "0.1.0", SOCK);
    assert!(u.info().await.can_update);
}

// ---- Start ----

#[tokio::test]
async fn start_backs_up_pulls_and_launches_the_helper() {
    let env = env().await;
    let fake = Fake::start().await;
    let me = fake.add_self(LATEST, true);
    fake.hold_pull(true);
    let u = env.updater(Some(fake.docker()), "0.1.0", SOCK);
    u.start().await.unwrap();
    assert!(["backup", "pulling"].contains(&u.info().await.state.as_str()));

    // While it pulls, the backup is done: written whole, owner only, no half-written file left.
    wait_state(&u, "pulling").await;
    let (path, tmp) = (env.dir.path().join("pre-update.tar.gz"), env.dir.path().join("pre-update.tar.gz.tmp"));
    assert!(std::fs::metadata(&path).unwrap().len() > 0);
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions()) & 0o777, 0o600);
    assert!(!tmp.exists());

    fake.hold_pull(false);
    wait_state(&u, "restarting").await;
    wait_for("the helper is running", || async { fake.container("dockfly-updater").is_some_and(|c| c.running) }).await;

    let pulls = fake.requests_to("/images/create");
    assert_eq!(pulls.len(), 1);
    assert!(pulls[0].query.contains("fromImage=oswaldohuillca/dockfly:latest"), "{}", pulls[0].query);
    let create = &fake.requests_to("/containers/create")[0];
    assert!(create.query.contains("name=dockfly-updater"), "{}", create.query);
    let b = &create.body;
    assert_eq!(b["Image"], LATEST);
    assert_eq!(b["Cmd"], json!(["self-update", me, LATEST]));
    assert_eq!(b["Labels"], json!({"dockfly.role": "updater"}));
    assert_eq!(b["Env"], json!(["DOCKFLY_DOCKER_SOCKET=/var/run/docker.sock"]));
    assert_eq!(b["HostConfig"]["Binds"], json!(["/host/docker.sock:/var/run/docker.sock"]));
    assert_eq!(b["Healthcheck"]["Test"], json!(["NONE"]));
    // The panel keeps the final state until the new container takes over.
    assert_eq!(u.info().await.state, "restarting");
}

#[tokio::test]
async fn start_behind_a_socket_proxy_joins_its_network() {
    let env = env().await;
    let fake = Fake::start().await;
    fake.add_self(LATEST, false);
    let u = env.updater(Some(fake.docker()), "0.1.0", "tcp://socket-proxy:2375");
    u.start().await.unwrap();
    wait_for("the helper is running", || async { fake.container("dockfly-updater").is_some_and(|c| c.running) }).await;
    let b = &fake.requests_to("/containers/create")[0].body;
    assert_eq!(b["Env"], json!(["DOCKFLY_DOCKER_SOCKET=tcp://socket-proxy:2375"]));
    assert_eq!(b["HostConfig"]["NetworkMode"], "dockfly");
    assert!(b["HostConfig"]["Binds"].is_null());
}

#[tokio::test]
async fn start_refuses_what_cannot_be_updated() {
    let env = env().await;
    let fake = Fake::start().await;
    fake.add_self("oswaldohuillca/dockfly:edge", true);
    let err = env.updater(Some(fake.docker()), "0.1.0", SOCK).start().await.unwrap_err();
    assert_eq!(err.to_string(), "updating from the panel is not possible (pinned_tag)");
    let err = env.updater(Some(fake.docker()), "0.2.0", SOCK).start().await.unwrap_err();
    assert_eq!(err.to_string(), "you already have the latest version (0.2.0)");
    assert!(matches!(err, StartError::Other(_)));
    assert!(fake.requests_to("/containers/create").is_empty());
}

#[tokio::test]
async fn start_twice_is_busy() {
    let env = env().await;
    let fake = Fake::start().await;
    fake.add_self(LATEST, true);
    fake.hold_pull(true);
    let u = env.updater(Some(fake.docker()), "0.1.0", SOCK);
    u.start().await.unwrap();
    assert!(matches!(u.start().await, Err(StartError::Busy)));
    // A clone shares the state.
    assert!(matches!(u.clone().start().await, Err(StartError::Busy)));
    fake.hold_pull(false);
}

#[tokio::test]
async fn failed_pull_sets_failed_state() {
    let env = env().await;
    let fake = Fake::start().await;
    fake.add_self(LATEST, true);
    fake.fail("pull");
    let u = env.updater(Some(fake.docker()), "0.1.0", SOCK);
    u.start().await.unwrap();
    wait_state(&u, "failed").await;
    let info = u.info().await;
    assert_eq!(info.error, "pulling oswaldohuillca/dockfly:latest: manifest unknown");
    assert!(fake.requests_to("/containers/create").is_empty());
    // A failed update does not block the next try.
    assert!(!matches!(u.start().await, Err(StartError::Busy)));
}

// ---- Cleanup ----

#[tokio::test]
async fn cleanup_reports_a_failed_helper() {
    let env = env().await;
    let fake = Fake::start().await;
    fake.add_helper(3, &frame(2, b"time=x level=ERROR msg=\"the new version failed\"\n\n"));
    let u = env.updater(Some(fake.docker()), "0.1.0", SOCK);
    u.cleanup().await;
    let info = u.info().await;
    assert_eq!(info.state, "failed");
    assert_eq!(
        info.error,
        "the update failed and rolled back to the previous version: time=x level=ERROR msg=\"the new version failed\""
    );
    assert!(fake.container("dockfly-updater").is_none());
}

#[tokio::test]
async fn cleanup_removes_a_finished_helper_and_ignores_no_helper() {
    let env = env().await;
    let fake = Fake::start().await;
    let u = env.updater(Some(fake.docker()), "0.1.0", SOCK);
    u.cleanup().await;
    assert!(fake.requests_to("/logs").is_empty());
    fake.add_helper(0, b"");
    u.cleanup().await;
    assert!(fake.container("dockfly-updater").is_none());
    assert_eq!(u.info().await.state, "");
}

// ---- Recreating a container ----

#[tokio::test]
async fn clone_creates_the_container_with_the_old_settings() {
    let fake = Fake::start().await;
    let id = format!("{}{}", "0123456789ab", "c".repeat(52));
    fake.add_old("dockfly", &id, "oswaldohuillca/dockfly:0.1.0", true);
    let docker = fake.docker();
    let old = docker.inspect_full(&id).await.unwrap();
    let new_id = docker.clone_container(&old, "dockfly-new", NEW_IMAGE).await.unwrap();
    assert_eq!(fake.container("dockfly-new").map(|c| c.id), Some(new_id));
    let create = &fake.requests_to("/containers/create")[0];
    assert!(create.query.contains("name=dockfly-new"), "{}", create.query);
    let b = &create.body;
    assert_eq!(b["Image"], NEW_IMAGE);
    assert_eq!(b["Env"], json!(["A=b"]));
    assert_eq!(b["Labels"], json!({"mine": "yes"}));
    assert!(b["Hostname"].is_null());
    assert_eq!(b["Healthcheck"]["Test"], json!(["CMD", "/usr/local/bin/dockfly", "healthcheck"]));
    assert_eq!(b["HostConfig"]["PortBindings"]["81/tcp"][0]["HostPort"], "8081");
    assert_eq!(b["HostConfig"]["RestartPolicy"]["Name"], "unless-stopped");
    assert_eq!(b["HostConfig"]["Mounts"], json!([{"Type": "volume", "Source": "anon", "Target": "/data"}]));
    let net = &b["NetworkingConfig"]["EndpointsConfig"]["dockfly"];
    assert_eq!(net["Aliases"], json!(["dockfly"]));
    assert_eq!(net["IPAMConfig"]["IPv4Address"], "172.18.0.9");
}

#[tokio::test]
async fn removing_a_missing_container_is_fine() {
    let fake = Fake::start().await;
    fake.docker().remove_container_keep_volumes("nothing").await.unwrap();
    let q = &fake.requests_to("/containers/nothing")[0].query;
    assert!(q.contains("force=true") && !q.contains("v=true"), "{q}");
}

#[tokio::test(start_paused = true)]
async fn wait_healthy_returns_at_once_without_a_healthcheck() {
    let fake = Fake::start().await;
    let id = fake.add_old("plain", &"1".repeat(64), "x", false);
    // Sleeping one poll would trip this (the clock is paused: it advances only when all is idle).
    let waited = tokio::time::timeout(Duration::from_secs(1), fake.docker().wait_healthy(&id, Duration::from_secs(180))).await;
    assert!(waited.expect("it did not wait").is_ok());
}

// ---- The helper ----

const OLD_ID: &str = "0123456789abcccccccccccccccccccccccccccccccccccccccccccccccccccc";

async fn run_helper(fail: &[&'static str], outcome: Outcome) -> (Fake, anyhow::Result<()>) {
    let fake = Fake::start().await;
    fake.add_old("dockfly", OLD_ID, "oswaldohuillca/dockfly:0.1.0", true);
    fake.outcome(outcome);
    for f in fail {
        fake.fail(f);
    }
    let result = selfupdate::helper(&fake.docker(), OLD_ID, NEW_IMAGE).await;
    (fake, result)
}

/// The old container is back with its name and running, and nothing else is left.
fn assert_rolled_back(fake: &Fake) {
    let old = fake.container("dockfly").expect("the old container has its name back");
    assert_eq!(old.id, OLD_ID);
    assert!(old.running, "the old container runs again");
    assert_eq!(fake.names(), ["dockfly"], "the new container is gone");
}

fn renames(fake: &Fake) -> Vec<String> {
    // Only the name: the query is `name=<name>`.
    fake.requests_to("/rename").iter().map(|r| r.query.clone()).collect()
}

#[tokio::test(start_paused = true)]
async fn helper_updates_and_removes_the_old_one() {
    let (fake, result) = run_helper(&[], Outcome::Healthy).await;
    result.unwrap();
    let new = fake.container("dockfly").expect("the new container took the name");
    assert_ne!(new.id, OLD_ID);
    assert!(new.running);
    assert_eq!(fake.names(), ["dockfly"], "the old one is removed");
    assert_eq!(renames(&fake), ["name=dockfly-pre-update"]);
    let create = &fake.requests_to("/containers/create")[0];
    assert!(create.query.contains("name=dockfly&") || create.query.ends_with("name=dockfly"), "{}", create.query);
    assert_eq!(create.body["Image"], NEW_IMAGE);
    // Its anonymous volumes stay: Dockfly's data may live in one.
    let delete = fake.requests().into_iter().rfind(|r| r.method == "DELETE").unwrap();
    assert!(delete.path.ends_with(OLD_ID) && !delete.query.contains("v=true"), "{delete:?}");
}

#[tokio::test(start_paused = true)]
async fn helper_rolls_back_when_stop_fails() {
    let (fake, result) = run_helper(&["stop"], Outcome::Healthy).await;
    let e = result.unwrap_err().to_string();
    assert!(e.starts_with("stopping dockfly: "), "{e}");
    assert!(renames(&fake).is_empty(), "nothing was renamed");
    assert!(fake.requests_to("/containers/create").is_empty());
    assert_rolled_back(&fake);
}

#[tokio::test(start_paused = true)]
async fn helper_rolls_back_when_rename_fails() {
    let (fake, result) = run_helper(&["rename"], Outcome::Healthy).await;
    let e = result.unwrap_err().to_string();
    assert!(e.starts_with("renaming dockfly: "), "{e}");
    assert!(fake.requests_to("/containers/create").is_empty());
    // It had been stopped: it runs again.
    assert!(fake.requests_to("/stop").len() == 1 && fake.requests_to("/start").len() == 1);
    assert_rolled_back(&fake);
}

#[tokio::test(start_paused = true)]
async fn helper_rolls_back_when_create_fails() {
    let (fake, result) = run_helper(&["create"], Outcome::Healthy).await;
    let e = result.unwrap_err().to_string();
    assert!(e.starts_with("creating the new container: "), "{e}");
    assert_eq!(renames(&fake), ["name=dockfly-pre-update", "name=dockfly"]);
    assert_rolled_back(&fake);
}

#[tokio::test(start_paused = true)]
async fn helper_rolls_back_when_start_fails() {
    let (fake, result) = run_helper(&["start-new"], Outcome::Healthy).await;
    let e = result.unwrap_err().to_string();
    assert!(e.starts_with("starting the new container: "), "{e}");
    assert_eq!(renames(&fake), ["name=dockfly-pre-update", "name=dockfly"]);
    assert_rolled_back(&fake);
}

#[tokio::test(start_paused = true)]
async fn helper_rolls_back_when_the_new_container_stops() {
    let (fake, result) = run_helper(&[], Outcome::Exits(3)).await;
    let e = result.unwrap_err().to_string();
    assert_eq!(e, "the new version failed: the container stopped (exit code 3)");
    assert_rolled_back(&fake);
}

#[tokio::test(start_paused = true)]
async fn helper_rolls_back_when_the_new_container_is_unhealthy() {
    let (fake, result) = run_helper(&[], Outcome::Unhealthy).await;
    assert_eq!(result.unwrap_err().to_string(), "the new version failed: the healthcheck is failing");
    assert_rolled_back(&fake);
}

#[tokio::test(start_paused = true)]
async fn helper_rolls_back_after_three_minutes_without_health() {
    let start = tokio::time::Instant::now();
    let (fake, result) = run_helper(&[], Outcome::Starting).await;
    assert_eq!(result.unwrap_err().to_string(), "the new version failed: did not become healthy within 3m0s");
    assert!(start.elapsed() >= Duration::from_secs(180));
    assert_rolled_back(&fake);
}

#[tokio::test(start_paused = true)]
async fn helper_reports_when_the_old_version_cannot_come_back() {
    let (fake, result) = run_helper(&["start-new", "start-old"], Outcome::Healthy).await;
    let e = result.unwrap_err().to_string();
    assert!(e.starts_with("starting the new container: "), "{e}");
    assert!(e.contains("; and the previous version could not be started again: "), "{e}");
    // It still has its name, for whoever fixes it by hand.
    assert!(fake.container("dockfly").is_some());
}
