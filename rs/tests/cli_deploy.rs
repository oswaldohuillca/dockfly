//! `dockfly deploy` against a stand-in for the panel and against the real one.

mod common;

use std::collections::HashMap;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{FromRequest, Multipart, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use dockfly::cli::deploy_with;
use serde_json::{Value, json};

/// What the stand-in received: (field name, file name, content) of each part, in order.
type Parts = Arc<Mutex<Vec<(String, String, Vec<u8>)>>>;

async fn panel(State(got): State<Parts>, req: Request) -> Response {
    // Read the headers up front: a borrow of `req` held across an await would make the future !Send.
    let (auth, agent, upload) = {
        let header = |n: &str| req.headers().get(n).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        (header("authorization"), header("user-agent"), header("x-dockfly-upload"))
    };
    if auth != "Bearer dfy_ok" {
        return (StatusCode::UNAUTHORIZED, r#"{"error":"Invalid, expired or revoked API token"}"#).into_response();
    }
    assert_eq!(agent, "dockfly-cli");
    match (req.method().as_str(), req.uri().path()) {
        ("GET", "/api/sites") => {
            axum::Json(json!([{"id": 7, "name": "web", "domains": ["web.test"], "ssl": true}])).into_response()
        }
        ("POST", "/api/sites/7/deployments") if upload == "1" => {
            let mut form = Multipart::from_request(req, &()).await.expect("a multipart body");
            while let Some(field) = form.next_field().await.expect("a well-formed part") {
                let (name, file) = (field.name().unwrap_or("").to_string(), field.file_name().unwrap_or("").to_string());
                let content = field.bytes().await.expect("content").to_vec();
                got.lock().unwrap().push((name, file, content));
            }
            (StatusCode::CREATED, axum::Json(json!({"id": 3, "file_count": 2, "total_bytes": 27}))).into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn start_panel() -> (String, Parts) {
    let got = Parts::default();
    let app = Router::new().fallback(panel).with_state(got.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, got)
}

fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + Send + use<> {
    let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |k| map.get(k).cloned()
}

/// Runs the command; returns (exit code, standard output, standard error).
async fn run(args: &[&str], vars: &[(&str, &str)]) -> (i32, String, String) {
    let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
    let code = deploy_with(args.iter().map(|s| s.to_string()).collect(), env(vars), &mut out, &mut err).await;
    (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
}

fn write(path: impl AsRef<Path>, content: &[u8]) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn names(got: &Parts) -> Vec<(String, String)> {
    let mut v: Vec<_> = got.lock().unwrap().iter().map(|(n, f, _)| (n.clone(), f.clone())).collect();
    v.sort();
    v
}

#[tokio::test]
async fn deploy_uploads_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path().join("index.html"), b"<h1>hi</h1>");
    write(dir.path().join("assets/app.js"), b"console.log(1)");
    write(dir.path().join(".git/HEAD"), b"ref");
    let d = dir.path().to_str().unwrap();
    let (url, got) = start_panel().await;

    // The trailing slash of the address goes.
    let (code, out, err) = run(&[d, "--site", "web", "--url", &format!("{url}/"), "--token", "dfy_ok"], &[]).await;
    assert_eq!(code, 0, "{err}");
    let files: HashMap<_, _> = got.lock().unwrap().iter().map(|(n, _, c)| (n.clone(), String::from_utf8(c.clone()).unwrap())).collect();
    assert_eq!(files.len(), 2, "{files:?}");
    assert_eq!(files["file:index.html"], "<h1>hi</h1>");
    assert_eq!(files["file:assets/app.js"], "console.log(1)");
    assert!(names(&got).contains(&("file:assets/app.js".into(), "app.js".into())));
    assert!(out.contains("Deployment #3 published: 2 files (27 B)"), "{out}");
    assert!(out.contains("https://web.test"), "{out}");
    assert!(out.starts_with(&format!("▶ Uploading {d} to web…\n")), "{out}");

    // Through environment variables, with the directory after the options.
    let vars = [("DOCKFLY_URL", url.as_str()), ("DOCKFLY_TOKEN", "dfy_bad")];
    let (code, _, err) = run(&["--site", "web", d], &vars).await;
    assert_eq!(code, 1);
    assert!(err.contains("Invalid, expired or revoked API token"), "{err}");
    assert!(err.starts_with("✘ "), "{err}");

    let (code, _, err) = run(&[d], &vars).await;
    assert_eq!(code, 2);
    assert!(err.starts_with("usage: dockfly deploy <directory> --site <name>"), "{err}");

    let vars = [("DOCKFLY_URL", url.as_str()), ("DOCKFLY_TOKEN", "dfy_ok")];
    let (code, _, err) = run(&[d, "--site", "other"], &vars).await;
    assert_eq!(code, 1);
    assert!(err.contains("\"other\""), "{err}");
    // A site by its id.
    assert_eq!(run(&[d, "--site", "7"], &vars).await.0, 0);
    // Not a directory, and an unknown option.
    assert_eq!(run(&[&format!("{d}/index.html"), "--site", "web"], &vars).await.0, 1);
    assert_eq!(run(&[d, "--site", "web", "--nope"], &vars).await.0, 2);
}

#[tokio::test]
async fn names_cannot_break_the_framing() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path().join("a\"b.txt"), b"quote");
    write(dir.path().join("x\r\ny.txt"), b"newline");
    write(dir.path().join("sub\"dir/z.txt"), b"nested");
    let (url, got) = start_panel().await;
    let (code, _, err) = run(&[dir.path().to_str().unwrap(), "--site", "web", "--url", &url, "--token", "dfy_ok"], &[]).await;
    assert_eq!(code, 0, "{err}");
    // Each file is one part with its own name: nothing was injected as an extra header or part.
    assert_eq!(
        names(&got),
        [
            ("file:a\"b.txt".to_string(), "a\"b.txt".to_string()),
            ("file:sub\"dir/z.txt".to_string(), "z.txt".to_string()),
            // CR and LF would end the header: they become `_`.
            ("file:x__y.txt".to_string(), "x__y.txt".to_string()),
        ]
    );
    let content: Vec<_> = got.lock().unwrap().iter().map(|(_, _, c)| c.clone()).collect();
    assert!(content.contains(&b"quote".to_vec()) && content.contains(&b"newline".to_vec()) && content.contains(&b"nested".to_vec()));
}

#[tokio::test]
async fn symlinks_and_git_are_skipped() {
    let outside = tempfile::tempdir().unwrap();
    write(outside.path().join("secret.txt"), b"secret");
    let dir = tempfile::tempdir().unwrap();
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    write(dir.path().join("real.txt"), b"real");
    write(dir.path().join("big.bin"), &big);
    write(dir.path().join("sub/ok.txt"), b"ok");
    write(dir.path().join("sub/.git/config"), b"x");
    write(dir.path().join(".DS_Store"), b"x");
    write(dir.path().join("sub/Thumbs.db"), b"x");
    symlink(dir.path().join("real.txt"), dir.path().join("link.txt")).unwrap();
    symlink(outside.path(), dir.path().join("escape")).unwrap();
    symlink(outside.path().join("secret.txt"), dir.path().join("sub/secret-link.txt")).unwrap();

    let (url, got) = start_panel().await;
    let (code, _, err) = run(&[dir.path().to_str().unwrap(), "--site", "web", "--url", &url, "--token", "dfy_ok"], &[]).await;
    assert_eq!(code, 0, "{err}");
    let field: Vec<_> = names(&got).into_iter().map(|(n, _)| n).collect();
    assert_eq!(field, ["file:big.bin", "file:real.txt", "file:sub/ok.txt"]);
    // A file bigger than the chunks it travels in arrives whole.
    let parts = got.lock().unwrap();
    assert_eq!(parts.iter().find(|p| p.0 == "file:big.bin").unwrap().2, big);
}

async fn json_call(app: &common::TestApp, method: reqwest::Method, path: &str, body: Value) -> (u16, Value) {
    let mut r = app.client.request(method, format!("{}{path}", app.base));
    if !body.is_null() {
        r = r.json(&body);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn deploy_against_the_panel() {
    let app = common::start().await;
    let admin = json!({"name": "Admin", "email": "admin@test.com", "password": "secret123"});
    assert_eq!(json_call(&app, reqwest::Method::POST, "/api/setup", admin).await.0, 201);
    let (code, token) = json_call(&app, reqwest::Method::POST, "/api/tokens", json!({"name": "ci", "role": "deployer"})).await;
    assert_eq!(code, 201, "{token}");
    let token = token["token"].as_str().unwrap().to_string();
    let site = json!({"name": "web", "domains": ["web.test"]});
    assert_eq!(json_call(&app, reqwest::Method::POST, "/api/sites", site).await.0, 201);

    let dir = tempfile::tempdir().unwrap();
    write(dir.path().join("index.html"), b"<h1>hi</h1>");
    write(dir.path().join("assets/app.js"), b"console.log(1)");
    write(dir.path().join(".git/HEAD"), b"ref");
    let (code, out, err) = run(&[dir.path().to_str().unwrap(), "--site", "web"], &[("DOCKFLY_URL", &app.base), ("DOCKFLY_TOKEN", &token)]).await;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Deployment #1 published: 2 files"), "{out}");
    assert!(out.contains("://web.test"), "{out}");

    let (code, site) = json_call(&app, reqwest::Method::GET, "/api/sites/1", Value::Null).await;
    assert_eq!((code, site["deployments"][0]["file_count"].clone()), (200, json!(2)), "{site}");
}
