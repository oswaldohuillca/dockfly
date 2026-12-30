//! Proxy hosts and their locations, through the API, checked on the live route table.

mod common;

use std::sync::Arc;

use dockfly::proxy::table::{Router, Step};
use reqwest::{Method, StatusCode};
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

/// The plain-HTTP router with that name, if the table has it.
fn router(app: &common::TestApp, name: &str) -> Option<Arc<Router>> {
    app.state.shared.table.load().web.iter().find(|r| r.name == name).cloned()
}

fn url(app: &common::TestApp, name: &str) -> String {
    let u = router(app, name).unwrap().upstream.clone().unwrap();
    format!("{}://{}:{}", u.scheme, u.host, u.port)
}

#[tokio::test]
async fn proxy_host_crud() {
    let app = started().await;
    let host = r#"{"domains":["App.Test.com","app.test.com"],"target_type":"external","forward_host":"10.0.0.5","forward_port":8080}"#;
    let (code, body) = send(&app, Method::POST, "/api/proxy-hosts", host).await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    assert_eq!(body["proxy_host"]["domains"], json!(["app.test.com"]));
    let r = router(&app, "ph-1").unwrap();
    assert_eq!(r.hosts, ["app.test.com"]);
    assert_eq!(url(&app, "ph-1"), "http://10.0.0.5:8080");

    assert_eq!(send(&app, Method::POST, "/api/proxy-hosts", host).await.0, StatusCode::CONFLICT);
    let bad = r#"{"domains":["x.com"],"target_type":"external","forward_host":"http://1.1.1.1/","forward_port":80}"#;
    let (code, body) = send(&app, Method::POST, "/api/proxy-hosts", bad).await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::BAD_REQUEST, Some("proxy_forward_host_invalid")));
    assert_eq!(send(&app, Method::PUT, "/api/proxy-hosts/abc", host).await.0, StatusCode::BAD_REQUEST);
    let (code, body) = send(&app, Method::PUT, "/api/proxy-hosts/999", host).await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::NOT_FOUND, Some("proxy_host_not_found")));

    // Editing the host itself with its own domains isn't a conflict.
    let (code, body) = send(&app, Method::PUT, "/api/proxy-hosts/1", &host.replace("8080", "9090")).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(url(&app, "ph-1"), "http://10.0.0.5:9090");
    let (_, list) = send(&app, Method::GET, "/api/proxy-hosts", "").await;
    assert_eq!(list[0]["forward_port"], 9090);

    assert_eq!(send(&app, Method::DELETE, "/api/proxy-hosts/1", "").await.0, StatusCode::NO_CONTENT);
    assert!(router(&app, "ph-1").is_none());
    let (code, body) = send(&app, Method::DELETE, "/api/proxy-hosts/1", "").await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::NOT_FOUND, Some("proxy_host_not_found")));
}

#[tokio::test]
async fn proxy_host_locations() {
    let app = started().await;
    send(&app, Method::POST, "/api/access-lists", r#"{"name":"team","users":[{"username":"ana","password":"secret1"}]}"#).await;
    let host = |locations: &str| {
        format!(
            r#"{{"domains":["app.test"],"target_type":"external","forward_scheme":"http","forward_host":"10.0.0.1","forward_port":3000,"access_list_id":1,"locations":{locations}}}"#
        )
    };
    for (name, locations, want) in [
        ("root", r#"[{"path":"/","target_type":"external","forward_host":"api","forward_port":3001}]"#, "location_path_root"),
        ("no slash", r#"[{"path":"api","target_type":"external","forward_host":"api","forward_port":3001}]"#, "location_path_invalid"),
        (
            "duplicate",
            r#"[{"path":"/api","target_type":"external","forward_host":"a","forward_port":1},{"path":"/api/","target_type":"external","forward_host":"b","forward_port":2}]"#,
            "location_path_duplicate",
        ),
        ("no port", r#"[{"path":"/api","target_type":"external","forward_host":"api"}]"#, "location_invalid"),
        (
            "no such list",
            r#"[{"path":"/api","target_type":"external","forward_host":"api","forward_port":1,"access":"list"}]"#,
            "location_access_invalid",
        ),
    ] {
        let (code, body) = send(&app, Method::POST, "/api/proxy-hosts", &host(locations)).await;
        assert_eq!((code, body["code"].as_str()), (StatusCode::BAD_REQUEST, Some(want)), "{name}: {body}");
    }
    for path in ["/a b", "/a?b", "/a#b", "/a`b"] {
        let loc = json!([{"path": path, "target_type": "external", "forward_host": "api", "forward_port": 1}]);
        let (code, body) = send(&app, Method::POST, "/api/proxy-hosts", &host(&loc.to_string())).await;
        assert_eq!((code, body["code"].as_str()), (StatusCode::BAD_REQUEST, Some("location_path_invalid")), "{path}");
    }
    let missing = r#"[{"path":"/api","target_type":"external","forward_host":"api","forward_port":1,"access":"list","access_list_id":99}]"#;
    let (code, body) = send(&app, Method::POST, "/api/proxy-hosts", &host(missing)).await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::BAD_REQUEST, Some("access_list_missing")));
    let (_, body) = send(&app, Method::POST, "/api/proxy-hosts", &host(r#"[{"path":"/api","target_type":"external","forward_host":"api"}]"#)).await;
    assert_eq!(body["error"], "Location /api: The port must be between 1 and 65535");
    assert_eq!(body["params"], json!({"path": "/api", "detail": "The port must be between 1 and 65535"}));

    let (code, body) = send(
        &app,
        Method::POST,
        "/api/proxy-hosts",
        &host(
            r#"[
        {"path":"/api/","target_type":"docker","forward_scheme":"http","forward_host":"api","forward_port":3001},
        {"path":"/api/v2","target_type":"external","forward_scheme":"https","forward_host":"v2.internal","forward_port":443,"strip_prefix":true,"access":"public"},
        {"path":"/admin","target_type":"host","forward_host":"host.docker.internal","forward_port":9000,"access":"list","access_list_id":1}]"#,
        ),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    let locs = body["proxy_host"]["locations"].as_array().unwrap();
    let paths: Vec<&str> = locs.iter().map(|l| l["path"].as_str().unwrap()).collect();
    assert_eq!(paths, ["/api/v2", "/admin", "/api"], "longest to shortest, no trailing /");
    assert_eq!(locs[2]["access"], "inherit");

    assert_eq!(router(&app, "ph-1-loc0").unwrap().rule, "(Host(`app.test`)) && PathPrefix(`/api/v2`)");
    assert_eq!(router(&app, "ph-1-loc2").unwrap().rule, "(Host(`app.test`)) && PathPrefix(`/api`)");
    // /api/v2 is public and strips the prefix.
    assert_eq!(router(&app, "ph-1-loc0").unwrap().steps, [Step::StripPrefix("/api/v2".into())]);
    // /api inherits the host's list and /admin uses its own.
    for name in ["ph-1", "ph-1-loc1", "ph-1-loc2"] {
        let steps = &router(&app, name).unwrap().steps;
        assert!(matches!(&steps[0], Step::BasicAuth(u) if u[0].0 == "ana"), "{name}: {steps:?}");
    }
    assert_eq!(url(&app, "ph-1"), "http://10.0.0.1:3000");
    assert_eq!(url(&app, "ph-1-loc2"), "http://api:3001");
    assert_eq!(url(&app, "ph-1-loc0"), "https://v2.internal:443");
}

#[tokio::test]
async fn create_response_shape() {
    let app = started().await;
    let (code, body) = send(
        &app,
        Method::POST,
        "/api/proxy-hosts",
        r#"{"domains":["a.test"],"target_type":"external","forward_host":"10.0.0.1","forward_port":80}"#,
    )
    .await;
    assert_eq!(code, StatusCode::CREATED);
    assert_eq!(body["warnings"], Value::Null);
    let h = &body["proxy_host"];
    assert_eq!((h["id"].as_i64(), h["forward_scheme"].as_str()), (Some(1), Some("http")));
    assert_eq!((h["enabled"].as_bool(), h["preserve_host"].as_bool()), (Some(true), Some(true)));
    assert_eq!(h["locations"], json!([]));
    assert!(h["created_at"].is_string());

    let (code, body) = send(
        &app,
        Method::POST,
        "/api/proxy-hosts",
        r#"{"domains":["b.test"],"target_type":"docker","forward_host":"web","forward_port":80}"#,
    )
    .await;
    assert_eq!(code, StatusCode::CREATED);
    assert_eq!(body["warnings"], json!(["Docker isn't available: couldn't check the container's network"]));

    let (code, body) = send(
        &app,
        Method::POST,
        "/api/proxy-hosts",
        r#"{"domains":["c.test"],"target_type":"docker","forward_host":"web","forward_port":80,
            "locations":[{"path":"/api","target_type":"docker","forward_host":"api","forward_port":3000},
                         {"path":"/same","target_type":"docker","forward_host":"web","forward_port":3000}]}"#,
    )
    .await;
    assert_eq!(code, StatusCode::CREATED);
    assert_eq!(
        body["warnings"],
        json!([
            "Docker isn't available: couldn't check the container's network",
            "/api: Docker isn't available: couldn't check the container's network"
        ])
    );

    // Unknown fields are rejected, inside locations too.
    for bad in [
        r#"{"domains":["d.test"],"target_type":"external","forward_host":"x","forward_port":80,"nope":1}"#,
        r#"{"domains":["d.test"],"target_type":"external","forward_host":"x","forward_port":80,"locations":[{"nope":1}]}"#,
    ] {
        let (code, body) = send(&app, Method::POST, "/api/proxy-hosts", bad).await;
        assert_eq!((code, body["code"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_json")), "{bad}");
    }

    // A wildcard with SSL needs a DNS zone or a certificate of ours.
    let (code, body) = send(
        &app,
        Method::POST,
        "/api/proxy-hosts",
        r#"{"domains":["*.w.test"],"target_type":"external","forward_host":"x","forward_port":80,"ssl":true}"#,
    )
    .await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::BAD_REQUEST, Some("wildcard_ssl_needs_dns")));

    let (code, body) = send(&app, Method::GET, "/api/docker/containers", "").await;
    assert_eq!((code, body), (StatusCode::OK, json!({"available": false, "containers": []})));
}

#[tokio::test]
async fn collections_accept_trailing_slash() {
    let app = started().await;
    for p in ["/api/proxy-hosts/", "/api/redirects/", "/api/access-lists/"] {
        let (code, body) = send(&app, Method::GET, p, "").await;
        assert_eq!((code, body), (StatusCode::OK, json!([])), "{p}");
    }
    let host = r#"{"domains":["a.test"],"target_type":"external","forward_host":"10.0.0.1","forward_port":80}"#;
    assert_eq!(send(&app, Method::POST, "/api/proxy-hosts", host).await.0, StatusCode::CREATED);
    let (code, body) = send(&app, Method::PUT, "/api/proxy-hosts/1/", host).await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::NOT_FOUND, Some("route_not_found")));
}

#[tokio::test]
async fn locations_are_capped_and_null_means_default() {
    let app = started().await;
    // Like Go, locations past the 50th are dropped without an error.
    let locations: Vec<Value> = (0..51)
        .map(|i| json!({"path": format!("/p{i}"), "target_type": "external", "forward_host": "api", "forward_port": 1}))
        .collect();
    let body = json!({"domains": ["a.test"], "target_type": "external", "forward_host": "x", "forward_port": 80, "locations": locations});
    let (code, body) = send(&app, Method::POST, "/api/proxy-hosts", &body.to_string()).await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    assert_eq!(body["proxy_host"]["locations"].as_array().unwrap().len(), 50);

    // An explicit null is the zero value, as in Go's decoder.
    let host = r#"{"domains":["b.test"],"target_type":"external","forward_scheme":null,"forward_host":"x","forward_port":80,"ssl":null,"locations":null}"#;
    let (code, body) = send(&app, Method::POST, "/api/proxy-hosts", host).await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    assert_eq!((&body["proxy_host"]["locations"], &body["proxy_host"]["forward_scheme"]), (&json!([]), &json!("http")));
    let (code, body) = send(&app, Method::POST, "/api/proxy-hosts", r#"{"domains":null}"#).await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::BAD_REQUEST, Some("no_domains")));
    let (code, body) = send(&app, Method::POST, "/api/access-lists", r#"{"name":"x","users":null,"allow_ips":["10.0.0.1"]}"#).await;
    assert_eq!((code, body), (StatusCode::CREATED, json!({"id": 1})));
    let (code, body) = send(&app, Method::POST, "/api/redirects", r#"{"domains":["c.test"],"target":null}"#).await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::BAD_REQUEST, Some("redirect_target_invalid")));
}
