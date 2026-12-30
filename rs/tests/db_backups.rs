//! Database backups: the API, the manager and the storage, against the fake Docker (and, gated,
//! real databases). Go's `dbbackup_test.go` and the backup handlers.

mod common;

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use chrono::Utc;
use common::fake_docker::{self, FakeDocker, frame};
use dockfly::dbbackup::{self, Manager};
use dockfly::docker::{ContainerSpec, Docker};
use dockfly::objstore;
use dockfly::store::{
    APP_SOURCE_COMPOSE, APP_SOURCE_IMAGE, App, AppDeployment, DB_BACKUP_FAILED, DB_BACKUP_RUNNING, DB_BACKUP_SUCCESS,
    DBBackup, DBBackupPolicy, DEPLOY_QUEUED, Store, TRIGGER_PUSH,
};
use futures_util::FutureExt;
use reqwest::{Client, Method, Response};
use sea_orm::ConnectionTrait;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;

/// A dump the compressor cannot shrink below the 64-byte minimum.
fn dump() -> Vec<u8> {
    let mut state = 12345u32;
    (0..2000)
        .map(|_| {
            state = state.wrapping_mul(1103515245).wrapping_add(12345);
            (state >> 16) as u8
        })
        .collect()
}

fn gunzip(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(raw).read_to_end(&mut out).unwrap();
    out
}

struct Env {
    app: common::TestApp,
    fake: FakeDocker,
    client: Client,
}

impl Env {
    async fn new() -> Env {
        let fake = fake_docker::start().await;
        fake.set_exec_output(frame(1, &dump()));
        let app = common::start_with_docker(&fake).await;
        let client = login(&app).await;
        Env { app, fake, client }
    }

    fn manager(&self) -> &Arc<Manager> {
        self.app.state.db_backups.as_ref().expect("Docker is on")
    }

    fn store(&self) -> &Store {
        &self.app.state.store
    }

    fn backups_dir(&self) -> PathBuf {
        self.app.dir.path().join("db-backups")
    }

    async fn send(&self, method: Method, path: &str, body: Value) -> (u16, Value) {
        let res = self.request(method, path, body).await;
        let status = res.status().as_u16();
        (status, res.json().await.unwrap_or(Value::Null))
    }

    async fn request(&self, method: Method, path: &str, body: Value) -> Response {
        let mut r = self.client.request(method, format!("{}/api{path}", self.app.base));
        if !body.is_null() {
            r = r.json(&body);
        }
        r.send().await.unwrap()
    }

    /// An app from `image` with a running container in the fake Docker.
    async fn db_app(&self, name: &str, image: &str) -> App {
        self.fake.add_image("alpine:3");
        let docker = self.app.state.docker.clone().expect("Docker is on");
        let container = format!("dockfly-app-{name}-1");
        let spec = ContainerSpec { name: container.clone(), image: "alpine:3".into(), ..Default::default() };
        docker.create_container(&spec).await.unwrap();
        deploy(self.store(), name, image, &container).await
    }

    /// Waits until the backup stops running.
    async fn finished(&self, app_id: i64, id: i64) -> DBBackup {
        for _ in 0..1000 {
            let b = self.store().get_db_backup(app_id, id).await.unwrap().unwrap();
            if b.status != DB_BACKUP_RUNNING {
                return b;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("backup {id} never finished");
    }

    /// Starts a backup through the API and waits for its end.
    async fn backup(&self, app_id: i64) -> DBBackup {
        let (status, body) = self.send(Method::POST, &format!("/apps/{app_id}/backups"), Value::Null).await;
        assert_eq!(status, 202, "{body}");
        self.finished(app_id, body["id"].as_i64().unwrap()).await
    }

    fn tmp_files(&self) -> Vec<PathBuf> {
        let Ok(dir) = std::fs::read_dir(self.app.dir.path().join("tmp")) else { return vec![] };
        dir.map(|e| e.unwrap().path()).filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("dbbackup-")).collect()
    }
}

async fn login(app: &common::TestApp) -> Client {
    let c = Client::builder().cookie_store(true).build().unwrap();
    let r = c
        .post(format!("{}/api/setup", app.base))
        .header("content-type", "application/json")
        .body(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    c
}

/// An app whose live deployment runs in `container`.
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

async fn wait_for(what: &str, mut done: impl AsyncFnMut() -> bool) {
    for _ in 0..1000 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Only the real databases: gated like Go's, and it never runs without `DOCKFLY_DOCKER_TESTS=1`.
struct DbCase {
    engine: &'static str,
    image: &'static str,
    env: &'static [&'static str],
    write: &'static [&'static str],
    read: &'static [&'static str],
    wipe: &'static [&'static str],
}

const CASES: &[DbCase] = &[
    DbCase {
        engine: "postgres",
        image: "postgres:17-alpine",
        env: &["POSTGRES_PASSWORD=secret", "POSTGRES_USER=app", "POSTGRES_DB=app"],
        write: &["psql", "-U", "app", "-d", "app", "-c", "CREATE TABLE notes (t text); INSERT INTO notes VALUES ('hello from postgres')"],
        read: &["psql", "-U", "app", "-d", "app", "-tAc", "SELECT t FROM notes"],
        wipe: &["psql", "-U", "app", "-d", "app", "-c", "DROP TABLE notes"],
    },
    DbCase {
        engine: "mysql",
        image: "mysql:8.4",
        env: &["MYSQL_ROOT_PASSWORD=secret", "MYSQL_DATABASE=app"],
        write: &["mysql", "-uroot", "-psecret", "app", "-e", "CREATE TABLE notes (t text); INSERT INTO notes VALUES ('hello from mysql')"],
        read: &["mysql", "-uroot", "-psecret", "app", "-N", "-e", "SELECT t FROM notes"],
        wipe: &["mysql", "-uroot", "-psecret", "app", "-e", "DROP TABLE notes"],
    },
    DbCase {
        engine: "mysql",
        image: "mariadb:11",
        env: &["MARIADB_ROOT_PASSWORD=secret", "MARIADB_DATABASE=app"],
        write: &["mariadb", "-uroot", "-psecret", "app", "-e", "CREATE TABLE notes (t text); INSERT INTO notes VALUES ('hello from mariadb')"],
        read: &["mariadb", "-uroot", "-psecret", "app", "-N", "-e", "SELECT t FROM notes"],
        wipe: &["mariadb", "-uroot", "-psecret", "app", "-e", "DROP TABLE notes"],
    },
    DbCase {
        engine: "redis",
        image: "redis:7-alpine",
        env: &[],
        write: &["redis-cli", "SET", "note", "hello from redis"],
        read: &["redis-cli", "GET", "note"],
        wipe: &[],
    },
];

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn backup_and_restore() {
    if std::env::var("DOCKFLY_DOCKER_TESTS").map_or(true, |v| v != "1") {
        return;
    }
    let docker = Docker::connect(&dockfly::config::Config::default().docker_socket).unwrap();
    if !docker.available().await {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("t.db")).await.unwrap());
    let backups = dir.path().join("backups");
    let local: Arc<dyn objstore::Store> = Arc::new(objstore::Local { dir: backups.clone() });
    let manager = Arc::new(Manager::new(
        store.clone(),
        Arc::new({
            let docker = docker.clone();
            move |_: &App| Some(docker.clone())
        }),
        Arc::new(move || {
            let local = local.clone();
            async move { Ok::<_, anyhow::Error>(local) }.boxed()
        }),
        dir.path().join("tmp"),
    ));

    for case in CASES {
        if !docker.image_exists(case.image).await.unwrap() {
            docker.pull_image(case.image, &mut std::io::sink()).await.unwrap();
        }
        let name = format!("dockfly-test-db-{}-{}", case.engine, Utc::now().timestamp_nanos_opt().unwrap());
        let spec = ContainerSpec {
            name: name.clone(),
            image: case.image.into(),
            env: strings(case.env),
            keep_caps: true,
            ..Default::default()
        };
        let id = docker.create_container(&spec).await.unwrap();
        docker.start_container(&id).await.unwrap();
        let exec = async |cmd: &[&str]| {
            let mut out = Vec::new();
            let code = docker.exec_stream(&id, &strings(cmd), None::<tokio::io::Empty>, &mut out, &mut tokio::io::sink()).await.unwrap();
            (String::from_utf8_lossy(&out).trim().to_string(), code)
        };
        // The images start twice while they initialize: wait until they accept connections.
        let mut tries = 0;
        while exec(case.write).await.1 != 0 {
            tries += 1;
            assert!(tries < 120, "{} did not start", case.image);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let want = exec(case.read).await.0;
        assert!(want.starts_with("hello from"), "written value: {want:?}");

        let mut app = App { name: format!("{}-{}", case.engine, case.image.replace([':', '/', '.'], "-")), source: APP_SOURCE_IMAGE.into(), image: case.image.into(), ..Default::default() };
        store.create_app(&mut app).await.unwrap();
        let mut d = AppDeployment { app_id: app.id, status: DEPLOY_QUEUED.into(), container: name.clone(), ..Default::default() };
        store.create_app_deployment(&mut d).await.unwrap();
        store.update_app_deployment(&d).await.unwrap();
        store.start_app_deployment(d.id).await.unwrap();
        store.go_live(app.id, d.id).await.unwrap();
        let app = store.get_app(app.id).await.unwrap().unwrap();

        let b = manager.start(&app, "manual").await.unwrap();
        assert!(matches!(manager.start(&app, "manual").await, Err(dbbackup::StartError::Busy)), "two backups at once");
        let mut b = b;
        while b.status == DB_BACKUP_RUNNING {
            tokio::time::sleep(Duration::from_millis(300)).await;
            b = store.get_db_backup(app.id, b.id).await.unwrap().unwrap();
        }
        assert!(b.status == DB_BACKUP_SUCCESS && b.size >= 64 && b.location == backups.display().to_string(), "{b:?}");

        if !dbbackup::can_restore(case.engine) {
            drop(manager.open(&b).await.unwrap());
        } else {
            exec(case.wipe).await;
            assert_ne!(exec(case.read).await.0, want, "the value should have been deleted");
            manager.restore(&app, &b).await.unwrap();
            assert_eq!(exec(case.read).await.0, want, "after restoring");
            // Before restoring, whatever was there got backed up.
            let list = store.list_db_backups(app.id).await.unwrap();
            assert!(list.len() == 2 && list[0].status == DB_BACKUP_SUCCESS, "the backup taken before the restore is missing: {list:?}");
            // A backup cut off halfway is not taken as restored.
            let path = backups.join(&b.object_key);
            let raw = std::fs::read(&path).unwrap();
            std::fs::write(&path, &raw[..raw.len() / 2]).unwrap();
            assert!(manager.restore(&app, &b).await.is_err(), "restoring a truncated backup must fail");
        }
        docker.remove_container(&id).await.unwrap();
    }
}

#[tokio::test]
async fn api_without_docker() {
    // Never the machine's Docker, even with DOCKFLY_DOCKER_TESTS=1.
    let app = common::start_configured(|c| c.docker_socket = "/nonexistent/docker.sock".into()).await;
    let c = login(&app).await;
    let mut a = App { name: "db".into(), source: APP_SOURCE_IMAGE.into(), image: "postgres:17".into(), ..Default::default() };
    app.state.store.create_app(&mut a).await.unwrap();
    let mut compose = App { name: "stack".into(), source: APP_SOURCE_COMPOSE.into(), image: "postgres:17".into(), ..Default::default() };
    app.state.store.create_app(&mut compose).await.unwrap();
    let call = async |method: Method, path: &str, body: Value| {
        let mut r = c.request(method, format!("{}/api{path}", app.base));
        if !body.is_null() {
            r = r.json(&body);
        }
        let r = r.send().await.unwrap();
        (r.status().as_u16(), r.json::<Value>().await.unwrap_or(Value::Null))
    };

    let (status, body) = call(Method::GET, &format!("/apps/{}/backups", a.id), Value::Null).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["engine"], "postgres");
    assert_eq!(body["can_restore"], true);
    assert_eq!(body["policy"]["enabled"], false);
    assert_eq!((body["policy"]["interval_hours"].as_i64(), body["policy"]["keep"].as_i64()), (Some(24), Some(7)));
    assert_eq!(body["backups"], json!([]));
    assert_eq!(body["location"], app.dir.path().join("db-backups").display().to_string());
    // A Compose app has no backups, whatever its image.
    let (_, body) = call(Method::GET, &format!("/apps/{}/backups", compose.id), Value::Null).await;
    assert_eq!((body["engine"].as_str(), body["can_restore"].as_bool()), (Some(""), Some(false)));

    for (method, path, body) in [
        (Method::PUT, "/apps/1/backups/policy", json!({"enabled": true, "interval_hours": 24, "keep": 7})),
        (Method::POST, "/apps/1/backups", Value::Null),
        (Method::GET, "/apps/1/backups/1/download", Value::Null),
        (Method::POST, "/apps/1/backups/1/restore", Value::Null),
        (Method::DELETE, "/apps/1/backups/1", Value::Null),
    ] {
        let (status, res) = call(method.clone(), path, body).await;
        assert_eq!((status, res["code"].as_str()), (503, Some("db_backups_docker_unavailable")), "{method} {path}: {res}");
    }
}

#[tokio::test]
async fn api_checks() {
    let env = Env::new().await;
    let db = env.db_app("db", "postgres:17").await;
    let web = env.db_app("web", "nginx:alpine").await;
    let mut stack = App { name: "stack".into(), source: APP_SOURCE_COMPOSE.into(), image: "postgres:17".into(), ..Default::default() };
    env.store().create_app(&mut stack).await.unwrap();

    // Not a database, or a Compose project: nothing to back up.
    for id in [web.id, stack.id] {
        for (method, path, body) in [
            (Method::PUT, format!("/apps/{id}/backups/policy"), json!({"enabled": true, "interval_hours": 24, "keep": 7})),
            (Method::POST, format!("/apps/{id}/backups"), Value::Null),
        ] {
            let (status, res) = env.send(method.clone(), &path, body).await;
            assert_eq!((status, res["code"].as_str()), (400, Some("db_backup_unsupported")), "{method} {path}: {res}");
        }
    }
    let (status, res) = env.send(Method::GET, "/apps/999/backups", Value::Null).await;
    assert_eq!((status, res["code"].as_str()), (404, Some("app_not_found")));
    let (status, res) = env.send(Method::GET, "/apps/abc/backups", Value::Null).await;
    assert_eq!((status, res["code"].as_str()), (400, Some("invalid_id")));
    let (status, res) = env.send(Method::GET, &format!("/apps/{}/backups/abc/download", db.id), Value::Null).await;
    assert_eq!((status, res["code"].as_str()), (400, Some("db_backup_invalid_id")));
    let (status, res) = env.send(Method::DELETE, &format!("/apps/{}/backups/99", db.id), Value::Null).await;
    assert_eq!((status, res["code"].as_str()), (404, Some("db_backup_not_found")));

    // Policy bounds: 1..=720 hours, keep 1..=365.
    let policy = |hours: i64, keep: i64| json!({"enabled": true, "interval_hours": hours, "keep": keep});
    for (hours, keep) in [(0, 7), (721, 7), (24, 0), (24, 366), (-1, 7)] {
        let (status, res) = env.send(Method::PUT, &format!("/apps/{}/backups/policy", db.id), policy(hours, keep)).await;
        assert_eq!((status, res["code"].as_str()), (400, Some("db_backup_policy_invalid")), "{hours} {keep}: {res}");
    }
    for (hours, keep) in [(1, 1), (720, 365)] {
        let (status, res) = env.send(Method::PUT, &format!("/apps/{}/backups/policy", db.id), policy(hours, keep)).await;
        assert_eq!(status, 200, "{res}");
        assert_eq!((res["app_id"].as_i64(), res["interval_hours"].as_i64(), res["keep"].as_i64()), (Some(db.id), Some(hours), Some(keep)));
    }
    let (_, res) = env.send(Method::GET, &format!("/apps/{}/backups", db.id), Value::Null).await;
    assert_eq!((res["policy"]["enabled"].as_bool(), res["policy"]["interval_hours"].as_i64()), (Some(true), Some(720)));

    // Go's decoder refuses unknown fields; the app is checked before the body.
    let (status, res) = env.send(Method::PUT, &format!("/apps/{}/backups/policy", db.id), json!({"enabled": true, "interval_hours": 24, "keep": 7, "extra": 1})).await;
    assert_eq!((status, res["code"].as_str()), (400, Some("invalid_json")), "{res}");
    let (status, res) = env.send(Method::PUT, &format!("/apps/{}/backups/policy", db.id), json!({"enabled": true, "interval_hours": 24, "keep": 7, "app_id": 1, "updated_at": "x"})).await;
    assert_eq!(status, 200, "{res}");
    let (status, res) = env.send(Method::PUT, "/apps/999/backups/policy", json!({"extra": 1})).await;
    assert_eq!((status, res["code"].as_str()), (404, Some("app_not_found")));
    let (status, res) = env.send(Method::PUT, &format!("/apps/{}/backups/policy", web.id), json!({"extra": 1})).await;
    assert_eq!((status, res["code"].as_str()), (400, Some("db_backup_unsupported")));

    // A stopped database cannot be backed up.
    env.store().set_app_stopped(db.id, true).await.unwrap();
    let (status, res) = env.send(Method::POST, &format!("/apps/{}/backups", db.id), Value::Null).await;
    assert_eq!(status, 400, "{res}");
    assert_eq!(res["error"], "the database is not running");
}

#[tokio::test]
async fn backup_storage_setting() {
    let app = common::start().await;
    let st = &app.state;
    assert_eq!(st.backup_storage().await.unwrap().describe(), app.dir.path().join("db-backups").display().to_string());
    // Sealed like Go writes it.
    let seal = |json: &str| base64::engine::general_purpose::STANDARD.encode(st.secrets.seal(json.as_bytes()));
    st.store.set_setting("backup_storage", &seal(r#"{"type":"local"}"#)).await.unwrap();
    assert!(st.backup_storage().await.is_ok());
    st.store.set_setting("backup_storage", &seal(r#"{"type":"s3","bucket":"b","secret_key":"hunter2"}"#)).await.unwrap();
    assert_eq!(st.backup_storage().await.unwrap().describe(), "s3://b");
    st.store.set_setting("backup_storage", "not base64 !").await.unwrap();
    assert!(st.backup_storage().await.is_err());
}

#[tokio::test]
async fn backup_flow() {
    let env = Env::new().await;
    let app = env.db_app("db", "postgres:17").await;
    let base = format!("/apps/{}/backups", app.id);

    let (status, body) = env.send(Method::POST, &base, Value::Null).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!((body["status"].as_str(), body["engine"].as_str(), body["trigger"].as_str()), (Some("running"), Some("postgres"), Some("manual")));
    assert_eq!(body["finished_at"], Value::Null);
    let id = body["id"].as_i64().unwrap();
    let b = env.finished(app.id, id).await;
    assert_eq!((b.status.as_str(), b.error.as_str()), (DB_BACKUP_SUCCESS, ""), "{b:?}");
    assert!(b.size >= 64 && b.finished_at.is_some());

    // Stored under Go's key, as gzip of the dump.
    let created = chrono::DateTime::parse_from_rfc3339(body["created_at"].as_str().unwrap()).unwrap().to_utc();
    let key = format!("db/db-{}-{id}.sql.gz", created.format("%Y%m%d-%H%M%S"));
    assert_eq!((b.object_key.as_str(), b.location.as_str()), (key.as_str(), env.backups_dir().to_str().unwrap()));
    let stored = std::fs::read(env.backups_dir().join(&key)).unwrap();
    assert_eq!(stored.len() as i64, b.size);
    assert_eq!(gunzip(&stored), dump());
    // The dump command is Go's.
    let execs = env.fake.requests_to("/exec");
    let cmd = execs[0].json()["Cmd"].clone();
    assert_eq!(cmd, json!(["sh", "-c", r#"exec pg_dumpall --clean --if-exists -U "${POSTGRES_USER:-postgres}""#]));

    // The list shows it.
    let (_, list) = env.send(Method::GET, &base, Value::Null).await;
    assert_eq!(list["backups"][0]["id"], id);

    // The download is the stored file, streamed with its size.
    let res = env.request(Method::GET, &format!("{base}/{id}/download"), Value::Null).await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "application/gzip");
    assert_eq!(res.headers()["content-disposition"], format!("attachment; filename=\"db-{}-{id}.sql.gz\"", created.format("%Y%m%d-%H%M%S")));
    assert_eq!(res.headers()["content-length"], stored.len().to_string());
    assert_eq!(res.bytes().await.unwrap().to_vec(), stored);

    // A backup kept in another storage location cannot be opened.
    env.store().db().execute_unprepared(&format!("UPDATE db_backups SET location = 's3://elsewhere/x' WHERE id = {id}")).await.unwrap();
    let (status, res) = env.send(Method::GET, &format!("{base}/{id}/download"), Value::Null).await;
    assert_eq!((status, res["code"].as_str()), (409, Some("unexpected_error")));
    assert_eq!(res["error"], "the backup is in s3://elsewhere/x, which is no longer the configured storage");
    env.store().db().execute_unprepared(&format!("UPDATE db_backups SET location = '{}' WHERE id = {id}", b.location)).await.unwrap();

    // A dump under 64 bytes (gzipped) is an empty one.
    env.fake.set_exec_output(frame(1, b"tiny"));
    let empty = env.backup(app.id).await;
    assert_eq!((empty.status.as_str(), empty.error.as_str()), (DB_BACKUP_FAILED, "the dump is empty"));
    assert!(empty.object_key.is_empty() && empty.finished_at.is_some());
    // A failed backup has nothing to download.
    let (status, res) = env.send(Method::GET, &format!("{base}/{}/download", empty.id), Value::Null).await;
    assert_eq!((status, res["error"].as_str()), (409, Some("this backup did not finish successfully")));

    // A command that fails: its exit code and the start of its error output.
    env.fake.set_exit_code(1);
    env.fake.set_exec_output([frame(1, &dump()), frame(2, b" pg_dumpall: boom \n")].concat());
    let failed = env.backup(app.id).await;
    assert_eq!((failed.status.as_str(), failed.error.as_str()), (DB_BACKUP_FAILED, "the dump exited with code 1: pg_dumpall: boom"));
    env.fake.set_exec_output([frame(1, &dump()), frame(2, "x".repeat(6000).as_bytes())].concat());
    let long = env.backup(app.id).await;
    assert_eq!(long.error, format!("the dump exited with code 1: {}", "x".repeat(4096)));
    env.fake.set_exit_code(0);

    // Deleting removes the file and the row; the second time there is no row.
    let (status, _) = env.send(Method::DELETE, &format!("{base}/{id}"), Value::Null).await;
    assert_eq!(status, 204);
    assert!(!env.backups_dir().join(&key).exists());
    let (status, res) = env.send(Method::DELETE, &format!("{base}/{id}"), Value::Null).await;
    assert_eq!((status, res["code"].as_str()), (404, Some("db_backup_not_found")));
}

#[tokio::test]
async fn running_backup_cannot_be_deleted() {
    let env = Env::new().await;
    let app = env.db_app("db", "mariadb:11").await;
    let base = format!("/apps/{}/backups", app.id);
    env.fake.hold_streams();
    let (status, body) = env.send(Method::POST, &base, Value::Null).await;
    assert_eq!(status, 202, "{body}");
    let id = body["id"].as_i64().unwrap();
    let (status, res) = env.send(Method::DELETE, &format!("{base}/{id}"), Value::Null).await;
    assert_eq!((status, res["code"].as_str()), (409, Some("db_backup_running")));
    env.fake.release_streams();
    assert_eq!(env.finished(app.id, id).await.status, DB_BACKUP_SUCCESS);
    // MySQL and MariaDB use Go's script.
    let cmd = env.fake.requests_to("/exec")[0].json()["Cmd"][2].as_str().unwrap().to_string();
    assert!(cmd.starts_with("D=mysqldump; command -v mariadb-dump >/dev/null && D=mariadb-dump\n"), "{cmd}");
    assert!(cmd.ends_with("--all-databases --single-transaction --routines --events --triggers"), "{cmd}");
    assert_eq!(env.store().get_db_backup(app.id, id).await.unwrap().unwrap().object_key.rsplit('.').nth(1), Some("sql"));
}

#[tokio::test]
async fn dump_files_are_private_and_removed() {
    let env = Env::new().await;
    let app = env.db_app("db", "postgres:17").await;
    let base = format!("/apps/{}/backups", app.id);

    // While the dump runs, the file is 0600 in a 0700 folder.
    env.fake.hold_streams();
    let (status, body) = env.send(Method::POST, &base, Value::Null).await;
    assert_eq!(status, 202, "{body}");
    wait_for("the temporary file", async || !env.tmp_files().is_empty()).await;
    let files = env.tmp_files();
    assert_eq!(files.len(), 1);
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&files[0]), 0o600);
    assert_eq!(mode(files[0].parent().unwrap()), 0o700);
    env.fake.release_streams();
    assert_eq!(env.finished(app.id, body["id"].as_i64().unwrap()).await.status, DB_BACKUP_SUCCESS);
    wait_for("the temporary file to go", async || env.tmp_files().is_empty()).await;

    // A failed dump leaves none behind either.
    env.fake.set_exit_code(1);
    assert_eq!(env.backup(app.id).await.status, DB_BACKUP_FAILED);
    env.fake.set_exec_output(vec![]);
    env.fake.set_exit_code(0);
    assert_eq!(env.backup(app.id).await.error, "the dump is empty");
    wait_for("the temporary files to go", async || env.tmp_files().is_empty()).await;
    // And the stored backup is private too.
    let (_, list) = env.send(Method::GET, &base, Value::Null).await;
    let stored = env.backups_dir().join(list["backups"].as_array().unwrap().iter().find(|b| b["status"] == "success").unwrap()["object_key"].as_str().unwrap());
    assert_eq!(mode(&stored), 0o600);
    assert_eq!(mode(stored.parent().unwrap()), 0o700);
}

#[tokio::test]
async fn one_operation_per_database() {
    let env = Env::new().await;
    let app = env.db_app("db", "postgres:17").await;
    let base = format!("/apps/{}/backups", app.id);
    let done = env.backup(app.id).await;
    assert_eq!(done.status, DB_BACKUP_SUCCESS);

    env.fake.hold_streams();
    let (status, body) = env.send(Method::POST, &base, Value::Null).await;
    assert_eq!(status, 202, "{body}");
    let id = body["id"].as_i64().unwrap();
    // A second backup and a restore wait for the first to end.
    let (status, res) = env.send(Method::POST, &base, Value::Null).await;
    assert_eq!((status, res["code"].as_str()), (409, Some("db_backup_busy")), "{res}");
    let (status, res) = env.send(Method::POST, &format!("{base}/{}/restore", done.id), Value::Null).await;
    assert_eq!((status, res["code"].as_str()), (409, Some("db_backup_busy")), "{res}");
    assert_eq!(env.store().list_db_backups(app.id).await.unwrap().len(), 2, "no extra record");
    // Another database is not held back.
    let other = env.db_app("other", "redis:7").await;
    let (status, res) = env.send(Method::POST, &format!("/apps/{}/backups", other.id), Value::Null).await;
    assert_eq!(status, 202, "{res}");

    env.fake.release_streams();
    assert_eq!(env.finished(app.id, id).await.status, DB_BACKUP_SUCCESS);
    wait_for("the slot", async || env.manager().start(&app, "manual").await.is_ok()).await;
}

#[tokio::test]
async fn restore_outlives_the_request() {
    let env = Env::new().await;
    let app = env.db_app("db", "postgres:17").await;
    let base = format!("/apps/{}/backups", app.id);
    let done = env.backup(app.id).await;
    let url = format!("{}/api{base}/{}/restore", env.app.base, done.id);

    // The browser goes away while the safety backup is running.
    env.fake.hold_streams();
    let calls = env.fake.requests_to("/exec").len();
    let client = env.client.clone();
    let request = tokio::spawn(async move { client.post(url).send().await });
    wait_for("the restore to start", async || env.fake.requests_to("/exec").len() > calls).await;
    request.abort();
    let _ = request.await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    env.fake.release_streams();

    // The safety backup and the restore both finish, and the restore got the whole dump.
    // The exec is listed once created, before its input has arrived: wait for the whole dump.
    wait_for("the restore", async || env.fake.exec_stdin() == vec![dump()]).await;
    let cmd = env.fake.requests_to("/exec").last().unwrap().json()["Cmd"].clone();
    assert_eq!(cmd, json!(["sh", "-c", r#"exec psql -q -v ON_ERROR_STOP=0 -U "${POSTGRES_USER:-postgres}" -d postgres"#]));
    wait_for("the safety backup", async || {
        let list = env.store().list_db_backups(app.id).await.unwrap();
        list.len() == 2 && list.iter().all(|b| b.status == DB_BACKUP_SUCCESS)
    })
    .await;
    // Nothing is left holding the database.
    wait_for("the slot", async || env.manager().start(&app, "manual").await.is_ok()).await;
}

#[tokio::test]
async fn restore_failures() {
    let env = Env::new().await;
    let app = env.db_app("db", "postgres:17").await;
    let url = |id: i64| format!("/apps/{}/backups/{id}/restore", app.id);
    let done = env.backup(app.id).await;

    // A restore ends with 204 and loads the dump through the command's input.
    let (status, res) = env.send(Method::POST, &url(done.id), Value::Null).await;
    assert_eq!(status, 204, "{res}");
    assert_eq!(env.fake.exec_stdin(), vec![dump()]);

    // If the current data cannot be backed up first, nothing is restored.
    env.fake.set_exit_code(1);
    let (status, res) = env.send(Method::POST, &url(done.id), Value::Null).await;
    assert_eq!((status, res["code"].as_str()), (400, Some("db_backup_restore_failed")), "{res}");
    assert!(
        res["error"].as_str().unwrap().starts_with(
            "Couldn't restore: the current data could not be backed up first, so nothing is restored: the dump exited with code 1"
        ),
        "{res}"
    );
    assert_eq!(env.fake.exec_stdin().len(), 1, "no second restore ran");
    env.fake.set_exit_code(0);

    // A backup that is not gzip is damaged; one cut off halfway is not taken as restored.
    let path = env.backups_dir().join(&done.object_key);
    let raw = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"this is not gzip").unwrap();
    let (status, res) = env.send(Method::POST, &url(done.id), Value::Null).await;
    assert_eq!(status, 400, "{res}");
    assert!(res["error"].as_str().unwrap().starts_with("Couldn't restore: the backup is damaged: "), "{res}");
    std::fs::write(&path, &raw[..raw.len() / 2]).unwrap();
    let (status, res) = env.send(Method::POST, &url(done.id), Value::Null).await;
    assert_eq!(status, 400, "{res}");
    let error = res["error"].as_str().unwrap();
    assert!(error.starts_with("Couldn't restore: ") && (error.contains("cut short") || error.contains("damaged")), "{res}");
    // The file vanished.
    std::fs::remove_file(&path).unwrap();
    let (status, res) = env.send(Method::POST, &url(done.id), Value::Null).await;
    assert_eq!((status, res["error"].as_str()), (400, Some("Couldn't restore: the backup does not exist")));

    // A backup of another engine is refused before anything is touched (no safety backup).
    let mut other = DBBackup { app_id: app.id, status: DB_BACKUP_SUCCESS.into(), engine: "mysql".into(), ..Default::default() };
    env.store().create_db_backup(&mut other).await.unwrap();
    let (execs, rows) = (env.fake.requests_to("/exec").len(), env.store().list_db_backups(app.id).await.unwrap().len());
    let (status, res) = env.send(Method::POST, &url(other.id), Value::Null).await;
    assert_eq!(status, 400, "{res}");
    assert_eq!(res["error"], "Couldn't restore: this backup is from a mysql database, but the app runs postgres");
    assert_eq!((env.fake.requests_to("/exec").len(), env.store().list_db_backups(app.id).await.unwrap().len()), (execs, rows));

    // Redis is restored by hand.
    let redis = env.db_app("cache", "redis:7").await;
    let b = env.backup(redis.id).await;
    let (status, res) = env.send(Method::POST, &format!("/apps/{}/backups/{}/restore", redis.id, b.id), Value::Null).await;
    assert_eq!(status, 400, "{res}");
    assert_eq!(res["error"], "Couldn't restore: redis backups are restored by hand: download it and follow the engine's guide");
    // Its dump is Go's, and it is stored as .rdb.gz.
    assert!(b.object_key.ends_with(".rdb.gz"), "{}", b.object_key);
    let cmd = env.fake.requests_to("/exec").iter().rev().find_map(|r| r.json()["Cmd"][2].as_str().map(String::from)).unwrap();
    assert!(cmd.starts_with("F=/tmp/dockfly-$$.rdb\nredis-cli "), "{cmd}");
}

async fn seed(env: &Env, app: &App, status: &str, key: &str) -> DBBackup {
    let mut b = DBBackup {
        app_id: app.id,
        status: status.into(),
        trigger: "manual".into(),
        engine: "postgres".into(),
        location: env.backups_dir().display().to_string(),
        ..Default::default()
    };
    env.store().create_db_backup(&mut b).await.unwrap();
    if status == DB_BACKUP_SUCCESS {
        b.object_key = format!("{}/{key}-{}.sql.gz", app.name, b.id);
        let path = env.backups_dir().join(&b.object_key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"x").unwrap();
    }
    if status != DB_BACKUP_RUNNING {
        env.store().finish_db_backup(&mut b).await.unwrap();
    }
    b
}

async fn count(env: &Env, app_id: i64, status: &str) -> usize {
    env.store().list_db_backups(app_id).await.unwrap().iter().filter(|b| b.status == status).count()
}

#[tokio::test]
async fn prune_and_schedule() {
    let env = Env::new().await;
    let app = env.db_app("db", "postgres:17").await;

    // Pruning: successes beyond `keep` go with their files, failures beyond 20 go.
    let mut policy = DBBackupPolicy { app_id: app.id, enabled: false, interval_hours: 24, keep: 2, ..Default::default() };
    env.store().save_db_backup_policy(&mut policy).await.unwrap();
    let mut old = vec![];
    for i in 0..3 {
        old.push(seed(&env, &app, DB_BACKUP_SUCCESS, &format!("old{i}")).await);
    }
    for _ in 0..22 {
        seed(&env, &app, DB_BACKUP_FAILED, "").await;
    }
    let newest = env.backup(app.id).await;
    assert_eq!(newest.status, DB_BACKUP_SUCCESS);
    wait_for("the pruning", async || count(&env, app.id, DB_BACKUP_SUCCESS).await == 2 && count(&env, app.id, DB_BACKUP_FAILED).await == 20).await;
    let kept: Vec<i64> = env.store().list_db_backups(app.id).await.unwrap().iter().filter(|b| b.status == DB_BACKUP_SUCCESS).map(|b| b.id).collect();
    assert_eq!(kept, vec![newest.id, old[2].id], "the newest are kept");
    let exists = |b: &DBBackup| env.backups_dir().join(&b.object_key).exists();
    assert!(exists(&newest) && exists(&old[2]) && !exists(&old[1]) && !exists(&old[0]));

    // Scheduling, at a time the test chooses.
    let app = env.db_app("sched", "postgres:17").await;
    let mut policy = DBBackupPolicy { app_id: app.id, enabled: true, interval_hours: 24, keep: 7, ..Default::default() };
    env.store().save_db_backup_policy(&mut policy).await.unwrap();
    let now = Utc::now();
    let rows = async || env.store().list_db_backups(app.id).await.unwrap();
    let mgr = env.manager().clone();
    // Never backed up: due at once, as a scheduled backup.
    wait_for("the first scheduled backup", async || {
        mgr.tick_at(now).await;
        rows().await.len() == 1
    })
    .await;
    let first = rows().await.remove(0);
    assert_eq!(first.trigger, "schedule");
    env.finished(app.id, first.id).await;
    // Not due again inside the interval.
    mgr.tick_at(now + chrono::TimeDelta::hours(23)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rows().await.len(), 1);
    // Due after it.
    wait_for("the second scheduled backup", async || {
        mgr.tick_at(now + chrono::TimeDelta::hours(25)).await;
        rows().await.len() == 2
    })
    .await;
    let second = rows().await.remove(0);
    env.finished(app.id, second.id).await;

    // After a failure it retries in an hour, not after the interval.
    env.fake.set_exit_code(1);
    wait_for("the third scheduled backup", async || {
        mgr.tick_at(now + chrono::TimeDelta::hours(50)).await;
        rows().await.len() == 3
    })
    .await;
    let third = rows().await.remove(0);
    assert_eq!(env.finished(app.id, third.id).await.status, DB_BACKUP_FAILED);
    let later = Utc::now();
    mgr.tick_at(later + chrono::TimeDelta::minutes(30)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rows().await.len(), 3, "too soon to retry");
    wait_for("the retry", async || {
        mgr.tick_at(later + chrono::TimeDelta::minutes(61)).await;
        rows().await.len() == 4
    })
    .await;
    let fourth = rows().await.remove(0);
    env.finished(app.id, fourth.id).await;
    env.fake.set_exit_code(0);

    // A stopped app is skipped; so is one with a backup still running.
    env.store().set_app_stopped(app.id, true).await.unwrap();
    mgr.tick_at(now + chrono::TimeDelta::days(30)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rows().await.len(), 4);
    env.store().db().execute_unprepared(&format!("UPDATE apps SET stopped = 0 WHERE id = {}", app.id)).await.unwrap();
    seed(&env, &app, DB_BACKUP_RUNNING, "").await;
    mgr.tick_at(now + chrono::TimeDelta::days(30)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rows().await.len(), 5);
}

#[tokio::test]
async fn recover_fails_interrupted_backups() {
    let env = Env::new().await;
    let app = env.db_app("db", "postgres:17").await;
    let stuck = seed(&env, &app, DB_BACKUP_RUNNING, "").await;
    // A dump left by a crash is deleted too.
    let tmp = env.app.dir.path().join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(tmp.join("dbbackup-left.gz"), b"x").unwrap();
    std::fs::write(tmp.join("other.txt"), b"x").unwrap();
    // Done when `recover` returns: main awaits it before the API serves.
    env.manager().recover().await;
    assert!(!tmp.join("dbbackup-left.gz").exists());
    assert!(tmp.join("other.txt").exists());
    let b = env.store().get_db_backup(app.id, stuck.id).await.unwrap().unwrap();
    assert_eq!(b.status, DB_BACKUP_FAILED);
    assert_eq!(b.error, "interrupted: Dockfly restarted");
    assert!(b.finished_at.is_some());
}

#[tokio::test]
async fn shutdown_fails_the_running_backup() {
    let env = Env::new().await;
    let app = env.db_app("db", "postgres:17").await;
    env.fake.hold_streams();
    let (status, body) = env.send(Method::POST, &format!("/apps/{}/backups", app.id), Value::Null).await;
    assert_eq!(status, 202, "{body}");
    wait_for("the temporary file", async || !env.tmp_files().is_empty()).await;
    // When `shutdown` returns, the row is recorded and the dump deleted.
    tokio::time::timeout(Duration::from_secs(30), env.manager().shutdown()).await.expect("shutdown waits for the backup");
    let b = env.store().get_db_backup(app.id, body["id"].as_i64().unwrap()).await.unwrap().unwrap();
    assert_eq!((b.status.as_str(), b.error.as_str()), (DB_BACKUP_FAILED, "interrupted: Dockfly restarted"));
    assert!(b.finished_at.is_some());
    assert!(env.tmp_files().is_empty(), "{:?}", env.tmp_files());
    // No backup starts any more.
    let (status, body) = env.send(Method::POST, &format!("/apps/{}/backups", app.id), Value::Null).await;
    assert_ne!(status, 202, "{body}");
    env.fake.release_streams();
}

#[tokio::test]
async fn reads_the_stored_backup_through_the_manager() {
    let env = Env::new().await;
    let app = env.db_app("db", "postgres:17").await;
    let b = env.backup(app.id).await;
    let mut raw = Vec::new();
    env.manager().open(&b).await.unwrap().read_to_end(&mut raw).await.unwrap();
    assert_eq!(gunzip(&raw), dump());
    // A failed backup cannot be opened; a missing file is "does not exist".
    let mut failed = b.clone();
    failed.status = DB_BACKUP_FAILED.into();
    assert_eq!(env.manager().open(&failed).await.err().unwrap().to_string(), "this backup did not finish successfully");
    std::fs::remove_file(env.backups_dir().join(&b.object_key)).unwrap();
    let err = env.manager().open(&b).await.err().unwrap();
    assert!(err.downcast_ref::<objstore::NotFound>().is_some());
    // Deleting a backup whose file is already gone still removes the row.
    env.manager().delete(&b).await.unwrap();
    assert!(env.store().get_db_backup(app.id, b.id).await.unwrap().is_none());
}

#[tokio::test]
async fn panicking_backup_marks_the_row_failed() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("t.db")).await.unwrap());
    let app = deploy(&store, "db", "postgres:17", "dockfly-app-db-1").await;
    let manager = Arc::new(Manager::new(
        store.clone(),
        Arc::new(|_: &App| None),
        Arc::new(|| -> futures_util::future::BoxFuture<'static, anyhow::Result<Arc<dyn objstore::Store>>> { panic!("storage lookup blew up") }),
        dir.path().join("tmp"),
    ));
    let b = manager.start(&app, "manual").await.unwrap();
    wait_for("the row to fail", async || store.get_db_backup(app.id, b.id).await.unwrap().unwrap().status == DB_BACKUP_FAILED).await;
    let b = store.get_db_backup(app.id, b.id).await.unwrap().unwrap();
    assert_eq!(b.error, "the backup stopped unexpectedly");
    assert!(b.finished_at.is_some());
    // The slot is free again.
    wait_for("the slot", async || manager.start(&app, "manual").await.is_ok()).await;
}
