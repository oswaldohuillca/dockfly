//! MCP (Go's `mcp_test.go`): raw JSON-RPC over `POST /mcp`, with no client crate. The calls go into
//! the panel's own router in-process (`AppState.mcp_api`) so that each can come from its own client
//! IP; the administrator's session and the API tokens are made over HTTP as usual.

mod common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request};
use common::TestApp;
use http_body_util::BodyExt;
use hyper::service::Service;
use hyper_util::service::TowerToHyperService;
use reqwest::{Client, Method};
use serde_json::{Value, json};

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;

// --- Calling the API and the MCP endpoint ---

async fn api(app: &TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    let mut r = app.client.request(m, format!("{}/api{path}", app.base));
    if !body.is_null() {
        r = r.json(&body);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn panel() -> TestApp {
    let app = common::start().await;
    assert_eq!(api(&app, Method::POST, "/setup", serde_json::from_str(ADMIN).unwrap()).await.0, 201);
    app
}

/// An API token of `role`, and its id.
async fn token(app: &TestApp, role: &str) -> (String, i64) {
    let (code, body) = api(app, Method::POST, "/tokens", json!({"name": "agent", "role": role})).await;
    assert_eq!(code, 201, "creating a {role} token: {body}");
    (body["token"].as_str().unwrap().to_string(), body["api_token"]["id"].as_i64().unwrap())
}

/// A client IP nobody else uses, so the limit on bad tokens never gets in another test's way.
fn fresh_ip() -> SocketAddr {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    SocketAddr::from(([10, (n >> 16) as u8, (n >> 8) as u8, n as u8], 40000))
}

struct Raw {
    code: u16,
    headers: HeaderMap,
    body: String,
}

impl Raw {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

/// One request to the MCP route as `from`. A header may be given twice.
async fn raw(app: &TestApp, method: &str, target: &str, headers: &[(&str, &str)], body: impl Into<Body>, from: SocketAddr) -> Raw {
    let router = app.state.mcp_api.get().expect("the router is set").clone();
    let mut req = Request::builder().method(method).uri(target);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut req = req.header("content-type", "application/json").body(body.into()).unwrap();
    req.extensions_mut().insert(ConnectInfo(from));
    let res = TowerToHyperService::new(router).call(req).await.unwrap();
    let (code, headers) = (res.status().as_u16(), res.headers().clone());
    let body = String::from_utf8_lossy(&res.into_body().collect().await.unwrap().to_bytes()).into_owned();
    Raw { code, headers, body }
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

fn call_body(name: &str, args: Value) -> String {
    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}).to_string()
}

/// POST /mcp with a token.
async fn post(app: &TestApp, tok: &str, body: impl Into<Body>) -> Raw {
    raw(app, "POST", "/mcp", &[("authorization", &bearer(tok))], body, fresh_ip()).await
}

/// A tool's text and whether it reported an error. A JSON-RPC error is a failure of the test.
async fn tool(app: &TestApp, tok: &str, name: &str, args: Value) -> (String, bool) {
    let r = post(app, tok, call_body(name, args)).await;
    assert_eq!(r.code, 200, "{name}: {}", r.body);
    let v = r.json();
    assert!(v.get("error").is_none(), "{name}: {}", r.body);
    let text = v["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();
    (text, v["result"]["isError"] == true)
}

fn image_app(name: &str) -> Value {
    json!({"name": name, "source": "image", "image": "nginx:1.27"})
}

// --- Tests ---

#[tokio::test]
async fn mcp_flow() {
    let app = panel().await;
    let (deployer, _) = token(&app, "deployer").await;

    // Without a valid token there is no MCP at all.
    let r = raw(&app, "POST", "/mcp", &[], "{}", fresh_ip()).await;
    assert_eq!(r.code, 401);

    let init = json!({"jsonrpc": "2.0", "id": 7, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}});
    let v = post(&app, &deployer, init.to_string()).await.json();
    assert_eq!(v["id"], 7);
    assert_eq!(v["result"]["serverInfo"]["name"], "dockfly");
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
    assert!(v["result"]["instructions"].as_str().unwrap().starts_with("Dockfly deploys apps (containers)"));

    let list = post(&app, &deployer, json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}).to_string()).await.json();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 11);
    for t in tools {
        assert!(t["inputSchema"].is_object(), "{t}");
        assert!(t["annotations"]["title"].is_string(), "{t}");
        let read_only = ["list_apps", "get_app", "list_git_connections", "list_sites", "get_deployment", "get_build"]
            .contains(&t["name"].as_str().unwrap());
        assert_eq!(t["annotations"]["readOnlyHint"] == true, read_only, "{t}");
    }

    let (out, failed) = tool(&app, &deployer, "create_app", image_app("web")).await;
    assert!(!failed && out.contains(r#""name":"web""#), "create_app: {out}");
    // The API's validation and its message reach the agent.
    let (out, failed) = tool(&app, &deployer, "create_app", image_app("Bad Name")).await;
    assert!(failed && !out.is_empty(), "invalid app: {out:?}");
    let (out, failed) = tool(&app, &deployer, "list_apps", json!({})).await;
    assert!(!failed && out.contains(r#""web""#), "list_apps: {out}");

    // set_env merges on the server and never returns a value.
    tool(&app, &deployer, "set_env", json!({"app_id": 1, "set": {"A": "secret-a", "B": "secret-b"}})).await;
    let (out, failed) = tool(&app, &deployer, "set_env", json!({"app_id": 1, "set": {"C": "secret-c"}, "remove": ["A"]})).await;
    assert!(!failed);
    assert_eq!(out, r#"{"variables":["B","C"]}"#);
    let (_, env) = api(&app, Method::GET, "/apps/1/env", Value::Null).await;
    assert_eq!(env, json!({"B": "secret-b", "C": "secret-c"}));
    // Saving the variables must not touch the rest of the app.
    let (_, shown) = api(&app, Method::GET, "/apps/1", Value::Null).await;
    assert_eq!(shown["app"]["image"], "nginx:1.27");

    let (_, failed) = tool(&app, &deployer, "get_deployment", json!({"deployment_id": 999})).await;
    assert!(failed, "an unknown deployment is an error");

    // A viewer token reads but does not deploy: the role check is the API's.
    let (viewer, _) = token(&app, "viewer").await;
    assert!(!tool(&app, &viewer, "list_apps", json!({})).await.1);
    for (name, args) in [
        ("create_app", image_app("x")),
        ("deploy_app", json!({"app_id": 1})),
        ("set_env", json!({"app_id": 1, "set": {"X": "1"}})),
    ] {
        assert!(tool(&app, &viewer, name, args).await.1, "viewer {name} must be refused");
    }
}

#[tokio::test]
async fn cookie_alone_is_refused() {
    let app = panel().await;
    // The panel's session must not open /mcp (CSRF): log in with a client of its own.
    let c = Client::builder().build().unwrap();
    let r = c.post(format!("{}/api/auth/login", app.base)).json(&json!({"email": "admin@test.com", "password": "secret123"})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let cookie = r.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap().to_string();
    let r = raw(&app, "POST", "/mcp", &[("cookie", &cookie)], call_body("list_apps", json!({})), fresh_ip()).await;
    assert_eq!(r.code, 401, "{}", r.body);
    let r = raw(&app, "POST", "/mcp", &[("cookie", &cookie), ("authorization", "Bearer dfy_bad")], call_body("list_apps", json!({})), fresh_ip()).await;
    assert_eq!(r.code, 401, "{}", r.body);
}

#[tokio::test]
async fn unauthenticated_matrix() {
    let app = panel().await;
    let (viewer, _) = token(&app, "viewer").await;
    let cookie = "dockfly_session=whatever";
    let list = call_body("list_apps", json!({}));
    let shapes: Vec<(&str, Vec<(&str, String)>)> = vec![
        ("nothing", vec![]),
        ("garbage", vec![("authorization", "Bearer x".into())]),
        ("right prefix", vec![("authorization", format!("Bearer dfy_{}", "0".repeat(48)))]),
        ("empty token", vec![("authorization", "Bearer ".into())]),
        ("basic", vec![("authorization", format!("Basic {viewer}"))]),
        ("no scheme", vec![("authorization", viewer.clone())]),
        ("other header", vec![("x-api-key", viewer.clone())]),
        ("cookie alone", vec![("cookie", cookie.into())]),
        ("cookie + bad token", vec![("cookie", cookie.into()), ("authorization", "Bearer dfy_bad".into())]),
        ("sql in token", vec![("authorization", "Bearer dfy_' OR '1'='1".into())]),
    ];
    for (name, h) in &shapes {
        let h: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
        for target in ["/mcp".to_string(), "/mcp/".into(), "/mcp/x".into(), format!("/mcp?token={viewer}")] {
            for method in ["POST", "GET", "DELETE", "PUT"] {
                // Each from its own IP: the limit on bad tokens would answer 429 after ten.
                let r = raw(&app, method, &target, &h, list.clone(), fresh_ip()).await;
                assert_eq!(r.code, 401, "{name}: {method} {target}: {}", r.body);
            }
        }
    }
}

#[tokio::test]
async fn smuggled_authorization() {
    let app = panel().await;
    let (viewer, _) = token(&app, "viewer").await;
    let (deployer, _) = token(&app, "deployer").await;
    // The gate and the tools read the same (first) header: a viewer cannot borrow the deployer's rights.
    let body = call_body("create_app", image_app("smuggled"));
    let r = raw(&app, "POST", "/mcp", &[("authorization", &bearer(&viewer)), ("authorization", &bearer(&deployer))], body, fresh_ip()).await;
    assert_eq!(r.json()["result"]["isError"], true, "{}", r.body);
    let (_, apps) = api(&app, Method::GET, "/apps", Value::Null).await;
    assert_eq!(apps, json!([]));
    // A bad first one is refused at the gate.
    let list = call_body("list_apps", json!({}));
    let r = raw(&app, "POST", "/mcp", &[("authorization", "Bearer dfy_bad"), ("authorization", &bearer(&deployer))], list, fresh_ip()).await;
    assert_eq!(r.code, 401, "{}", r.body);
}

/// An app with every setting filled and a variable, made by a deployer.
async fn full_app(app: &TestApp, tok: &str) {
    let full = json!({"name": "web", "source": "image", "image": "nginx:1.27", "port": 8080, "domains": ["web.example.com"],
        "volumes": [{"name": "data", "path": "/data"}], "command": "nginx -g 'daemon off;'", "memory_mb": 256, "cpus": 0.5,
        "health_path": "/healthz", "env": {"KEEP": "s3cr3t-keep"}});
    let (out, failed) = tool(app, tok, "create_app", full).await;
    assert!(!failed, "create_app: {out}");
}

#[tokio::test]
async fn no_tool_leaks_values() {
    let app = panel().await;
    let (viewer, _) = token(&app, "viewer").await;
    let (deployer, _) = token(&app, "deployer").await;
    full_app(&app, &deployer).await;
    let (out, failed) = tool(&app, &deployer, "set_env", json!({"app_id": 1, "set": {"DB": "s3cr3t-db"}})).await;
    assert!(!failed && !out.contains("s3cr3t"), "{out}");
    // No tool hands a value back, whatever the role; errors do not either.
    for tok in [&viewer, &deployer] {
        for (name, args) in [
            ("list_apps", json!({})),
            ("get_app", json!({"app_id": 1})),
            ("get_deployment", json!({"deployment_id": 1})),
            ("set_env", json!({"app_id": 1, "set": {"BAD NAME": "s3cr3t-err"}})),
        ] {
            let r = post(&app, tok, call_body(name, args)).await;
            assert!(!r.body.contains("s3cr3t"), "{name} leaks a variable value: {}", r.body);
        }
    }
    let r = post(&app, &deployer, json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}).to_string()).await;
    assert!(!r.body.contains("s3cr3t"));
}

#[tokio::test]
async fn set_env_changes_only_the_variables() {
    let app = panel().await;
    let (deployer, _) = token(&app, "deployer").await;
    full_app(&app, &deployer).await;
    let (_, before) = api(&app, Method::GET, "/apps/1", Value::Null).await;
    let (out, failed) = tool(&app, &deployer, "set_env", json!({"app_id": 1, "set": {"DB": "s3cr3t-db"}})).await;
    assert!(!failed, "{out}");
    let (_, after) = api(&app, Method::GET, "/apps/1", Value::Null).await;
    let (mut b, mut a) = (before["app"].clone(), after["app"].clone());
    b.as_object_mut().unwrap().remove("updated_at");
    a.as_object_mut().unwrap().remove("updated_at");
    assert_eq!(b, a, "set_env changed more than the variables");
    let (_, env) = api(&app, Method::GET, "/apps/1/env", Value::Null).await;
    assert_eq!(env, json!({"DB": "s3cr3t-db", "KEEP": "s3cr3t-keep"}));
}

#[tokio::test]
async fn viewer_cannot_write() {
    let app = panel().await;
    let (viewer, _) = token(&app, "viewer").await;
    let (deployer, _) = token(&app, "deployer").await;
    full_app(&app, &deployer).await;
    for (name, args) in [
        ("create_app", image_app("x")),
        ("deploy_app", json!({"app_id": 1})),
        ("rollback_app", json!({"app_id": 1, "deployment_id": 1})),
        ("build_site", json!({"site_id": 1})),
        ("set_env", json!({"app_id": 1, "remove": ["KEEP"]})),
    ] {
        let (out, failed) = tool(&app, &viewer, name, args).await;
        assert!(failed, "viewer {name} must be refused: {out}");
    }
    let (_, env) = api(&app, Method::GET, "/apps/1/env", Value::Null).await;
    assert_eq!(env["KEEP"], "s3cr3t-keep", "a viewer removed a variable");
}

#[tokio::test]
async fn deployer_cannot_link_a_repo() {
    let app = panel().await;
    let (deployer, _) = token(&app, "deployer").await;
    let args = json!({"name": "repo", "source": "git", "connection_id": 1, "repo": "o/private", "branch": "main"});
    let (out, failed) = tool(&app, &deployer, "create_app", args).await;
    assert!(failed, "a deployer linked a repository: {out}");
}

#[tokio::test]
async fn hostile_bodies() {
    let app = panel().await;
    let (deployer, _) = token(&app, "deployer").await;
    full_app(&app, &deployer).await;
    let list = call_body("list_apps", json!({}));
    let deep = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"create_app","arguments":{}1{}}}}}"#,
        r#"{"a":"#.repeat(5000), "}".repeat(5000));
    let bodies: Vec<String> = vec![
        String::new(), "{".into(), "null".into(), "[]".into(), format!("[{list},{list}]"),
        r#"{"jsonrpc":"2.0","id":1,"method":"nope"}"#.into(),
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call"}"#.into(),
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":null}"#.into(),
        r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#.into(),
        r#"{"jsonrpc":"2.0","id":1e30,"method":"ping"}"#.into(),
        r#"{"jsonrpc":"2.0","id":-5,"method":"ping"}"#.into(),
        r#"{"jsonrpc":"2.0","id":9223372036854775807,"method":"ping"}"#.into(),
        call_body("nope", json!({})), call_body("get_app", Value::Null), call_body("get_app", json!([])), call_body("get_app", json!("1")),
        call_body("get_app", json!({"app_id": "1/../../tokens"})), call_body("get_app", json!({"app_id": 1.5})),
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_app","arguments":{"app_id":1e30}}}"#.into(),
        call_body("get_app", json!({"app_id": -1})), call_body("get_app", json!({"app_id": i64::MAX})),
        call_body("get_app", json!({"app_id": 1, "extra": true})),
        call_body("get_deployment", json!({"deployment_id": i64::MIN})), call_body("get_build", json!({"build_id": 0})),
        call_body("set_env", json!({"app_id": 1, "set": null, "remove": null})), call_body("set_env", json!({"app_id": 1, "set": {"A": 1}})),
        call_body("set_env", json!({"app_id": 1, "set": {"A=B": "x", "": "y", "A\nB": "z"}})),
        call_body("create_app", json!({"name": "../../etc", "source": "image", "image": "nginx"})),
        call_body("create_app", json!({"name": "inj", "source": "image", "image": "nginx; rm -rf /"})),
        call_body("create_app", json!({"name": "vol", "source": "image", "image": "nginx", "volumes": [{"name": "/var/run/docker.sock", "path": "/sock"}]})),
        call_body("create_app", json!({"name": "srv", "source": "image", "image": "nginx", "server_id": 999})),
        deep,
    ];
    for body in bodies {
        let r = post(&app, &deployer, body.clone()).await;
        let head: String = body.chars().take(80).collect();
        assert!(r.code < 500, "{head} -> {} {}", r.code, r.body);
        for bad in [r#""name":"../../etc""#, r#""name":"inj""#, r#""name":"vol""#, r#""name":"srv""#, "token_hash", "password"] {
            assert!(!r.body.contains(bad), "{head} -> {}", r.body);
        }
    }
    // None of the apps they name exists.
    let (_, apps) = api(&app, Method::GET, "/apps", Value::Null).await;
    assert_eq!(apps.as_array().unwrap().len(), 1);
    // 5 MiB is refused before it is parsed.
    let big = call_body("get_app", json!({"app_id": 1, "pad": "A".repeat(5 << 20)}));
    assert_eq!(post(&app, &deployer, big).await.code, 413);
    // Nothing above changed the variables, and the server still answers.
    let (_, env) = api(&app, Method::GET, "/apps/1/env", Value::Null).await;
    assert_eq!(env.as_object().unwrap().len(), 1);
    let (out, failed) = tool(&app, &deployer, "list_apps", json!({})).await;
    assert!(!failed && out.contains(r#""id":"#), "{out}");
}

#[tokio::test]
async fn parallel_set_env() {
    let app = panel().await;
    let (deployer, _) = token(&app, "deployer").await;
    let mut with_two = image_app("web");
    with_two["env"] = json!({"ONE": "1", "TWO": "2"});
    assert!(!tool(&app, &deployer, "create_app", with_two).await.1);
    let mut calls = Vec::new();
    for i in 0..20 {
        let name = format!("K{i}");
        calls.push(tool(&app, &deployer, "set_env", json!({"app_id": 1, "set": {name: "v"}})));
    }
    for (out, failed) in futures_util::future::join_all(calls).await {
        assert!(!failed, "{out}");
    }
    let (_, env) = api(&app, Method::GET, "/apps/1/env", Value::Null).await;
    assert_eq!(env.as_object().unwrap().len(), 22, "20 parallel set_env on 2 variables");
}

#[tokio::test]
async fn revoked_token_stops_at_once() {
    let app = panel().await;
    let (tok, id) = token(&app, "deployer").await;
    assert!(!tool(&app, &tok, "list_apps", json!({})).await.1);
    assert_eq!(api(&app, Method::DELETE, &format!("/tokens/{id}"), Value::Null).await.0, 204);
    let r = post(&app, &tok, call_body("list_apps", json!({}))).await;
    assert_eq!(r.code, 401, "{}", r.body);
}

#[tokio::test]
async fn bad_tokens_are_limited() {
    let app = panel().await;
    let (viewer, _) = token(&app, "viewer").await;
    let (from, list) = (fresh_ip(), call_body("list_apps", json!({})));
    let good = bearer(&viewer);
    // Valid calls never count, however many.
    for _ in 0..20 {
        assert_eq!(raw(&app, "POST", "/mcp", &[("authorization", &good)], list.clone(), from).await.code, 200);
    }
    for i in 0..10 {
        let r = raw(&app, "POST", "/mcp", &[("authorization", "Bearer dfy_bad")], list.clone(), from).await;
        assert_eq!(r.code, 401, "bad token {i}");
    }
    let r = raw(&app, "POST", "/mcp", &[("authorization", "Bearer dfy_bad")], list.clone(), from).await;
    assert_eq!(r.code, 429);
    assert!(r.headers.contains_key("retry-after"));
    // The limit refuses before looking the token up: a valid one from that IP waits too.
    let r = raw(&app, "POST", "/mcp", &[("authorization", &good)], list, from).await;
    assert_eq!(r.code, 429);
    // Another IP is unaffected.
    assert_eq!(post(&app, &viewer, call_body("list_apps", json!({}))).await.code, 200);
}

#[tokio::test]
async fn notifications_get_202() {
    let app = panel().await;
    let (viewer, _) = token(&app, "viewer").await;
    let r = post(&app, &viewer, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
    assert_eq!((r.code, r.body.as_str()), (202, ""));
    let r = post(&app, &viewer, r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#).await;
    assert_eq!(r.json()["result"], json!({}));
}

#[tokio::test]
async fn get_and_delete_are_405_with_a_token() {
    let app = panel().await;
    let (viewer, _) = token(&app, "viewer").await;
    for method in ["GET", "DELETE", "PUT"] {
        let r = raw(&app, method, "/mcp", &[("authorization", &bearer(&viewer))], "", fresh_ip()).await;
        assert_eq!(r.code, 405, "{method}");
        assert_eq!(r.headers.get("allow").map(|v| v.to_str().unwrap()), Some("POST"));
    }
}
