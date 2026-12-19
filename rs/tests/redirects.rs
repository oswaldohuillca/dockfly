//! Redirect hosts through the API.

mod common;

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

fn redirect(domain: &str, target: &str) -> String {
    json!({"domains": [domain], "target": target}).to_string()
}

#[tokio::test]
async fn redirect_rules() {
    let app = common::start().await;
    assert_eq!(send(&app, Method::POST, "/api/setup", ADMIN).await.0, StatusCode::CREATED);

    for (target, want) in [
        ("ftp://x", "redirect_target_invalid"),
        ("new.com", "redirect_target_invalid"),
        ("https:new.com", "redirect_target_invalid"),
        ("https://new.com/$1", "redirect_target_dollar"),
        ("https://old.com/", "redirect_loop"),
        // The WHATWG parser would strip these; Go rejects them.
        ("https://new.com/a\nb", "redirect_target_invalid"),
        ("https://new\r\n.com", "redirect_target_invalid"),
        ("https://new.com/\tx", "redirect_target_invalid"),
        ("https://new.com/%zz", "redirect_target_invalid"),
    ] {
        let (code, body) = send(&app, Method::POST, "/api/redirects", &redirect("old.com", target)).await;
        assert_eq!((code, body["code"].as_str()), (StatusCode::BAD_REQUEST, Some(want)), "{target}");
    }

    let (code, body) = send(&app, Method::POST, "/api/redirects", &redirect("Old.com", " https://new.com/ ")).await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    assert_eq!(body["target"], "https://new.com");
    assert_eq!(body["domains"], json!(["old.com"]));
    for k in ["permanent", "preserve_path", "enabled"] {
        assert_eq!(body[k], true, "{k}");
    }
    assert_eq!(body["ssl"], false);
    let table = app.state.shared.table.load();
    assert!(table.web.iter().any(|r| r.name == "rd-1"), "{table:?}");

    // A domain of a proxy host can't be redirected.
    let host = r#"{"domains":["a.test"],"target_type":"external","forward_host":"10.0.0.1","forward_port":80}"#;
    assert_eq!(send(&app, Method::POST, "/api/proxy-hosts", host).await.0, StatusCode::CREATED);
    let (code, body) = send(&app, Method::POST, "/api/redirects", &redirect("a.test", "https://new.com")).await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert_eq!(body["code"], "domain_in_use");
    assert_eq!(body["params"], json!({"domain": "a.test", "kind": "proxy_host"}));
    // ...and a redirect's domain can't become a proxy host.
    let (code, body) = send(&app, Method::POST, "/api/proxy-hosts", &host.replace("a.test", "old.com")).await;
    assert_eq!((code, &body["params"]), (StatusCode::CONFLICT, &json!({"domain": "old.com", "kind": "redirect"})));

    // Editing it with its own domain isn't a conflict.
    let (code, body) = send(&app, Method::PUT, "/api/redirects/1", &redirect("old.com", "https://other.com")).await;
    assert_eq!((code, body["target"].as_str()), (StatusCode::OK, Some("https://other.com")));
    let (code, body) = send(&app, Method::PUT, "/api/redirects/999", &redirect("x.com", "https://new.com")).await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::NOT_FOUND, Some("redirect_not_found")));
    let (_, list) = send(&app, Method::GET, "/api/redirects", "").await;
    assert_eq!(list.as_array().unwrap().len(), 1);

    assert_eq!(send(&app, Method::DELETE, "/api/redirects/1", "").await.0, StatusCode::NO_CONTENT);
    let table = app.state.shared.table.load();
    assert!(!table.web.iter().chain(&table.secure).any(|r| r.name.starts_with("rd-1")), "{table:?}");
    let (code, body) = send(&app, Method::DELETE, "/api/redirects/1", "").await;
    assert_eq!((code, body["code"].as_str()), (StatusCode::NOT_FOUND, Some("redirect_not_found")));
}
