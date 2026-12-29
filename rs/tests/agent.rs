//! The agent: its API, the route push, the persistence and the whole thing against a real hub.

mod common;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use dockfly::agent::api::{ApiState, DYNAMIC_REFUSED, MAX_BODY};
use dockfly::agent::proxy::Core;
use dockfly::agent::wire::Routes;
use dockfly::agent::{self, Config};
use dockfly::docker::Docker;
use dockfly::proxy::route::Route;
use dockfly::tunnel::{Hub, Info};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

fn route(name: &str, domain: &str, url: &str) -> Route {
    Route {
        name: name.into(),
        domains: vec![domain.into()],
        url: url.into(),
        preserve_host: false,
        skip_tls_verify: false,
        ssl: false,
        force_https: false,
        hsts: false,
        compress: false,
        middlewares: Vec::new(),
        path_prefix: String::new(),
        strip_prefix: false,
        redirect: None,
        resolver: String::new(),
    }
}

fn body_of(routes: Vec<Route>) -> Vec<u8> {
    serde_json::to_vec(&Routes { routes, middlewares: BTreeMap::new() }).unwrap()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// An HTTP server that answers `text` to everything.
async fn upstream(text: &'static str) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move || async move { text });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// The agent's router on a local port, over a Core in `dir`.
async fn serve_api(dir: &Path, docker: &str) -> (String, Arc<Core>) {
    dockfly::install_crypto_provider();
    let core = Core::new(dir);
    core.load_saved();
    let state = ApiState { version: "9.9.9".into(), docker: Docker::connect(docker).unwrap(), data_dir: dir.to_path_buf(), core: core.clone() };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = agent::api::router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, core)
}

fn served(core: &Core, host: &str) -> bool {
    core.shared.table.load().find(false, host, "/").is_some()
}

/// Status of a raw request with a declared body length and no body.
async fn declared_put(base: &str, path: &str, length: usize) -> u16 {
    let mut s = TcpStream::connect(base.trim_start_matches("http://")).await.unwrap();
    s.write_all(format!("PUT {path} HTTP/1.1\r\nHost: agent\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    let _ = timeout(Duration::from_secs(5), s.read_to_end(&mut raw)).await.expect("an answer");
    String::from_utf8_lossy(&raw).split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// One plain request to the agent's proxy: (status, whole answer).
async fn http_get(port: u16, host: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    let _ = timeout(Duration::from_secs(5), s.read_to_end(&mut raw)).await.expect("an answer");
    let raw = String::from_utf8_lossy(&raw).to_string();
    (raw.split_whitespace().nth(1).unwrap().parse().unwrap(), raw)
}

#[tokio::test]
async fn info_stats_probe() {
    let dir = tempfile::tempdir().unwrap();
    let fake = common::fake_docker::start().await;
    let (base, _) = serve_api(dir.path(), &fake.socket()).await;
    let http = reqwest::Client::new();

    // Key order from the raw text: a parsed `Value` sorts its keys.
    let raw = http.get(format!("{base}/info")).send().await.unwrap().text().await.unwrap();
    let at: Vec<usize> = ["\"version\"", "\"hostname\"", "\"traefik_running\"", "\"docker_available\""].iter().map(|k| raw.find(k).unwrap()).collect();
    assert!(at.is_sorted(), "{raw}");
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["version"], "9.9.9");
    assert_eq!(v["traefik_running"], false);
    assert_eq!(v["docker_available"], true);

    let v: Value = http.get(format!("{base}/stats")).send().await.unwrap().json().await.unwrap();
    assert!(v["cores"].as_u64().unwrap() >= 1);
    assert!(v["mem_total"].as_u64().unwrap() > 0);

    let open = upstream("ok").await;
    let status = |q: String| {
        let http = http.clone();
        async move { timeout(Duration::from_secs(5), http.get(q).send()).await.expect("bounded").unwrap().status() }
    };
    assert_eq!(status(format!("{base}/probe?addr={open}&path=")).await, 204);
    assert_eq!(status(format!("{base}/probe?addr=127.0.0.1:{}&path=", free_port())).await, 503);
    assert_eq!(status(format!("{base}/probe?addr={open}&path=/x")).await, 204);
    // The path cannot turn the address into userinfo.
    assert_eq!(status(format!("{base}/probe?addr={open}&path=@evil.test/")).await, 400);
}

#[tokio::test]
async fn routes_are_applied_and_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let fake = common::fake_docker::start().await;
    let (base, core) = serve_api(dir.path(), &fake.socket()).await;
    let http = reqwest::Client::new();
    let body = body_of(vec![route("web", "a.test", "http://127.0.0.1:1")]);

    let resp = http.put(format!("{base}/routes")).body(body.clone()).send().await.unwrap();
    assert_eq!(resp.status(), 204);
    assert!(served(&core, "a.test"));

    let file = dir.path().join("agent-routes.json");
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    let saved: Routes = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved.routes[0].name, "web");
    assert!(!dir.path().join("agent-routes.json.tmp").exists());

    // A new run on the same directory serves the same routes before any panel answers.
    let (_, again) = serve_api(dir.path(), &fake.socket()).await;
    assert!(served(&again, "a.test"));
}

#[tokio::test]
async fn bad_routes_keep_the_old_ones() {
    let dir = tempfile::tempdir().unwrap();
    let fake = common::fake_docker::start().await;
    let (base, core) = serve_api(dir.path(), &fake.socket()).await;
    let http = reqwest::Client::new();
    let put = |body: Vec<u8>| http.put(format!("{base}/routes")).body(body).send();
    assert_eq!(put(body_of(vec![route("web", "a.test", "http://127.0.0.1:1")])).await.unwrap().status(), 204);
    let before = std::fs::read(dir.path().join("agent-routes.json")).unwrap();

    let mut ghost = route("web", "b.test", "http://127.0.0.1:1");
    ghost.middlewares = vec!["ghost".into()];
    let bad_cidr = br#"{"routes":[{"name":"w","domains":["b.test"],"url":"http://x:1","preserve_host":false,"skip_tls_verify":false,"ssl":false,"force_https":false,"hsts":false,"compress":false,"middlewares":["l"],"path_prefix":"","strip_prefix":false,"redirect":null,"resolver":""}],"middlewares":{"l":{"type":"ip_allow","ranges":["10.0.0.0/99"]}}}"#;
    let unknown_type = br#"{"routes":[],"middlewares":{"l":{"type":"teleport"}}}"#;
    let cases: Vec<Vec<u8>> = vec![b"{not json".to_vec(), bad_cidr.to_vec(), unknown_type.to_vec(), body_of(vec![ghost])];
    for body in cases {
        let resp = put(body).await.unwrap();
        assert_eq!(resp.status(), 400);
        assert!(resp.text().await.unwrap().starts_with("invalid configuration: "));
        assert!(served(&core, "a.test"), "the old routes still serve");
        assert!(!served(&core, "b.test"));
        assert_eq!(std::fs::read(dir.path().join("agent-routes.json")).unwrap(), before, "the file is untouched");
    }
}

#[tokio::test]
async fn routes_body_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let fake = common::fake_docker::start().await;
    let (base, _) = serve_api(dir.path(), &fake.socket()).await;
    assert_eq!(declared_put(&base, "/routes", MAX_BODY + 1).await, 413);
}

#[tokio::test]
async fn dynamic_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let fake = common::fake_docker::start().await;
    let (base, _) = serve_api(dir.path(), &fake.socket()).await;
    let resp = reqwest::Client::new().put(format!("{base}/dynamic")).body("http:\n  routers: {}\n").send().await.unwrap();
    assert_eq!(resp.status(), 501);
    assert_eq!(resp.text().await.unwrap(), DYNAMIC_REFUSED);
    assert_eq!(DYNAMIC_REFUSED, "this agent takes routes as JSON: update the panel");
}

// A minimal panel: `Bearer ok` is server 7.
fn authorized(h: &HeaderMap) -> bool {
    h.get(header::AUTHORIZATION).is_some_and(|v| v.as_bytes() == b"Bearer ok")
}

async fn control(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let info = Info {
        version: "t".into(),
        hostname: "h".into(),
        addr: "127.0.0.1".into(),
        network: String::new(),
        since: chrono::Utc::now(),
    };
    hub.serve_control(7, info)
}

async fn data(State(hub): State<Arc<Hub>>, UrlPath(id): UrlPath<String>, req: Request) -> Response {
    if !authorized(req.headers()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    hub.serve_data(7, &id, req)
}

async fn panel(hub: Arc<Hub>) -> SocketAddr {
    let app = Router::new().route("/api/agent/control", get(control)).route("/api/agent/data/{id}", post(data)).with_state(hub);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

fn config(dir: &Path, docker: &str, panel: SocketAddr, proxy: Option<(u16, u16)>) -> Config {
    let (http, https) = proxy.unwrap_or((0, 0));
    Config {
        panel_url: format!("http://{panel}"),
        token: "ok".into(),
        version: "1.2.3".into(),
        docker: Docker::connect(docker).unwrap(),
        data_dir: dir.to_path_buf(),
        network: String::new(),
        http_addr: format!("127.0.0.1:{http}"),
        https_addr: format!("127.0.0.1:{https}"),
        acme_email: String::new(),
        proxy: proxy.is_some(),
    }
}

async fn wait_online(hub: &Hub) {
    timeout(Duration::from_secs(10), async {
        while hub.online(7).is_none() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the agent connects");
}

#[tokio::test]
async fn agent_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let fake = common::fake_docker::start().await;
    let hub = Arc::new(Hub::default());
    let addr = panel(hub.clone()).await;
    let stop = CancellationToken::new();
    let run = tokio::spawn(agent::run(config(dir.path(), &fake.socket(), addr, None), stop.clone()));
    wait_online(&hub).await;

    let (status, body) = hub.agent_call(7, Method::GET, "/info", None).await.unwrap();
    assert_eq!(status, 200);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!((v["version"].as_str(), v["docker_available"].as_bool()), (Some("1.2.3"), Some(true)));

    let mut c = hub.dial(7, "docker").await.ok().expect("docker target");
    c.write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut got = Vec::new();
    c.read_to_end(&mut got).await.unwrap();
    assert!(String::from_utf8_lossy(&got).starts_with("HTTP/1.1 200"), "{}", String::from_utf8_lossy(&got));

    let (status, _) = hub.agent_call(7, Method::PUT, "/routes", Some(body_of(vec![route("web", "a.test", "http://127.0.0.1:1")]))).await.unwrap();
    assert_eq!(status, 204);
    assert!(dir.path().join("agent-routes.json").exists());

    stop.cancel();
    timeout(Duration::from_secs(10), run).await.expect("the agent stops").unwrap().unwrap();
}

#[tokio::test]
async fn agent_proxy_serves_pushed_routes() {
    let dir = tempfile::tempdir().unwrap();
    let fake = common::fake_docker::start().await;
    let hub = Arc::new(Hub::default());
    let addr = panel(hub.clone()).await;
    let up = upstream("hello from upstream").await;
    let (http_port, https_port) = (free_port(), free_port());
    let issuer = Arc::new(common::FakeIssuer::default());
    let dyn_issuer: Arc<dyn dockfly::acme::Issuer> = issuer.clone();
    let stop = CancellationToken::new();
    let cfg = config(dir.path(), &fake.socket(), addr, Some((http_port, https_port)));
    let run = tokio::spawn(agent::run_with(cfg, stop.clone(), Some(dyn_issuer)));
    wait_online(&hub).await;

    let push = |routes: Vec<Route>| {
        let hub = hub.clone();
        async move { hub.agent_call(7, Method::PUT, "/routes", Some(body_of(routes))).await.unwrap().0 }
    };
    assert_eq!(push(vec![route("a", "a.test", &format!("http://{up}"))]).await, 204);
    let (status, raw) = http_get(http_port, "a.test").await;
    assert_eq!(status, 200);
    assert!(raw.contains("hello from upstream"));
    assert_eq!(http_get(http_port, "other.test").await.0, 404);

    // A second push replaces the first.
    assert_eq!(push(vec![]).await, 204);
    assert_eq!(http_get(http_port, "a.test").await.0, 404);

    // An ssl route is ordered from the ACME manager, and a dns resolver is treated as HTTP-01.
    let mut secure = route("b", "b.test", &format!("http://{up}"));
    secure.ssl = true;
    secure.resolver = "dns-cloudflare".into();
    assert_eq!(push(vec![secure]).await, 204);
    timeout(Duration::from_secs(15), async {
        loop {
            if issuer.calls.lock().unwrap().iter().any(|r| r.domains == ["b.test"] && r.resolver == "letsencrypt") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the ACME manager was asked for b.test over HTTP-01");

    stop.cancel();
    timeout(Duration::from_secs(15), run).await.expect("the agent stops").unwrap().unwrap();
}
