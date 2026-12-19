//! Access lists through the API, checked on the live route table.

mod common;

use std::sync::Arc;

use dockfly::proxy::table::{Router, Step};
use dockfly::store::Store;
use reqwest::{Method, StatusCode};
use sea_orm::ConnectionTrait;
use serde_json::{Value, json};

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;

async fn send(app: &common::TestApp, m: Method, path: &str, body: &str) -> (StatusCode, Value) {
    let mut r = app.client.request(m, format!("{}{path}", app.base));
    if !body.is_empty() {
        r = r.header("content-type", "application/json").body(body.to_string());
    }
    let r = r.send().await.unwrap();
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

async fn started() -> common::TestApp {
    let app = common::start().await;
    assert_eq!(send(&app, Method::POST, "/api/setup", ADMIN).await.0, StatusCode::CREATED);
    app
}

fn router(app: &common::TestApp, name: &str) -> Arc<Router> {
    app.state.shared.table.load().web.iter().find(|r| r.name == name).cloned().unwrap()
}

/// oswa's hash in the basic-auth step of `ph-1`.
fn hash(app: &common::TestApp) -> String {
    router(app, "ph-1")
        .steps
        .iter()
        .find_map(|s| match s {
            Step::BasicAuth(users) => users.iter().find(|u| u.0 == "oswa").map(|u| u.1.clone()),
            _ => None,
        })
        .unwrap()
}

#[tokio::test]
async fn access_lists() {
    let app = started().await;
    for (name, body) in [
        ("empty", r#"{"name":"x"}"#),
        ("invalid IP", r#"{"name":"x","allow_ips":["999.1.1.1"]}"#),
        ("no password", r#"{"name":"x","users":[{"username":"a"}]}"#),
        ("username with :", r#"{"name":"x","users":[{"username":"a:b","password":"secret"}]}"#),
    ] {
        assert_eq!(send(&app, Method::POST, "/api/access-lists", body).await.0, StatusCode::BAD_REQUEST, "{name}");
    }
    let (code, res) = send(
        &app,
        Method::POST,
        "/api/access-lists",
        r#"{"name":"Team","users":[{"username":"oswa","password":"secret1"}],"allow_ips":["10.0.0.5","192.168.1.77/24"]}"#,
    )
    .await;
    assert_eq!((code, res), (StatusCode::CREATED, json!({"id": 1})));
    let (_, lists) = send(&app, Method::GET, "/api/access-lists", "").await;
    assert!(!lists.to_string().contains("$2a$"), "the hashes must never leave the server");
    assert_eq!(
        lists,
        json!([{"id": 1, "name": "Team", "users": ["oswa"], "allow_ips": ["10.0.0.5/32", "192.168.1.0/24"], "used_by": 0}])
    );

    let protected = |id: i64| {
        format!(r#"{{"domains":["a.test"],"target_type":"external","forward_host":"1.1.1.1","forward_port":80,"access_list_id":{id}}}"#)
    };
    let (code, body) = send(&app, Method::POST, "/api/proxy-hosts", &protected(99)).await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::BAD_REQUEST, Some("access_list_missing")));
    assert_eq!(send(&app, Method::POST, "/api/proxy-hosts", &protected(1)).await.0, StatusCode::CREATED);
    let steps = &router(&app, "ph-1").steps;
    assert!(matches!(&steps[0], Step::IpAllow(n) if n[0].to_string() == "10.0.0.5/32"), "{steps:?}");
    let before = hash(&app);
    assert!(before.starts_with("$2a$"), "{before}");

    // Editing without a password keeps the previous one.
    let (code, res) = send(
        &app,
        Method::PUT,
        "/api/access-lists/1",
        r#"{"name":"Team","users":[{"username":"oswa"}],"allow_ips":["10.0.0.5"]}"#,
    )
    .await;
    assert_eq!((code, res), (StatusCode::OK, json!({"id": 1})));
    assert_eq!(hash(&app), before);
    let (code, body) = send(&app, Method::DELETE, "/api/access-lists/1", "").await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::CONFLICT, Some("access_list_in_use")));
    assert_eq!(body["params"], json!({"count": "1"}));
}

#[tokio::test]
async fn access_list_usage_and_fail_closed() {
    let app = started().await;
    send(&app, Method::POST, "/api/access-lists", r#"{"name":"a","allow_ips":["10.0.0.0/8"]}"#).await;

    // Used by a custom location.
    let (code, _) = send(
        &app,
        Method::POST,
        "/api/proxy-hosts",
        r#"{"domains":["app.test"],"target_type":"external","forward_host":"10.0.0.1","forward_port":80,
            "locations":[{"path":"/admin","target_type":"external","forward_host":"10.0.0.2","forward_port":80,"access":"list","access_list_id":1}]}"#,
    )
    .await;
    assert_eq!(code, StatusCode::CREATED);
    let (_, list) = send(&app, Method::GET, "/api/access-lists", "").await;
    assert_eq!(list[0]["used_by"], 1);
    assert_eq!(send(&app, Method::DELETE, "/api/access-lists/1", "").await.0, StatusCode::CONFLICT);

    // Used by the previews.
    let other = Store::open(&app.dir.path().join("dockfly.db")).await.unwrap();
    other
        .db()
        .execute_unprepared("INSERT INTO settings (key, value) VALUES ('preview_access_list', '1')")
        .await
        .unwrap();
    let (_, list) = send(&app, Method::GET, "/api/access-lists", "").await;
    assert_eq!(list[0]["used_by"], 2);

    // The /admin location carries the list's middleware.
    let steps = &router(&app, "ph-1-loc0").steps;
    assert!(matches!(&steps[0], Step::IpAllow(n) if n[0].to_string() == "10.0.0.0/8"), "{steps:?}");

    // A list deleted anyway leaves the location denied, not open.
    other.delete_access_list(1).await.unwrap();
    app.state.apply().await.unwrap();
    let steps = &router(&app, "ph-1-loc0").steps;
    assert_eq!(steps.first(), Some(&Step::Deny), "{steps:?}");
}

#[tokio::test]
async fn access_list_rules() {
    let app = started().await;
    let (code, body) =
        send(&app, Method::POST, "/api/access-lists", r#"{"name":"x","users":[{"username":"ana","password":"12345"}]}"#).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "access_list_password_too_short");
    assert_eq!(body["params"], json!({"username": "ana", "min": "6"}));
    assert_eq!(body["error"], "The password for ana must be at least 6 characters long");

    let long = json!({"name": "x", "users": [{"username": "ana", "password": "a".repeat(73)}]});
    let (code, body) = send(&app, Method::POST, "/api/access-lists", &long.to_string()).await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::BAD_REQUEST, Some("unexpected_error")));
    assert_eq!(body["error"], "bcrypt: password length exceeds 72 bytes");

    let dup = r#"{"name":"x","users":[{"username":"ana","password":"secret1"},{"username":"ana","password":"secret2"}]}"#;
    let (code, body) = send(&app, Method::POST, "/api/access-lists", dup).await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::BAD_REQUEST, Some("access_list_user_invalid")));

    let (code, res) = send(&app, Method::POST, "/api/access-lists", r#"{"name":" v6 ","allow_ips":["::1"," "]}"#).await;
    assert_eq!((code, res), (StatusCode::CREATED, json!({"id": 1})));
    let (_, lists) = send(&app, Method::GET, "/api/access-lists", "").await;
    assert_eq!(lists[0]["allow_ips"], json!(["::1/128"]));
    assert_eq!(lists[0]["name"], "v6");

    let (code, body) = send(&app, Method::PUT, "/api/access-lists/9", r#"{"name":"x","allow_ips":["::1"]}"#).await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::NOT_FOUND, Some("access_list_not_found")));

    assert_eq!(send(&app, Method::DELETE, "/api/access-lists/1", "").await.0, StatusCode::NO_CONTENT);
    let (code, body) = send(&app, Method::DELETE, "/api/access-lists/1", "").await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::NOT_FOUND, Some("access_list_not_found")));
}
