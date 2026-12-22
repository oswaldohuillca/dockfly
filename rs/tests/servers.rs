//! Remote servers (Go's `servers_test.go`, `monitors.go`'s remote half): the API, the agents'
//! endpoints, the route pushes, the remote monitors and `Docker::connect_remote`. The agents are
//! `tunnel::Agent`s whose `docker` target is the fake Docker's socket and whose `agent` target is a
//! small axum app that records what the panel sends it.

mod common;

use std::future::Future;
use std::io;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, put};
use common::fake_docker::{self, FakeDocker};
use common::{TestApp, capture};
use dockfly::apps::{Hooks, Remote};
use dockfly::docker::{ContainerSpec, Docker};
use dockfly::store::{
    APP_SOURCE_IMAGE, App, AppDeployment, DEPLOY_RUNNING, NotificationChannel, SETTING_PUBLIC_URL,
};
use dockfly::api::monitors::ResourceWatch;
use dockfly::tunnel::{Agent, Conn, Opener, Targets};
use futures_util::{FutureExt, stream};
use reqwest::{Client, Method};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;
const PUBLIC_URL: &str = "https://dockfly.example.com";
const WAIT: Duration = Duration::from_secs(5);
/// How long to wait for something that must not arrive.
const QUIET: Duration = Duration::from_millis(300);
/// The network the test agents report.
const NETWORK: &str = "remote-net";

// --- Calling the API ---

async fn send_as(c: &Client, app: &TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    let mut r = c.request(m, format!("{}/api{path}", app.base));
    if !body.is_null() {
        r = r.json(&body);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn send(app: &TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    send_as(&app.client, app, m, path, body).await
}

fn code(r: &(u16, Value)) -> (u16, &str) {
    (r.0, r.1["code"].as_str().unwrap_or_default())
}

/// The panel with its administrator logged in, the server hooks started and a public HTTPS URL.
async fn started() -> TestApp {
    let app = common::start().await;
    assert_eq!(send(&app, Method::POST, "/setup", serde_json::from_str(ADMIN).unwrap()).await.0, 201);
    app.state.start_servers();
    app.state.store.set_setting(SETTING_PUBLIC_URL, PUBLIC_URL).await.unwrap();
    app
}

async fn invite(app: &TestApp, role: &str) -> Client {
    let user = json!({"name": role, "email": format!("{role}@test.com"), "role": role});
    let (_, inv) = send(app, Method::POST, "/users", user).await;
    let token = inv["link"].as_str().unwrap().split("/invite/").nth(1).unwrap();
    let c = Client::builder().cookie_store(true).build().unwrap();
    assert_eq!(send_as(&c, app, Method::POST, &format!("/invite/{token}"), json!({"password": "user-secret"})).await.0, 200);
    c
}

/// Creates a server through the API; returns its id and its token.
async fn create_server(app: &TestApp, name: &str) -> (i64, String) {
    let (status, body) = send(app, Method::POST, "/servers", json!({"name": name})).await;
    assert_eq!(status, 201, "{body}");
    (body["server"]["id"].as_i64().unwrap(), body["token"].as_str().unwrap().to_string())
}

/// What an agent (or anything else) gets from a public endpoint. `auth` is the whole header value.
async fn agent_request(app: &TestApp, method: Method, path: &str, auth: Option<&str>) -> (u16, String) {
    let mut r = Client::new().request(method, format!("{}/api/agent{path}", app.base));
    if let Some(auth) = auth {
        r = r.header("authorization", auth);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !cond() {
        assert!(std::time::Instant::now() < deadline, "waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// --- The test agent ---

/// What the panel sent to the agent's API, and how it answers.
#[derive(Default)]
struct AgentApi {
    /// (content type, body) of every `PUT /routes`.
    puts: Mutex<Vec<(String, Value)>>,
    /// 0 = 204.
    routes_status: AtomicU16,
    /// (status, body) of `GET /stats`; status 0 = 200 with a plausible reading.
    stats: Mutex<(u16, String)>,
    /// The next `PUT /routes` is held until `release`.
    hold: AtomicBool,
    release: Notify,
    probes: Mutex<Vec<String>>,
}

impl AgentApi {
    fn puts(&self) -> Vec<Value> {
        self.puts.lock().unwrap().iter().map(|(_, b)| b.clone()).collect()
    }

    fn put_count(&self) -> usize {
        self.puts.lock().unwrap().len()
    }

    fn set_stats(&self, status: u16, body: &str) {
        *self.stats.lock().unwrap() = (status, body.to_string());
    }
}

async fn put_routes(State(api): State<Arc<AgentApi>>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let content_type = headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    api.puts.lock().unwrap().push((content_type, serde_json::from_slice(&body).unwrap_or(Value::Null)));
    if api.hold.swap(false, Ordering::SeqCst) {
        api.release.notified().await;
    }
    match api.routes_status.load(Ordering::SeqCst) {
        0 => StatusCode::NO_CONTENT,
        s => StatusCode::from_u16(s).unwrap(),
    }
}

async fn get_stats(State(api): State<Arc<AgentApi>>) -> (StatusCode, String) {
    let (status, body) = api.stats.lock().unwrap().clone();
    match status {
        0 => (StatusCode::OK, r#"{"cores":2,"mem_total":100,"mem_used":10,"disk_total":100,"disk_used":50}"#.into()),
        s => (StatusCode::from_u16(s).unwrap(), body),
    }
}

/// 204, unless the path asked about is `/down`.
async fn get_probe(State(api): State<Arc<AgentApi>>, Query(q): Query<std::collections::HashMap<String, String>>) -> StatusCode {
    api.probes.lock().unwrap().push(format!("{}|{}", q["addr"], q["path"]));
    if q["path"] == "/down" { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::NO_CONTENT }
}

fn opener<F, Fut>(f: F) -> Opener
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = io::Result<Conn>> + Send + 'static,
{
    Arc::new(move || f().boxed())
}

/// The agent's API: an axum app on a loopback port.
async fn api_target(api: Arc<AgentApi>) -> Opener {
    let router = Router::new()
        .route("/routes", put(put_routes))
        .route("/stats", get(get_stats))
        .route("/probe", get(get_probe))
        .with_state(api);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    opener(move || async move { Ok(Box::new(TcpStream::connect(addr).await?) as Conn) })
}

fn docker_target(fake: &FakeDocker) -> Opener {
    let path = fake.socket_path();
    opener(move || {
        let path = path.clone();
        async move { Ok(Box::new(UnixStream::connect(path).await?) as Conn) }
    })
}

struct TestAgent {
    stop: CancellationToken,
    api: Arc<AgentApi>,
}

impl TestAgent {
    /// Disconnects it and waits until the panel knows.
    async fn drop_connection(&self, app: &TestApp, id: i64) {
        self.stop.cancel();
        wait_until("the agent to disconnect", || app.state.hub.online(id).is_none()).await;
    }

    /// Waits for the push the panel makes every time an agent connects, and forgets it.
    async fn settle(&self) {
        wait_until("the push of the connection", || self.api.put_count() >= 1).await;
        self.api.puts.lock().unwrap().clear();
    }
}

impl Drop for TestAgent {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Runs an agent with `token` for server `id` and waits until it is connected.
async fn connect(app: &TestApp, id: i64, token: &str, docker: Option<&FakeDocker>) -> TestAgent {
    connect_with(app, id, token, docker, Arc::new(AgentApi::default())).await
}

async fn connect_with(app: &TestApp, id: i64, token: &str, docker: Option<&FakeDocker>, api: Arc<AgentApi>) -> TestAgent {
    let mut targets = Targets::new();
    targets.insert("agent".into(), api_target(api.clone()).await);
    if let Some(fake) = docker {
        targets.insert("docker".into(), docker_target(fake));
    }
    let agent = Agent { panel_url: app.base.clone(), token: token.into(), version: "test".into(), network: NETWORK.into(), targets };
    let stop = CancellationToken::new();
    let run_stop = stop.clone();
    tokio::spawn(async move { agent.run(run_stop).await });
    wait_until("the agent to connect", || app.state.hub.online(id).is_some()).await;
    TestAgent { stop, api }
}

// --- Apps on a server ---

fn remote_app(name: &str, server: i64, domain: &str) -> App {
    App {
        name: name.into(),
        source: APP_SOURCE_IMAGE.into(),
        image: "nginx:1".into(),
        port: 80,
        domains: vec![domain.into()],
        server_id: Some(server),
        ..Default::default()
    }
}

/// Makes `container` the current deployment of the app, as a deploy leaves it.
async fn go_live(app: &TestApp, app_id: i64, container: &str) {
    let s = &app.state.store;
    let mut d = AppDeployment { app_id, status: DEPLOY_RUNNING.into(), container: container.into(), ..Default::default() };
    s.create_app_deployment(&mut d).await.unwrap();
    s.go_live(app_id, d.id).await.unwrap();
}

/// Creates a live app on `server` and returns its id.
async fn live_app(app: &TestApp, name: &str, server: i64, domain: &str, container: &str) -> i64 {
    let mut a = remote_app(name, server, domain);
    app.state.store.create_app(&mut a).await.unwrap();
    go_live(app, a.id, container).await;
    a.id
}

/// Whether the panel's own proxy routes the app.
fn routed(app: &TestApp, id: i64) -> bool {
    let table = app.state.shared.table.load();
    table.web.iter().chain(table.secure.iter()).any(|r| r.name == format!("app-{id}"))
}

// --- The API ---

#[tokio::test]
async fn servers_and_agent() {
    let fake = fake_docker::start().await;
    let local = Docker::connect(&fake.socket()).unwrap();
    local.create_network(NETWORK).await.unwrap();
    let app = started().await;
    // The panel has no Docker of its own here: whatever deploys, deploys through the tunnel.
    let hooks: Arc<dyn Hooks> = Arc::new(app.state.clone());
    tokio::spawn(app.state.apps.clone().run(hooks));

    let (status, body) = send(&app, Method::POST, "/servers", json!({"name": "Madrid-1"})).await;
    assert_eq!(status, 201, "{body}");
    let token = body["token"].as_str().unwrap().to_string();
    let command = body["command"].as_str().unwrap();
    assert!(token.starts_with("dfa_"), "{token}");
    assert!(command.contains(&format!("agent --join {PUBLIC_URL} --token {token}")), "{command}");
    assert_eq!(body["warning"], "");
    assert_eq!((&body["server"]["name"], &body["server"]["online"], &body["server"]["apps"]), (&json!("madrid-1"), &json!(false), &json!(0)));
    assert!(!body.to_string().contains("token_hash"), "{body}");
    assert_eq!(code(&send(&app, Method::POST, "/servers", json!({"name": "madrid-1"})).await), (409, "server_name_taken"));

    // An agent with a bogus token doesn't get in.
    let r = agent_request(&app, Method::GET, "/control", Some("Bearer dfa_fake")).await;
    assert_eq!(r.0, 401, "{}", r.1);
    assert!(r.1.contains("agent_token_invalid"), "{}", r.1);

    let agent = connect(&app, 1, &token, Some(&fake)).await;
    agent.settle().await;
    let (_, list) = send(&app, Method::GET, "/servers", Value::Null).await;
    let server = &list[0];
    assert_eq!((&server["online"], &server["version"]), (&json!(true), &json!("test")), "{list}");
    assert_ne!(server["last_addr"], "", "{list}");
    assert!(server["last_seen_at"].is_string(), "{list}");
    // The server's fields come first, as Go's embedded struct, then `online` and `apps`.
    let raw = send_raw(&app, "/servers").await;
    let at: Vec<usize> = ["\"id\"", "\"name\"", "\"last_seen_at\"", "\"online\"", "\"apps\""].iter().map(|k| raw.find(k).unwrap()).collect();
    assert!(at.is_sorted(), "{raw}");

    // The server's stats and this panel's.
    let (status, stats) = send(&app, Method::GET, "/servers/1/stats", Value::Null).await;
    assert_eq!((status, &stats["disk_total"], &stats["disk_used"]), (200, &json!(100), &json!(50)), "{stats}");
    let (status, own) = send(&app, Method::GET, "/servers/0/stats", Value::Null).await;
    assert!(status == 200 && own["cores"].as_u64().unwrap() >= 1, "{own}");

    // An app on the remote server deploys through the fake Docker, on the network the agent
    // reported, and its route goes to the agent: not to the panel's own proxy.
    let compose = json!({"name": "web", "source": "compose", "image": "nginx", "connection_id": 1, "repo": "a/b", "branch": "main", "server_id": 1});
    assert_eq!(code(&send(&app, Method::POST, "/apps", compose).await), (400, "app_compose_remote"));
    let body = json!({"name": "api", "source": "image", "image": "traefik/whoami", "port": 80, "domains": ["api.remote.test"], "server_id": 1, "deploy": true});
    let (status, created) = send(&app, Method::POST, "/apps", body).await;
    assert_eq!(status, 201, "{created}");
    let (app_id, deployment) = (created["app"]["id"].as_i64().unwrap(), created["deployment"]["id"].as_i64().unwrap());
    let log = app.state.apps.log_path(deployment);
    wait_until("the remote deploy to end", || {
        std::fs::read_to_string(&log).is_ok_and(|l| l.contains("\n✔ ") || l.contains("\n✘ "))
    })
    .await;
    let deploy_log = std::fs::read_to_string(&log).unwrap();
    assert!(deploy_log.contains("\n✔ "), "{deploy_log}");
    let container = app.state.store.get_app(app_id).await.unwrap().unwrap().current.unwrap().container;
    assert!(fake.networks_of(&container).contains(&NETWORK.to_string()), "{:?}", fake.networks_of(&container));
    assert!(agent.api.probes.lock().unwrap().iter().all(|p| p.ends_with(":80|")), "{:?}", agent.api.probes.lock().unwrap());
    wait_until("the agent to receive the route", || {
        agent.api.puts().last().is_some_and(|b| b["routes"].as_array().is_some_and(|r| !r.is_empty()))
    })
    .await;
    let (content_type, pushed) = agent.api.puts.lock().unwrap().last().cloned().unwrap();
    assert!(content_type.starts_with("application/json"), "{content_type}");
    assert_eq!(pushed["routes"][0]["domains"], json!(["api.remote.test"]), "{pushed}");
    assert_eq!(pushed["routes"][0]["url"], format!("http://{container}:80"), "{pushed}");
    assert!(!routed(&app, app_id), "the remote app must not be routed by the local proxy");

    // Its state, read through the tunnel.
    assert_eq!(send(&app, Method::GET, "/apps/1", Value::Null).await.1["app"]["state"], "running");

    // With apps a server can't be deleted.
    let r = send(&app, Method::DELETE, "/servers/1", Value::Null).await;
    assert_eq!(code(&r), (409, "server_has_apps"), "{}", r.1);
    assert_eq!((&r.1["params"]["count"], &r.1["error"]), (&json!(1), &json!("The server has 1 apps: delete them first")));
    let (_, list) = send(&app, Method::GET, "/servers", Value::Null).await;
    assert_eq!(list[0]["apps"], 1);

    // Rotating the token voids the previous one and kicks the connected agent; the app shows
    // "offline" until another connects.
    let (status, rot) = send(&app, Method::POST, "/servers/1/token", Value::Null).await;
    assert_eq!(status, 200, "{rot}");
    assert_ne!(rot["token"], token.as_str());
    assert!(rot["command"].as_str().unwrap().contains(rot["token"].as_str().unwrap()));
    wait_until("the kicked agent", || app.state.hub.online(1).is_none()).await;
    let r = agent_request(&app, Method::GET, "/control", Some(&format!("Bearer {token}"))).await;
    assert!(r.0 == 401 && r.1.contains("agent_token_invalid"), "{r:?}");
    assert_eq!(send(&app, Method::GET, "/apps/1", Value::Null).await.1["app"]["state"], "offline");
    agent.stop.cancel();

    // An empty server goes away, with its agent.
    let (empty, empty_token) = create_server(&app, "empty").await;
    let empty_agent = connect(&app, empty, &empty_token, None).await;
    assert_eq!(send(&app, Method::DELETE, &format!("/servers/{empty}"), Value::Null).await.0, 204);
    wait_until("the deleted server's agent to go", || app.state.hub.online(empty).is_none()).await;
    empty_agent.stop.cancel();
    let (_, list) = send(&app, Method::GET, "/servers", Value::Null).await;
    assert_eq!(list.as_array().unwrap().len(), 1);

    // A viewer reads and doesn't write.
    let viewer = invite(&app, "viewer").await;
    assert_eq!(send_as(&viewer, &app, Method::GET, "/servers", Value::Null).await.0, 200);
    assert_eq!(send_as(&viewer, &app, Method::GET, "/servers/0/stats", Value::Null).await.0, 200);
    for (m, path, body) in [
        (Method::POST, "/servers", json!({"name": "other"})),
        (Method::POST, "/servers/1/token", Value::Null),
        (Method::DELETE, "/servers/1", Value::Null),
    ] {
        let r = send_as(&viewer, &app, m.clone(), path, body).await;
        assert_eq!(code(&r), (403, "role_forbidden"), "{m} {path}");
    }
}

async fn send_raw(app: &TestApp, path: &str) -> String {
    app.client.get(format!("{}/api{path}", app.base)).send().await.unwrap().text().await.unwrap()
}

/// Without a public HTTPS URL the agent's command is not generated: the channel carries the token
/// and the remote server's Docker API, so it has to be encrypted.
#[tokio::test]
async fn server_command_needs_https() {
    let app = started().await;
    let set = |url: &'static str| app.state.store.set_setting(SETTING_PUBLIC_URL, url);
    let create = |name: &'static str| send(&app, Method::POST, "/servers", json!({"name": name}));
    set("").await.unwrap();
    let (_, body) = create("s1").await;
    assert_eq!(body["command"], "");
    assert!(body["warning"].as_str().unwrap().contains("public URL (https://)"), "{body}");
    set("http://insecure.test").await.unwrap();
    let (_, body) = create("s2").await;
    assert_eq!((&body["command"], body["warning"].as_str().unwrap().is_empty()), (&json!(""), false), "{body}");
    set("https://secure.test").await.unwrap();
    let (_, body) = create("s3").await;
    assert!(body["command"].as_str().unwrap().contains("agent --join https://secure.test --token dfa_"), "{body}");
    assert_eq!(body["warning"], "");
    // The command is the one of Go.
    let command = body["command"].as_str().unwrap();
    assert!(command.starts_with("docker run -d --name dockfly-agent --restart unless-stopped \\\n  -p 80:80 -p 443:443 \\\n"), "{command}");
    assert!(command.contains("  -v /var/run/docker.sock:/var/run/docker.sock \\\n  -v dockfly-agent:/data \\\n"), "{command}");
}

#[tokio::test]
async fn agent_token_errors() {
    let app = started().await;
    let (_, token) = create_server(&app, "s1").await;
    let api_token = send(&app, Method::POST, "/tokens", json!({"name": "ci", "role": "admin"})).await.1["token"].as_str().unwrap().to_string();
    assert!(api_token.starts_with("dfy_"));
    let cases: [(Option<String>, &str); 6] = [
        (None, "agent_token_missing"),
        (Some("Bearer".into()), "agent_token_missing"),
        (Some(format!("Bearer {api_token}")), "agent_token_missing"),
        (Some("Bearer something".into()), "agent_token_missing"),
        (Some(format!("Basic {token}")), "agent_token_missing"),
        (Some("Bearer dfa_0000".into()), "agent_token_invalid"),
    ];
    for (method, path) in [(Method::GET, "/control"), (Method::POST, "/data/abc")] {
        for (auth, want) in &cases {
            let (status, body) = agent_request(&app, method.clone(), path, auth.as_deref()).await;
            assert_eq!(status, 401, "{method} {path} {auth:?}: {body}");
            assert!(body.contains(want), "{method} {path} {auth:?}: {body}");
        }
    }
    // A valid token with nothing to deliver.
    let (status, body) = agent_request(&app, Method::POST, "/data/abc", Some(&format!("Bearer {token}"))).await;
    assert_eq!((status, body.trim()), (404, "unknown or expired connection"));
    // Not even a user's own session works as an agent token.
    let r = app.client.get(format!("{}/api/agent/control", app.base)).send().await.unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn invalid_names() {
    let app = started().await;
    let over = "a".repeat(33);
    for name in ["Bad Name", "-x", "x-", over.as_str(), "", "   ", "a_b", "a.b"] {
        let r = send(&app, Method::POST, "/servers", json!({"name": name})).await;
        assert_eq!(code(&r), (400, "server_invalid_name"), "{name:?}");
    }
    let (status, body) = send(&app, Method::POST, "/servers", json!({"name": "  Madrid-1 "})).await;
    assert_eq!((status, &body["server"]["name"]), (201, &json!("madrid-1")), "{body}");
    assert_eq!(send(&app, Method::POST, "/servers", json!({"name": "a".repeat(32)})).await.0, 201);
    // Unknown fields and a missing body are bad JSON, as everywhere.
    assert_eq!(code(&send(&app, Method::POST, "/servers", json!({"name": "ok", "x": 1})).await), (400, "invalid_json"));
}

#[tokio::test]
async fn delete_and_rotate_disconnect() {
    let app = started().await;
    let (id, token) = create_server(&app, "a").await;
    let agent = connect(&app, id, &token, None).await;
    assert_eq!(send(&app, Method::DELETE, &format!("/servers/{id}"), Value::Null).await.0, 204);
    wait_until("the deleted server's agent to disconnect", || app.state.hub.online(id).is_none()).await;
    // Its token no longer opens anything.
    let r = agent_request(&app, Method::GET, "/control", Some(&format!("Bearer {token}"))).await;
    assert!(r.0 == 401 && r.1.contains("agent_token_invalid"), "{r:?}");
    assert_eq!(send(&app, Method::GET, "/servers", Value::Null).await.1, json!([]));
    agent.stop.cancel();

    let (id, token) = create_server(&app, "b").await;
    let agent = connect(&app, id, &token, None).await;
    let (_, rot) = send(&app, Method::POST, &format!("/servers/{id}/token"), Value::Null).await;
    wait_until("the agent with the old token to disconnect", || app.state.hub.online(id).is_none()).await;
    agent.stop.cancel();
    let new_token = rot["token"].as_str().unwrap();
    let again = connect(&app, id, new_token, None).await;
    assert!(app.state.hub.online(id).is_some());
    again.stop.cancel();

    for (m, path) in [(Method::DELETE, "/servers/99"), (Method::POST, "/servers/99/token"), (Method::GET, "/servers/99/stats")] {
        assert_eq!(code(&send(&app, m.clone(), path, Value::Null).await), (404, "server_not_found"), "{m} {path}");
    }
    assert_eq!(code(&send(&app, Method::DELETE, "/servers/abc", Value::Null).await), (400, "invalid_id"));
}

#[tokio::test]
async fn remote_stats_errors() {
    let app = started().await;
    let (id, token) = create_server(&app, "edge").await;
    let path = format!("/servers/{id}/stats");
    let stats = || send(&app, Method::GET, &path, Value::Null);
    assert_eq!(code(&stats().await), (503, "server_offline"));

    let agent = connect(&app, id, &token, None).await;
    assert_eq!(stats().await.0, 200);
    agent.api.set_stats(404, "");
    assert_eq!(code(&stats().await), (503, "agent_outdated"));
    agent.api.set_stats(200, "this is not json");
    assert_eq!(code(&stats().await), (503, "server_stats_unavailable"));
    agent.api.set_stats(500, "boom");
    assert_eq!(code(&stats().await), (503, "server_stats_unavailable"));
    // `AppState::remote_stats` is the same answer, as the monitors use it.
    agent.api.set_stats(0, "");
    assert_eq!(app.state.remote_stats(id).await.unwrap().disk_used, 50);
    agent.drop_connection(&app, id).await;
    assert_eq!(app.state.remote_stats(id).await.unwrap_err().code, "server_offline");

    // This panel needs no agent.
    let (status, own) = send(&app, Method::GET, "/servers/0/stats", Value::Null).await;
    assert!(status == 200 && own["mem_total"].as_u64().unwrap() > 0, "{own}");
}

// --- Route pushes ---

#[tokio::test]
async fn push_sends_only_used_middlewares() {
    let app = started().await;
    let list = send(&app, Method::POST, "/access-lists", json!({"name": "office", "allow_ips": ["10.0.0.0/8"]})).await;
    assert_eq!(list.0, 201, "{}", list.1);
    let list_id = list.1["id"].as_i64().unwrap();
    let (one, one_token) = create_server(&app, "one").await;
    let (two, two_token) = create_server(&app, "two").await;
    let a1 = connect(&app, one, &one_token, None).await;
    let a2 = connect(&app, two, &two_token, None).await;
    a1.settle().await;
    a2.settle().await;

    let mut guarded = remote_app("guarded", one, "guarded.remote.test");
    guarded.access_list_id = Some(list_id);
    app.state.store.create_app(&mut guarded).await.unwrap();
    go_live(&app, guarded.id, "guarded-1").await;
    live_app(&app, "open", two, "open.remote.test", "open-1").await;
    app.state.apply().await.unwrap();
    wait_until("both pushes", || a1.api.put_count() >= 1 && a2.api.put_count() >= 1).await;

    let first = a1.api.puts().pop().unwrap();
    assert_eq!(first["routes"][0]["domains"], json!(["guarded.remote.test"]), "{first}");
    assert_eq!(first["middlewares"].as_object().map(|m| m.len()), Some(1), "the list's middleware goes to its own server: {first}");
    let second = a2.api.puts().pop().unwrap();
    assert_eq!(second["routes"][0]["domains"], json!(["open.remote.test"]), "{second}");
    assert_eq!(second["middlewares"], json!({}), "the other server gets none: {second}");
    // Neither received the other's routes.
    assert!(!second.to_string().contains("guarded") && !first.to_string().contains("open.remote.test"));
}

#[tokio::test]
async fn stale_push_is_dropped() {
    let app = started().await;
    let (id, token) = create_server(&app, "edge").await;
    let agent = connect(&app, id, &token, None).await;
    agent.settle().await;

    live_app(&app, "app0", id, "app0.remote.test", "app0-1").await;
    agent.api.hold.store(true, Ordering::SeqCst);
    app.state.apply().await.unwrap();
    wait_until("the first push to be held", || agent.api.put_count() == 1).await;
    for i in 1..=10 {
        live_app(&app, &format!("app{i}"), id, &format!("app{i}.remote.test"), &format!("app{i}-1")).await;
        app.state.apply().await.unwrap();
    }
    agent.api.release.notify_one();
    wait_until("the last push", || agent.api.put_count() >= 2).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let puts = agent.api.puts();
    assert_eq!(puts.len(), 2, "the pushes in between are stale: {puts:?}");
    assert_eq!(puts[0]["routes"].as_array().unwrap().len(), 1);
    assert_eq!(puts[1]["routes"].as_array().unwrap().len(), 11, "the last one carries every app");
}

#[tokio::test]
async fn reconnect_resends_routes() {
    let app = started().await;
    let (id, token) = create_server(&app, "edge").await;
    let first = connect(&app, id, &token, None).await;
    first.settle().await;
    live_app(&app, "api", id, "api.remote.test", "api-1").await;
    app.state.apply().await.unwrap();
    wait_until("the route", || first.api.put_count() >= 1).await;
    first.drop_connection(&app, id).await;

    // Nothing applies again: the agent gets the current routes by connecting.
    let second = connect(&app, id, &token, None).await;
    wait_until("the routes after the reconnection", || second.api.put_count() >= 1).await;
    let pushed = second.api.puts().pop().unwrap();
    assert_eq!(pushed["routes"][0]["domains"], json!(["api.remote.test"]), "{pushed}");
}

#[tokio::test]
async fn offline_server_is_skipped() {
    let app = started().await;
    let (id, token) = create_server(&app, "edge").await;
    let agent = connect(&app, id, &token, None).await;
    agent.settle().await;
    agent.drop_connection(&app, id).await;
    live_app(&app, "api", id, "api.remote.test", "api-1").await;
    // No error, no push: it keeps its last configuration.
    app.state.apply().await.unwrap();
    tokio::time::sleep(QUIET).await;
    assert_eq!(agent.api.put_count(), 0);
    assert!(!routed(&app, 1));
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The only test of this binary that sets the global subscriber.
#[tokio::test]
async fn go_agent_gets_one_warning() {
    let log = Log::default();
    let writer = log.clone();
    let sub = tracing_subscriber::fmt().with_ansi(false).with_max_level(tracing::Level::INFO).with_writer(move || writer.clone()).finish();
    tracing::subscriber::set_global_default(sub).unwrap();
    let logged = || String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    let count = |server: &str, what: &str| logged().lines().filter(|l| l.contains(&format!("server={server}")) && l.contains(what)).count();

    let app = started().await;
    let (go, go_token) = create_server(&app, "goagent").await;
    let (broken, broken_token) = create_server(&app, "brokenagent").await;
    live_app(&app, "a", go, "a.remote.test", "a-1").await;

    // A Go agent has no `PUT /routes`: 404. One warning per connection, however many applies.
    let api = Arc::new(AgentApi::default());
    api.routes_status.store(404, Ordering::SeqCst);
    let agent = connect_with(&app, go, &go_token, None, api.clone()).await;
    wait_until("the push of the connection", || api.put_count() == 1).await;
    for n in 2..=4 {
        app.state.apply().await.unwrap();
        wait_until("the push", || api.put_count() == n).await;
    }
    wait_until("the warning", || count("goagent", "too old to receive routes") >= 1).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(count("goagent", "too old to receive routes"), 1, "{}", logged());
    assert!(!send_raw(&app, "/servers").await.contains("too old"));
    // A new connection is warned about again.
    agent.drop_connection(&app, go).await;
    let again = connect_with(&app, go, &go_token, None, api.clone()).await;
    wait_until("the push after the reconnection", || api.put_count() == 5).await;
    wait_until("the second warning", || count("goagent", "too old to receive routes") >= 2).await;
    again.stop.cancel();

    // Any other failure is warned about every time.
    let api = Arc::new(AgentApi::default());
    api.routes_status.store(500, Ordering::SeqCst);
    let _agent = connect_with(&app, broken, &broken_token, None, api.clone()).await;
    wait_until("the push of the connection", || api.put_count() == 1).await;
    for n in 2..=3 {
        app.state.apply().await.unwrap();
        wait_until("the push", || api.put_count() == n).await;
    }
    wait_until("the warnings", || count("brokenagent", "WARN") >= 3).await;
    assert_eq!(count("brokenagent", "WARN"), 3, "{}", logged());
    assert_eq!(count("brokenagent", "too old"), 0);

    // The agent's tokens never reach the log.
    let text = logged();
    assert!(text.contains("agent connected"), "{text}");
    assert!(!text.contains(&go_token) && !text.contains(&broken_token), "{text}");
}

// --- The remote monitors ---

async fn channel(app: &TestApp, events: &[&str], url: &str) {
    let config = json!({"url": url}).to_string();
    let mut c = NotificationChannel {
        kind: "webhook".into(),
        name: "w".into(),
        events: events.iter().map(|e| e.to_string()).collect(),
        enabled: true,
        config_enc: app.state.secrets.seal(config.as_bytes()),
        ..Default::default()
    };
    app.state.store.create_notification_channel(&mut c).await.unwrap();
}

async fn next(hook: &capture::Capture) -> Value {
    serde_json::from_slice(&hook.next(WAIT).await.expect("an event").body).unwrap()
}

async fn quiet(hook: &capture::Capture) {
    if let Some(got) = hook.next(QUIET).await {
        panic!("nothing should have arrived: {}", String::from_utf8_lossy(&got.body));
    }
}

/// The next event whose title mentions `who`: the panel's own readings are none of the test's
/// business. `None` when there is none within `within`.
async fn next_about(hook: &capture::Capture, who: &str, within: Duration) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let left = deadline.checked_duration_since(tokio::time::Instant::now())?;
        let ev: Value = serde_json::from_slice(&hook.next(left).await?.body).unwrap();
        if ev["title"].as_str().unwrap().contains(who) {
            return Some(ev);
        }
    }
}

/// The monitors' checks, driven by hand: what the clock would do every minute.
#[tokio::test]
async fn server_down_and_up() {
    let hook = capture::start().await;
    let app = started().await;
    channel(&app, &["server_down", "server_up"], &hook.url()).await;
    let (id, token) = create_server(&app, "edge").await;
    // Never connected: not "down", it isn't installed yet.
    create_server(&app, "fresh").await;
    let mut down = std::collections::HashSet::new();
    app.state.check_remote(&mut down).await;
    quiet(&hook).await;

    let agent = connect(&app, id, &token, None).await;
    app.state.check_remote(&mut down).await;
    quiet(&hook).await;

    agent.drop_connection(&app, id).await;
    app.state.check_remote(&mut down).await;
    let ev = next(&hook).await;
    assert_eq!((&ev["event"], &ev["severity"], &ev["title"]), (&json!("server_down"), &json!("error"), &json!("Server edge is disconnected")));
    assert_eq!(
        ev["message"],
        "Its agent is not connected to the panel. Its apps keep serving with their last configuration, but they can't be deployed or monitored."
    );
    assert_eq!(ev["url"], format!("{PUBLIC_URL}/servers"));
    // Once per outage.
    app.state.check_remote(&mut down).await;
    quiet(&hook).await;

    let _again = connect(&app, id, &token, None).await;
    app.state.check_remote(&mut down).await;
    let ev = next(&hook).await;
    assert_eq!((&ev["event"], &ev["severity"], &ev["title"]), (&json!("server_up"), &json!("success"), &json!("Server edge is connected again")));
    app.state.check_remote(&mut down).await;
    quiet(&hook).await;
}

#[tokio::test]
async fn remote_container_watch() {
    let fake = fake_docker::start().await;
    fake.add_image("nginx");
    let hook = capture::start().await;
    let app = started().await;
    channel(&app, &["container_down", "container_recovered"], &hook.url()).await;
    let docker = Docker::connect(&fake.socket()).unwrap();
    docker.create_container(&ContainerSpec { name: "shop-c".into(), image: "nginx".into(), ..Default::default() }).await.unwrap();
    docker.start_container("shop-c").await.unwrap();
    let (id, token) = create_server(&app, "edge").await;
    let mut shop = remote_app("shop", id, "shop.test");
    shop.domains.push("www.shop.test".into());
    app.state.store.create_app(&mut shop).await.unwrap();
    go_live(&app, shop.id, "shop-c").await;
    let link = format!("{PUBLIC_URL}/apps/{}", shop.id);
    let mut down = std::collections::HashSet::new();

    // Offline: nothing is known about its containers.
    docker.stop_container("shop-c", Duration::ZERO).await.unwrap();
    app.state.check_remote(&mut down).await;
    quiet(&hook).await;

    let agent = connect(&app, id, &token, Some(&fake)).await;
    docker.start_container("shop-c").await.unwrap();
    app.state.check_remote(&mut down).await;
    quiet(&hook).await;

    docker.stop_container("shop-c", Duration::ZERO).await.unwrap();
    app.state.check_remote(&mut down).await;
    let ev = next(&hook).await;
    assert_eq!((&ev["event"], &ev["severity"], &ev["title"], &ev["url"]), (&json!("container_down"), &json!("error"), &json!("App shop is down"), &json!(link)));
    assert_eq!(ev["message"], "Its container shop-c is not running. It affects: shop.test, www.shop.test.");
    app.state.check_remote(&mut down).await;
    quiet(&hook).await;

    docker.start_container("shop-c").await.unwrap();
    app.state.check_remote(&mut down).await;
    let ev = next(&hook).await;
    assert_eq!((&ev["event"], &ev["severity"], &ev["title"]), (&json!("container_recovered"), &json!("success"), &json!("App shop is working again")));
    quiet(&hook).await;

    // The server's agent drops while its container is down: its apps are skipped, not reported.
    docker.stop_container("shop-c", Duration::ZERO).await.unwrap();
    agent.drop_connection(&app, id).await;
    app.state.check_remote(&mut down).await;
    quiet(&hook).await;
    // A local Docker check leaves the remote entries alone.
    app.state.check_containers(&docker, &mut down).await;
    assert!(down.contains(&format!("server:{id}")), "{down:?}");
}

#[tokio::test]
async fn remote_resources() {
    let hook = capture::start().await;
    let app = started().await;
    channel(&app, &["resource_high", "resource_normal"], &hook.url()).await;
    let (id, token) = create_server(&app, "edge").await;
    let mut watch = ResourceWatch::default();

    // No connection: nothing is alerted.
    app.state.check_resources(&mut watch).await;
    assert!(next_about(&hook, "edge", QUIET).await.is_none());

    let agent = connect(&app, id, &token, None).await;
    // An old agent has no /stats: nothing either.
    agent.api.set_stats(404, "");
    app.state.check_resources(&mut watch).await;
    assert!(next_about(&hook, "edge", QUIET).await.is_none());

    agent.api.set_stats(200, r#"{"disk_total":100,"disk_used":95}"#);
    app.state.check_resources(&mut watch).await;
    let ev = next_about(&hook, "edge", WAIT).await.expect("the disk alert");
    assert_eq!((&ev["event"], &ev["severity"], &ev["title"]), (&json!("resource_high"), &json!("warning"), &json!("Disk on edge is at 95 %")));
    assert_eq!(ev["url"], format!("{PUBLIC_URL}/servers"));
    // Not again while it stays high.
    app.state.check_resources(&mut watch).await;
    assert!(next_about(&hook, "edge", QUIET).await.is_none());

    // An agent that goes quiet resolves nothing; a reading below the limit does.
    agent.api.set_stats(500, "");
    app.state.check_resources(&mut watch).await;
    assert!(next_about(&hook, "edge", QUIET).await.is_none());
    agent.api.set_stats(200, r#"{"disk_total":100,"disk_used":50}"#);
    app.state.check_resources(&mut watch).await;
    let ev = next_about(&hook, "edge", WAIT).await.expect("back to normal");
    assert_eq!((&ev["event"], &ev["title"]), (&json!("resource_normal"), &json!("Disk on edge is back to normal levels (50 %)")));
}

// --- Docker over the tunnel ---

#[tokio::test]
async fn remote_docker_over_the_tunnel() {
    let fake = fake_docker::start().await;
    fake.add_image("nginx");
    let local = Docker::connect(&fake.socket()).unwrap();
    local.create_container(&ContainerSpec { name: "db".into(), image: "nginx".into(), ..Default::default() }).await.unwrap();
    local.start_container("db").await.unwrap();

    let app = started().await;
    let (id, token) = create_server(&app, "edge").await;
    let hub = app.state.hub.clone();
    let dial: dockfly::docker::client::Dial = Arc::new(move || {
        let hub = hub.clone();
        async move { hub.dial(id, "docker").await.map_err(io::Error::other) }.boxed()
    });
    let docker = Docker::connect_remote(dial, "server test").unwrap();

    // Offline: the dial's own error, and not available.
    assert!(!docker.available().await);
    let err = docker.start_container("db").await.unwrap_err();
    assert!(err.to_string().contains("the server is not connected"), "{err}");

    let _agent = connect(&app, id, &token, Some(&fake)).await;
    assert!(docker.available().await);
    assert!(docker.dial().await.is_ok(), "the raw dial works too");
    assert_eq!(docker.list_containers().await.unwrap()[0].name, "db");

    // A 5 MiB request body.
    let chunk = Bytes::from(vec![7u8; 1 << 20]);
    let tar = stream::iter((0..5).map(move |_| Ok::<_, io::Error>(chunk.clone())));
    docker.put_archive("db", "/", tar).await.unwrap();
    assert_eq!(fake.archive("db").len(), 5 << 20);

    // A hijacked connection: an exec with stdin upgrades the connection.
    fake.set_exec_output(fake_docker::frame(1, b"out"));
    let cmd = ["cat".to_string()];
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let code = docker.exec_stream("db", &cmd, Some(&b"dump"[..]), &mut stdout, &mut stderr).await.unwrap();
    assert_eq!((code, stdout.as_slice()), (0, &b"out"[..]));
    assert_eq!(fake.exec_stdin(), [b"dump".to_vec()]);

    // The apps' view of the same thing: the Docker is cached and goes through the same tunnel.
    let remote = app.state.remotes.docker(id).expect("connected");
    assert!(remote.available().await);
    assert_eq!(app.state.remotes.network(id), NETWORK);
    assert!(app.state.remotes.probe(id, "10.0.0.2:80", "").await);
    assert!(!app.state.remotes.probe(id, "10.0.0.2:80", "/down").await);
    assert!(app.state.remotes.docker(id + 1).is_none(), "no agent, no Docker");
    assert_eq!(app.state.remotes.network(id + 1), "dockfly");
}
