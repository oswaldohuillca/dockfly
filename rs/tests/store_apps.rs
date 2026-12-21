//! Apps, deployments, scheduled tasks and database backups in the store, and apps as routing data.

mod common;

use dockfly::api::proxy_hosts::{OWNER_APP, check_domains};
use dockfly::store::go_time::GoTime;
use dockfly::store::*;
use reqwest::{Method, StatusCode};
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use serde_json::{Value, json};

async fn fresh() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("new.db")).await.unwrap(), dir)
}

async fn text(s: &Store, sql: &str) -> String {
    let row = s.db().query_one_raw(Statement::from_string(DbBackend::Sqlite, sql)).await.unwrap().unwrap();
    row.try_get_by_index(0).unwrap()
}

async fn exec(s: &Store, sql: &str) {
    s.db().execute_unprepared(sql).await.unwrap();
}

fn new_app(name: &str) -> App {
    App { name: name.into(), source: APP_SOURCE_IMAGE.into(), image: "nginx".into(), ..Default::default() }
}

async fn deployment(s: &Store, app_id: i64) -> AppDeployment {
    let mut d = AppDeployment { app_id, status: DEPLOY_QUEUED.into(), trigger: TRIGGER_PUSH.into(), ..Default::default() };
    s.create_app_deployment(&mut d).await.unwrap();
    d
}

/// The two apps Go would have written: raw column text, one of them deployed.
async fn go_rows(s: &Store) {
    let t = "'2026-12-01 10:00:00.5+00:00'";
    exec(
        s,
        &format!(
            "INSERT INTO apps (name, source, image, domains, volumes, port, cpus, memory_mb, env_enc, webhook_secret, current_deployment_id, created_at, updated_at) VALUES
             ('web', 'image', 'nginx', '[\"a.test\",\"b.test\"]', '[{{\"name\":\"data\",\"path\":\"/data\"}}]', 8080, 0.5, 256, X'53454352455456414C', 'whsecret', 1, {t}, {t}),
             ('worker', 'git', '', '[]', '[]', 0, 1, 0, NULL, '', NULL, {t}, {t})"
        ),
    )
    .await;
    exec(s, &format!("INSERT INTO app_deployments (app_id, status, trigger, container, created_at) VALUES (1, 'live', 'manual', 'dockfly-app-web-1', {t})")).await;
}

#[tokio::test]
async fn app_json_matches_go() {
    let (s, _d) = fresh().await;
    go_rows(&s).await;
    let web = serde_json::to_string(&s.get_app(1).await.unwrap().unwrap()).unwrap();
    let keys = r#"{"id":1,"name":"web","source":"image","image":"nginx","git_connection_id":null,"repo":"","branch":"","root_dir":"","dockerfile":"","compose_file":"","compose_service":"","webhook_id":"","port":8080,"domains":["a.test","b.test"],"ssl":false,"force_https":false,"hsts":false,"volumes":[{"name":"data","path":"/data"}],"command":"","memory_mb":256,"cpus":0.5,"health_path":"","access_list_id":null,"stopped":false,"server_id":null,"current_deployment_id":1,"created_at":"2026-12-01T10:00:00.5Z","updated_at":"2026-12-01T10:00:00.5Z","current":{"id":1,"app_id":1,"status":"live","trigger":"manual","image":"","container":"dockfly-app-web-1","commit_sha":"","commit_message":"","error":"","created_at":"2026-12-01T10:00:00.5Z","started_at":null,"finished_at":null}}"#;
    assert_eq!(web, keys);

    let worker = serde_json::to_string(&s.get_app(2).await.unwrap().unwrap()).unwrap();
    assert!(worker.contains(r#""cpus":1,"#), "{worker}");
    assert!(worker.contains(r#""domains":[],"#) && !worker.contains("\"current\""), "{worker}");
    let list = s.list_apps().await.unwrap();
    assert_eq!(list.iter().map(|a| a.id).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(list[0].current.as_ref().unwrap().container, "dockfly-app-web-1");
    assert!(list[1].current.is_none());
    assert!(s.get_app(3).await.unwrap().is_none());
}

#[tokio::test]
async fn hidden_columns_stay_hidden() {
    let (s, _d) = fresh().await;
    go_rows(&s).await;
    let a = s.get_app(1).await.unwrap().unwrap();
    assert_eq!(a.env_enc, b"SECRETVAL");
    assert_eq!(a.webhook_secret, "whsecret");
    let json = serde_json::to_string(&a).unwrap();
    let value: Value = serde_json::from_str(&json).unwrap();
    for hidden in ["env_enc", "webhook_secret", "SECRETVAL", "whsecret"] {
        assert!(!json.contains(hidden), "{hidden} leaked: {json}");
    }
    assert!(value.get("env_enc").is_none() && value.get("webhook_secret").is_none());
    let printed = format!("{a:?}");
    assert!(!printed.contains("SECRETVAL") && !printed.contains("whsecret"), "{printed}");
}

#[tokio::test]
async fn go_reads_what_rust_wrote() {
    let (s, _d) = fresh().await;
    let mut a = App {
        domains: vec!["a.test".into(), "b.test".into()],
        volumes: vec![AppVolume { name: "data".into(), path: "/var/lib/data".into() }],
        cpus: 1.0,
        env_enc: vec![1, 2],
        ..new_app("web")
    };
    s.create_app(&mut a).await.unwrap();
    assert_eq!(text(&s, "SELECT domains FROM apps").await, r#"["a.test","b.test"]"#);
    assert_eq!(text(&s, "SELECT volumes FROM apps").await, r#"[{"name":"data","path":"/var/lib/data"}]"#);
    assert_eq!(text(&s, "SELECT typeof(cpus) FROM apps").await, "real");
    assert_eq!(text(&s, "SELECT typeof(current_deployment_id) FROM apps").await, "null");
    let re = regex::Regex::new(r"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d(\.\d*[1-9])?\+00:00$").unwrap();
    assert!(re.is_match(&text(&s, "SELECT created_at FROM apps").await));
    assert_eq!(text(&s, "SELECT CAST(created_at = updated_at AS TEXT) FROM apps").await.as_str(), "1");

    let mut plain = new_app("plain");
    s.create_app(&mut plain).await.unwrap();
    assert_eq!(text(&s, "SELECT typeof(env_enc) FROM apps WHERE name = 'plain'").await, "null");
    assert_eq!(text(&s, "SELECT domains FROM apps WHERE name = 'plain'").await, "[]");
    assert_eq!(text(&s, "SELECT volumes FROM apps WHERE name = 'plain'").await, "[]");

    let d = deployment(&s, a.id).await;
    assert!(re.is_match(&text(&s, "SELECT created_at FROM app_deployments").await));
    assert!(s.start_app_deployment(d.id).await.unwrap());
    assert!(re.is_match(&text(&s, "SELECT started_at FROM app_deployments").await));
    assert_eq!(text(&s, "SELECT typeof(finished_at) FROM app_deployments").await, "null");

    // A name already taken is a unique-constraint error.
    let err = s.create_app(&mut new_app("web")).await.unwrap_err();
    assert!(matches!(err.sql_err(), Some(sea_orm::SqlErr::UniqueConstraintViolation(_))), "{err:?}");
}

#[tokio::test]
async fn update_keeps_state_columns() {
    let (s, _d) = fresh().await;
    exec(&s, "INSERT INTO servers (name, token_hash, created_at) VALUES ('remote', 'h', '2026-12-01 10:00:00+00:00')").await;
    assert!(s.server_exists(1).await.unwrap() && !s.server_exists(2).await.unwrap());
    let mut a = App { server_id: Some(1), env_enc: vec![9], ..new_app("web") };
    s.create_app(&mut a).await.unwrap();
    let d = deployment(&s, a.id).await;
    s.start_app_deployment(d.id).await.unwrap();
    s.go_live(a.id, d.id).await.unwrap();
    s.set_app_webhook(a.id, "77", "secret").await.unwrap();
    s.set_app_stopped(a.id, true).await.unwrap();
    let before = s.get_app(a.id).await.unwrap().unwrap();
    assert_eq!((before.webhook_id.as_str(), before.webhook_secret.as_str(), before.stopped), ("77", "secret", true));

    // The form's copy knows none of the state.
    let form = App {
        id: a.id,
        name: "renamed".into(),
        image: "nginx:2".into(),
        port: 80,
        domains: vec!["x.test".into()],
        cpus: 2.0,
        env_enc: vec![7, 7],
        ..Default::default()
    };
    s.update_app(&form).await.unwrap();
    let after = s.get_app(a.id).await.unwrap().unwrap();
    assert_eq!((after.name.as_str(), after.image.as_str(), after.port, after.cpus), ("renamed", "nginx:2", 80, 2.0));
    assert_eq!((after.domains.clone(), after.env_enc.clone()), (vec!["x.test".to_string()], vec![7, 7]));
    assert_eq!(after.current_deployment_id, Some(d.id));
    assert_eq!((after.stopped, after.webhook_id.as_str(), after.webhook_secret.as_str()), (true, "77", "secret"));
    assert_eq!(after.server_id, Some(1));
    assert_eq!(after.created_at, before.created_at);
    assert!(after.updated_at >= before.updated_at);
    assert!(matches!(s.update_app(&App { id: 99, ..new_app("x") }).await, Err(sea_orm::DbErr::RecordNotFound(_))));
    assert!(matches!(s.set_app_stopped(99, true).await, Err(sea_orm::DbErr::RecordNotFound(_))));
    assert!(matches!(s.delete_app(99).await, Err(sea_orm::DbErr::RecordNotFound(_))));
}

#[tokio::test]
async fn deployment_lifecycle() {
    let (s, _d) = fresh().await;
    let (mut a, mut b) = (new_app("a"), new_app("b"));
    s.create_app(&mut a).await.unwrap();
    s.create_app(&mut b).await.unwrap();

    // A canceled deployment cannot start, and a finished one cannot finish again.
    let canceled = deployment(&s, a.id).await;
    assert!(s.finish_app_deployment(canceled.id, DEPLOY_CANCELED, "canceled by the user").await.unwrap());
    assert!(!s.start_app_deployment(canceled.id).await.unwrap());
    assert!(!s.finish_app_deployment(canceled.id, DEPLOY_FAILED, "late").await.unwrap());
    let got = s.get_app_deployment(canceled.id).await.unwrap().unwrap();
    assert_eq!((got.status.as_str(), got.error.as_str()), (DEPLOY_CANCELED, "canceled by the user"));
    assert!(got.finished() && got.finished_at.is_some() && got.started_at.is_none());

    // The first deployment goes live.
    let first = deployment(&s, a.id).await;
    assert!(s.start_app_deployment(first.id).await.unwrap());
    let mut running = s.get_app_deployment(first.id).await.unwrap().unwrap();
    assert!(!running.finished() && running.started_at.is_some());
    running.image = "dockfly/a:2".into();
    running.container = "dockfly-app-a-2".into();
    running.commit_sha = "abc".into();
    running.commit_message = "msg".into();
    running.status = DEPLOY_FAILED.into(); // not saved by update
    s.update_app_deployment(&running).await.unwrap();
    s.go_live(a.id, first.id).await.unwrap();
    let live = s.get_app_deployment(first.id).await.unwrap().unwrap();
    assert_eq!((live.status.as_str(), live.container.as_str(), live.commit_sha.as_str(), live.commit_message.as_str()), (DEPLOY_LIVE, "dockfly-app-a-2", "abc", "msg"));
    assert_eq!(s.get_app(a.id).await.unwrap().unwrap().current.unwrap().id, first.id);

    // The second replaces it, clears its error and starts a stopped app again.
    s.set_app_stopped(a.id, true).await.unwrap();
    let second = deployment(&s, a.id).await;
    s.start_app_deployment(second.id).await.unwrap();
    exec(&s, &format!("UPDATE app_deployments SET error = 'old' WHERE id = {}", second.id)).await;
    s.go_live(a.id, second.id).await.unwrap();
    assert_eq!(s.get_app_deployment(first.id).await.unwrap().unwrap().status, DEPLOY_REPLACED);
    let now_live = s.get_app_deployment(second.id).await.unwrap().unwrap();
    assert_eq!((now_live.status.as_str(), now_live.error.as_str()), (DEPLOY_LIVE, ""));
    let a_now = s.get_app(a.id).await.unwrap().unwrap();
    assert_eq!((a_now.current_deployment_id, a_now.stopped), (Some(second.id), false));

    // Canceled while it was starting: Go's message, and nothing changes.
    let third = deployment(&s, a.id).await;
    s.start_app_deployment(third.id).await.unwrap();
    assert!(s.finish_app_deployment(third.id, DEPLOY_CANCELED, "canceled").await.unwrap());
    let err = s.go_live(a.id, third.id).await.unwrap_err();
    assert_eq!(err.to_string(), "the deployment was no longer running (was it canceled?)");
    assert_eq!(s.get_app_deployment(second.id).await.unwrap().unwrap().status, DEPLOY_LIVE);
    assert_eq!(s.get_app(a.id).await.unwrap().unwrap().current_deployment_id, Some(second.id));

    // Newest first, limited, and by status.
    let ids: Vec<i64> = s.list_app_deployments(a.id, 2).await.unwrap().iter().map(|d| d.id).collect();
    assert_eq!(ids, [third.id, second.id]);
    assert_eq!(s.list_app_deployments(b.id, 10).await.unwrap().len(), 0);
    let live_ids: Vec<i64> = s.list_app_deployments_by_status(DEPLOY_LIVE).await.unwrap().iter().map(|d| d.id).collect();
    assert_eq!(live_ids, [second.id]);

    // Superseding keeps `keep` and the other apps' rows.
    let (q1, q2, q3) = (deployment(&s, a.id).await, deployment(&s, a.id).await, deployment(&s, a.id).await);
    let other = deployment(&s, b.id).await;
    s.supersede_queued_app(a.id, q2.id).await.unwrap();
    let status = |id| {
        let s = &s;
        async move { s.get_app_deployment(id).await.unwrap().unwrap() }
    };
    for id in [q1.id, q3.id] {
        let d = status(id).await;
        assert_eq!((d.status.as_str(), d.error.as_str()), (DEPLOY_CANCELED, "superseded by a more recent deployment"));
        assert!(d.finished_at.is_some());
    }
    assert_eq!(status(q2.id).await.status, DEPLOY_QUEUED);
    assert_eq!(status(other.id).await.status, DEPLOY_QUEUED);
    assert_eq!(status(second.id).await.status, DEPLOY_LIVE);

    // Deleting the app removes its deployments (ON DELETE CASCADE).
    s.delete_app(a.id).await.unwrap();
    assert!(s.get_app_deployment(second.id).await.unwrap().is_none());
    assert!(s.get_app_deployment(other.id).await.unwrap().is_some());
}

#[tokio::test]
async fn app_jobs() {
    let (s, _d) = fresh().await;
    let mut a = new_app("web");
    s.create_app(&mut a).await.unwrap();
    let mut j = AppJob { app_id: a.id, command: "echo hi".into(), schedule: "* * * * *".into(), enabled: true, ..Default::default() };
    let mut off = AppJob { enabled: false, ..j.clone() };
    s.create_app_job(&mut j).await.unwrap();
    s.create_app_job(&mut off).await.unwrap();
    assert_eq!(s.list_app_jobs(a.id).await.unwrap().iter().map(|j| j.id).collect::<Vec<_>>(), [j.id, off.id]);
    assert_eq!(s.enabled_app_jobs().await.unwrap().iter().map(|j| j.id).collect::<Vec<_>>(), [j.id]);

    // The form never touches the result of the last run.
    s.start_app_job(j.id, GoTime::now()).await.unwrap();
    s.finish_app_job(j.id, -1, "boom").await.unwrap();
    s.update_app_job(&AppJob { id: j.id, command: "date".into(), schedule: "0 * * * *".into(), enabled: false, ..Default::default() }).await.unwrap();
    let got = s.get_app_job(j.id).await.unwrap().unwrap();
    assert_eq!((got.command.as_str(), got.schedule.as_str(), got.enabled), ("date", "0 * * * *", false));
    assert_eq!((got.last_exit_code, got.last_output.as_str()), (Some(-1), "boom"));
    assert!(got.last_run_at.is_some());
    assert!(s.enabled_app_jobs().await.unwrap().is_empty());

    // Starting a run clears the exit code: running.
    s.start_app_job(j.id, GoTime::now()).await.unwrap();
    let running = serde_json::to_string(&s.get_app_job(j.id).await.unwrap().unwrap()).unwrap();
    assert!(running.contains(r#""last_exit_code":null"#), "{running}");
    assert!(running.starts_with(&format!(r#"{{"id":{},"app_id":{},"command":"date","schedule":"0 * * * *","enabled":false,"last_run_at":""#, j.id, a.id)), "{running}");

    assert!(matches!(s.update_app_job(&AppJob { id: 99, ..Default::default() }).await, Err(sea_orm::DbErr::RecordNotFound(_))));
    s.delete_app_job(off.id).await.unwrap();
    assert!(matches!(s.delete_app_job(off.id).await, Err(sea_orm::DbErr::RecordNotFound(_))));
    assert!(s.get_app_job(off.id).await.unwrap().is_none());
}

#[tokio::test]
async fn backup_policy_default_and_prune_queries() {
    let (s, _d) = fresh().await;
    let mut a = new_app("db");
    s.create_app(&mut a).await.unwrap();
    let p = s.get_db_backup_policy(a.id).await.unwrap();
    assert_eq!((p.app_id, p.enabled, p.interval_hours, p.keep), (a.id, false, 24, 7));
    assert!(s.enabled_db_backup_policies().await.unwrap().is_empty());

    let mut p = DBBackupPolicy { app_id: a.id, enabled: true, interval_hours: 6, keep: 3, ..Default::default() };
    s.save_db_backup_policy(&mut p).await.unwrap();
    p.keep = 5;
    s.save_db_backup_policy(&mut p).await.unwrap();
    let got = s.get_db_backup_policy(a.id).await.unwrap();
    assert_eq!((got.enabled, got.interval_hours, got.keep), (true, 6, 5));
    assert_eq!(text(&s, "SELECT CAST(COUNT(*) AS TEXT) FROM db_backup_policies").await.as_str(), "1");
    assert_eq!(s.enabled_db_backup_policies().await.unwrap().len(), 1);
    let json = serde_json::to_string(&got).unwrap();
    assert!(json.starts_with(&format!(r#"{{"app_id":{},"enabled":true,"interval_hours":6,"keep":5,"updated_at":""#, a.id)), "{json}");

    // Newest first, per app, and only the app's own in `get`.
    let mut other = new_app("other");
    s.create_app(&mut other).await.unwrap();
    let mut ids = vec![];
    for app_id in [a.id, a.id, other.id, a.id] {
        let mut b = DBBackup { app_id, status: DB_BACKUP_RUNNING.into(), trigger: "manual".into(), engine: "postgres".into(), ..Default::default() };
        s.create_db_backup(&mut b).await.unwrap();
        ids.push(b.id);
    }
    assert_eq!(s.list_db_backups(a.id).await.unwrap().iter().map(|b| b.id).collect::<Vec<_>>(), [ids[3], ids[1], ids[0]]);
    assert_eq!(s.last_db_backup(a.id).await.unwrap().unwrap().id, ids[3]);
    assert!(s.get_db_backup(a.id, ids[2]).await.unwrap().is_none());
    assert!(s.get_db_backup(other.id, ids[2]).await.unwrap().is_some());
    assert!(s.last_db_backup(9999).await.unwrap().is_none());

    let mut done = s.get_db_backup(a.id, ids[0]).await.unwrap().unwrap();
    done.status = DB_BACKUP_SUCCESS.into();
    done.location = "local".into();
    done.object_key = "db/a.sql.gz".into();
    done.size = 123;
    s.finish_db_backup(&mut done).await.unwrap();
    let got = s.get_db_backup(a.id, ids[0]).await.unwrap().unwrap();
    assert_eq!((got.status.as_str(), got.object_key.as_str(), got.size), (DB_BACKUP_SUCCESS, "db/a.sql.gz", 123));
    assert_eq!(got.finished_at, done.finished_at);
    assert!(got.finished_at.is_some());

    s.delete_db_backup(ids[0]).await.unwrap();
    assert!(matches!(s.delete_db_backup(ids[0]).await, Err(sea_orm::DbErr::RecordNotFound(_))));
}

#[tokio::test]
async fn fail_running_db_backups_marks_only_running() {
    let (s, _d) = fresh().await;
    let mut a = new_app("db");
    s.create_app(&mut a).await.unwrap();
    let mut ids = vec![];
    for status in [DB_BACKUP_RUNNING, DB_BACKUP_SUCCESS, DB_BACKUP_FAILED] {
        let mut b = DBBackup { app_id: a.id, status: status.into(), error: if status == DB_BACKUP_FAILED { "disk full".into() } else { String::new() }, ..Default::default() };
        s.create_db_backup(&mut b).await.unwrap();
        ids.push(b.id);
    }
    s.fail_running_db_backups().await.unwrap();
    let get = |i: usize| {
        let (s, a, id) = (&s, a.id, ids[i]);
        async move { s.get_db_backup(a, id).await.unwrap().unwrap() }
    };
    let (r, ok, failed) = (get(0).await, get(1).await, get(2).await);
    assert_eq!((r.status.as_str(), r.error.as_str()), (DB_BACKUP_FAILED, "interrupted: Dockfly restarted"));
    assert!(r.finished_at.is_some());
    assert_eq!((ok.status.as_str(), ok.error.as_str(), ok.finished_at), (DB_BACKUP_SUCCESS, "", None));
    assert_eq!(failed.error, "disk full");
}

#[tokio::test]
async fn connections_in_use_are_found_through_apps() {
    let (s, _d) = fresh().await;
    exec(&s, "INSERT INTO git_connections (provider, base_url, username, token_enc, created_at) VALUES ('github', 'https://api.github.com', 'u', X'01', '2026-12-01 10:00:00+00:00'), ('github', 'https://api.github.com', 'v', X'01', '2026-12-01 10:00:00+00:00')").await;
    for (name, conn) in [("a", Some(1)), ("b", None), ("c", Some(2)), ("d", Some(1))] {
        let mut x = App { git_connection_id: conn, ..new_app(name) };
        s.create_app(&mut x).await.unwrap();
    }
    assert_eq!(s.app_names_using_connections(&[1]).await.unwrap(), ["a", "d"]);
    assert_eq!(s.app_names_using_connections(&[1, 2]).await.unwrap(), ["a", "c", "d"]);
    assert!(s.app_names_using_connections(&[]).await.unwrap().is_empty());
}

// --- Apps as routing data, through the API (no Docker) ---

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

/// Creates an app and makes its first deployment live in `container`.
async fn deployed(s: &Store, mut a: App, container: &str) -> App {
    s.create_app(&mut a).await.unwrap();
    let mut d = deployment(s, a.id).await;
    d.container = container.into();
    s.update_app_deployment(&d).await.unwrap();
    s.start_app_deployment(d.id).await.unwrap();
    s.go_live(a.id, d.id).await.unwrap();
    a
}

#[tokio::test]
async fn app_domains_conflict() {
    let app = started().await;
    let a = App { domains: vec!["app.test".into()], port: 80, ..new_app("web") };
    app.state.store.create_app(&mut { a }).await.unwrap();

    // Another resource cannot take the app's domain.
    let host = r#"{"domains":["app.test"],"target_type":"external","forward_host":"10.0.0.1","forward_port":80}"#;
    let (code, body) = send(&app, Method::POST, "/api/proxy-hosts", host).await;
    assert_eq!((code, &body["code"], &body["params"]), (StatusCode::CONFLICT, &json!("domain_in_use"), &json!({"domain": "app.test", "kind": "app"})));
    let (code, body) = send(&app, Method::POST, "/api/sites", r#"{"name":"s","domains":["app.test"]}"#).await;
    assert_eq!((code, &body["params"]["kind"]), (StatusCode::CONFLICT, &json!("app")));
    let (code, body) = send(&app, Method::POST, "/api/redirects", r#"{"domains":["app.test"],"target":"https://new.com"}"#).await;
    assert_eq!((code, &body["params"]["kind"]), (StatusCode::CONFLICT, &json!("app")));

    // The app cannot take theirs, but can keep its own.
    assert_eq!(send(&app, Method::POST, "/api/proxy-hosts", &host.replace("app.test", "host.test")).await.0, StatusCode::CREATED);
    assert_eq!(send(&app, Method::POST, "/api/sites", r#"{"name":"s","domains":["site.test"]}"#).await.0, StatusCode::CREATED);
    assert_eq!(send(&app, Method::POST, "/api/redirects", r#"{"domains":["old.test"],"target":"https://new.com"}"#).await.0, StatusCode::CREATED);
    for (domain, kind) in [("host.test", "proxy_host"), ("site.test", "site"), ("old.test", "redirect")] {
        let err = check_domains(&app.state, &[domain.to_string()], OWNER_APP, 1).await.unwrap_err();
        assert_eq!((err.code, err.params["kind"].clone(), err.params["domain"].clone()), ("domain_in_use", json!(kind), json!(domain)));
    }
    check_domains(&app.state, &["app.test".to_string(), "free.test".to_string()], OWNER_APP, 1).await.unwrap();
    // Another app (id 2) does conflict.
    let err = check_domains(&app.state, &["app.test".to_string()], OWNER_APP, 2).await.unwrap_err();
    assert_eq!(err.params["kind"], json!("app"));
}

#[tokio::test]
async fn apps_reach_routing_and_certificates() {
    let app = started().await;
    let s = &app.state.store;
    send(&app, Method::POST, "/api/access-lists", r#"{"name":"a","allow_ips":["10.0.0.0/8"]}"#).await;

    let web = App { domains: vec!["web.test".into()], ssl: true, port: 8080, access_list_id: Some(1), ..new_app("web") };
    let web = deployed(s, web, "dockfly-app-web-1").await;
    let idle = App { domains: vec!["idle.test".into()], ssl: true, port: 80, ..new_app("idle") };
    s.create_app(&mut { idle }).await.unwrap(); // never deployed
    app.state.apply().await.unwrap();

    let table = app.state.shared.table.load();
    let all: Vec<_> = table.web.iter().chain(table.secure.iter()).collect();
    let route = all.iter().find(|r| r.name == format!("app-{}", web.id)).expect("the deployed app routes");
    let up = route.upstream.as_ref().unwrap();
    assert_eq!((up.scheme.as_str(), up.host.as_str(), up.port, up.pass_host), ("http", "dockfly-app-web-1", 8080, true));
    assert!(route.hosts.contains(&"web.test".to_string()));
    assert!(all.iter().all(|r| !r.hosts.contains(&"idle.test".to_string())), "an app without a deployment does not route");

    // SSL apps are in the certificates list, even the idle one.
    let (_, certs) = send(&app, Method::GET, "/api/certificates", "").await;
    let domains: Vec<&str> = certs.as_array().unwrap().iter().map(|c| c["domain"].as_str().unwrap()).collect();
    assert_eq!(domains, ["idle.test", "web.test"]);
    assert!(table.cert_requests.iter().any(|r| r.domains == ["web.test"]));

    // A stopped app no longer routes but still holds its access list.
    s.set_app_stopped(web.id, true).await.unwrap();
    app.state.apply().await.unwrap();
    let table = app.state.shared.table.load();
    assert!(table.web.iter().chain(table.secure.iter()).all(|r| r.name != format!("app-{}", web.id)));
    let (_, lists) = send(&app, Method::GET, "/api/access-lists", "").await;
    assert_eq!(lists[0]["used_by"], 1);
    let (code, body) = send(&app, Method::DELETE, "/api/access-lists/1", "").await;
    assert_eq!((code, &body["code"]), (StatusCode::CONFLICT, &json!("access_list_in_use")), "{body}");
}
