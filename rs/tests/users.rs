mod common;

use std::time::{SystemTime, UNIX_EPOCH};

use axum::routing::{get, put};
use dockfly::auth::totp;
use reqwest::{Client, Method, StatusCode};
use sea_orm::{ConnectionTrait, Database};
use serde_json::{Value, json};

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;

fn anon() -> Client {
    dockfly::install_crypto_provider();
    Client::builder().cookie_store(true).build().unwrap()
}

async fn send(c: &Client, app: &common::TestApp, m: Method, path: &str, body: &str) -> (StatusCode, Value) {
    let mut r = c.request(m, format!("{}{path}", app.base));
    if !body.is_empty() {
        r = r.header("content-type", "application/json").body(body.to_string());
    }
    let r = r.send().await.unwrap();
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// Stand-ins for routes later tasks add.
fn authed_routes() -> axum::Router<dockfly::api::AppState> {
    axum::Router::new()
        .route("/proxy-hosts", get(|| async { "[]" }).post(|| async { "{}" }))
        .route("/sites", get(|| async { "[]" }).post(|| async { "{}" }))
        .route("/sites/{id}", get(|| async { "{}" }).put(|| async { "{}" }))
        .route("/backup", get(|| async { "{}" }))
        .route("/sites/{id}/builds", put(|| async { "{}" }).post(|| async { "{}" }))
}

async fn started() -> (common::TestApp, Client) {
    let app = common::start_with_authed_routes(axum::Router::new(), authed_routes()).await;
    let admin = anon();
    assert_eq!(send(&admin, &app, Method::POST, "/api/setup", ADMIN).await.0, StatusCode::CREATED);
    (app, admin)
}

/// Accepts an invitation or reset link with `c`.
async fn accept(app: &common::TestApp, c: &Client, link: &str, password: &str) -> (StatusCode, Value) {
    let token = link.split("/invite/").nth(1).expect("link has /invite/");
    send(c, app, Method::POST, &format!("/api/invite/{token}"), &json!({"password": password}).to_string()).await
}

async fn set_public_url(app: &common::TestApp, url: &str) {
    let db = Database::connect(format!("sqlite://{}", app.dir.path().join("dockfly.db").display())).await.unwrap();
    db.execute_unprepared(&format!("INSERT INTO settings (key, value) VALUES ('public_url', '{url}')")).await.unwrap();
}

#[tokio::test]
async fn users_and_roles() {
    let (app, admin) = started().await;
    set_public_url(&app, "https://dockfly.example.com").await;
    let call = |c: &Client, m: Method, p: &'static str, b: &'static str| {
        let (app, c) = (&app, c.clone());
        async move { send(&c, app, m, p, b).await }
    };

    let (code, b) = call(&admin, Method::POST, "/api/users", r#"{"name":"Dev","email":"dev@test.com","role":"boss"}"#).await;
    assert_eq!((code, &b["code"]), (StatusCode::BAD_REQUEST, &json!("unknown_role")));
    let (code, inv) = call(&admin, Method::POST, "/api/users", r#"{"name":"Dev","email":"Dev@Test.com","role":"deployer"}"#).await;
    assert_eq!(code, StatusCode::CREATED, "{inv}");
    assert!(inv["link"].as_str().unwrap().starts_with("https://dockfly.example.com/invite/"));
    assert_eq!((&inv["user"]["pending"], &inv["user"]["email"]), (&json!(true), &json!("dev@test.com")));
    assert!(inv["expires_at"].as_str().unwrap().ends_with('Z'));
    let (code, b) = call(&admin, Method::POST, "/api/users", r#"{"name":"Otro","email":"dev@test.com","role":"viewer"}"#).await;
    assert_eq!((code, &b["code"]), (StatusCode::CONFLICT, &json!("user_email_taken")));
    let (_, vinv) = call(&admin, Method::POST, "/api/users", r#"{"name":"Mira","email":"mira@test.com","role":"viewer"}"#).await;

    // An invited user can't sign in until they accept the invitation.
    let dev = anon();
    let (code, _) = call(&dev, Method::POST, "/api/auth/login", r#"{"email":"dev@test.com","password":""}"#).await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);
    let link = inv["link"].as_str().unwrap();
    let token = link.split("/invite/").nth(1).unwrap();
    let (code, b) = send(&dev, &app, Method::GET, &format!("/api/invite/{token}"), "").await;
    assert_eq!((code, &b["email"], &b["new"], &b["name"]), (StatusCode::OK, &json!("dev@test.com"), &json!(true), &json!("Dev")));
    let (code, b) = accept(&app, &dev, link, "short").await;
    assert_eq!((code, &b["code"], &b["params"]["min"]), (StatusCode::BAD_REQUEST, &json!("password_too_short"), &json!("8")));
    let (code, b) = accept(&app, &dev, link, "dev-secret").await;
    assert_eq!((code, &b["role"]), (StatusCode::OK, &json!("deployer")));
    let (code, b) = accept(&app, &anon(), link, "other-password").await;
    assert_eq!((code, &b["code"]), (StatusCode::NOT_FOUND, &json!("invite_link_invalid")));
    let (code, _) = send(&anon(), &app, Method::GET, "/api/invite/not.a.valid.token", "").await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let viewer = anon();
    accept(&app, &viewer, vinv["link"].as_str().unwrap(), "mira-secret").await;

    // Permissions.
    let check = |name: &'static str, c: &Client, m: Method, p: &'static str, b: &'static str, want: StatusCode| {
        let (app, c) = (&app, c.clone());
        async move {
            let (code, resp) = send(&c, app, m.clone(), p, b).await;
            assert_eq!(code, want, "{name} {m} {p}: {resp}");
        }
    };
    check("deployer", &dev, Method::POST, "/api/sites", r#"{"name":"web"}"#, StatusCode::OK).await;
    check("deployer", &dev, Method::GET, "/api/proxy-hosts", "", StatusCode::OK).await;
    check("deployer", &dev, Method::POST, "/api/proxy-hosts", "{}", StatusCode::FORBIDDEN).await;
    check("deployer", &dev, Method::GET, "/api/users", "", StatusCode::FORBIDDEN).await;
    check("deployer", &dev, Method::GET, "/api/backup", "", StatusCode::FORBIDDEN).await;
    check("viewer", &viewer, Method::GET, "/api/sites/1", "", StatusCode::OK).await;
    check("viewer", &viewer, Method::PUT, "/api/sites/1", "{}", StatusCode::FORBIDDEN).await;
    check("viewer", &viewer, Method::GET, "/api/auth/2fa", "", StatusCode::OK).await;

    // There is always one administrator left.
    check("admin", &admin, Method::PUT, "/api/users/1", r#"{"name":"Admin","role":"viewer"}"#, StatusCode::CONFLICT).await;
    check("admin", &admin, Method::DELETE, "/api/users/1", "", StatusCode::CONFLICT).await;
    let (_, b) = call(&admin, Method::PUT, "/api/users/2", r#"{"name":"Dev","role":"admin"}"#).await;
    assert_eq!((&b["role"], &b["pending"]), (&json!("admin"), &json!(false)));
    check("admin", &admin, Method::PUT, "/api/users/1", r#"{"name":"Admin","role":"viewer"}"#, StatusCode::OK).await;
    // The role change takes effect at once, without signing in again.
    check("ex-admin", &admin, Method::GET, "/api/users", "", StatusCode::FORBIDDEN).await;
    check("new admin", &dev, Method::GET, "/api/users", "", StatusCode::OK).await;
    check("new admin", &dev, Method::DELETE, "/api/users/2", "", StatusCode::CONFLICT).await;
    check("new admin", &dev, Method::DELETE, "/api/users/0", "", StatusCode::BAD_REQUEST).await;
    let (code, b) = call(&dev, Method::DELETE, "/api/users/99", "").await;
    assert_eq!((code, &b["code"]), (StatusCode::NOT_FOUND, &json!("user_not_found")));

    // Changing the password closes the other sessions (but not the current one).
    let other = anon();
    call(&other, Method::POST, "/api/auth/login", r#"{"email":"dev@test.com","password":"dev-secret"}"#).await;
    check("other session", &other, Method::GET, "/api/auth/me", "", StatusCode::OK).await;
    let (code, b) = call(&dev, Method::PUT, "/api/auth/password", r#"{"current":"wrong","new":"new-password"}"#).await;
    assert_eq!((code, &b["code"]), (StatusCode::FORBIDDEN, &json!("wrong_password")));
    let (code, b) = call(&dev, Method::PUT, "/api/auth/password", r#"{"current":"dev-secret","new":"short"}"#).await;
    assert_eq!((code, &b["code"]), (StatusCode::BAD_REQUEST, &json!("password_too_short")));
    check("dev", &dev, Method::PUT, "/api/auth/password", r#"{"current":"dev-secret","new":"new-password"}"#, StatusCode::NO_CONTENT).await;
    check("dev", &dev, Method::GET, "/api/auth/me", "", StatusCode::OK).await;
    check("other session", &other, Method::GET, "/api/auth/me", "", StatusCode::UNAUTHORIZED).await;
    let (code, b) = call(&anon(), Method::POST, "/api/auth/login", r#"{"email":"dev@test.com","password":"new-password"}"#).await;
    assert_eq!((code, &b["email"]), (StatusCode::OK, &json!("dev@test.com")));

    // Password reset link: single use, over the Host header when no public URL is set.
    let (code, rl) = call(&dev, Method::POST, "/api/users/3/link", "").await;
    assert_eq!(code, StatusCode::OK, "{rl}");
    let reset = anon();
    assert_eq!(accept(&app, &reset, rl["link"].as_str().unwrap(), "mira-nueva").await.0, StatusCode::OK);
    check("viewer with the old password", &viewer, Method::GET, "/api/auth/me", "", StatusCode::UNAUTHORIZED).await;
    assert_eq!(accept(&app, &anon(), rl["link"].as_str().unwrap(), "otra-mas").await.0, StatusCode::NOT_FOUND);

    // Deleting a user closes their session.
    check("admin", &dev, Method::DELETE, "/api/users/3", "", StatusCode::NO_CONTENT).await;
    check("deleted", &reset, Method::GET, "/api/auth/me", "", StatusCode::UNAUTHORIZED).await;
    let (code, list) = call(&dev, Method::GET, "/api/users", "").await;
    assert_eq!((code, list.as_array().unwrap().len()), (StatusCode::OK, 2));
    assert_eq!(list[0]["pending"], false);
    assert!(list[0].get("password_hash").is_none());
}

#[tokio::test]
async fn link_falls_back_to_the_request_host() {
    let (app, admin) = started().await;
    let (_, b) = send(&admin, &app, Method::POST, "/api/users", r#"{"name":"A","email":"a@test.com","role":"viewer"}"#).await;
    assert!(b["link"].as_str().unwrap().starts_with(&format!("{}/invite/", app.base)), "{b}");
}

#[tokio::test]
async fn last_admin_is_protected() {
    let (app, admin) = started().await;
    let (_, inv) = send(&admin, &app, Method::POST, "/api/users", r#"{"name":"B","email":"b@test.com","role":"admin"}"#).await;
    // An admin who hasn't accepted the invite doesn't count: the only active admin stays protected.
    let (code, b) = send(&admin, &app, Method::PUT, "/api/users/1", r#"{"name":"Admin","role":"deployer"}"#).await;
    assert_eq!((code, &b["code"]), (StatusCode::CONFLICT, &json!("last_admin")), "{b}");
    // Deleting yourself is refused (the only way to delete the last admin is to be them).
    let (code, b) = send(&admin, &app, Method::DELETE, "/api/users/1", "").await;
    assert_eq!((code, &b["code"]), (StatusCode::CONFLICT, &json!("delete_own_account")));
    // Once the second admin is active, the first can be demoted, and the second is then protected.
    let second = anon();
    accept(&app, &second, inv["link"].as_str().unwrap(), "b-secret-pw").await;
    let (code, _) = send(&admin, &app, Method::PUT, "/api/users/1", r#"{"name":"Admin","role":"viewer"}"#).await;
    assert_eq!(code, StatusCode::OK);
    let (code, b) = send(&second, &app, Method::PUT, "/api/users/2", r#"{"name":"B","role":"viewer"}"#).await;
    assert_eq!((code, &b["code"]), (StatusCode::CONFLICT, &json!("last_admin")), "{b}");
}

#[tokio::test]
async fn cannot_delete_yourself() {
    let (app, admin) = started().await;
    let (code, r) = send(&admin, &app, Method::DELETE, "/api/users/1", "").await;
    assert_eq!((code, &r["code"]), (StatusCode::CONFLICT, &json!("delete_own_account")));
}

#[tokio::test]
async fn token_cannot_manage_panel() {
    let (app, admin) = started().await;
    let (_, b) = send(&admin, &app, Method::POST, "/api/tokens", r#"{"name":"ci","role":"admin"}"#).await;
    let bearer = format!("Bearer {}", b["token"].as_str().unwrap());
    let c = anon();
    for (m, p, body) in [
        (Method::GET, "/api/users", ""),
        (Method::POST, "/api/users", r#"{"name":"Y","email":"y@test.com","role":"admin"}"#),
        (Method::POST, "/api/users/1/link", ""),
        (Method::POST, "/api/tokens", r#"{"name":"x","role":"admin"}"#),
        (Method::PUT, "/api/auth/password", r#"{"current":"secret123","new":"other-password"}"#),
    ] {
        let mut r = c.request(m.clone(), format!("{}{p}", app.base)).header("authorization", &bearer);
        if !body.is_empty() {
            r = r.header("content-type", "application/json").body(body);
        }
        let r = r.send().await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{m} {p}");
        assert_eq!(r.json::<Value>().await.unwrap()["code"], "panel_only", "{m} {p}");
    }
}

#[tokio::test]
async fn resetting_a_2fa_user_still_asks_for_the_second_factor() {
    let app = common::start_seeded().await;
    let c = &app.client;
    let (_, b) = send(c, &app, Method::POST, "/api/auth/login", r#"{"email":"admin@example.com","password":"fixture-password-1"}"#).await;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let body = json!({"ticket": b["ticket"], "code": totp::generate("D5S3TU2ED5EHV27SYSOG3I6ACYTBYN2V", now)}).to_string();
    assert_eq!(send(c, &app, Method::POST, "/api/auth/login/2fa", &body).await.0, StatusCode::OK);
    let (code, rl) = send(c, &app, Method::POST, "/api/users/1/link", "").await;
    assert_eq!(code, StatusCode::OK, "{rl}");
    let fresh = anon();
    let (code, b) = accept(&app, &fresh, rl["link"].as_str().unwrap(), "brand-new-password").await;
    assert_eq!((code, &b["two_factor"]), (StatusCode::OK, &json!(true)), "{b}");
    assert!(b["ticket"].as_str().is_some());
    // No session was opened for the fresh client.
    assert_eq!(send(&fresh, &app, Method::GET, "/api/auth/me", "").await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn collection_routes_accept_trailing_slash() {
    let (app, admin) = started().await;
    for p in ["/api/tokens/", "/api/users/"] {
        assert_eq!(send(&admin, &app, Method::GET, p, "").await.0, StatusCode::OK, "{p}");
    }
    let (st, body) = send(&admin, &app, Method::GET, "/api/auth/me/", "").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "route_not_found");
}
