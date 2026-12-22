//! Backup storage settings (`/backup-storage`) against a local S3 server, and the database backups
//! that go through it. Nothing here contacts a real S3. Go's `TestBackupStorageSettings`.

mod common;

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::fake_docker::{self, frame};
use dockfly::store::{
    APP_SOURCE_IMAGE, App, AppDeployment, DB_BACKUP_RUNNING, DB_BACKUP_SUCCESS, DBBackup, DEPLOY_QUEUED, Store, TRIGGER_PUSH,
};
use reqwest::{Client, Method};
use serde_json::{Value, json};

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;
const MASK: &str = "••••••••";

/// A local S3: records `METHOD /path`, keeps the objects and refuses the access key `MALA`.
#[derive(Default)]
struct FakeS3 {
    seen: Mutex<Vec<String>>,
    objects: Mutex<HashMap<String, Vec<u8>>>,
}

impl FakeS3 {
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

async fn s3_server() -> (String, Arc<FakeS3>) {
    let state = Arc::new(FakeS3::default());
    let st = state.clone();
    let app = Router::new().fallback(move |req: Request| {
        let st = st.clone();
        async move {
            let (parts, body) = req.into_parts();
            let path = parts.uri.path().to_string();
            st.seen.lock().unwrap().push(format!("{} {path}", parts.method));
            let auth = parts.headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
            let reply = |status: u16, body: Vec<u8>| Response::builder().status(status).body(Body::from(body)).unwrap();
            if auth.contains("Credential=MALA/") {
                return reply(403, b"<Error><Code>InvalidAccessKeyId</Code></Error>".to_vec());
            }
            match parts.method.as_str() {
                "PUT" => {
                    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                    st.objects.lock().unwrap().insert(path, bytes.to_vec());
                    reply(200, vec![])
                }
                "GET" => match st.objects.lock().unwrap().get(&path) {
                    Some(o) => reply(200, o.clone()),
                    None => reply(404, vec![]),
                },
                _ => {
                    st.objects.lock().unwrap().remove(&path);
                    reply(204, vec![])
                }
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), state)
}

fn cfg(endpoint: &str, key: &str, secret: &str) -> Value {
    json!({"type": "s3", "endpoint": format!("{endpoint}/"), "region": "auto", "bucket": "backups", "prefix": "/dockfly/",
           "access_key": key, "secret_key": secret})
}

async fn send(c: &Client, app: &common::TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    let mut r = c.request(m, format!("{}/api{path}", app.base));
    if !body.is_null() {
        r = r.json(&body);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn started() -> common::TestApp {
    let app = common::start().await;
    let r = app.client.post(format!("{}/api/setup", app.base)).header("content-type", "application/json").body(ADMIN).send().await.unwrap();
    assert_eq!(r.status(), 201);
    app
}

/// What the `backup_storage` setting holds, opened.
async fn stored(app: &common::TestApp) -> String {
    let raw = app.state.store.get_setting("backup_storage").await.unwrap();
    String::from_utf8(app.state.secrets.open(&STANDARD.decode(raw).unwrap()).unwrap()).unwrap()
}

#[tokio::test]
async fn backup_storage_settings() {
    let (s3, seen) = s3_server().await;
    let app = started().await;
    let c = &app.client;

    let (_, body) = send(c, &app, Method::GET, "/backup-storage", Value::Null).await;
    assert_eq!(body["config"]["type"], "local");
    assert!(body["location"].as_str().unwrap().ends_with("/db-backups"), "{body}");

    let (code, body) = send(c, &app, Method::PUT, "/backup-storage", cfg(&s3, "MALA", "x")).await;
    assert_eq!((code, body["code"].as_str()), (400, Some("backup_storage_write_failed")), "{body}");
    assert!(body["params"]["detail"].as_str().unwrap().contains("InvalidAccessKeyId"), "{body}");
    let ftp = json!({"type": "s3", "endpoint": "ftp://x", "bucket": "b", "access_key": "a", "secret_key": "s"});
    let (code, body) = send(c, &app, Method::PUT, "/backup-storage", ftp).await;
    assert_eq!((code, body["code"].as_str()), (400, Some("backup_storage_endpoint_invalid")));
    let (code, body) = send(c, &app, Method::PUT, "/backup-storage", json!({"type": "s3", "endpoint": s3, "bucket": "b"})).await;
    assert_eq!((code, body["code"].as_str()), (400, Some("backup_storage_missing_credentials")));
    let (code, body) = send(c, &app, Method::PUT, "/backup-storage", json!({"type": "ftp"})).await;
    assert_eq!((code, body["code"].as_str()), (400, Some("backup_storage_type_unknown")));

    let (code, body) = send(c, &app, Method::PUT, "/backup-storage", cfg(&s3, "AK", "s3-secret")).await;
    assert_eq!((code, body["location"].as_str()), (200, Some("s3://backups/dockfly")), "{body}");
    let seen = seen.seen();
    assert!(seen.contains(&"PUT /backups/dockfly/.dockfly-check".to_string()), "{seen:?}");
    assert!(seen.contains(&"DELETE /backups/dockfly/.dockfly-check".to_string()), "{seen:?}");
    assert_eq!(body["config"]["secret_key"], MASK);

    // Saving with the masked key keeps the stored one.
    let (code, _) = send(c, &app, Method::PUT, "/backup-storage", cfg(&s3, "AK", MASK)).await;
    assert_eq!(code, 200);
    assert!(stored(&app).await.contains(r#""secret_key":"s3-secret""#));

    // Back to the local folder.
    let (_, body) = send(c, &app, Method::PUT, "/backup-storage", json!({"type": "local", "bucket": "ignored"})).await;
    assert_eq!((body["config"]["type"].as_str(), body["config"]["bucket"].as_str()), (Some("local"), Some("")));
}

#[tokio::test]
async fn storage_secret_is_masked() {
    let (s3, _) = s3_server().await;
    let app = started().await;
    let c = &app.client;
    let secret = "very-secret-key-123";

    // A refused save answers nothing of the key.
    let (_, bad) = send(c, &app, Method::PUT, "/backup-storage", cfg(&s3, "MALA", secret)).await;
    assert!(!bad.to_string().contains(secret), "{bad}");
    let (code, saved) = send(c, &app, Method::PUT, "/backup-storage", cfg(&s3, "AK", secret)).await;
    assert_eq!(code, 200);
    let (_, got) = send(c, &app, Method::GET, "/backup-storage", Value::Null).await;
    for v in [&saved, &got] {
        assert!(!v.to_string().contains(secret), "{v}");
        assert_eq!(v["config"]["secret_key"], MASK);
    }

    // The setting is base64 of sealed JSON, in Go's key order, and not readable as it is.
    let raw = app.state.store.get_setting("backup_storage").await.unwrap();
    assert!(!raw.contains(secret) && !String::from_utf8_lossy(&STANDARD.decode(&raw).unwrap()).contains(secret));
    let want = format!(
        r#"{{"type":"s3","endpoint":"{s3}","region":"auto","bucket":"backups","prefix":"dockfly","access_key":"AK","secret_key":"{secret}"}}"#
    );
    assert_eq!(stored(&app).await, want);

    // What Go sealed for that configuration opens (same format and key order), and the masked
    // save keeps its key.
    let go_sealed = STANDARD.encode(app.state.secrets.seal(
        br#"{"type":"s3","endpoint":"http://127.0.0.1:1","region":"","bucket":"b","prefix":"p","access_key":"AK","secret_key":"from-go"}"#,
    ));
    app.state.store.set_setting("backup_storage", &go_sealed).await.unwrap();
    let (_, got) = send(c, &app, Method::GET, "/backup-storage", Value::Null).await;
    assert_eq!((got["location"].as_str(), got["config"]["secret_key"].as_str()), (Some("s3://b/p"), Some(MASK)));
    assert!(!got.to_string().contains("from-go"));
}

fn dump() -> Vec<u8> {
    let mut state = 12345u32;
    (0..2000)
        .map(|_| {
            state = state.wrapping_mul(1103515245).wrapping_add(12345);
            (state >> 16) as u8
        })
        .collect()
}

/// An app whose live deployment runs in `container` (as tests/db_backups.rs does).
async fn deploy(s: &Store, name: &str, image: &str, container: &str) -> App {
    let mut a = App { name: name.into(), source: APP_SOURCE_IMAGE.into(), image: image.into(), ..Default::default() };
    s.create_app(&mut a).await.unwrap();
    let mut d = AppDeployment { app_id: a.id, status: DEPLOY_QUEUED.into(), trigger: TRIGGER_PUSH.into(), ..Default::default() };
    s.create_app_deployment(&mut d).await.unwrap();
    d.container = container.into();
    s.update_app_deployment(&d).await.unwrap();
    assert!(s.start_app_deployment(d.id).await.unwrap());
    s.go_live(a.id, d.id).await.unwrap();
    s.get_app(a.id).await.unwrap().unwrap()
}

#[tokio::test]
async fn db_backup_goes_to_s3() {
    let (s3, fake_s3) = s3_server().await;
    let fake = fake_docker::start().await;
    fake.set_exec_output(frame(1, &dump()));
    fake.add_image("alpine:3");
    let app = common::start_with_docker(&fake).await;
    let r = app.client.post(format!("{}/api/setup", app.base)).header("content-type", "application/json").body(ADMIN).send().await.unwrap();
    assert_eq!(r.status(), 201);
    let c = &app.client;
    let (code, _) = send(c, &app, Method::PUT, "/backup-storage", cfg(&s3, "AK", "SK")).await;
    assert_eq!(code, 200);

    let docker = app.state.docker.clone().expect("Docker is on");
    let spec = dockfly::docker::ContainerSpec { name: "dockfly-app-pg-1".into(), image: "alpine:3".into(), ..Default::default() };
    docker.create_container(&spec).await.unwrap();
    let pg = deploy(&app.state.store, "pg", "postgres:17", "dockfly-app-pg-1").await;

    let base = format!("/apps/{}/backups", pg.id);
    let (code, body) = send(c, &app, Method::POST, &base, Value::Null).await;
    assert_eq!(code, 202, "{body}");
    let id = body["id"].as_i64().unwrap();
    let mut b: DBBackup;
    let mut tries = 0;
    loop {
        b = app.state.store.get_db_backup(pg.id, id).await.unwrap().unwrap();
        tries += 1;
        if b.status != DB_BACKUP_RUNNING || tries > 1000 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!((b.status.as_str(), b.error.as_str()), (DB_BACKUP_SUCCESS, ""), "{b:?}");
    assert_eq!(b.location, "s3://backups/dockfly");
    assert!(b.object_key.starts_with("pg/") && b.object_key.ends_with(".sql.gz"), "{}", b.object_key);

    // PUT to <prefix>/<key>, with the gzip of the dump.
    let path = format!("/backups/dockfly/{}", b.object_key);
    let object = fake_s3.objects.lock().unwrap().get(&path).cloned().expect("the object was uploaded");
    assert_eq!(object.len() as i64, b.size);
    let mut plain = Vec::new();
    flate2::read::GzDecoder::new(&object[..]).read_to_end(&mut plain).unwrap();
    assert_eq!(plain, dump());

    // The download GETs it back.
    let res = c.get(format!("{}/api{base}/{id}/download", app.base)).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.bytes().await.unwrap().to_vec(), object);
    assert!(fake_s3.seen().contains(&format!("GET {path}")), "{:?}", fake_s3.seen());

    // The list says where it is.
    let (_, list) = send(c, &app, Method::GET, &base, Value::Null).await;
    assert_eq!(list["location"], "s3://backups/dockfly");

    // Deleting it DELETEs the object.
    let (code, _) = send(c, &app, Method::DELETE, &format!("{base}/{id}"), Value::Null).await;
    assert_eq!(code, 204);
    assert!(fake_s3.seen().contains(&format!("DELETE {path}")));
    assert!(fake_s3.objects.lock().unwrap().get(&path).is_none());
}

/// One plain HTTP request to the proxy; the status.
async fn http(port: u16, host: &str, path: &str) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    String::from_utf8_lossy(&raw).split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// An upstream that answers 404 to `/missing` and 200 to anything else.
async fn upstream() -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let status = if String::from_utf8_lossy(&buf[..n]).starts_with("GET /missing") { "404 Not Found" } else { "200 OK" };
                let _ = s.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").as_bytes()).await;
            });
        }
    });
    port
}

#[tokio::test]
async fn proxy_meters_each_routed_request() {
    let app = common::start_configured(|c| c.proxy = true).await;
    let r = app.client.post(format!("{}/api/setup", app.base)).header("content-type", "application/json").body(ADMIN).send().await.unwrap();
    assert_eq!(r.status(), 201);
    let c = &app.client;
    let up = upstream().await;
    let host = |domain: &str, list: Value| {
        json!({"domains": [domain], "target_type": "external", "forward_scheme": "http", "forward_host": "127.0.0.1",
               "forward_port": up, "access_list_id": list})
    };
    send(c, &app, Method::POST, "/access-lists", json!({"name": "team", "users": [{"username": "ana", "password": "secret1"}]})).await;
    assert_eq!(send(c, &app, Method::POST, "/proxy-hosts", host("one.test", Value::Null)).await.0, 201);
    assert_eq!(send(c, &app, Method::POST, "/proxy-hosts", host("two.test", json!(1))).await.0, 201);
    let (code, body) = send(c, &app, Method::POST, "/redirects", json!({"domains": ["old.test"], "target": "https://new.test"})).await;
    assert_eq!(code, 201, "{body}");

    let port = app.http_port;
    assert_eq!(http(port, "one.test", "/").await, 200);
    assert_eq!(http(port, "one.test", "/").await, 200);
    assert_eq!(http(port, "one.test", "/missing").await, 404);
    assert_eq!(http(port, "old.test", "/").await, 301);
    assert_eq!(http(port, "two.test", "/").await, 401);
    // Not counted: an ACME challenge and an unknown host (no router matched).
    assert_eq!(http(port, "one.test", "/.well-known/acme-challenge/nope").await, 404);
    assert_eq!(http(port, "nobody.test", "/").await, 404);

    // `logging` runs after the client has its answer: collect until all six are in.
    let mut got: HashMap<String, (i64, i64)> = HashMap::new();
    for _ in 0..100 {
        dockfly::traffic::collect(&app.state.meter, &app.state.store, chrono::Utc::now()).await.unwrap();
        got.clear();
        for r in app.state.store.traffic("", 0).await.unwrap() {
            let e = got.entry(r.owner).or_default();
            e.0 += r.requests;
            e.1 += r.s4xx;
        }
        if got.values().map(|v| v.0).sum::<i64>() >= 6 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let want: HashMap<String, (i64, i64)> =
        [("ph-1", (3, 1)), ("rd-1", (1, 0)), ("ph-2", (1, 1))].into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    assert_eq!(got, want);
}

#[tokio::test]
async fn traffic_api() {
    let app = started().await;
    let c = &app.client;
    let now_min = chrono::Utc::now().timestamp() / 60;
    let row = |owner: &str, minute: i64, requests: i64| dockfly::store::TrafficMinute {
        owner: owner.into(),
        minute,
        requests,
        s4xx: 1,
        s5xx: 0,
        duration_sum: 0.5,
        buckets: vec![requests as f64; 12],
    };
    app.state.store.add_traffic(vec![row("ph-1", now_min - 10, 10), row("site-2", now_min - 3, 4)]).await.unwrap();

    let at = |p: &Value| chrono::DateTime::parse_from_rfc3339(p["t"].as_str().unwrap()).unwrap().timestamp();
    for (range, n, step) in [("1h", 60, 60), ("24h", 48, 1800), ("7d", 42, 14400)] {
        let (code, body) = send(c, &app, Method::GET, &format!("/traffic/ph-1?range={range}"), Value::Null).await;
        assert_eq!(code, 200, "{range}: {body}");
        let points = body["points"].as_array().unwrap();
        assert_eq!((points.len(), body["step_seconds"].as_i64()), (n, Some(step)), "{range}");
        assert!(points.iter().all(|p| at(p) % step == 0), "{range}: points start on a multiple of the step");
        let with: Vec<&Value> = points.iter().filter(|p| p["requests"] != 0).collect();
        assert_eq!(with.len(), 1, "{range}");
        let t = at(with[0]);
        let minute_secs = (now_min - 10) * 60;
        assert!(t <= minute_secs && minute_secs < t + step, "{range}: the row is in its point");
        assert_eq!((with[0]["requests"].as_i64(), body["totals"]["requests"].as_i64(), body["totals"]["s4xx"].as_i64()), (Some(10), Some(10), Some(1)));
    }
    // 24h is the default.
    let (_, body) = send(c, &app, Method::GET, "/traffic/ph-1", Value::Null).await;
    assert_eq!(body["points"].as_array().unwrap().len(), 48);

    let (code, body) = send(c, &app, Method::GET, "/traffic/x-1", Value::Null).await;
    assert_eq!((code, body["code"].as_str()), (400, Some("traffic_invalid_owner")));
    let (code, body) = send(c, &app, Method::GET, "/traffic/ph-1?range=2h", Value::Null).await;
    assert_eq!((code, body["code"].as_str()), (400, Some("traffic_invalid_range")));

    let (code, all) = send(c, &app, Method::GET, "/traffic", Value::Null).await;
    assert_eq!(code, 200);
    assert_eq!(all.as_object().unwrap().len(), 2, "{all}");
    assert_eq!((all["ph-1"]["requests"].as_i64(), all["site-2"]["requests"].as_i64()), (Some(10), Some(4)));
    assert_eq!(all["ph-1"]["spark"].as_array().unwrap().len(), 24);

    // A viewer can read both.
    let (_, t) = send(c, &app, Method::POST, "/tokens", json!({"name": "ro", "role": "viewer"})).await;
    let bearer = format!("Bearer {}", t["token"].as_str().unwrap());
    for path in ["/traffic", "/traffic/ph-1?range=1h"] {
        let r = Client::new().get(format!("{}/api{path}", app.base)).header("authorization", &bearer).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{path}");
    }
}
