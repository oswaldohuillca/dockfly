mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use common::TestApp;
use dockfly::backup::{self, Snapshot};
use dockfly::store::{Site, Store};
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path).unwrap();
    f.write_all(content.as_bytes()).unwrap();
}

#[tokio::test]
async fn round_trip() {
    let src = tempfile::tempdir().unwrap();
    let s = src.path();
    let st = Store::open(&s.join("dockfly.db")).await.unwrap();
    // With the database open, this lives in the WAL and not in dockfly.db: exactly what copying
    // the file by hand would lose.
    let mut site = Site { name: "web".into(), domains: vec!["web.com".into()], ..Default::default() };
    st.create_site(&mut site).await.unwrap();
    let wal = fs::metadata(s.join("dockfly.db-wal"));
    assert!(wal.is_ok_and(|m| m.len() > 0), "the test needs data in the WAL");
    write(&s.join("secret.key"), "session-key");
    write(&s.join("encryption.key"), "encryption-key");
    write(&s.join("traefik/acme.json"), r#"{"certs":1}"#);
    write(&s.join("acme-account.json"), r#"{"account":1}"#);
    write(&s.join("sites/1/7/index.html"), "hello");
    write(&s.join("sites/1/.staging-x/junk"), "no");
    write(&s.join("builds/1.log"), "no");
    write(&s.join("db-backups/pg/pg-1.sql.gz"), "dump");

    let snap = Snapshot::new(s).unwrap();
    st.snapshot(snap.path()).await.unwrap();
    let mut buf = Vec::new();
    backup::create(snap.path(), s, "1.2.3", &mut buf).unwrap();
    let snap_path = snap.path().to_path_buf();
    drop(snap);
    assert!(!snap_path.exists(), "the database copy is removed");
    st.db().clone().close().await.unwrap();

    // Restore into another installation that had data of its own.
    let dst_dir = tempfile::tempdir().unwrap();
    let dst = dst_dir.path();
    write(&dst.join("dockfly.db"), "old");
    write(&dst.join("secret.key"), "old");
    fs::create_dir_all(dst.join("traefik")).unwrap();
    let m = backup::stage(&buf[..], dst).unwrap();
    assert_eq!((m.version, m.dockfly.as_str()), (1, "1.2.3"));
    assert_eq!(fs::read_to_string(dst.join("secret.key")).unwrap(), "old", "staging must not touch the data in use");
    let kept = backup::apply_pending(dst).unwrap().expect("applied");
    assert!(backup::apply_pending(dst).unwrap().is_none(), "a backup is applied once");

    let st2 = Store::open(&dst.join("dockfly.db")).await.unwrap();
    let sites = st2.list_sites().await.unwrap();
    assert_eq!(sites.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["web"], "the WAL's data is restored");
    for (name, want) in [
        ("secret.key", "session-key"),
        ("encryption.key", "encryption-key"),
        ("traefik/acme.json", r#"{"certs":1}"#),
        ("acme-account.json", r#"{"account":1}"#),
        ("sites/1/7/index.html", "hello"),
        ("db-backups/pg/pg-1.sql.gz", "dump"),
    ] {
        assert_eq!(fs::read_to_string(dst.join(name)).unwrap_or_default(), want, "{name}");
    }
    let mode = fs::metadata(dst.join("traefik/acme.json")).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "acme.json keeps its 0600");
    for name in ["sites/1/.staging-x", "builds/1.log", ".restore-staging", "restore-pending"] {
        assert!(!dst.join(name).exists(), "{name} must not be there");
    }
    assert_eq!(fs::read_to_string(kept.join("secret.key")).unwrap(), "old", "the previous data is kept");
    st2.db().clone().close().await.unwrap();
}

fn client() -> Client {
    dockfly::install_crypto_provider();
    Client::builder().cookie_store(true).build().unwrap()
}

async fn send(c: &Client, app: &TestApp, m: Method, path: &str, body: &str) -> (StatusCode, Value) {
    let mut r = c.request(m, format!("{}{path}", app.base));
    if !body.is_empty() {
        r = r.header(CONTENT_TYPE, "application/json").body(body.to_string());
    }
    let r = r.send().await.unwrap();
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

async fn started() -> (TestApp, Client) {
    let app = common::start().await;
    let admin = client();
    assert_eq!(send(&admin, &app, Method::POST, "/api/setup", ADMIN).await.0, StatusCode::CREATED);
    (app, admin)
}

/// The download: status, content type, content disposition and body.
async fn download(c: &Client, app: &TestApp, password: Option<&str>) -> (StatusCode, String, String, Vec<u8>) {
    let mut r = c.get(format!("{}/api/backup", app.base));
    if let Some(p) = password {
        r = r.header("X-Backup-Password", p);
    }
    let r = r.send().await.unwrap();
    let header = |h: reqwest::header::HeaderName| r.headers().get(h).map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
    let (ctype, disposition) = (header(CONTENT_TYPE), header(CONTENT_DISPOSITION));
    (r.status(), ctype, disposition, r.bytes().await.unwrap().to_vec())
}

/// A multipart body with the parts in this order; `backup` is the file.
fn form(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, content) in parts {
        let file = if *name == "backup" { "; filename=\"backup.tar.gz\"" } else { "" };
        body.extend(format!("--XX\r\nContent-Disposition: form-data; name=\"{name}\"{file}\r\n\r\n").as_bytes());
        body.extend_from_slice(content);
        body.extend(b"\r\n");
    }
    body.extend(b"--XX--\r\n");
    body
}

/// Uploads `archive` after `fields`, like the panel.
async fn restore(c: &Client, app: &TestApp, archive: &[u8], fields: &[(&str, &str)]) -> (StatusCode, Value) {
    let mut parts: Vec<(&str, &[u8])> = fields.iter().map(|(k, v)| (*k, v.as_bytes())).collect();
    parts.push(("backup", archive));
    restore_parts(c, app, &parts, None).await
}

async fn restore_parts(c: &Client, app: &TestApp, parts: &[(&str, &[u8])], bearer: Option<&str>) -> (StatusCode, Value) {
    let mut r = c
        .post(format!("{}/api/backup/restore", app.base))
        .header(CONTENT_TYPE, "multipart/form-data; boundary=XX")
        .header("X-Dockfly-Upload", "1")
        .body(form(parts));
    if let Some(token) = bearer {
        r = r.header("Authorization", format!("Bearer {token}"));
    }
    let r = r.send().await.unwrap();
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// Invites a user with `role` and accepts the invitation with a client of their own.
async fn user_with_role(app: &TestApp, admin: &Client, role: &str) -> Client {
    let body = json!({"name": role, "email": format!("{role}@test.com"), "role": role}).to_string();
    let (code, inv) = send(admin, app, Method::POST, "/api/users", &body).await;
    assert_eq!(code, StatusCode::CREATED, "{inv}");
    let token = inv["link"].as_str().unwrap().split("/invite/").nth(1).unwrap().to_string();
    let c = client();
    let pw = json!({"password": format!("password-{role}")}).to_string();
    assert_eq!(send(&c, app, Method::POST, &format!("/api/invite/{token}"), &pw).await.0, StatusCode::OK);
    c
}

fn assert_staged(code: StatusCode, body: &Value) {
    assert_eq!(code, StatusCode::ACCEPTED, "{body}");
    assert!(body["created_at"].as_str().is_some_and(|t| t.ends_with('Z')), "{body}");
    let message = body["message"].as_str().unwrap();
    assert!(message.starts_with("Backup from ") && message.ends_with(" staged. Dockfly is restarting to apply it."), "{message}");
}

#[tokio::test]
async fn backup_endpoints() {
    // Login's limit (10 a minute) covers the setup, the two invitations and the 7 restores below.
    let (app, admin) = started().await;
    let site = r#"{"name":"web","domains":["web.test"]}"#;
    assert_eq!(send(&admin, &app, Method::POST, "/api/sites", site).await.0, StatusCode::CREATED);

    let anon = client();
    assert_eq!(download(&anon, &app, None).await.0, StatusCode::UNAUTHORIZED);
    let (code, ctype, disposition, archive) = download(&admin, &app, None).await;
    assert_eq!((code, ctype.as_str()), (StatusCode::OK, "application/gzip"));
    assert!(archive.len() > 100 && archive.starts_with(&[0x1f, 0x8b]), "{} bytes", archive.len());
    // dockfly-backup-YYYYMMDD-HHMM.tar.gz
    let name = disposition.strip_prefix("attachment; filename=\"").and_then(|d| d.strip_suffix('"')).unwrap();
    let stamp = name.strip_prefix("dockfly-backup-").and_then(|n| n.strip_suffix(".tar.gz")).unwrap();
    assert!(stamp.len() == 13 && stamp.as_bytes()[8] == b'-', "{name}");
    assert!(stamp.chars().filter(|c| *c != '-').all(|c| c.is_ascii_digit()), "{name}");
    let leftovers = fs::read_dir(app.dir.path().join("tmp")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(leftovers, 0, "the database copy is removed after the download");

    // Once there are users, restoring needs a session: otherwise anyone could replace the data.
    assert_eq!(restore(&anon, &app, &archive, &[]).await.0, StatusCode::UNAUTHORIZED);
    // Only an administrator, confirming their password.
    for role in ["viewer", "deployer"] {
        let other = user_with_role(&app, &admin, role).await;
        let pw = format!("password-{role}");
        let (code, body) = restore(&other, &app, &archive, &[("password", pw.as_str())]).await;
        assert_eq!((code, &body["code"]), (StatusCode::FORBIDDEN, &json!("role_forbidden")), "{role}");
    }
    let (code, body) = restore(&admin, &app, &archive, &[]).await;
    assert_eq!((code, &body["code"]), (StatusCode::FORBIDDEN, &json!("wrong_password")));
    let (code, body) = restore(&admin, &app, &archive, &[("password", "wrong")]).await;
    assert_eq!((code, &body["code"]), (StatusCode::FORBIDDEN, &json!("wrong_password")));
    let (code, body) = restore(&admin, &app, b"junk", &[("password", "secret123")]).await;
    assert_eq!((code, &body["code"]), (StatusCode::BAD_REQUEST, &json!("backup_invalid")));
    assert_eq!(body["error"], "Invalid backup: not a .tar.gz");
    let (code, body) = restore(&admin, &app, &archive, &[("password", "secret123")]).await;
    assert_staged(code, &body);
    assert!(app.dir.path().join("restore-pending/dockfly.db").exists());

    // A fresh install restores with no session (a migration), but with the setup code.
    let fresh = common::start_with_setup_token().await;
    let token = fs::read_to_string(fresh.dir.path().join("setup-token")).unwrap().trim().to_string();
    assert!(token.len() >= 20, "{token}");
    let (code, body) = restore(&client(), &fresh, &archive, &[]).await;
    assert_eq!((code, &body["code"]), (StatusCode::FORBIDDEN, &json!("setup_token_invalid")));
    let upper = token.to_uppercase();
    let (code, body) = restore(&client(), &fresh, &archive, &[("setup_token", upper.as_str())]).await;
    assert_staged(code, &body);
}

#[tokio::test]
async fn restore_permissions() {
    let (app, admin) = started().await;
    let (_, _, _, archive) = download(&admin, &app, None).await;
    let (code, t) = send(&admin, &app, Method::POST, "/api/tokens", r#"{"name":"ci","role":"admin"}"#).await;
    assert_eq!(code, StatusCode::CREATED, "{t}");
    let token = t["token"].as_str().unwrap();
    // A panel session only: an API token is not one, even an admin's.
    let parts: [(&str, &[u8]); 2] = [("password", b"secret123"), ("backup", &archive)];
    let (code, body) = restore_parts(&client(), &app, &parts, Some(token)).await;
    assert_eq!((code, &body["code"]), (StatusCode::UNAUTHORIZED, &json!("unauthenticated")));

    assert!(!app.state.restart.is_cancelled());
    let (code, body) = restore(&admin, &app, &archive, &[("password", "secret123")]).await;
    assert_staged(code, &body);
    assert!(!app.state.restart.is_cancelled(), "the response goes out before the restart");
    let restarted = tokio::time::timeout(Duration::from_secs(10), app.state.restart.cancelled()).await;
    assert!(restarted.is_ok(), "a restore restarts Dockfly");
}

#[tokio::test]
async fn encrypted_download_and_restore() {
    let (app, admin) = started().await;
    let (code, ctype, disposition, archive) = download(&admin, &app, Some("backup-pw")).await;
    assert_eq!((code, ctype.as_str()), (StatusCode::OK, "application/octet-stream"));
    assert!(disposition.ends_with(".tar.gz.enc\""), "{disposition}");
    assert!(archive.starts_with(b"DFLYENC1"));

    let (code, body) = restore(&admin, &app, &archive, &[("password", "secret123")]).await;
    assert_eq!((code, &body["code"]), (StatusCode::BAD_REQUEST, &json!("backup_encrypted")));
    let fields = [("password", "secret123"), ("encryption_password", "other")];
    let (code, body) = restore(&admin, &app, &archive, &fields).await;
    assert_eq!((code, &body["code"]), (StatusCode::BAD_REQUEST, &json!("backup_invalid")));
    assert_eq!(body["params"]["detail"], "wrong password or damaged backup");
    let fields = [("password", "secret123"), ("encryption_password", "backup-pw")];
    let (code, body) = restore(&admin, &app, &archive, &fields).await;
    assert_staged(code, &body);
}

/// Go reads the confirmation fields before the file: one after it does not count.
#[tokio::test]
async fn fields_after_the_file_are_ignored() {
    let (app, admin) = started().await;
    let (_, _, _, archive) = download(&admin, &app, None).await;
    let parts: [(&str, &[u8]); 2] = [("backup", &archive), ("password", b"secret123")];
    let (code, body) = restore_parts(&admin, &app, &parts, None).await;
    assert_eq!((code, &body["code"]), (StatusCode::FORBIDDEN, &json!("wrong_password")));
}

/// On a fresh install the upload is read before any check: a part's headers can't fill memory.
#[tokio::test]
async fn restore_part_headers_are_bounded() {
    let app = common::start_with_setup_token().await;
    let name = "a".repeat(2 << 20);
    let mut body = format!("--XX\r\nContent-Disposition: form-data; name=\"backup\"; filename=\"{name}\"\r\n\r\n").into_bytes();
    body.extend_from_slice(b"x\r\n--XX--\r\n");
    let r = client()
        .post(format!("{}/api/backup/restore", app.base))
        .header(CONTENT_TYPE, "multipart/form-data; boundary=XX")
        .header("X-Dockfly-Upload", "1")
        .body(body)
        .send()
        .await
        .unwrap();
    let status = r.status();
    let body: Value = r.json().await.unwrap();
    assert_eq!((status, &body["code"]), (StatusCode::BAD_REQUEST, &json!("backup_upload_failed")), "{body}");
}

/// Go's authLimit covers /setup, /auth/login and /backup/restore with one counter per IP.
#[tokio::test]
async fn restore_shares_logins_limit() {
    let (app, admin) = started().await; // the setup is the first of 10
    let wrong = r#"{"email":"admin@test.com","password":"nope"}"#;
    for _ in 0..9 {
        send(&client(), &app, Method::POST, "/api/auth/login", wrong).await;
    }
    let (code, body) = restore(&admin, &app, b"junk", &[("password", "secret123")]).await;
    assert_eq!((code, &body["code"]), (StatusCode::TOO_MANY_REQUESTS, &json!("too_many_attempts")));
}

/// The key comes from the password's raw bytes, as Go's, even when they are not UTF-8.
#[tokio::test]
async fn raw_password_bytes() {
    let (app, admin) = started().await;
    let pw = reqwest::header::HeaderValue::from_bytes(b"pw\xff").unwrap();
    let r = admin.get(format!("{}/api/backup", app.base)).header("X-Backup-Password", pw).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let archive = r.bytes().await.unwrap().to_vec();
    let parts: [(&str, &[u8]); 3] = [("password", b"secret123"), ("encryption_password", b"pw\xff"), ("backup", &archive)];
    let (code, body) = restore_parts(&admin, &app, &parts, None).await;
    assert_staged(code, &body);
}
