mod common;

use axum::routing::{get, post};
use reqwest::{Client, Method, StatusCode};
use sea_orm::{ConnectionTrait, Database};
use serde_json::{Value, json};

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;

fn anon() -> Client {
    dockfly::install_crypto_provider();
    Client::builder().cookie_store(true).build().unwrap()
}

async fn send(c: &Client, app: &common::TestApp, m: Method, path: &str, body: &str, auth: Option<&str>) -> (StatusCode, Value) {
    let mut r = c.request(m, format!("{}{path}", app.base));
    if let Some(a) = auth {
        r = r.header("authorization", a);
    }
    if !body.is_empty() {
        r = r.header("content-type", "application/json").body(body.to_string());
    }
    let r = r.send().await.unwrap();
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn api_tokens() {
    let authed = axum::Router::new()
        .route("/sites", get(|| async { "[]" }))
        .route("/sites/{id}", get(|| async { "{}" }))
        .route("/sites/{id}/builds", post(|| async { "{}" }))
        .route("/proxy-hosts", post(|| async { "{}" }));
    let app = common::start_with_authed_routes(axum::Router::new(), authed).await;
    let admin = anon();
    send(&admin, &app, Method::POST, "/api/setup", ADMIN, None).await;

    let (code, b) = send(&admin, &app, Method::POST, "/api/tokens", r#"{"name":"","role":"deployer"}"#, None).await;
    assert_eq!((code, &b["code"]), (StatusCode::BAD_REQUEST, &json!("token_name_required")));
    let (code, b) = send(&admin, &app, Method::POST, "/api/tokens", r#"{"name":"x","role":"boss"}"#, None).await;
    assert_eq!((code, &b["code"]), (StatusCode::BAD_REQUEST, &json!("unknown_role")));
    let (code, b) = send(&admin, &app, Method::POST, "/api/tokens", r#"{"name":"x","role":"viewer","expires_days":3651}"#, None).await;
    assert_eq!((code, &b["code"], &b["params"]["max"]), (StatusCode::BAD_REQUEST, &json!("token_expiry_out_of_range"), &json!("3650")));
    assert_eq!(b["error"], "Expiry must be between 0 (never) and 3650 days");
    let (code, b) = send(&admin, &app, Method::POST, "/api/tokens", r#"{"name":"GitHub Actions","role":"deployer","expires_days":30}"#, None).await;
    assert_eq!(code, StatusCode::CREATED, "{b}");
    let token = b["token"].as_str().unwrap().to_string();
    let meta = &b["api_token"];
    assert!(token.len() == 52 && token.starts_with("dfy_"));
    assert_eq!(meta["prefix"], token[..10]);
    assert!(meta["expires_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!((&meta["last_used_at"], &meta["role"], &meta["user_id"]), (&Value::Null, &json!("deployer"), &json!(1)));

    let (_, list) = send(&admin, &app, Method::GET, "/api/tokens", "", None).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert!(list[0].get("token_hash").is_none() && list[0].get("token").is_none());

    // The token works without a session cookie.
    let cli = anon();
    let bearer = format!("Bearer {token}");
    let go = |m: Method, p: &'static str, b: &'static str| {
        let (app, cli, bearer) = (&app, cli.clone(), bearer.clone());
        async move { send(&cli, app, m, p, b, Some(&bearer)).await }
    };
    assert_eq!(go(Method::GET, "/api/sites/1", "").await.0, StatusCode::OK);
    assert_eq!(go(Method::POST, "/api/sites/1/builds", "").await.0, StatusCode::OK);
    // A deploy token touches neither the admin side, nor the account, nor other tokens.
    assert_eq!(go(Method::POST, "/api/proxy-hosts", "{}").await.0, StatusCode::FORBIDDEN);
    let (code, b) = go(Method::POST, "/api/tokens", r#"{"name":"x","role":"admin"}"#).await;
    assert_eq!((code, &b["code"]), (StatusCode::FORBIDDEN, &json!("panel_only")));
    let (code, b) = send(&cli, &app, Method::GET, "/api/sites", "", Some("Bearer dfy_fake")).await;
    assert_eq!((code, &b["code"]), (StatusCode::UNAUTHORIZED, &json!("invalid_api_token")));
    // An invalid Authorization is not waved through by a valid cookie.
    assert_eq!(send(&admin, &app, Method::GET, "/api/sites", "", Some("Bearer dfy_fake")).await.0, StatusCode::UNAUTHORIZED);
    // The first use is recorded.
    let (_, list) = send(&admin, &app, Method::GET, "/api/tokens", "", None).await;
    assert!(list[0]["last_used_at"].as_str().is_some());

    // A token can never do more than its user, even if the user is demoted later.
    let (_, inv) = send(&admin, &app, Method::POST, "/api/users", r#"{"name":"Mira","email":"mira@test.com","role":"deployer"}"#, None).await;
    let viewer = anon();
    let tok = inv["link"].as_str().unwrap().split("/invite/").nth(1).unwrap();
    send(&viewer, &app, Method::POST, &format!("/api/invite/{tok}"), r#"{"password":"mira-secret"}"#, None).await;
    let (code, b) = send(&viewer, &app, Method::POST, "/api/tokens", r#"{"name":"x","role":"admin"}"#, None).await;
    assert_eq!((code, &b["code"]), (StatusCode::FORBIDDEN, &json!("token_role_too_high")));
    let (_, vt) = send(&viewer, &app, Method::POST, "/api/tokens", r#"{"name":"ci","role":"deployer"}"#, None).await;
    let vb = format!("Bearer {}", vt["token"].as_str().unwrap());
    assert_eq!(send(&cli, &app, Method::POST, "/api/sites/1/builds", "", Some(&vb)).await.0, StatusCode::OK);
    send(&admin, &app, Method::PUT, "/api/users/2", r#"{"name":"Mira","role":"viewer"}"#, None).await;
    assert_eq!(send(&cli, &app, Method::POST, "/api/sites/1/builds", "", Some(&vb)).await.0, StatusCode::FORBIDDEN);

    // Expired or revoked: out.
    let db = Database::connect(format!("sqlite://{}", app.dir.path().join("dockfly.db").display())).await.unwrap();
    db.execute_unprepared(
        "INSERT INTO api_tokens (user_id, name, token_hash, prefix, role, expires_at, created_at) VALUES \
         (1, 'old', '0d50d7ea8ac22e19435113dad44e2e2788cd422eed8798753a73d505bcb524d5', 'dfy_old', 'admin', '2020-01-01 00:00:00+00:00', '2020-01-01 00:00:00+00:00')",
    )
    .await
    .unwrap();
    assert_eq!(send(&cli, &app, Method::GET, "/api/sites", "", Some("Bearer dfy_expired")).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(send(&admin, &app, Method::DELETE, "/api/tokens/1", "", None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(send(&cli, &app, Method::GET, "/api/sites", "", Some(&bearer)).await.0, StatusCode::UNAUTHORIZED);
    let (code, b) = send(&viewer, &app, Method::DELETE, "/api/tokens/1", "", None).await;
    assert_eq!((code, &b["code"]), (StatusCode::NOT_FOUND, &json!("token_not_found")));
    assert_eq!(send(&viewer, &app, Method::DELETE, "/api/tokens/x", "", None).await.0, StatusCode::BAD_REQUEST);
}
