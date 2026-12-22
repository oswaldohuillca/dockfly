//! `/api/system/update`: Go's JSON, its codes and who may start an update. The GitHub API and
//! Docker are local fakes, and the updater is the one the app was built with, pointed at them.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::http::header;
use axum::routing::get;
use dockfly::api::{self, AppState};
use dockfly::config::Config;
use dockfly::docker::{Docker, SelfInfo};
use dockfly::selfupdate::Updater;
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;
const NOTES_URL: &str = "https://example.test/release";

struct App {
    base: String,
    admin: Client,
    _dir: tempfile::TempDir,
    _docker: common::fake_docker::FakeDocker,
}

async fn github() -> String {
    let body = json!({"tag_name": "v0.2.0", "html_url": NOTES_URL, "body": "notes"}).to_string();
    let app = Router::new().route(
        &format!("/repos/{}/releases/latest", dockfly::selfupdate::REPO),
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

/// The panel running `version`, in a fake Docker where it is `oswaldohuillca/dockfly:latest`
/// behind a socket proxy, with an administrator signed in.
async fn start(version: &str) -> App {
    dockfly::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    let docker = common::fake_docker::start().await;
    docker.set_self(SelfInfo {
        image: "oswaldohuillca/dockfly:latest".into(),
        ips: [("dockfly".to_string(), "172.18.0.2".to_string())].into(),
        ..Default::default()
    });
    let cfg = Config {
        data_dir: dir.path().to_path_buf(),
        database_path: dir.path().join("dockfly.db"),
        listen: "127.0.0.1:0".parse().unwrap(),
        proxy: false,
        docker_socket: docker.socket(),
        ..Default::default()
    };
    let mut state = AppState::open(cfg).await.unwrap();
    state.prepare().await.unwrap();
    // The panel's own Docker is the fake one; the helper is told it is behind a socket proxy,
    // which needs no socket mount.
    state.updater = Arc::new(
        Updater::new(
            Some(Docker::connect(&docker.socket()).unwrap()),
            state.store.clone(),
            dir.path().to_path_buf(),
            version,
            "tcp://socket-proxy:2375".into(),
        )
        .with_api(github().await),
    );
    let app = api::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap() });
    let admin = Client::builder().cookie_store(true).build().unwrap();
    let app = App { base, admin, _dir: dir, _docker: docker };
    assert_eq!(send(&app.admin, &app, Method::POST, "/api/setup", ADMIN, None).await.0, StatusCode::CREATED);
    app
}

async fn send(c: &Client, app: &App, m: Method, path: &str, body: &str, bearer: Option<&str>) -> (StatusCode, Value) {
    let (status, text) = send_raw(c, app, m, path, body, bearer).await;
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

async fn send_raw(c: &Client, app: &App, m: Method, path: &str, body: &str, bearer: Option<&str>) -> (StatusCode, String) {
    let mut r = c.request(m, format!("{}{path}", app.base));
    if let Some(t) = bearer {
        r = r.header("authorization", format!("Bearer {t}"));
    }
    if !body.is_empty() {
        r = r.header("content-type", "application/json").body(body.to_string());
    }
    let r = r.send().await.unwrap();
    (r.status(), r.text().await.unwrap())
}

/// An API token with `role`, of the administrator.
async fn token(app: &App, role: &str) -> String {
    let body = json!({"name": role, "role": role}).to_string();
    let (code, b) = send(&app.admin, app, Method::POST, "/api/tokens", &body, None).await;
    assert_eq!(code, StatusCode::CREATED, "{b}");
    b["token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn get_returns_gos_json_for_a_viewer() {
    let app = start("0.1.0").await;
    let viewer = token(&app, "viewer").await;
    let (code, text) = send_raw(&Client::new(), &app, Method::GET, "/api/system/update", "", Some(&viewer)).await;
    assert_eq!(code, StatusCode::OK, "{text}");
    // Go's key order, and no `reason` or `error` when empty.
    assert_eq!(
        text.trim_end(),
        format!(
            r#"{{"current":"0.1.0","latest":{{"version":"0.2.0","url":"{NOTES_URL}","notes":"notes"}},"available":true,"can_update":true,"state":""}}"#
        )
    );
}

#[tokio::test]
async fn the_latest_version_is_nothing_to_update() {
    let app = start("0.2.0").await;
    let (code, b) = send(&app.admin, &app, Method::GET, "/api/system/update", "", None).await;
    assert_eq!((code, &b["available"], &b["can_update"]), (StatusCode::OK, &json!(false), &json!(false)));
}

#[tokio::test]
async fn post_needs_the_admins_password() {
    let app = start("0.1.0").await;
    for body in [r#"{}"#, r#"{"password":"wrong"}"#] {
        let (code, b) = send(&app.admin, &app, Method::POST, "/api/system/update", body, None).await;
        assert_eq!((code, &b["code"]), (StatusCode::FORBIDDEN, &json!("wrong_password")), "{body}");
    }
    // Nothing was started.
    let (_, b) = send(&app.admin, &app, Method::GET, "/api/system/update", "", None).await;
    assert_eq!(b["state"], "");
}

#[tokio::test]
async fn only_an_admin_may_start_it() {
    let app = start("0.1.0").await;
    for role in ["viewer", "deployer"] {
        let t = token(&app, role).await;
        let (code, b) = send(&Client::new(), &app, Method::POST, "/api/system/update", r#"{"password":"secret123"}"#, Some(&t)).await;
        assert_eq!((code, &b["code"]), (StatusCode::FORBIDDEN, &json!("role_forbidden")), "{role}");
    }
}

#[tokio::test]
async fn post_starts_it_and_a_second_one_is_busy() {
    let app = start("0.1.0").await;
    let (code, b) = send(&app.admin, &app, Method::POST, "/api/system/update", r#"{"password":"secret123"}"#, None).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{b}");
    assert_eq!((&b["current"], &b["latest"]["version"], &b["available"]), (&json!("0.1.0"), &json!("0.2.0"), &json!(true)));
    assert!(["backup", "pulling", "restarting"].contains(&b["state"].as_str().unwrap()), "{b}");

    let (code, b) = send(&app.admin, &app, Method::POST, "/api/system/update", r#"{"password":"secret123"}"#, None).await;
    assert_eq!((code, &b["code"]), (StatusCode::CONFLICT, &json!("update_in_progress")));
}

#[tokio::test]
async fn a_refusal_is_update_failed_with_its_detail() {
    let app = start("0.2.0").await;
    let (code, b) = send(&app.admin, &app, Method::POST, "/api/system/update", r#"{"password":"secret123"}"#, None).await;
    assert_eq!((code, &b["code"]), (StatusCode::BAD_REQUEST, &json!("update_failed")));
    assert_eq!(b["params"]["detail"], "you already have the latest version (0.2.0)");
    assert_eq!(b["error"], "The update couldn't start: you already have the latest version (0.2.0)");
}
