//! Sites through the API: CRUD, uploads, publishing and what visitors get.

mod common;

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::{TestApp, fake_git};
use dockfly::api::sites::activate;
use dockfly::builder::Hooks;
use dockfly::proxy::table::Step;
use dockfly::store::{Deployment, GitConnection, SiteGit};
use futures_util::stream;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, HOST, SET_COOKIE};
use reqwest::{Body, Client, Method};
use sea_orm::{ConnectionTrait, Database, TransactionTrait};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const FORM: &str = "multipart/form-data; boundary=XX";

async fn send_as(c: &Client, app: &TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    let mut r = c.request(m, format!("{}{path}", app.base));
    if !body.is_null() {
        r = r.json(&body);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn send(app: &TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    send_as(&app.client, app, m, path, body).await
}

async fn started(f: impl FnOnce(&mut dockfly::config::Config)) -> TestApp {
    let app = common::start_configured(f).await;
    let admin = json!({"name": "Admin", "email": "admin@test.com", "password": "secret123"});
    assert_eq!(send(&app, Method::POST, "/api/setup", admin).await.0, 201);
    app
}

async fn create(app: &TestApp, name: &str) {
    let (code, body) = send(app, Method::POST, "/api/sites", json!({"name": name, "domains": [format!("{name}.test")]})).await;
    assert_eq!(code, 201, "{body}");
}

/// One multipart part, up to its content.
fn part(name: &str) -> String {
    format!("--XX\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"f\"\r\nContent-Type: application/octet-stream\r\n\r\n")
}

fn form(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, content) in parts {
        body.extend([part(name).as_bytes(), content, b"\r\n"].concat());
    }
    body.extend(b"--XX--\r\n");
    body
}

fn zip(files: &[(&str, &str)]) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, content) in files {
        z.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
        z.write_all(content.as_bytes()).unwrap();
    }
    z.finish().unwrap().into_inner()
}

async fn upload(app: &TestApp, site: i64, parts: &[(&str, &[u8])]) -> (u16, Value) {
    let r = app.client.post(format!("{}/api/sites/{site}/deployments", app.base));
    let r = r.header(CONTENT_TYPE, FORM).header("X-Dockfly-Upload", "1").body(form(parts)).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap())
}

async fn upload_index(app: &TestApp, site: i64, text: &str) -> i64 {
    let (code, body) = upload(app, site, &[("file:index.html", text.as_bytes())]).await;
    assert_eq!(code, 201, "{body}");
    body["id"].as_i64().unwrap()
}

/// The connection of an upload to site 1 whose body, of `len` bytes, is still to be written.
async fn raw_upload(app: &TestApp, len: usize) -> TcpStream {
    let login = json!({"email": "admin@test.com", "password": "secret123"});
    let r = app.client.post(format!("{}/api/auth/login", app.base)).json(&login).send().await.unwrap();
    let cookie = r.headers()[SET_COOKIE].to_str().unwrap().split(';').next().unwrap();
    let head = format!(
        "POST /api/sites/1/deployments HTTP/1.1\r\nHost: x\r\nConnection: close\r\nCookie: {cookie}\r\n\
         X-Dockfly-Upload: 1\r\nContent-Type: {FORM}\r\nContent-Length: {len}\r\n\r\n"
    );
    let mut s = TcpStream::connect(app.base.strip_prefix("http://").unwrap()).await.unwrap();
    s.write_all(head.as_bytes()).await.unwrap();
    s
}

/// GET `path` of `host` at a local address, without following redirects.
async fn get(addr: &str, host: &str, path: &str) -> (u16, String) {
    let c = Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().build().unwrap();
    let r = c.get(format!("http://{addr}{path}")).header(HOST, host).send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

fn proxy_addr(app: &TestApp) -> String {
    format!("127.0.0.1:{}", app.http_port)
}

/// What the site's folder holds, sorted.
fn stored(app: &TestApp, site: i64) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(site_dir(app, site)) else { return Vec::new() };
    let mut names: Vec<_> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

fn site_dir(app: &TestApp, site: i64) -> PathBuf {
    app.dir.path().join(format!("sites/{site}"))
}

/// Waits (generously, for a loaded machine) until `done`.
async fn eventually(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn site_deploy_flow() {
    let app = started(|_| {}).await;
    let sites = app.state.config.static_addr.clone();
    let web = json!({"name": "Mi-Web", "domains": ["web.test"], "ssl": true, "force_https": true});
    let (code, body) = send(&app, Method::POST, "/api/sites", web).await;
    assert_eq!((code, &body["name"]), (201, &json!("mi-web")), "{body}");
    // Go's keys; the lists are never null and there is no deployment yet.
    assert_eq!((&body["locations"], &body["active_deployment_id"], &body["repo"]), (&json!([]), &Value::Null, &json!("")));
    assert!(body.get("active_deployment").is_none() && body.get("webhook_secret").is_none());
    let (code, body) = send(&app, Method::POST, "/api/sites", json!({"name": "mi web", "domains": ["x.test"]})).await;
    assert_eq!((code, &body["code"]), (400, &json!("site_name_invalid")));
    let (code, body) = send(&app, Method::POST, "/api/sites/", json!({"name": "mi-web", "domains": ["other.test"]})).await;
    assert_eq!((code, &body["code"]), (409, &json!("site_name_taken")));
    let (code, body) = send(&app, Method::POST, "/api/sites", json!({"name": "x", "domains": ["web.test"]})).await;
    assert_eq!((code, &body["code"], &body["params"]["kind"]), (409, &json!("domain_in_use"), &json!("site")));
    let host = json!({"domains": ["web.test"], "target_type": "external", "forward_host": "1.1.1.1", "forward_port": 80});
    let (code, body) = send(&app, Method::POST, "/api/proxy-hosts", host).await;
    assert_eq!((code, &body["code"]), (409, &json!("domain_in_use")));

    // Routed with no deployments: the notice shows.
    assert!(app.state.shared.table.load().secure.iter().any(|r| r.name == "site-1-secure"));
    assert!(get(&sites, "web.test", "/").await.1.contains("has no deployments yet"));

    // Deployment 1: a folder.
    let (code, body) = upload(&app, 1, &[("file:index.html", b"v1"), ("ignored", b"x"), ("file:css/app.css", b"body{}")]).await;
    assert_eq!((code, &body["file_count"], &body["total_bytes"], &body["source"]), (201, &json!(2), &json!(8), &json!("upload")), "{body}");
    assert_eq!(get(&sites, "web.test", "/").await.1, "v1");
    assert_eq!(get(&sites, "web.test", "/css/app.css").await.1, "body{}");

    // Deployment 2: a zip with everything inside dist/ (one level is stripped).
    let (code, body) = upload(&app, 1, &[("archive", &zip(&[("dist/index.html", "v2"), ("dist/about.html", "about")]))]).await;
    assert_eq!(code, 201, "{body}");
    assert_eq!(get(&sites, "web.test", "/").await.1, "v2");
    assert_eq!(get(&sites, "web.test", "/about").await.1, "about");
    assert_eq!(stored(&app, 1), ["1", "2"], "no staging folder or spooled zip is left");

    // Rollback to deployment 1; the published one can't be deleted, the other one can.
    assert_eq!(send(&app, Method::POST, "/api/sites/1/deployments/1/activate", Value::Null).await.0, 204);
    assert_eq!(get(&sites, "web.test", "/").await.1, "v1");
    assert_eq!(send(&app, Method::DELETE, "/api/sites/1/deployments/1", Value::Null).await.0, 409);
    assert_eq!(send(&app, Method::DELETE, "/api/sites/1/deployments/2", Value::Null).await.0, 204);
    assert_eq!(stored(&app, 1), ["1"]);
    let (code, body) = send(&app, Method::GET, "/api/sites/1/", Value::Null).await;
    assert_eq!((code, body["deployments"].as_array().unwrap().len()), (200, 1), "{body}");
    assert_eq!(body["site"]["active_deployment"]["id"], 1);

    // Turn on SPA mode while editing. The answer carries the new date.
    let created = body["site"]["created_at"].clone();
    let before = body["site"]["updated_at"].clone();
    let (code, body) = send(&app, Method::PUT, "/api/sites/1", json!({"name": "mi-web", "domains": ["web.test"], "spa": true, "hsts": true})).await;
    assert_eq!((code, &body["spa"], &body["hsts"], &body["created_at"]), (200, &json!(true), &json!(false), &created), "{body}");
    assert_eq!(body["active_deployment_id"], 1);
    let (_, list) = send(&app, Method::GET, "/api/sites", Value::Null).await;
    assert_eq!(list[0]["updated_at"], body["updated_at"]);
    assert_ne!(body["updated_at"], before);
    assert_eq!(get(&sites, "web.test", "/users/42").await.1, "v1");

    assert_eq!(send(&app, Method::DELETE, "/api/sites/1", Value::Null).await.0, 204);
    assert_eq!(get(&sites, "web.test", "/").await.0, 404);
    let (code, body) = send(&app, Method::GET, "/api/sites/1", Value::Null).await;
    assert_eq!((code, &body["code"]), (404, &json!("site_not_found")));
    assert_eq!(send(&app, Method::GET, "/api/sites/0", Value::Null).await.1["code"], "invalid_id");
}

#[tokio::test]
async fn site_input_is_checked_in_go_order() {
    let app = started(|_| {}).await;
    create(&app, "web").await;
    // Every request breaks its own rule and all the later ones.
    let loc = |l: Value| json!({"name": "a", "domains": ["a.test"], "locations": [l]});
    let target = json!({"path": "/x", "target_type": "external", "forward_host": "h", "forward_port": 1, "access": "list", "access_list_id": 9});
    for (body, want) in [
        (json!({"name": "a", "nope": 1}), (400, "invalid_json")),
        (json!({"name": "-", "domains": ["no good"]}), (400, "site_name_invalid")),
        (json!({"name": "a", "domains": ["no good"], "locations": [{}]}), (400, "invalid_domain")),
        (json!({"name": "a", "domains": ["web.test"], "locations": [{}]}), (400, "location_path_root")),
        (json!({"name": "a", "domains": ["web.test", "*.a.test"], "access_list_id": 9, "ssl": true}), (409, "domain_in_use")),
        (json!({"name": "a", "domains": ["*.a.test"], "access_list_id": 9, "ssl": true}), (400, "access_list_missing")),
        (json!({"name": "a", "domains": ["*.a.test"], "ssl": true, "locations": [target]}), (400, "wildcard_ssl_needs_dns")),
        (loc(target.clone()), (400, "access_list_missing")),
        (json!({"name": null, "domains": null}), (400, "site_name_invalid")),
    ] {
        let (code, res) = send(&app, Method::POST, "/api/sites", body.clone()).await;
        assert_eq!((code, res["code"].as_str().unwrap()), want, "{body}");
    }
    // The site is looked up before its new configuration is read.
    assert_eq!(send(&app, Method::PUT, "/api/sites/99", json!({"nope": 1})).await.1["code"], "site_not_found");
    create(&app, "other").await;
    let (code, res) = send(&app, Method::PUT, "/api/sites/2", json!({"name": "web", "domains": ["other.test"]})).await;
    assert_eq!((code, &res["code"]), (409, &json!("site_name_taken")));
}

#[tokio::test]
async fn upload_errors_come_in_go_order() {
    let app = started(|_| {}).await;
    create(&app, "s").await;
    let post = |site: i64, kind: &'static str, header: bool, body: Vec<u8>| {
        let mut r = app.client.post(format!("{}/api/sites/{site}/deployments", app.base)).header(CONTENT_TYPE, kind).body(body);
        if header {
            r = r.header("X-Dockfly-Upload", "1");
        }
        async move {
            let r = r.send().await.unwrap();
            (r.status().as_u16(), r.json::<Value>().await.unwrap())
        }
    };
    let good = form(&[("file:index.html", b"x")]);
    let check = |(code, body): (u16, Value), want: (u16, &str)| assert_eq!((code, body["code"].as_str().unwrap()), want, "{body}");

    // The anti-CSRF check of every route comes first.
    check(post(1, FORM, false, good.clone()).await, (415, "json_required"));
    // Everything wrong: the unknown site wins, then the header, then the type.
    check(post(99, "application/json", false, b"{}".to_vec()).await, (404, "site_not_found"));
    check(post(99, FORM, true, good.clone()).await, (404, "site_not_found"));
    let res = post(1, "application/json", false, b"{}".to_vec()).await;
    assert_eq!(res.1["error"], "The X-Dockfly-Upload header is missing");
    check(res, (400, "upload_header_missing"));
    check(post(1, "application/json", true, b"{}".to_vec()).await, (400, "multipart_expected"));
    check(post(1, "multipart/form-data", true, good.clone()).await, (400, "multipart_expected"));

    let res = post(1, FORM, true, form(&[])).await;
    assert_eq!((&res.1["params"], &res.1["error"]), (&json!({"detail": "no file was received"}), &json!("Invalid deployment: no file was received")));
    check(res, (400, "deployment_invalid"));
    check(post(1, FORM, true, form(&[("file:.DS_Store", b"x")])).await, (400, "deployment_invalid"));
    for (parts, detail) in [
        (form(&[("archive", b"not a zip")]), "not a valid .zip file"),
        (form(&[("file:a", b"x"), ("file:a", b"y")]), "duplicate file: a"),
    ] {
        let res = post(1, FORM, true, parts).await;
        assert_eq!(res.1["params"]["detail"], detail);
        check(res, (400, "deployment_invalid"));
    }
    // A body cut before its last boundary isn't an empty or a complete upload.
    let cut = good[..good.len() - 8].to_vec();
    check(post(1, FORM, true, cut).await, (500, "internal_error"));

    eventually("nothing is left behind", || stored(&app, 1).is_empty()).await;
    assert_eq!(send(&app, Method::GET, "/api/sites/1", Value::Null).await.1["deployments"], json!([]));
}

#[tokio::test]
async fn upload_too_large() {
    let app = started(|c| c.max_upload_mb = 1).await;
    create(&app, "s").await;
    const CHUNK: usize = 64 << 10;
    let end = "\r\n--XX--\r\n";
    // `None`: a chunked body. The same content just under the limit is accepted.
    for (name, chunks, declared, want) in [
        ("file:big.bin", 32, true, 413),
        ("file:big.bin", 32, false, 413),
        ("archive", 32, true, 413),
        ("archive", 32, false, 413),
        ("other", 32, false, 413),
        ("file:big.bin", 15, false, 201),
    ] {
        let head = part(name);
        let len = head.len() + chunks * CHUNK + end.len();
        let mut body = vec![Ok::<_, std::io::Error>(head.into_bytes())];
        body.extend((0..chunks).map(|_| Ok(vec![b'x'; CHUNK])));
        body.push(Ok(end.into()));
        let mut r = app.client.post(format!("{}/api/sites/1/deployments", app.base));
        r = r.header(CONTENT_TYPE, FORM).header("X-Dockfly-Upload", "1").body(Body::wrap_stream(stream::iter(body)));
        if declared {
            r = r.header(CONTENT_LENGTH, len);
        }
        let r = r.send().await.unwrap_or_else(|e| panic!("{name}, declared {declared}: {e:?}"));
        let code = r.status().as_u16();
        let body: Value = r.json().await.unwrap();
        assert_eq!(code, want, "{name}, declared {declared}: {body}");
        if want == 413 {
            assert_eq!((&body["code"], &body["params"]), (&json!("upload_too_large"), &json!({"max_mb": 1})));
            assert_eq!(body["error"], "The upload exceeds 1 MiB");
            eventually("nothing is left behind", || stored(&app, 1).is_empty()).await;
        }
    }
    assert_eq!(stored(&app, 1), ["1"], "failed uploads take no row");
}

/// This client looks at the answer only once it has sent everything, more than the sockets buffer.
#[tokio::test]
async fn a_refused_upload_gets_its_answer() {
    let app = started(|c| c.max_upload_mb = 1).await;
    create(&app, "s").await;
    let head = part("file:big.bin");
    let mut s = raw_upload(&app, head.len() + (12 << 20)).await;
    s.write_all(head.as_bytes()).await.unwrap();
    for _ in 0..192 {
        s.write_all(&[b'x'; 64 << 10]).await.unwrap();
    }
    let mut answer = String::new();
    s.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 413 ") && answer.contains("upload_too_large"), "{answer}");
}

/// Uploads `start` and 4 MiB more of a body that never ends: only a limit can refuse it.
async fn refused_before_its_end(start: &str) {
    let app = started(|_| {}).await;
    create(&app, "s").await;
    let mut s = raw_upload(&app, 100 << 20).await;
    s.write_all(start.as_bytes()).await.unwrap();
    for _ in 0..64 {
        s.write_all(&[b'x'; 64 << 10]).await.unwrap();
    }
    let mut answer = String::new();
    let read = tokio::time::timeout(Duration::from_secs(60), s.read_to_string(&mut answer)).await;
    read.expect("no answer: the body is being held in memory").unwrap();
    assert!(answer.starts_with("HTTP/1.1 500 ") && answer.contains("internal_error"), "{answer}");
    eventually("nothing is left behind", || stored(&app, 1).is_empty()).await;
}

#[tokio::test]
async fn endless_part_headers_are_refused() {
    refused_before_its_end("--XX\r\nContent-Disposition: form-data; name=\"").await;
    // Also after a part.
    refused_before_its_end(&format!("{}ok\r\n--XX\r\nX: ", part("file:a"))).await;
}

#[tokio::test]
async fn an_upload_without_boundary_is_refused() {
    refused_before_its_end("no boundary").await;
}

#[tokio::test]
async fn a_large_ignored_part_does_not_stop_an_upload() {
    let app = started(|_| {}).await;
    create(&app, "s").await;
    let mut body = vec![Ok::<_, std::io::Error>(part("other").into_bytes())];
    body.extend((0..64).map(|_| Ok(vec![b'x'; 64 << 10])));
    body.push(Ok(format!("\r\n{}ok\r\n--XX--\r\n", part("file:index.html")).into()));
    let r = app.client.post(format!("{}/api/sites/1/deployments", app.base));
    let r = r.header(CONTENT_TYPE, FORM).header("X-Dockfly-Upload", "1").body(Body::wrap_stream(stream::iter(body)));
    assert_eq!(r.send().await.unwrap().status(), 201);
    assert_eq!(get(&app.state.config.static_addr, "s.test", "/").await.1, "ok");
}

#[tokio::test]
async fn dropped_upload_leaves_nothing_behind() {
    let app = started(|_| {}).await;
    create(&app, "s").await;
    // The second one leaves with a finished file in the folder and a zip half spooled.
    for start in [part("file:a/b.html"), format!("{}done\r\n{}", part("file:x"), part("archive"))] {
        let mut s = raw_upload(&app, 1_000_000).await;
        s.write_all(format!("{start}half").as_bytes()).await.unwrap();
        let spools = start.contains("archive");
        eventually("the upload has started", || {
            let names = stored(&app, 1);
            names.iter().any(|n| n.starts_with(".staging-")) && (!spools || names.iter().any(|n| n.ends_with(".zip")))
        })
        .await;
        drop(s);
        eventually("the staging folder and the spooled zip are deleted", || stored(&app, 1).is_empty()).await;
    }
    assert!(app.state.store.list_deployments(1).await.unwrap().is_empty());
}

#[tokio::test]
async fn folder_upload_paths() {
    let app = started(|_| {}).await;
    create(&app, "s").await;
    let (code, body) = upload(&app, 1, &[("file:../../x", b"1"), ("file:/etc/x", b"2"), ("file:a/b.html", b"3"), ("file:a\\c.html", b"4")]).await;
    assert_eq!((code, &body["file_count"]), (201, &json!(4)), "{body}");
    let read = |p: &str| std::fs::read_to_string(site_dir(&app, 1).join("1").join(p)).unwrap();
    assert_eq!([read("x"), read("etc/x"), read("a/b.html"), read("a/c.html")], ["1", "2", "3", "4"]);
    assert_eq!(stored(&app, 1), ["1"]);
    assert!(!app.dir.path().join("x").exists() && !app.dir.path().join("sites/x").exists());
}

#[tokio::test]
async fn active_deployment_cannot_be_deleted() {
    let app = started(|_| {}).await;
    create(&app, "s").await;
    let id = upload_index(&app, 1, "v1").await;
    let (code, body) = send(&app, Method::DELETE, &format!("/api/sites/1/deployments/{id}"), Value::Null).await;
    assert_eq!((code, &body["code"]), (409, &json!("deployment_active")));
    assert_eq!(get(&app.state.config.static_addr, "s.test", "/").await.1, "v1");
}

#[tokio::test]
async fn deployment_of_another_site_is_404() {
    let app = started(|_| {}).await;
    create(&app, "a").await;
    create(&app, "b").await;
    let theirs = upload_index(&app, 2, "b").await;
    for (m, path) in [(Method::POST, format!("{theirs}/activate")), (Method::DELETE, theirs.to_string())] {
        let (code, body) = send(&app, m, &format!("/api/sites/1/deployments/{path}"), Value::Null).await;
        assert_eq!((code, &body["code"]), (404, &json!("deployment_not_found")), "{path}");
    }
    for bad in ["0", "x"] {
        let (code, body) = send(&app, Method::DELETE, &format!("/api/sites/1/deployments/{bad}"), Value::Null).await;
        assert_eq!((code, &body["code"]), (400, &json!("invalid_deployment_id")), "{bad}");
    }
    assert_eq!(stored(&app, 2), [theirs.to_string()]);
}

#[tokio::test]
async fn delete_site_removes_files_and_webhook() {
    let app = started(|_| {}).await;
    let (st, g) = (&app.state, fake_git::start().await);
    create(&app, "s").await;
    create(&app, "other").await;
    let mut conn = GitConnection {
        provider: "github".into(),
        base_url: g.url().into(),
        username: "oswa".into(),
        token_enc: st.secrets.seal(b"ghp_x"),
        ..Default::default()
    };
    st.store.create_git_connection(&mut conn).await.unwrap();
    let git = SiteGit {
        git_connection_id: Some(conn.id),
        repo: "oswa/web".into(),
        webhook_id: "42".into(),
        webhook_secret: "s3cret".into(),
        ..Default::default()
    };
    st.store.update_site_git(1, &git).await.unwrap();
    upload_index(&app, 1, "v1").await;
    upload_index(&app, 2, "other").await;
    // Editing keeps the link to the repository.
    assert_eq!(send(&app, Method::PUT, "/api/sites/1", json!({"name": "s", "domains": ["s.test"]})).await.0, 200);

    assert_eq!(send(&app, Method::DELETE, "/api/sites/1", Value::Null).await.0, 204);
    let seen = g.requests();
    assert_eq!(seen.iter().map(|r| (r.method.as_str(), r.path.as_str())).collect::<Vec<_>>(), [("DELETE", "/repos/oswa/web/hooks/42")]);
    assert!(!site_dir(&app, 1).exists());
    assert_eq!(get(&app.state.config.static_addr, "s.test", "/").await.0, 404);
    assert_eq!(get(&app.state.config.static_addr, "other.test", "/").await.1, "other");
    let (code, body) = send(&app, Method::DELETE, "/api/sites/1", Value::Null).await;
    assert_eq!((code, &body["code"]), (404, &json!("site_not_found")));
}

#[tokio::test]
async fn a_client_that_leaves_does_not_stop_a_deletion_halfway() {
    let app = started(|_| {}).await;
    create(&app, "s").await;
    upload_index(&app, 1, "v1").await;
    // The deletion stops between the row and the files, waiting to apply the configuration.
    let lock = app.state.apply_lock.clone().lock_owned().await;
    let request = tokio::spawn(app.client.delete(format!("{}/api/sites/1", app.base)).send());
    while app.state.store.get_site(1).await.unwrap().is_some() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    request.abort();
    let _ = request.await;
    tokio::time::sleep(Duration::from_millis(300)).await; // for the server to notice
    assert!(site_dir(&app, 1).exists());
    drop(lock);
    eventually("the files are deleted", || !site_dir(&app, 1).exists()).await;
}

/// Sends a change whose client leaves while the database is saving it, until it gets saved.
async fn leave_while_saving(app: &TestApp, m: Method, path: &str, body: Value, saved: impl AsyncFn() -> bool) {
    let db = Database::connect(format!("sqlite://{}", app.dir.path().join("dockfly.db").display())).await.unwrap();
    // Again if the machine was so slow that the client left before the request got going.
    for _ in 0..20 {
        // Another writer: the server's own write waits for it.
        let writer = db.begin().await.unwrap();
        writer.execute_unprepared("UPDATE settings SET value = value").await.unwrap();
        let request = app.client.request(m.clone(), format!("{}{path}", app.base)).json(&body).send();
        let request = tokio::spawn(request);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!request.is_finished(), "the request should be waiting to save");
        request.abort();
        let _ = request.await;
        tokio::time::sleep(Duration::from_millis(300)).await; // for the server to notice
        writer.rollback().await.unwrap();
        for _ in 0..50 {
            if saved().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    panic!("the change was never saved");
}

#[tokio::test]
async fn a_site_edit_is_applied_after_its_client_leaves() {
    let app = started(|_| {}).await;
    create(&app, "s").await;
    let edit = json!({"name": "s", "domains": ["new.test"]});
    let st = &app.state;
    leave_while_saving(&app, Method::PUT, "/api/sites/1", edit, async || st.store.get_site(1).await.unwrap().unwrap().domains == ["new.test"]).await;
    eventually("the new domain is routed", || st.shared.table.load().web.iter().any(|r| r.hosts == ["new.test"])).await;
}

#[tokio::test]
async fn an_activation_is_applied_after_its_client_leaves() {
    let app = started(|_| {}).await;
    create(&app, "s").await;
    upload_index(&app, 1, "v1").await;
    upload_index(&app, 1, "v2").await;
    let st = &app.state;
    let active = async || st.store.get_site(1).await.unwrap().unwrap().active_deployment_id == Some(1);
    leave_while_saving(&app, Method::POST, "/api/sites/1/deployments/1/activate", json!({}), active).await;
    let start = Instant::now();
    while get(&st.config.static_addr, "s.test", "/").await.1 != "v1" {
        assert!(start.elapsed() < Duration::from_secs(60), "the activation was never applied");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_proxy_host_edit_is_applied_after_its_client_leaves() {
    let app = started(|_| {}).await;
    let host = |port: u16| json!({"domains": ["h.test"], "target_type": "external", "forward_host": "10.0.0.1", "forward_port": port});
    assert_eq!(send(&app, Method::POST, "/api/proxy-hosts", host(80)).await.0, 201);
    let st = &app.state;
    let saved = async || st.store.get_proxy_host(1).await.unwrap().unwrap().forward_port == 81;
    leave_while_saving(&app, Method::PUT, "/api/proxy-hosts/1", host(81), saved).await;
    let applied = || st.shared.table.load().web.iter().any(|r| r.name == "ph-1" && r.upstream.as_ref().unwrap().port == 81);
    eventually("the new port is routed", applied).await;
}

#[tokio::test]
async fn published_site_is_served() {
    let app = started(|c| c.proxy = true).await;
    let proxy = proxy_addr(&app);
    create(&app, "s").await;
    let v1 = upload_index(&app, 1, "v1").await;
    assert_eq!(get(&proxy, "s.test", "/").await, (200, "v1".into()));
    upload_index(&app, 1, "v2").await;
    assert_eq!(get(&proxy, "s.test", "/").await, (200, "v2".into()));
    assert_eq!(send(&app, Method::POST, &format!("/api/sites/1/deployments/{v1}/activate"), Value::Null).await.0, 204);
    assert_eq!(get(&proxy, "s.test", "/").await, (200, "v1".into()));
}

#[tokio::test]
async fn prune_keeps_the_latest_deployments() {
    let app = started(|_| {}).await;
    create(&app, "s").await;
    for i in 1..=13 {
        assert_eq!(upload_index(&app, 1, &format!("v{i}")).await, i);
    }
    let ids = async || {
        let (_, body) = send(&app, Method::GET, "/api/sites/1", Value::Null).await;
        body["deployments"].as_array().unwrap().iter().map(|d| d["id"].as_i64().unwrap()).collect::<Vec<_>>()
    };
    assert_eq!(ids().await, (4..=13).rev().collect::<Vec<_>>());
    let mut dirs: Vec<String> = (4..=13).map(|i| i.to_string()).collect();
    dirs.sort();
    assert_eq!(stored(&app, 1), dirs);
    let sites = &app.state.config.static_addr;
    assert_eq!(get(sites, "s.test", "/").await.1, "v13");
    assert_eq!(send(&app, Method::POST, "/api/sites/1/deployments/1/activate", Value::Null).await.0, 404);

    // Rolled back to the oldest one kept, which a cleanup must then spare.
    assert_eq!(send(&app, Method::POST, "/api/sites/1/deployments/4/activate", Value::Null).await.0, 204);
    assert_eq!(get(sites, "s.test", "/").await.1, "v4");
    let mut d = Deployment { site_id: 1, ..Default::default() };
    app.state.store.create_deployment(&mut d).await.unwrap();
    std::fs::create_dir(site_dir(&app, 1).join("14")).unwrap();
    app.state.publish(1, 14).await.unwrap();
    assert_eq!(ids().await, (5..=14).rev().collect::<Vec<_>>());
    activate(&app.state, 1, 5).await.unwrap();
    assert_eq!(get(sites, "s.test", "/").await.1, "v5");
}

#[tokio::test]
async fn a_failed_read_never_publishes_a_preview_as_production() {
    let app = started(|_| {}).await;
    create(&app, "s").await;
    assert_eq!(upload_index(&app, 1, "v1").await, 1);
    let mut d = Deployment { site_id: 1, preview: "p".into(), ..Default::default() };
    app.state.store.create_deployment(&mut d).await.unwrap();
    let db = app.state.store.db();
    db.execute_unprepared("ALTER TABLE deployments RENAME TO gone").await.unwrap();
    let failed = app.state.publish(1, d.id).await;
    db.execute_unprepared("ALTER TABLE gone RENAME TO deployments").await.unwrap();
    assert!(failed.is_err());
    assert_eq!(app.state.store.get_site(1).await.unwrap().unwrap().active_deployment_id, Some(1));
}

#[tokio::test]
async fn deployer_cannot_change_site_routing() {
    let app = started(|_| {}).await;
    assert_eq!(send(&app, Method::POST, "/api/access-lists", json!({"name": "office", "allow_ips": ["10.0.0.0/8"]})).await.0, 201);
    let web = |extra: Value| {
        let mut v = json!({"name": "web", "domains": ["web.test"]});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        v
    };
    assert_eq!(send(&app, Method::POST, "/api/sites", web(json!({"access_list_id": 1}))).await.0, 201);
    let (_, inv) = send(&app, Method::POST, "/api/users", json!({"name": "Dev", "email": "dev@test.com", "role": "deployer"})).await;
    let dev = Client::builder().cookie_store(true).build().unwrap();
    let invite = inv["link"].as_str().unwrap().split("/invite/").nth(1).unwrap();
    assert_eq!(send_as(&dev, &app, Method::POST, &format!("/api/invite/{invite}"), json!({"password": "dev-secret"})).await.0, 200);

    let x = json!([{"path": "/x", "target_type": "external", "forward_scheme": "http", "forward_host": "169.254.169.254", "forward_port": 80, "access": "public"}]);
    let with_location = web(json!({"access_list_id": 1, "locations": x}));
    for body in [with_location.clone(), web(json!({}))] {
        let (code, res) = send_as(&dev, &app, Method::PUT, "/api/sites/1", body).await;
        assert_eq!((code, &res["code"]), (403, &json!("site_routing_admin_only")));
    }
    let (code, res) = send_as(&dev, &app, Method::PUT, "/api/sites/1", web(json!({"access_list_id": 1, "spa": true}))).await;
    assert_eq!(code, 200, "{res}");
    let other = |extra: Value| {
        let mut v = web(extra);
        (v["name"], v["domains"]) = (json!("other"), json!(["other.test"]));
        v
    };
    assert_eq!(send_as(&dev, &app, Method::POST, "/api/sites", other(json!({"locations": x}))).await.0, 403);
    // As in Go, a new site may take an existing list.
    assert_eq!(send_as(&dev, &app, Method::POST, "/api/sites", other(json!({"access_list_id": 1}))).await.0, 201);

    assert_eq!(send(&app, Method::PUT, "/api/sites/1", with_location.clone()).await.0, 200);
    // What an administrator set doesn't stop a deployer from editing the rest.
    assert_eq!(send_as(&dev, &app, Method::PUT, "/api/sites/1", with_location.clone()).await.0, 200);
    // An administrator's deployer token has the deployer's limits.
    let (_, token) = send(&app, Method::POST, "/api/tokens", json!({"name": "ci", "role": "deployer"})).await;
    let r = Client::new().put(format!("{}/api/sites/1", app.base)).bearer_auth(token["token"].as_str().unwrap());
    assert_eq!(r.json(&web(json!({}))).send().await.unwrap().status(), 403);
}

#[tokio::test]
async fn site_locations() {
    let app = started(|_| {}).await;
    let list = json!({"name": "team", "users": [{"username": "ana", "password": "secret1"}]});
    assert_eq!(send(&app, Method::POST, "/api/access-lists", list).await.0, 201);
    let dns = json!({"provider": "cloudflare", "zones": ["app.test"], "env": {"CLOUDFLARE_DNS_API_TOKEN": "cf"}});
    assert_eq!(send(&app, Method::PUT, "/api/dns-providers", dns).await.0, 200);
    let site = |locations: Value| {
        json!({"name": "web", "domains": ["app.test", "*.app.test"], "ssl": true, "spa": true, "access_list_id": 1, "locations": locations})
    };
    for (location, want) in [
        (json!({"path": "/", "target_type": "docker", "forward_host": "api", "forward_port": 3001}), "location_path_root"),
        (json!({"path": "/api", "target_type": "docker", "forward_port": 3001}), "location_invalid"),
        (
            json!({"path": "/api", "target_type": "docker", "forward_host": "api", "forward_port": 3001, "access": "list", "access_list_id": 99}),
            "access_list_missing",
        ),
    ] {
        let (code, body) = send(&app, Method::POST, "/api/sites", site(json!([location]))).await;
        assert_eq!((code, body["code"].as_str().unwrap()), (400, want));
    }

    let locations = json!([
        {"path": "/signup", "target_type": "docker", "forward_host": "api", "forward_port": 3001, "access": "public"},
        {"path": "/api/", "target_type": "docker", "forward_host": "api", "forward_port": 3001},
    ]);
    let (code, body) = send(&app, Method::POST, "/api/sites", site(locations)).await;
    assert_eq!((code, &body["locations"][0]["path"], &body["locations"][1]["path"]), (201, &json!("/signup"), &json!("/api")), "{body}");
    let (_, read) = send(&app, Method::GET, "/api/sites/1", Value::Null).await;
    assert_eq!(read["site"]["locations"], body["locations"]);

    let table = app.state.shared.table.load();
    let router = |name: &str| table.secure.iter().find(|r| r.name == name).unwrap_or_else(|| panic!("no {name}"));
    let (web, api, signup) = (router("site-1-secure"), router("site-1-loc1-secure"), router("site-1-loc0-secure"));
    assert_eq!((&api.hosts[..], api.path_prefix.as_str()), (&["app.test".to_string(), "*.app.test".to_string()][..], "/api"));
    assert!(api.priority > web.priority, "location {}, site {}", api.priority, web.priority);
    let has = |steps: &[Step], f: fn(&Step) -> bool| steps.iter().any(f);
    let list: fn(&Step) -> bool = |s| matches!(s, Step::BasicAuth(_));
    let compress: fn(&Step) -> bool = |s| *s == Step::Compress;
    assert!(has(&web.steps, compress) && has(&web.steps, list));
    assert!(has(&api.steps, list) && !has(&api.steps, compress));
    assert!(!has(&signup.steps, list));
    let up = api.upstream.as_ref().unwrap();
    assert_eq!((up.scheme.as_str(), up.host.as_str(), up.port), ("http", "api", 3001));
}
