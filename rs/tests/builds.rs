//! Builds through the API: starting, listing, cancelling and following their log.

mod common;

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::TestApp;
use common::fake_git::{self, FakeGit};
use dockfly::builder::{BuilderConfig, ContainerBuild, ContainerJob, Manager};
use dockfly::gitprovider::Commit;
use dockfly::pages::Staging;
use dockfly::store::{BUILD_FAILED, BUILD_QUEUED, BUILD_RUNNING, BUILD_SUCCESS, Build};
use reqwest::{Client, Method, Response};
use serde_json::{Value, json};

const NO_DOCKER: &str = "Docker is unavailable: mount /var/run/docker.sock to be able to run builds";

async fn send_as(c: &Client, app: &TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    let mut r = c.request(m, format!("{}/api{path}", app.base));
    if !body.is_null() {
        r = r.json(&body);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn send(app: &TestApp, m: Method, path: &str) -> (u16, Value) {
    send_as(&app.client, app, m, path, Value::Null).await
}

/// The status and the error code of an answer.
fn code(answer: &(u16, Value)) -> (u16, &str) {
    (answer.0, answer.1["code"].as_str().unwrap_or_default())
}

/// An app with its administrator logged in, the site `web` (1) linked to `oswa/web`, and the
/// site `plain` (2) without a repository.
async fn start() -> (TestApp, FakeGit) {
    let (app, git) = (common::start().await, fake_git::start().await);
    let conn = json!({"provider": "github", "base_url": git.url(), "token": "good"});
    for (path, body) in [
        ("/setup", json!({"name": "Admin", "email": "admin@test.com", "password": "secret123"})),
        ("/git/connections", conn),
        ("/sites", json!({"name": "web", "domains": ["web.test"]})),
        ("/sites", json!({"name": "plain", "domains": ["plain.test"]})),
    ] {
        assert_eq!(send_as(&app.client, &app, Method::POST, path, body).await.0, 201, "{path}");
    }
    link(&app, "").await;
    (app, git)
}

async fn link(app: &TestApp, build_command: &str) {
    let git = json!({"connection_id": 1, "repo": "oswa/web", "branch": "main", "build_command": build_command});
    assert_eq!(send_as(&app.client, app, Method::PUT, "/sites/1/git", git).await.0, 200);
}

/// Polls the build until `done`.
async fn wait(app: &TestApp, id: &Value, done: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..600 {
        let (_, b) = send(app, Method::GET, &format!("/builds/{id}")).await;
        if done(&b) {
            return b;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for build {id}");
}

async fn finished(app: &TestApp, id: &Value) -> Value {
    wait(app, id, |b| b["finished_at"].is_string()).await
}

#[tokio::test]
async fn manual_builds() {
    let (app, git) = start().await;
    assert_eq!(send(&app, Method::GET, "/sites/1/builds").await, (200, json!([])));
    let (status, b) = send(&app, Method::POST, "/sites/1/builds").await;
    assert_eq!(status, 202, "{b}");
    assert_eq!((&b["id"], &b["status"], &b["trigger"], &b["branch"]), (&json!(1), &json!("queued"), &json!("manual"), &json!("main")));
    let b = finished(&app, &b["id"]).await;
    assert_eq!((&b["status"], &b["commit_sha"], &b["commit_message"]), (&json!("success"), &json!("abc123"), &json!("Fix the menu")), "{b}");
    assert_eq!(send(&app, Method::GET, "/builds/1/").await, (200, b.clone()));
    let (_, site) = send(&app, Method::GET, "/sites/1").await;
    assert_eq!(site["site"]["active_deployment_id"], b["deployment_id"]);

    // Without Docker, a build with commands fails and says why.
    link(&app, "npm run build").await;
    let (status, b) = send(&app, Method::POST, "/sites/1/builds").await;
    assert_eq!(status, 202);
    let b = finished(&app, &b["id"]).await;
    assert_eq!((&b["status"], &b["error"]), (&json!("failed"), &json!(NO_DOCKER)));
    assert!(std::fs::read_to_string(app.state.builds.log_path(2)).unwrap().contains(NO_DOCKER));
    let (_, list) = send(&app, Method::GET, "/sites/1/builds").await;
    assert_eq!(list.as_array().unwrap().iter().map(|b| b["id"].as_i64().unwrap()).collect::<Vec<_>>(), [2, 1]);

    // Cancelling, once.
    link(&app, "").await;
    git.stall_tarball();
    send(&app, Method::POST, "/sites/1/builds").await;
    wait(&app, &json!(3), |b| b["status"] == "running").await;
    assert_eq!(send(&app, Method::POST, "/builds/3/cancel").await, (204, Value::Null));
    assert_eq!(finished(&app, &json!(3)).await["status"], "canceled");
    git.release();
    let r = send(&app, Method::POST, "/builds/1/cancel").await;
    assert_eq!((code(&r), &r.1["error"]), ((409, "unexpected_error"), &json!("the build already finished")));

    // Only the last 20 are listed.
    for _ in 0..20 {
        insert(&app, BUILD_SUCCESS).await;
    }
    let (_, list) = send(&app, Method::GET, "/sites/1/builds").await;
    assert_eq!((list.as_array().unwrap().len(), &list[0]["id"]), (20, &json!(23)));
}

#[tokio::test]
async fn build_errors() {
    let (app, _git) = start().await;
    assert_eq!(code(&send(&app, Method::POST, "/sites/2/builds").await), (400, "site_not_linked"));
    for (m, path) in [
        (Method::GET, "/sites/9/builds"),
        (Method::POST, "/sites/9/builds"),
        (Method::DELETE, "/sites/9/cache"),
        (Method::GET, "/sites/9/deploy-hook"),
    ] {
        assert_eq!(code(&send(&app, m, path).await), (404, "site_not_found"), "{path}");
    }
    for (m, path) in [(Method::GET, ""), (Method::GET, "/logs"), (Method::POST, "/cancel")] {
        for id in ["x", "0", "-1"] {
            assert_eq!(code(&send(&app, m.clone(), &format!("/builds/{id}{path}")).await), (400, "build_invalid_id"), "{id}{path}");
        }
        assert_eq!(code(&send(&app, m, &format!("/builds/9{path}")).await), (404, "build_not_found"), "{path}");
    }
    assert_eq!(send(&app, Method::DELETE, "/sites/1/cache").await, (204, Value::Null));
}

#[tokio::test]
async fn viewers_only_look() {
    let (app, _git) = start().await;
    insert(&app, BUILD_SUCCESS).await;
    let client = async |role: &str| {
        let user = json!({"name": role, "email": format!("{role}@test.com"), "role": role});
        let (_, inv) = send_as(&app.client, &app, Method::POST, "/users", user).await;
        let token = inv["link"].as_str().unwrap().split("/invite/").nth(1).unwrap();
        let c = Client::builder().cookie_store(true).build().unwrap();
        assert_eq!(send_as(&c, &app, Method::POST, &format!("/invite/{token}"), json!({"password": "user-secret"})).await.0, 200);
        c
    };
    let (viewer, deployer) = (client("viewer").await, client("deployer").await);
    for (m, path, viewer_gets, deployer_gets) in [
        (Method::GET, "/sites/1/builds", 200, 200),
        (Method::GET, "/builds/1", 200, 200),
        (Method::GET, "/builds/1/logs", 200, 200),
        (Method::POST, "/sites/1/builds", 403, 202),
        (Method::POST, "/builds/1/cancel", 403, 409),
        (Method::DELETE, "/sites/1/cache", 403, 204),
        (Method::GET, "/sites/1/deploy-hook", 403, 200),
        (Method::POST, "/sites/1/deploy-hook", 403, 200),
        (Method::DELETE, "/sites/1/deploy-hook", 403, 200),
    ] {
        for (c, want) in [(&viewer, viewer_gets), (&deployer, deployer_gets), (&Client::new(), 401)] {
            assert_eq!(send_as(c, &app, m.clone(), path, Value::Null).await.0, want, "{m} {path}");
        }
    }

    // Nor does a viewer's API token see the deploy hook.
    let (status, token) = send_as(&viewer, &app, Method::POST, "/tokens", json!({"name": "ci", "role": "viewer"})).await;
    assert_eq!(status, 201, "{token}");
    let r = Client::new()
        .get(format!("{}/api/sites/1/deploy-hook", app.base))
        .bearer_auth(token["token"].as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
}

#[tokio::test]
async fn a_full_queue_is_a_503() {
    let (app, git) = start().await;
    app.state.store.set_site_deploy_hook(1, "tok").await.unwrap();
    git.stall_tarball_headers();
    while app.state.builds.enqueue(1, "manual", "main", "", Commit::default()).await.is_ok() {}
    for path in ["/sites/1/builds", "/hooks/deploy/tok"] {
        let r = send(&app, Method::POST, path).await;
        assert_eq!((code(&r), &r.1["error"]), ((503, "unexpected_error"), &json!("the build queue is full; try again in a few minutes")));
    }
}

struct BusyCache;

#[async_trait]
impl ContainerBuild for BusyCache {
    async fn recover(&self) {}
    async fn build(&self, job: ContainerJob<'_>) -> anyhow::Result<Staging> {
        Ok(job.staging)
    }
    async fn clear_cache(&self, _: i64) -> anyhow::Result<()> {
        anyhow::bail!("volume is in use")
    }
}

#[tokio::test]
async fn a_cache_in_use_is_a_409() {
    let (app, _git) = start().await;
    let mut st = app.state.clone();
    st.builds = Arc::new(Manager::new(BuilderConfig {
        store: st.store.clone(),
        secrets: st.secrets.clone(),
        providers: st.git.clone(),
        pages: st.pages.clone(),
        log_dir: app.dir.path().join("builds"),
        timeout: Duration::from_secs(60),
        concurrency: 1,
        container: Some(Arc::new(BusyCache)),
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, dockfly::api::router(st)).await.unwrap() });
    // The session cookie does not depend on the port.
    let r = app.client.delete(format!("http://127.0.0.1:{port}/api/sites/1/cache")).send().await.unwrap();
    let r = (r.status().as_u16(), r.json::<Value>().await.unwrap());
    assert_eq!(code(&r), (409, "build_cache_clear_failed"));
    assert_eq!(r.1["error"], "Couldn't clear the cache (is a build running?): volume is in use");
}

// --- The log ---

/// A build that the queue knows nothing about.
async fn insert(app: &TestApp, status: &str) -> i64 {
    let mut b = Build { site_id: 1, status: status.into(), ..Default::default() };
    app.state.store.create_build(&mut b).await.unwrap();
    b.id
}

fn write_log(app: &TestApp, id: i64, data: &[u8]) -> PathBuf {
    let path = app.state.builds.log_path(id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::File::options().create(true).append(true).open(&path).unwrap().write_all(data).unwrap();
    path
}

/// A followed log.
struct Events {
    response: Response,
    buf: Vec<u8>,
}

impl Events {
    async fn open(app: &TestApp, id: i64) -> Events {
        let r = app.client.get(format!("{}/api/builds/{id}/logs", app.base)).send().await.unwrap();
        assert_eq!(r.status(), 200);
        for (name, want) in [("content-type", "text/event-stream"), ("cache-control", "no-cache"), ("x-accel-buffering", "no")] {
            assert_eq!(r.headers()[name], want, "{name}");
        }
        Events { response: r, buf: Vec::new() }
    }

    /// The next event and its data; `None` once the stream ends.
    async fn next(&mut self) -> Option<(String, Value)> {
        loop {
            if let Some(end) = self.buf.windows(2).position(|w| w == b"\n\n") {
                let event: Vec<u8> = self.buf.drain(..end + 2).collect();
                let event = String::from_utf8(event).unwrap();
                let (name, data) = event.trim_end().split_once('\n').unwrap();
                let data = serde_json::from_str(data.strip_prefix("data: ").unwrap()).unwrap();
                return Some((name.strip_prefix("event: ").unwrap().into(), data));
            }
            let chunk = tokio::time::timeout(Duration::from_secs(20), self.response.chunk()).await.expect("an event in time");
            match chunk.unwrap() {
                Some(chunk) => self.buf.extend_from_slice(&chunk),
                None => {
                    assert!(self.buf.is_empty());
                    return None;
                }
            }
        }
    }

    async fn expect(&mut self, name: &str) -> Value {
        let (got, data) = self.next().await.expect("an event");
        assert_eq!(got, name, "{data}");
        data
    }
}

#[tokio::test]
async fn log_stream() {
    let (app, _git) = start().await;
    let st = &app.state.store;

    // A finished build: its whole log, whatever the size, and the end. The characters of 3 bytes
    // can't line up with the 32 KiB reads.
    let id = insert(&app, BUILD_SUCCESS).await;
    let text = format!("\"first\" <line>\r\n{}", "▶✔\n".repeat(30_000));
    write_log(&app, id, text.as_bytes());
    let mut events = Events::open(&app, id).await;
    let build = events.expect("status").await;
    assert_eq!((&build["id"], &build["status"]), (&json!(id), &json!("success")));
    let (mut got, mut chunks) = (String::new(), 0);
    let end = loop {
        match events.next().await.unwrap() {
            (name, data) if name == "log" => {
                let data = data.as_str().unwrap();
                assert!(data.len() <= 32 << 10, "{}", data.len());
                got += data;
                chunks += 1;
            }
            (name, data) => {
                assert_eq!(name, "end");
                break data;
            }
        }
    };
    assert!(got == text && chunks > 1, "{} of {} bytes in {chunks} chunks", got.len(), text.len());
    assert_eq!(end, build);
    assert_eq!(events.next().await, None);

    // One followed from the queue to the end.
    let id = insert(&app, BUILD_QUEUED).await;
    let mut events = Events::open(&app, id).await;
    assert_eq!(events.expect("status").await["status"], "queued");
    assert!(st.mark_build_started(id).await.unwrap());
    assert_eq!(events.expect("status").await["status"], "running");
    st.set_build_commit(id, "abc", "m").await.unwrap();
    assert_eq!(events.expect("status").await["commit_sha"], "abc");
    let emoji = "😀".as_bytes();
    write_log(&app, id, &[b"one ", &emoji[..1]].concat());
    assert_eq!(events.expect("log").await, "one ");
    // More of the character, but not all: nothing to say yet.
    write_log(&app, id, &emoji[1..3]);
    tokio::time::sleep(Duration::from_millis(700)).await;
    write_log(&app, id, &[&emoji[3..], b" two"].concat());
    assert_eq!(events.expect("log").await, "😀 two");
    // What is not text does not stop it, and a character cut off for good still shows.
    write_log(&app, id, &[b"\xff!", &emoji[..2]].concat());
    assert_eq!(events.expect("log").await, "\u{fffd}!");
    st.finish_build(id, BUILD_FAILED, "boom", None).await.unwrap();
    assert_eq!(events.expect("status").await["status"], "failed");
    assert_eq!(events.expect("log").await, "\u{fffd}");
    let end = events.expect("end").await;
    assert_eq!((&end["status"], &end["error"]), (&json!("failed"), &json!("boom")));
    assert_eq!(events.next().await, None);

    // Its log was pruned: only the state is left.
    let id = insert(&app, BUILD_SUCCESS).await;
    let mut events = Events::open(&app, id).await;
    events.expect("status").await;
    events.expect("end").await;
    assert_eq!(events.next().await, None);
}

#[tokio::test]
async fn a_client_that_leaves_ends_the_log_stream() {
    let (app, _git) = start().await;
    let id = insert(&app, BUILD_RUNNING).await;
    let path = write_log(&app, id, b"hello");
    let open = || std::fs::read_dir("/proc/self/fd").unwrap().flatten().any(|fd| std::fs::read_link(fd.path()).is_ok_and(|p| p == path));
    assert!(!open());
    let mut events = Events::open(&app, id).await;
    events.expect("status").await;
    assert_eq!(events.expect("log").await, "hello");
    assert!(open());
    drop(events);
    for _ in 0..100 {
        if !open() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the log is still being followed");
}
