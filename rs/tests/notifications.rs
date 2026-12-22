//! Notification channels through the API, the hooks that raise alerts and the monitors (Go's
//! `notifications_test.go` and `monitors.go`). Every channel points at a local capture server.

mod common;

use std::collections::HashSet;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use common::{TestApp, capture, fake_docker};
use dockfly::api::notifications::SECRET_MASK;
use dockfly::docker::{ContainerSpec, Docker};
use dockfly::notify::{self, Event, Severity};
use dockfly::store::{
    APP_SOURCE_IMAGE, App, AppDeployment, AppJob, BUILD_FAILED, BUILD_QUEUED, BUILD_SUCCESS, Build, Certificate,
    DB_BACKUP_FAILED, DB_BACKUP_SUCCESS, DBBackup, DEPLOY_FAILED, DEPLOY_QUEUED, NotificationChannel, ProxyHost,
    SETTING_PUBLIC_URL, Site, Store, TARGET_DOCKER, TRIGGER_PUSH,
};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::{Client, Method, StatusCode};
use sea_orm::ConnectionTrait;
use serde_json::{Value, json};
use sha2::Sha256;

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;
const PUBLIC_URL: &str = "https://dockfly.example.com";
const WAIT: Duration = Duration::from_secs(5);
/// How long to wait for something that must not arrive.
const QUIET: Duration = Duration::from_millis(300);

async fn request(c: &Client, app: &TestApp, m: Method, path: &str, body: Value) -> (StatusCode, String) {
    let mut r = c.request(m, format!("{}/api{path}", app.base));
    if !body.is_null() {
        r = r.json(&body);
    }
    let r = r.send().await.unwrap();
    let status = r.status();
    (status, r.text().await.unwrap())
}

async fn send_as(c: &Client, app: &TestApp, m: Method, path: &str, body: Value) -> (StatusCode, Value) {
    let (status, text) = request(c, app, m, path, body).await;
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

async fn send(app: &TestApp, m: Method, path: &str, body: Value) -> (StatusCode, Value) {
    send_as(&app.client, app, m, path, body).await
}

fn code(r: &(StatusCode, Value)) -> (u16, &str) {
    (r.0.as_u16(), r.1["code"].as_str().unwrap_or(""))
}

/// The app with its administrator logged in.
async fn started() -> TestApp {
    let app = common::start().await;
    let admin: Value = serde_json::from_str(ADMIN).unwrap();
    assert_eq!(send(&app, Method::POST, "/setup", admin).await.0, StatusCode::CREATED);
    app
}

/// A logged-in user with `role`.
async fn invite(app: &TestApp, role: &str) -> Client {
    let user = json!({"name": role, "email": format!("{role}@test.com"), "role": role});
    let (_, inv) = send(app, Method::POST, "/users", user).await;
    let token = inv["link"].as_str().unwrap().split("/invite/").nth(1).unwrap();
    let c = Client::builder().cookie_store(true).build().unwrap();
    assert_eq!(send_as(&c, app, Method::POST, &format!("/invite/{token}"), json!({"password": "user-secret"})).await.0, 200);
    c
}

/// A webhook channel to `url` for `events`, straight into the store.
async fn channel(app: &TestApp, events: &[&str], url: &str) {
    let config = json!({"url": url}).to_string();
    let mut c = NotificationChannel {
        kind: "webhook".into(),
        name: "w".into(),
        events: events.iter().map(|e| e.to_string()).collect(),
        enabled: true,
        config_enc: app.state.secrets.seal(config.as_bytes()),
        ..Default::default()
    };
    app.state.store.create_notification_channel(&mut c).await.unwrap();
}

/// The next event the capture server receives.
async fn next(hook: &capture::Capture) -> Value {
    let got = hook.next(WAIT).await.expect("an event");
    serde_json::from_slice(&got.body).unwrap()
}

async fn quiet(hook: &capture::Capture) {
    if let Some(got) = hook.next(QUIET).await {
        panic!("nothing should have arrived: {}", String::from_utf8_lossy(&got.body));
    }
}

/// A running deployment of `app_id` whose container is `container`.
async fn deployment(s: &Store, app_id: i64, container: &str) -> i64 {
    let mut d = AppDeployment {
        app_id,
        status: DEPLOY_QUEUED.into(),
        trigger: TRIGGER_PUSH.into(),
        image: "nginx:1".into(),
        ..Default::default()
    };
    s.create_app_deployment(&mut d).await.unwrap();
    d.container = container.into();
    s.update_app_deployment(&d).await.unwrap();
    assert!(s.start_app_deployment(d.id).await.unwrap());
    d.id
}

fn image_app(name: &str) -> App {
    App { name: name.into(), source: APP_SOURCE_IMAGE.into(), image: "nginx:1".into(), ..Default::default() }
}

fn docker_host(domain: &str, container: &str) -> ProxyHost {
    ProxyHost {
        domains: vec![domain.into()],
        target_type: TARGET_DOCKER.into(),
        forward_scheme: "http".into(),
        forward_host: container.into(),
        forward_port: 80,
        enabled: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn notification_channels() {
    let hook = capture::start().await;
    let app = started().await;
    let no_events = json!({"type": "webhook", "name": "x", "events": [], "config": {"url": "https://a"}});
    assert_eq!(code(&send(&app, Method::POST, "/notifications", no_events).await), (400, "channel_events_required"));
    let sms = json!({"type": "sms", "name": "x", "events": ["build_failed"], "config": {}});
    assert_eq!(code(&send(&app, Method::POST, "/notifications/", sms).await), (400, "channel_type_invalid"));

    let ok_url = format!("{}/ok", hook.url());
    let body = json!({"type": "webhook", "name": "My webhook", "events": ["build_failed"], "config": {"url": ok_url, "secret": "very-secret"}});
    let (status, raw) = request(&app.client, &app, Method::POST, "/notifications", body).await;
    assert_eq!(status, StatusCode::CREATED, "{raw}");
    let ch: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(ch["config"], json!({"secret": SECRET_MASK, "url": SECRET_MASK}), "the secret and the url must never be returned");
    assert_eq!((&ch["type"], &ch["enabled"], &ch["last_error"], &ch["last_sent_at"]), (&json!("webhook"), &json!(true), &json!(""), &Value::Null));
    // Go's key order: the channel's fields, then its settings.
    let keys = ["id", "type", "name", "events", "enabled", "last_error", "last_sent_at", "created_at", "config"];
    let at: Vec<usize> = keys.iter().map(|k| raw.find(&format!("\"{k}\"")).unwrap()).collect();
    assert!(at.is_sorted(), "{raw}");

    let (status, raw) = request(&app.client, &app, Method::GET, "/notifications", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!raw.contains("very-secret"), "the secret shows up in the listing: {raw}");

    // Editing without touching the secret (it arrives masked) keeps it.
    let id = ch["id"].as_i64().unwrap();
    let edit = json!({"type": "webhook", "name": "Renamed", "events": ["build_failed", "build_succeeded"], "config": {"url": ok_url, "secret": SECRET_MASK}});
    let (status, b) = send(&app, Method::PUT, &format!("/notifications/{id}"), edit).await;
    assert_eq!(status, StatusCode::OK, "{b}");
    assert_eq!((&b["name"], &b["events"], &b["config"]["secret"]), (&json!("Renamed"), &json!(["build_failed", "build_succeeded"]), &json!(SECRET_MASK)));
    let (status, b) = send(&app, Method::POST, &format!("/notifications/{id}/test"), Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{b}");
    let got = hook.next(WAIT).await.expect("the test notification must arrive");
    let ev: Value = serde_json::from_slice(&got.body).unwrap();
    assert_eq!((&ev["event"], &ev["severity"], &ev["title"]), (&json!("test"), &json!("info"), &json!("Dockfly test")));
    assert_eq!(ev["message"], "If you can see this, the \"Renamed\" channel is set up correctly.");
    assert!(ev.get("url").is_none(), "no public URL, no link: {ev}");
    let mut mac = Hmac::<Sha256>::new_from_slice(b"very-secret").unwrap();
    mac.update(&got.body);
    let want: String = mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(got.headers["x-dockfly-signature"], format!("sha256={want}").as_str(), "signed with the kept secret");

    // A broken channel returns the exact error when tested.
    let broken = json!({"type": "webhook", "name": "broken", "events": ["build_failed"], "config": {"url": format!("{}/broken", hook.url())}});
    let (_, bad) = send(&app, Method::POST, "/notifications", broken).await;
    let r = send(&app, Method::POST, &format!("/notifications/{}/test", bad["id"]), Value::Null).await;
    assert_eq!(code(&r), (502, "channel_test_failed"), "{}", r.1);
    assert!(r.1["error"].as_str().unwrap().contains("410"), "{}", r.1);
    let (_, list) = send(&app, Method::GET, "/notifications", Value::Null).await;
    assert!(list[1]["last_error"].as_str().unwrap().contains("410"), "{list}");
}

const MARKER: &str = "Zq9-secret-marker";

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The only test of this binary that sets the global subscriber.
#[tokio::test]
async fn channel_secrets_never_leave() {
    let log = Log::default();
    let writer = log.clone();
    let sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(sub).unwrap();

    let hook = capture::start().await;
    let app = started().await;
    let url = hook.url();
    // Every send fails: the capture server answers 404 under `/fails`, nothing listens on port 1.
    let kinds = [
        ("email", json!({"host": "127.0.0.1", "port": 1, "security": "none", "username": "u", "password": MARKER, "from": "a@test.com", "to": ["b@test.com"]})),
        ("discord", json!({"webhook_url": format!("{url}/fails/{MARKER}")})),
        ("slack", json!({"webhook_url": format!("{url}/fails/{MARKER}")})),
        ("telegram", json!({"bot_token": MARKER, "chat_id": "1", "api_url": format!("{url}/fails")})),
        ("webhook", json!({"url": format!("{url}/fails/{MARKER}"), "secret": MARKER})),
    ];
    let mut answers = String::new();
    let mut webhook_id = 0;
    for (kind, config) in kinds {
        let body = json!({"type": kind, "name": kind, "events": ["build_failed"], "config": config});
        let (status, raw) = request(&app.client, &app, Method::POST, "/notifications", body).await;
        assert_eq!(status, StatusCode::CREATED, "{kind}: {raw}");
        answers += &raw;
        let created: Value = serde_json::from_str(&raw).unwrap();
        for f in notify::secret_fields(kind) {
            assert_eq!(created["config"][*f], SECRET_MASK, "{kind}.{f}");
        }
        // The panel sends the masked settings back.
        let id = created["id"].as_i64().unwrap();
        if kind == "webhook" {
            webhook_id = id;
        }
        let edit = json!({"type": kind, "name": format!("{kind} 2"), "events": ["build_failed"], "config": created["config"]});
        let (status, raw) = request(&app.client, &app, Method::PUT, &format!("/notifications/{id}"), edit).await;
        assert_eq!(status, StatusCode::OK, "{kind}: {raw}");
        answers += &raw;
        let (status, raw) = request(&app.client, &app, Method::POST, &format!("/notifications/{id}/test"), Value::Null).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{kind}: {raw}");
        answers += &raw;
    }
    // The secrets were kept: the HTTP channels reached their (secret) addresses.
    assert_eq!(hook.all().iter().filter(|c| c.path.contains(MARKER)).count(), 4, "{:?}", hook.all());

    // A type change has nothing to keep: the masked secret is refused, as Go.
    let to_discord = json!({"type": "discord", "name": "x", "events": ["build_failed"], "config": {"webhook_url": SECRET_MASK}});
    let (status, raw) = request(&app.client, &app, Method::PUT, &format!("/notifications/{webhook_id}"), to_discord).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}");
    assert!(raw.contains("channel_config_invalid"), "{raw}");
    answers += &raw;

    let (_, raw) = request(&app.client, &app, Method::GET, "/notifications", Value::Null).await;
    let list: Value = serde_json::from_str(&raw).unwrap();
    assert!(list.as_array().unwrap().iter().all(|c| !c["last_error"].as_str().unwrap().is_empty()), "{raw}");
    answers += &raw;
    assert!(!answers.contains(MARKER), "{answers}");

    // The background fan-out is the path that logs delivery errors: all five channels (they all
    // want build_failed) fail and each logs one line. The subscriber is process-global, so wait
    // for those lines rather than for any output.
    const FAILED: &str = "could not send the notification";
    let logged = || String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    let before = logged().matches(FAILED).count();
    app.state.notify.notify(Event {
        kind: notify::BUILD_FAILED,
        severity: Severity::Error,
        title: "Build #1 of web failed".into(),
        message: "boom".into(),
        url: String::new(),
        time: None,
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while logged().matches(FAILED).count() < before + 5 {
        assert!(std::time::Instant::now() < deadline, "the five failures were never logged: {}", logged());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let logged = logged();
    assert!(!logged.contains(MARKER), "{logged}");

    let db = std::fs::read(app.dir.path().join("dockfly.db")).unwrap();
    assert!(!db.is_empty());
    // Only the WAL may be missing.
    let wal = std::fs::read(app.dir.path().join("dockfly.db-wal")).unwrap_or_default();
    for (f, bytes) in [("dockfly.db", db), ("dockfly.db-wal", wal)] {
        assert!(!bytes.windows(MARKER.len()).any(|w| w == MARKER.as_bytes()), "{f} holds a secret in clear");
    }
}

#[tokio::test]
async fn channel_input_errors() {
    let app = started().await;
    let input = |name: &str, events: Value| json!({"type": "webhook", "name": name, "events": events, "config": {"url": "https://hooks.example/x"}});
    let r = send(&app, Method::POST, "/notifications", input(" \t ", json!(["build_failed"]))).await;
    assert_eq!((code(&r), r.1["error"].as_str()), ((400, "channel_name_required"), Some("Give the channel a name")));
    let r = send(&app, Method::POST, "/notifications", input("x", json!(["build_failed", "nope"]))).await;
    assert_eq!(code(&r), (400, "channel_event_unknown"));
    assert_eq!((&r.1["params"]["event"], &r.1["error"]), (&json!("nope"), &json!("Unknown event: nope")));
    for (m, path) in [(Method::PUT, "/notifications/99"), (Method::DELETE, "/notifications/99"), (Method::POST, "/notifications/99/test")] {
        let body = if m == Method::PUT { input("x", json!(["build_failed"])) } else { Value::Null };
        let r = send(&app, m.clone(), path, body).await;
        assert_eq!((code(&r), r.1["error"].as_str()), ((404, "channel_not_found"), Some("Channel not found")), "{m} {path}");
    }

    // A viewer reads but doesn't touch.
    let (status, ch) = send(&app, Method::POST, "/notifications", input("x", json!(["build_failed"]))).await;
    assert_eq!(status, StatusCode::CREATED, "{ch}");
    let id = ch["id"].as_i64().unwrap();
    let viewer = invite(&app, "viewer").await;
    let writes = [
        (Method::POST, "/notifications".to_string(), input("y", json!(["build_failed"]))),
        (Method::PUT, format!("/notifications/{id}"), input("y", json!(["build_failed"]))),
        (Method::DELETE, format!("/notifications/{id}"), Value::Null),
        (Method::POST, format!("/notifications/{id}/test"), Value::Null),
    ];
    for (m, path, body) in writes {
        let r = send_as(&viewer, &app, m.clone(), &path, body).await;
        assert_eq!(code(&r), (403, "role_forbidden"), "{m} {path}");
    }
    let (status, list) = send_as(&viewer, &app, Method::GET, "/notifications", Value::Null).await;
    assert_eq!((status, list.as_array().map(Vec::len)), (StatusCode::OK, Some(1)));

    assert_eq!(send(&app, Method::DELETE, &format!("/notifications/{id}"), Value::Null).await.0, StatusCode::NO_CONTENT);
    assert_eq!(send(&app, Method::GET, "/notifications", Value::Null).await.1, json!([]));
}

#[tokio::test]
async fn build_failure_is_notified() {
    let hook = capture::start().await;
    let app = common::start().await;
    let (st, s) = (&app.state, &app.state.store);
    s.set_setting(SETTING_PUBLIC_URL, PUBLIC_URL).await.unwrap();
    let mut site = Site { name: "web".into(), domains: vec!["web.test".into()], ..Default::default() };
    s.create_site(&mut site).await.unwrap();
    channel(&app, &["build_failed"], &hook.url()).await;

    let mut b = Build {
        site_id: site.id,
        status: BUILD_QUEUED.into(),
        trigger: TRIGGER_PUSH.into(),
        branch: "main".into(),
        commit_sha: "abc1234def".into(),
        commit_message: "Breaks everything".into(),
        ..Default::default()
    };
    s.create_build(&mut b).await.unwrap();
    s.finish_build(b.id, BUILD_FAILED, "the build exited with code 1", None).await.unwrap();
    st.on_build_finished(b.id).await;
    let ev = next(&hook).await;
    assert_eq!((&ev["event"], &ev["severity"]), (&json!("build_failed"), &json!("error")));
    assert_eq!(ev["title"], format!("Build #{} of web failed", b.id));
    assert_eq!(ev["message"], "abc1234 Breaks everything (main)\nthe build exited with code 1");
    assert_eq!(ev["url"], format!("{PUBLIC_URL}/sites/{}", site.id));

    // A successful build does not reach a channel that only wants failures.
    let mut b2 = Build { site_id: site.id, status: BUILD_QUEUED.into(), trigger: TRIGGER_PUSH.into(), branch: "main".into(), ..Default::default() };
    s.create_build(&mut b2).await.unwrap();
    s.finish_build(b2.id, BUILD_SUCCESS, "", None).await.unwrap();
    st.on_build_finished(b2.id).await;
    quiet(&hook).await;

    // Certificate errors: one per domain per day, however often the ACME manager retries.
    channel(&app, &["cert_error"], &hook.url()).await;
    let nxdomain = "acme: error: 400 :: DNS problem: NXDOMAIN";
    st.on_cert_error(vec!["web.test".into()], nxdomain.into());
    st.on_cert_error(vec!["web.test".into()], nxdomain.into());
    let ev = next(&hook).await;
    assert_eq!((&ev["event"], &ev["title"]), (&json!("cert_error"), &json!("Couldn't obtain the certificate for web.test")));
    assert_eq!(ev["message"], format!("The domain has no DNS record (A/AAAA) pointing to this server.\n\n{nxdomain}"));
    assert_eq!(ev["url"], format!("{PUBLIC_URL}/proxy-hosts"));
    quiet(&hook).await;

    // Through the tracker, as the ACME manager reports them.
    st.start_monitors();
    st.tracker.record_error(&["hook.test".into()], "timeout during connect", Utc::now());
    let ev = next(&hook).await;
    assert_eq!(ev["title"], "Couldn't obtain the certificate for hook.test");
    assert!(ev["message"].as_str().unwrap().starts_with("Let's Encrypt could not reach port 80"), "{ev}");
}

#[tokio::test]
async fn app_and_backup_events() {
    let hook = capture::start().await;
    let app = common::start().await;
    let (st, s) = (&app.state, &app.state.store);
    s.set_setting(SETTING_PUBLIC_URL, PUBLIC_URL).await.unwrap();
    channel(&app, &["build_failed", "build_succeeded", "job_failed", "backup_failed"], &hook.url()).await;
    let mut a = image_app("shop");
    s.create_app(&mut a).await.unwrap();
    let link = format!("{PUBLIC_URL}/apps/{}", a.id);

    let d1 = deployment(s, a.id, "shop-1").await;
    assert!(s.finish_app_deployment(d1, DEPLOY_FAILED, "pull access denied").await.unwrap());
    st.on_app_deploy_finished(d1).await;
    let ev = next(&hook).await;
    assert_eq!((&ev["event"], &ev["severity"], &ev["url"]), (&json!("build_failed"), &json!("error"), &json!(link)));
    assert_eq!(ev["title"], format!("Deployment #{d1} of shop failed"));
    assert_eq!(ev["message"], "nginx:1\npull access denied\nThe previous version is still running.");

    let d2 = deployment(s, a.id, "shop-2").await;
    s.go_live(a.id, d2).await.unwrap();
    st.on_app_deploy_finished(d2).await;
    let ev = next(&hook).await;
    assert_eq!((&ev["event"], &ev["severity"], &ev["title"]), (&json!("build_succeeded"), &json!("success"), &json!("shop deployed")));
    assert_eq!(ev["message"], format!("Deployment #{d2} · nginx:1"));

    let job = AppJob { app_id: a.id, command: "php artisan backup".into(), ..Default::default() };
    st.on_job_failed(&a, &job, 3).await;
    let ev = next(&hook).await;
    assert_eq!((&ev["event"], &ev["title"], &ev["url"]), (&json!("job_failed"), &json!("A scheduled task of shop failed"), &json!(link)));
    assert_eq!(ev["message"], "\"php artisan backup\" exited with code 3.");
    st.on_job_failed(&a, &job, -1).await;
    assert_eq!(next(&hook).await["message"], "\"php artisan backup\" couldn't be run or went over the time limit.");

    let failed = DBBackup { app_id: a.id, status: DB_BACKUP_FAILED.into(), error: "pg_dump: connection refused".into(), ..Default::default() };
    st.on_db_backup_finished(&a, &failed).await;
    let ev = next(&hook).await;
    assert_eq!((&ev["event"], &ev["title"], &ev["url"]), (&json!("backup_failed"), &json!("The shop backup failed"), &json!(link)));
    assert_eq!(ev["message"], "pg_dump: connection refused");
    let ok = DBBackup { status: DB_BACKUP_SUCCESS.into(), ..failed };
    st.on_db_backup_finished(&a, &ok).await;
    quiet(&hook).await;
}

#[tokio::test]
async fn container_watch() {
    let fake = fake_docker::start().await;
    fake.add_image("nginx");
    let hook = capture::start().await;
    let app = common::start_with_docker(&fake).await;
    let (st, s) = (&app.state, &app.state.store);
    channel(&app, &["container_down", "container_recovered"], &hook.url()).await;
    let docker = st.docker.clone().expect("the fake Docker");
    docker.create_container(&ContainerSpec { name: "web".into(), image: "nginx".into(), ..Default::default() }).await.unwrap();
    docker.start_container("web").await.unwrap();
    s.create_proxy_host(&mut docker_host("a.test", "web")).await.unwrap();
    let mut down = HashSet::new();
    st.check_containers(&docker, &mut down).await;
    quiet(&hook).await;

    docker.stop_container("web", Duration::ZERO).await.unwrap();
    // Docker not answering is not the containers' fault.
    let broken = Docker::connect("tcp://127.0.0.1:1").unwrap();
    st.check_containers(&broken, &mut down).await;
    assert!(down.is_empty());
    quiet(&hook).await;

    st.check_containers(&docker, &mut down).await;
    let ev = next(&hook).await;
    assert_eq!((&ev["event"], &ev["severity"], &ev["title"]), (&json!("container_down"), &json!("error"), &json!("Container web is down")));
    assert_eq!(ev["message"], "Container web is \"exited\". It affects: a.test.");
    // Once per outage.
    st.check_containers(&docker, &mut down).await;
    quiet(&hook).await;

    docker.start_container("web").await.unwrap();
    st.check_containers(&docker, &mut down).await;
    let ev = next(&hook).await;
    assert_eq!((&ev["event"], &ev["title"]), (&json!("container_recovered"), &json!("Container web is working again")));
    assert_eq!(ev["message"], "It affects: a.test.");

    s.create_proxy_host(&mut docker_host("b.test", "gone")).await.unwrap();
    st.check_containers(&docker, &mut down).await;
    assert_eq!(next(&hook).await["message"], "Container gone does not exist. It affects: b.test.");

    // An app being deployed and an app on a remote server are skipped.
    let mut shop = App { domains: vec!["shop.test".into()], ..image_app("shop") };
    s.create_app(&mut shop).await.unwrap();
    let live = deployment(s, shop.id, "shop-c").await;
    s.go_live(shop.id, live).await.unwrap();
    let deploying = deployment(s, shop.id, "shop-c2").await;
    s.db().execute_unprepared("INSERT INTO servers (name, token_hash, created_at) VALUES ('remote', 'h', '2026-12-01 10:00:00+00:00')").await.unwrap();
    let mut remote = App { server_id: Some(1), ..image_app("remote") };
    s.create_app(&mut remote).await.unwrap();
    let remote_live = deployment(s, remote.id, "remote-c").await;
    s.go_live(remote.id, remote_live).await.unwrap();
    st.check_containers(&docker, &mut down).await;
    quiet(&hook).await;

    // Once the deployment ends, its container counts.
    assert!(s.finish_app_deployment(deploying, DEPLOY_FAILED, "").await.unwrap());
    st.check_containers(&docker, &mut down).await;
    assert_eq!(next(&hook).await["message"], "Container shop-c does not exist. It affects: app shop, shop.test.");
    quiet(&hook).await;
}

#[tokio::test]
async fn cert_expiry_watch() {
    let hook = capture::start().await;
    let app = common::start().await;
    let (st, s) = (&app.state, &app.state.store);
    channel(&app, &["cert_expiring"], &hook.url()).await;
    let until = Utc::now().timestamp() as u64 + 10 * 86_400 - 3_600;
    let mut params = rcgen::CertificateParams::new(vec!["x.test".to_string()]).unwrap();
    params.not_before = rcgen::date_time_ymd(2020, 1, 1);
    params.not_after = rcgen::date_time_ymd(1970, 1, 1) + Duration::from_secs(until);
    let key = rcgen::KeyPair::generate().unwrap();
    let cert_pem = params.self_signed(&key).unwrap().pem();
    let mut cert = Certificate { name: "x".into(), domains: vec!["x.test".into()], cert_pem, ..Default::default() };
    s.create_certificate(&mut cert).await.unwrap();
    s.create_proxy_host(&mut ProxyHost { ssl: true, ..docker_host("x.test", "web") }).await.unwrap();

    st.check_certificates().await;
    let ev = next(&hook).await;
    assert_eq!((&ev["event"], &ev["severity"]), (&json!("cert_expiring"), &json!("warning")));
    assert_eq!(ev["title"], "The certificate for x.test expires in 9 days");
    assert_eq!(ev["message"], "Dockfly should have renewed it: renewal is failing.");
    // Once a day.
    st.check_certificates().await;
    quiet(&hook).await;
}

#[tokio::test]
async fn panel_link_needs_public_url() {
    let hook = capture::start().await;
    let app = common::start().await;
    let st = &app.state;
    assert_eq!(st.panel_link("/apps/7").await, "");
    channel(&app, &["backup_failed"], &hook.url()).await;
    let a = App { id: 7, name: "db".into(), ..Default::default() };
    let failed = DBBackup { status: DB_BACKUP_FAILED.into(), error: "boom".into(), ..Default::default() };
    st.on_db_backup_finished(&a, &failed).await;
    let ev = next(&hook).await;
    assert!(ev.get("url").is_none(), "{ev}");

    st.store.set_setting(SETTING_PUBLIC_URL, "https://d.example").await.unwrap();
    assert_eq!(st.panel_link("/apps/7").await, "https://d.example/apps/7");
}
