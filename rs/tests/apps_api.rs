//! The apps API: CRUD, validation, deploys and rollbacks, the console, logs, stats, jobs and
//! roles, against `FakeDocker` and `FakeGit`.

mod common;

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::TestApp;
use common::fake_docker::{self, CtrState, FakeDocker, frame};
use common::fake_git::{self, FakeGit};
use dockfly::docker::{AppSpec, Docker};
use dockfly::store::{self, AppDeployment};
use reqwest::{Client, Method, Response};
use sea_orm::ConnectionTrait;
use serde_json::{Value, json};

const MARKER: &str = "env-marker-9917";

async fn send_as(c: &Client, app: &TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    let mut r = c.request(m, format!("{}/api{path}", app.base));
    if !body.is_null() {
        r = r.json(&body);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn send(app: &TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    send_as(&app.client, app, m, path, body).await
}

async fn get(app: &TestApp, path: &str) -> (u16, Value) {
    send(app, Method::GET, path, Value::Null).await
}

async fn post(app: &TestApp, path: &str, body: Value) -> (u16, Value) {
    send(app, Method::POST, path, body).await
}

/// The status and the error code of an answer.
fn code(answer: &(u16, Value)) -> (u16, &str) {
    (answer.0, answer.1["code"].as_str().unwrap_or_default())
}

async fn admin(app: &TestApp) {
    let admin = json!({"name": "Admin", "email": "admin@test.com", "password": "secret123"});
    assert_eq!(post(app, "/setup", admin).await.0, 201);
}

/// Without Docker, the administrator logged in.
async fn start() -> TestApp {
    let app = common::start().await;
    admin(&app).await;
    app
}

/// With Docker played by the fake, the administrator logged in.
async fn start_docker() -> (TestApp, FakeDocker) {
    let fake = fake_docker::start().await;
    let app = common::start_with_docker(&fake).await;
    admin(&app).await;
    (app, fake)
}

/// A user with `role`, logged in.
async fn invite(app: &TestApp, role: &str) -> Client {
    let user = json!({"name": role, "email": format!("{role}@test.com"), "role": role});
    let (_, inv) = post(app, "/users", user).await;
    let token = inv["link"].as_str().unwrap().split("/invite/").nth(1).unwrap();
    let c = Client::builder().cookie_store(true).build().unwrap();
    assert_eq!(send_as(&c, app, Method::POST, &format!("/invite/{token}"), json!({"password": "user-secret"})).await.0, 200);
    c
}

/// Creates an image app through the API; returns its id.
async fn image_app(app: &TestApp, name: &str, extra: Value) -> i64 {
    let mut body = json!({"name": name, "source": "image", "image": "nginx"});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let (status, res) = post(app, "/apps", body).await;
    assert_eq!(status, 201, "{res}");
    res["app"]["id"].as_i64().unwrap()
}

/// Makes a running container the app's current deployment, as a deploy leaves it. Returns the
/// container's name.
async fn live(app: &TestApp, fake: &FakeDocker, id: i64) -> String {
    let st = &app.state.store;
    let a = st.get_app(id).await.unwrap().unwrap();
    let mut d = AppDeployment {
        app_id: id,
        status: store::DEPLOY_RUNNING.into(),
        trigger: store::TRIGGER_MANUAL.into(),
        image: "nginx:latest".into(),
        ..Default::default()
    };
    st.create_app_deployment(&mut d).await.unwrap();
    d.container = dockfly::apps::container_name(&a, d.id);
    st.update_app_deployment(&d).await.unwrap();
    fake.add_image("nginx:latest");
    let dc = docker(fake);
    let spec = AppSpec { name: d.container.clone(), image: "nginx:latest".into(), ..Default::default() };
    let cid = dc.create_app_container(&spec).await.unwrap();
    dc.start_container(&cid).await.unwrap();
    st.go_live(id, d.id).await.unwrap();
    d.container
}

/// A client of the fake, to set the scene.
fn docker(fake: &FakeDocker) -> Docker {
    Docker::connect(&fake.socket()).unwrap()
}

/// Whether the proxy routes the app.
fn routed(app: &TestApp, id: i64) -> bool {
    let table = app.state.shared.table.load();
    table.web.iter().chain(table.secure.iter()).any(|r| r.name == format!("app-{id}"))
}

/// A followed SSE stream.
struct Events {
    response: Response,
    buf: Vec<u8>,
}

impl Events {
    /// Opens `path` and checks the headers of a log stream.
    async fn open(app: &TestApp, path: &str) -> Events {
        let r = app.client.get(format!("{}/api{path}", app.base)).send().await.unwrap();
        assert_eq!(r.status(), 200, "{path}");
        for (name, want) in [("content-type", "text/event-stream"), ("cache-control", "no-cache"), ("x-accel-buffering", "no")] {
            assert_eq!(r.headers()[name], want, "{name}");
        }
        Events { response: r, buf: Vec::new() }
    }

    /// The next event and its data within `wait`; `Some(None)` once the stream ends, `None` if
    /// nothing came in time.
    async fn within(&mut self, wait: Duration) -> Option<Option<(String, Value)>> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some(end) = self.buf.windows(2).position(|w| w == b"\n\n") {
                let event: Vec<u8> = self.buf.drain(..end + 2).collect();
                let event = String::from_utf8(event).unwrap();
                let (name, data) = event.trim_end().split_once('\n').unwrap();
                let data = serde_json::from_str(data.strip_prefix("data: ").unwrap()).unwrap();
                return Some(Some((name.strip_prefix("event: ").unwrap().into(), data)));
            }
            match tokio::time::timeout_at(deadline, self.response.chunk()).await {
                Err(_) => return None,
                Ok(chunk) => match chunk.unwrap() {
                    Some(chunk) => self.buf.extend_from_slice(&chunk),
                    None => {
                        assert!(self.buf.is_empty());
                        return Some(None);
                    }
                },
            }
        }
    }

    async fn next(&mut self) -> Option<(String, Value)> {
        self.within(Duration::from_secs(20)).await.expect("an event in time")
    }

    async fn expect(&mut self, name: &str) -> Value {
        let (got, data) = self.next().await.expect("an event");
        assert_eq!(got, name, "{data}");
        data
    }
}

/// Go's `TestAppsAPI`.
#[tokio::test]
async fn apps_api() {
    let app = start().await;
    assert_eq!(post(&app, "/sites", json!({"name": "web", "domains": ["web.test"]})).await.0, 201);

    for (case, body) in [
        ("invalid name", json!({"name": "Mi App", "source": "image", "image": "nginx"})),
        ("invalid image", json!({"name": "a", "source": "image", "image": "not valid!"})),
        ("domain with no port", json!({"name": "a", "source": "image", "image": "nginx", "domains": ["a.test"]})),
        ("relative volume", json!({"name": "a", "source": "image", "image": "nginx", "volumes": [{"name": "data", "path": "data"}]})),
        ("unclosed quote", json!({"name": "a", "source": "image", "image": "nginx", "command": "sh -c 'x"})),
        ("git with no repo", json!({"name": "a", "source": "git"})),
    ] {
        let (status, res) = post(&app, "/apps", body).await;
        assert_eq!(status, 400, "{case}: {res}");
    }
    let r = post(&app, "/apps", json!({"name": "a", "source": "image", "image": "nginx", "port": 80, "domains": ["web.test"]})).await;
    assert_eq!((code(&r), &r.1["params"]), ((409, "domain_in_use"), &json!({"kind": "site", "domain": "web.test"})));

    let body = json!({"name": "api", "source": "image", "image": "ghcr.io/oswa/api:1.2", "port": 3000,
        "domains": ["API.test"], "ssl": true, "env": {"DATABASE_URL": "postgres://postgres:5432/db"},
        "volumes": [{"name": "data", "path": "/data"}], "health_path": "health", "deploy": true});
    let (status, res) = post(&app, "/apps", body).await;
    assert_eq!(status, 201, "{res}");
    let a = &res["app"];
    assert_eq!((&a["health_path"], &a["domains"], &a["force_https"]), (&json!("/health"), &json!(["api.test"]), &json!(false)));
    // Without Docker it can't deploy: a warning, and the app stays.
    assert!(res["deploy_error"].as_str().unwrap().contains("Docker"), "{res}");
    assert_eq!((&res["deployment"], &res["webhook_warning"]), (&Value::Null, &Value::Null));
    assert!(a.get("env_enc").is_none() && a.get("webhook_secret").is_none(), "{a}");
    assert_eq!(get(&app, "/apps/1/env").await, (200, json!({"DATABASE_URL": "postgres://postgres:5432/db"})));
    let (status, list) = get(&app, "/apps/").await;
    assert_eq!((status, &list[0]["name"], &list[0]["state"]), (200, &json!("api"), &json!("")));

    // The name never changes (the volumes and the network depend on it) and `env: null` keeps the
    // variables.
    let body = json!({"name": "other", "source": "image", "image": "ghcr.io/oswa/api:1.3", "port": 3000, "domains": ["api.test"], "env": null});
    let (status, res) = send(&app, Method::PUT, "/apps/1", body).await;
    assert_eq!((status, &res["app"]["name"], &res["app"]["image"]), (200, &json!("api"), &json!("ghcr.io/oswa/api:1.3")), "{res}");
    assert_ne!(res["app"]["updated_at"], a["updated_at"], "the saved row is answered");
    assert_eq!(get(&app, "/apps/1/env").await.1["DATABASE_URL"], "postgres://postgres:5432/db");

    // The console: nothing runs without a command, and nothing is deployed.
    assert_eq!(code(&post(&app, "/apps/1/exec", json!({"command": "  "})).await), (400, "app_exec_empty"));
    assert_eq!(code(&post(&app, "/apps/1/exec", json!({"command": "ls"})).await), (409, "app_not_deployed"));

    // Scheduled tasks: validated, normalized and kept to their app.
    for (case, body) in [
        ("no command", json!({"command": " ", "schedule": "* * * * *", "enabled": true})),
        ("invalid schedule", json!({"command": "ls", "schedule": "every hour", "enabled": true})),
    ] {
        assert_eq!(post(&app, "/apps/1/jobs", body).await.0, 400, "{case}");
    }
    let job = json!({"command": " php artisan schedule:run ", "schedule": "*/5  * * * *", "enabled": true});
    let (status, res) = post(&app, "/apps/1/jobs", job).await;
    assert_eq!((status, &res["command"], &res["schedule"]), (201, &json!("php artisan schedule:run"), &json!("*/5 * * * *")), "{res}");
    let (status, res) = send(&app, Method::PUT, "/apps/1/jobs/1", json!({"command": "ls", "schedule": "0 3 * * *", "enabled": false})).await;
    assert_eq!((status, &res["enabled"]), (200, &json!(false)));
    assert_eq!(code(&post(&app, "/apps/1/jobs/1/run", Value::Null).await), (409, "job_app_not_running"));
    assert_eq!(send(&app, Method::DELETE, "/apps/2/jobs/1", Value::Null).await.0, 404);
    assert_eq!(send(&app, Method::DELETE, "/apps/1/jobs/1", Value::Null).await.0, 204);

    // Nothing deployed, nothing routed.
    app.state.apply().await.unwrap();
    assert!(!routed(&app, 1));
    assert_eq!(post(&app, "/apps/1/stop", Value::Null).await.0, 409);
    assert_eq!(send(&app, Method::DELETE, "/apps/1", Value::Null).await.0, 204);
    assert_eq!(code(&get(&app, "/apps/1").await), (404, "app_not_found"));
}

/// Go's `TestAppVolumesNotShared`: `shop` + `db-data` and `shop-db` + `data` are the same volume.
#[tokio::test]
async fn app_volumes_not_shared() {
    let app = start().await;
    image_app(&app, "shop", json!({"volumes": [{"name": "db-data", "path": "/d"}]})).await;
    let pg = |volume: &str| json!({"name": "shop-db", "source": "image", "image": "postgres", "volumes": [{"name": volume, "path": "/var/lib/postgresql/data"}]});
    let r = post(&app, "/apps", pg("data")).await;
    assert_eq!((code(&r), &r.1["params"]), ((409, "app_volume_shared"), &json!({"volume": "data", "app": "shop"})));
    assert_eq!(post(&app, "/apps", pg("pg")).await.0, 201);
    // An app keeps its own volumes on update.
    let body = json!({"name": "shop", "source": "image", "image": "nginx", "volumes": [{"name": "db-data", "path": "/d"}]});
    assert_eq!(send(&app, Method::PUT, "/apps/1", body).await.0, 200);
}

/// Go's `TestAppEnvValuesKeptVerbatim`.
#[tokio::test]
async fn env_values_kept_verbatim() {
    let app = start().await;
    image_app(&app, "api", json!({})).await;
    assert_eq!(get(&app, "/apps/1/env").await, (200, json!({})));
    let body = json!({"name": "api", "source": "image", "image": "nginx",
        "env": {"KEY": "foo:bar", "URL": "postgres://u:p@db:5432/x?a=b", "EMPTY": null}});
    assert_eq!(send(&app, Method::PUT, "/apps/1", body).await.0, 200);
    let want = json!({"KEY": "foo:bar", "URL": "postgres://u:p@db:5432/x?a=b", "EMPTY": ""});
    assert_eq!(get(&app, "/apps/1/env").await, (200, want));
    // An empty object clears them.
    let body = json!({"name": "api", "source": "image", "image": "nginx", "env": {}});
    assert_eq!(send(&app, Method::PUT, "/apps/1", body).await.0, 200);
    assert_eq!(get(&app, "/apps/1/env").await, (200, json!({})));
}

/// Go's `TestAppAccessListAdminOnly`.
#[tokio::test]
async fn access_list_admin_only() {
    let app = start().await;
    assert_eq!(post(&app, "/access-lists", json!({"name": "office", "allow_ips": ["10.0.0.0/8"]})).await.0, 201);
    let base = json!({"name": "api", "source": "image", "image": "nginx", "port": 80, "domains": ["api.test"]});
    let with = |extra: Value| {
        let mut v = base.clone();
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        v
    };
    assert_eq!(post(&app, "/apps", with(json!({"access_list_id": 1}))).await.0, 201);
    let dev = invite(&app, "deployer").await;

    // The deployer edits the app without touching the list.
    let r = send_as(&dev, &app, Method::PUT, "/apps/1", with(json!({"image": "nginx:1.2", "access_list_id": 1}))).await;
    assert_eq!(r.0, 200, "{}", r.1);
    // Dropping it (by leaving it out) is the administrator's.
    let r = send_as(&dev, &app, Method::PUT, "/apps/1", with(json!({"image": "nginx:1.2"}))).await;
    assert_eq!(code(&r), (403, "app_access_admin_only"));
    assert_eq!(app.state.store.get_app(1).await.unwrap().unwrap().access_list_id, Some(1));
    assert_eq!(send(&app, Method::PUT, "/apps/1", with(json!({"image": "nginx:1.2"}))).await.0, 200);
    assert_eq!(app.state.store.get_app(1).await.unwrap().unwrap().access_list_id, None);
}

/// The `/api/apps` half of Go's `TestDeployerCannotLinkRepos`, and `TestGitConnectionInUseByApp`
/// with the app created through the API.
#[tokio::test]
async fn deployer_cannot_link_repos_to_apps() {
    let (app, git) = (start().await, fake_git::start().await);
    assert_eq!(post(&app, "/git/connections", json!({"provider": "github", "base_url": git.url(), "token": "good"})).await.0, 201);
    let dev = invite(&app, "deployer").await;
    let git_app = |extra: Value| {
        let mut v = json!({"name": "api", "source": "git", "connection_id": 1, "repo": "oswa/web", "branch": "main", "port": 8080});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        v
    };
    assert_eq!(code(&send_as(&dev, &app, Method::POST, "/apps", git_app(json!({}))).await), (403, "repo_link_admin_only"));

    let (status, res) = post(&app, "/apps", git_app(json!({}))).await;
    assert_eq!(status, 201, "{res}");
    // No public URL: no webhook, and a warning the panel can translate.
    assert_eq!(res["webhook_warning"]["code"], "webhook_public_url_missing");
    // An already linked repository: the deployer changes the branch, not the repository.
    let r = send_as(&dev, &app, Method::PUT, "/apps/1", git_app(json!({"branch": "dev"}))).await;
    assert_eq!(r.0, 200, "{}", r.1);
    for extra in [json!({"repo": "oswa/other"}), json!({"connection_id": 2})] {
        let r = send_as(&dev, &app, Method::PUT, "/apps/1", git_app(extra.clone())).await;
        assert_eq!(code(&r), (403, "repo_link_admin_only"), "{extra}");
    }
    // A deployer may still create an image app.
    assert_eq!(send_as(&dev, &app, Method::POST, "/apps", json!({"name": "img", "source": "image", "image": "nginx"})).await.0, 201);

    let r = send(&app, Method::DELETE, "/git/connections/1", Value::Null).await;
    assert_eq!((code(&r), &r.1["params"]["sites"]), ((409, "git_connection_in_use"), &json!("api")));
}

/// One request per error code of the input and the handlers, with Go's params.
#[tokio::test]
async fn app_input_errors() {
    let app = start().await;
    image_app(&app, "shop", json!({"volumes": [{"name": "db-data", "path": "/d"}]})).await;
    let img = |extra: Value| {
        let mut v = json!({"name": "a", "source": "image", "image": "nginx"});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        v
    };
    let repo = |source: &str, extra: Value| {
        let mut v = json!({"name": "a", "source": source, "connection_id": 1, "repo": "oswa/web", "branch": "main"});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        v
    };
    let cases = [
        (img(json!({"name": "-a"})), 400, "app_name_invalid", Value::Null),
        (img(json!({"name": "a".repeat(43)})), 400, "app_name_invalid", Value::Null),
        (img(json!({"image": " not valid! "})), 400, "app_image_invalid", json!({"image": " not valid! "})),
        (repo("git", json!({"branch": " "})), 400, "app_git_source_incomplete", Value::Null),
        (repo("compose", json!({"connection_id": 0})), 400, "app_git_source_incomplete", Value::Null),
        (repo("git", json!({"root_dir": "../x"})), 400, "app_root_dir_dotdot", Value::Null),
        (repo("git", json!({"dockerfile": "a/../../Dockerfile"})), 400, "app_dockerfile_dotdot", Value::Null),
        (repo("compose", json!({"compose_file": "../c.yml"})), 400, "app_compose_file_dotdot", Value::Null),
        (repo("compose", json!({"volumes": [{"name": "d", "path": "/d"}]})), 400, "app_compose_volumes", Value::Null),
        (repo("compose", json!({"port": 80, "domains": ["a.test"]})), 400, "app_compose_service_required", Value::Null),
        (img(json!({"source": "zip"})), 400, "app_source_invalid", Value::Null),
        (img(json!({"port": 65536})), 400, "app_port_invalid", Value::Null),
        (img(json!({"port": -1})), 400, "app_port_invalid", Value::Null),
        (img(json!({"domains": ["a.test"]})), 400, "app_port_required", Value::Null),
        (img(json!({"port": 80, "domains": ["bad domain"]})), 400, "invalid_domain", json!({"domain": "bad domain"})),
        (img(json!({"memory_mb": -1})), 400, "app_resources_negative", Value::Null),
        (img(json!({"cpus": -0.5})), 400, "app_resources_negative", Value::Null),
        (img(json!({"volumes": [{"name": "Data", "path": "/d"}]})), 400, "app_volume_name_invalid", json!({"name": "Data"})),
        (img(json!({"volumes": [{"name": "d", "path": "/d"}, {"name": " d ", "path": "/e"}]})), 400, "app_volume_name_invalid", json!({"name": "d"})),
        (img(json!({"volumes": [{"name": "d", "path": "/"}]})), 400, "app_volume_path_not_absolute", json!({"name": "d"})),
        (img(json!({"volumes": [{"name": "d", "path": "/d", "driver": "x"}]})), 400, "invalid_json", Value::Null),
        (img(json!({"env": {"1BAD": "x"}})), 400, "app_env_name_invalid", json!({"name": "1BAD"})),
        (img(json!({"command": "sh -c \"x"})), 400, "app_command_unclosed_quote", Value::Null),
        (img(json!({"unknown": 1})), 400, "invalid_json", Value::Null),
        (img(json!({"name": "shop"})), 409, "app_name_taken", Value::Null),
        (img(json!({"name": "shop-db", "volumes": [{"name": "data", "path": "/d"}]})), 409, "app_volume_shared", json!({"volume": "data", "app": "shop"})),
        (img(json!({"access_list_id": 9})), 400, "access_list_missing", Value::Null),
    ];
    for (body, status, want, params) in cases {
        let r = post(&app, "/apps", body.clone()).await;
        assert_eq!(code(&r), (status, want), "{body}: {}", r.1);
        if !params.is_null() {
            assert_eq!(r.1["params"], params, "{body}");
        }
    }
    // The handlers'.
    for (m, path, body, status, want) in [
        (Method::GET, "/apps/9", Value::Null, 404, "app_not_found"),
        (Method::GET, "/apps/x", Value::Null, 400, "invalid_id"),
        (Method::PUT, "/apps/9", img(json!({})), 404, "app_not_found"),
        (Method::POST, "/apps/9/deploy", Value::Null, 404, "app_not_found"),
        (Method::POST, "/apps/1/deployments/x/redeploy", Value::Null, 400, "invalid_deployment_id"),
        (Method::POST, "/apps/1/deployments/9/redeploy", Value::Null, 404, "deployment_not_found"),
        (Method::GET, "/app-deployments/0/logs", Value::Null, 400, "invalid_deployment_id"),
        (Method::POST, "/app-deployments/9/cancel", Value::Null, 404, "deployment_not_found"),
        (Method::POST, "/apps/1/exec", json!({"command": ""}), 400, "app_exec_empty"),
        (Method::POST, "/apps/1/exec", json!({"command": "ls"}), 409, "app_not_deployed"),
        (Method::GET, "/apps/1/logs", Value::Null, 409, "app_not_deployed"),
        (Method::GET, "/apps/1/stats", Value::Null, 409, "app_not_deployed"),
        (Method::POST, "/apps/1/restart", Value::Null, 409, "unexpected_error"),
        (Method::PUT, "/apps/1/jobs/9", json!({"command": "ls", "schedule": "* * * * *"}), 404, "job_not_found"),
    ] {
        let r = send(&app, m.clone(), path, body).await;
        assert_eq!(code(&r), (status, want), "{m} {path}: {}", r.1);
    }
    // `app_exec_timeout` with `"minutes": 2` is the unit test `exec_errors_like_go` (waiting two
    // minutes has no place here).
}

/// Remote servers come in phase 6: their rows are checked, and nothing reaches them.
#[tokio::test]
async fn remote_apps_wait_for_phase_6() {
    let (app, _fake) = start_docker().await;
    let st = &app.state.store;
    let sql = "INSERT INTO servers (name, token_hash, created_at) VALUES ('remote', 'h', '2026-12-01 10:00:00+00:00')";
    st.db().execute_unprepared(sql).await.unwrap();
    let on = |server: i64, source: &str| {
        json!({"name": "a", "source": source, "image": "nginx", "connection_id": 1, "repo": "oswa/web", "branch": "main", "server_id": server})
    };
    assert_eq!(code(&post(&app, "/apps", on(9, "image")).await), (400, "app_server_not_found"));
    assert_eq!(code(&post(&app, "/apps", on(1, "compose")).await), (400, "app_compose_remote"));
    let (status, res) = post(&app, "/apps", on(1, "image")).await;
    assert_eq!((status, &res["app"]["server_id"]), (201, &json!(1)), "{res}");
    // 0 is this server.
    let (status, res) = post(&app, "/apps", json!({"name": "b", "source": "image", "image": "nginx", "server_id": 0})).await;
    assert_eq!((status, &res["app"]["server_id"]), (201, &Value::Null));

    // Deployed there before: shown offline, as a server that isn't connected.
    let mut d = AppDeployment { app_id: 1, status: store::DEPLOY_RUNNING.into(), container: "dockfly-app-a-1".into(), ..Default::default() };
    st.create_app_deployment(&mut d).await.unwrap();
    st.go_live(1, d.id).await.unwrap();
    assert_eq!(get(&app, "/apps/1").await.1["app"]["state"], "offline");
    assert_eq!(get(&app, "/apps").await.1[0]["state"], "offline");
    let r = post(&app, "/apps/1/deploy", Value::Null).await;
    assert_eq!((code(&r), &r.1["error"]), ((503, "unexpected_error"), &json!("Docker is not available: mount /var/run/docker.sock")));
}

#[tokio::test]
async fn app_view_state() {
    let (app, fake) = start_docker().await;
    let id = image_app(&app, "web", json!({})).await;
    let state = || async { get(&app, &format!("/apps/{id}")).await.1["app"]["state"].clone() };
    assert_eq!(state().await, "");
    let container = live(&app, &fake, id).await;
    assert_eq!(state().await, "running");
    assert_eq!(get(&app, "/apps").await.1[0]["state"], "running");
    fake.set_state(&container, CtrState { restarting: true, ..Default::default() });
    assert_eq!(state().await, "restarting");
    fake.set_state(&container, CtrState::default());
    docker(&fake).stop_container(&container, Duration::from_secs(1)).await.unwrap();
    assert_eq!(state().await, "exited");
    docker(&fake).remove_container(&container).await.unwrap();
    assert_eq!(state().await, "missing");
    let (status, detail) = get(&app, &format!("/apps/{id}")).await;
    assert_eq!((status, &detail["deployments"][0]["container"]), (200, &json!(container)));
}

#[tokio::test]
async fn deploy_and_rollback() {
    let (app, fake) = start_docker().await;
    let st = &app.state.store;
    let web = image_app(&app, "web", json!({})).await;
    let other = image_app(&app, "other", json!({})).await;

    let (status, d) = post(&app, &format!("/apps/{web}/deploy"), Value::Null).await;
    assert_eq!((status, &d["status"], &d["trigger"], &d["app_id"]), (202, &json!("queued"), &json!("manual"), &json!(web)), "{d}");

    let row = |app_id: i64, image: &str| AppDeployment {
        app_id,
        status: store::DEPLOY_REPLACED.into(),
        image: image.into(),
        commit_sha: "old".into(),
        commit_message: "Old".into(),
        ..Default::default()
    };
    let mut old = row(web, "dockfly/web:5");
    let mut foreign = row(other, "dockfly/other:7");
    let mut imageless = row(web, "");
    for d in [&mut old, &mut foreign, &mut imageless] {
        st.create_app_deployment(d).await.unwrap();
    }
    let redeploy = |id: i64| format!("/apps/{web}/deployments/{id}/redeploy");
    assert_eq!(code(&post(&app, &redeploy(foreign.id), Value::Null).await), (400, "app_no_reusable_image"));
    assert_eq!(code(&post(&app, &redeploy(imageless.id), Value::Null).await), (400, "app_no_reusable_image"));
    assert_eq!(code(&post(&app, &redeploy(old.id), Value::Null).await), (409, "app_image_gone"));

    fake.add_image("dockfly/web:5");
    let (status, d) = post(&app, &redeploy(old.id), Value::Null).await;
    assert_eq!(status, 202, "{d}");
    assert_eq!((&d["trigger"], &d["image"], &d["commit_sha"], &d["commit_message"]), (&json!("rollback"), &json!("dockfly/web:5"), &json!("old"), &json!("Old")));
    // The rollback supersedes the deploy still in the queue.
    let first = st.get_app_deployment(1).await.unwrap().unwrap();
    assert_eq!((first.status.as_str(), first.error.as_str()), ("canceled", "superseded by a more recent deployment"));

    // Canceling: the queued one, then again.
    let id = d["id"].as_i64().unwrap();
    assert_eq!(post(&app, &format!("/app-deployments/{id}/cancel"), Value::Null).await.0, 204);
    let r = post(&app, &format!("/app-deployments/{id}/cancel"), Value::Null).await;
    assert_eq!((code(&r), &r.1["error"]), ((409, "unexpected_error"), &json!("the deployment has already finished")));
}

#[tokio::test]
async fn exec_runs_only_in_the_current_container() {
    let (app, fake) = start_docker().await;
    let web = image_app(&app, "web", json!({})).await;
    let fresh = image_app(&app, "fresh", json!({})).await;
    let current = live(&app, &fake, web).await;

    fake.set_exec_output(frame(1, b"hi\n"));
    let r = post(&app, &format!("/apps/{web}/exec"), json!({"command": "echo hi"})).await;
    assert_eq!(r, (200, json!({"exit_code": 0, "output": "hi\n", "truncated": false})));
    let execs = fake.requests_to("/exec");
    assert_eq!(execs.len(), 1);
    assert_eq!(execs[0].path, format!("/containers/{current}/exec"));
    assert_eq!(execs[0].json()["Cmd"], json!(["sh", "-c", "echo hi"]));

    // A body naming another container is refused before anything runs.
    for extra in [json!({"container": "dockfly"}), json!({"container_id": "x"})] {
        let mut body = json!({"command": "id"});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        assert_eq!(code(&post(&app, &format!("/apps/{web}/exec"), body).await), (400, "invalid_json"));
    }
    assert_eq!(code(&post(&app, &format!("/apps/{web}/exec"), json!({"command": " \t"})).await), (400, "app_exec_empty"));
    assert_eq!(code(&post(&app, &format!("/apps/{fresh}/exec"), json!({"command": "id"})).await), (409, "app_not_deployed"));
    assert_eq!(fake.requests_to("/exec").len(), 1, "nothing else ran");
}

#[tokio::test]
async fn viewer_cannot_exec_or_read_env() {
    let (app, fake) = start_docker().await;
    let id = image_app(&app, "web", json!({"env": {"KEY": "v"}})).await;
    live(&app, &fake, id).await;
    assert_eq!(post(&app, &format!("/apps/{id}/jobs"), json!({"command": "ls", "schedule": "* * * * *"})).await.0, 201);
    let (viewer, deployer) = (invite(&app, "viewer").await, invite(&app, "deployer").await);
    let calls = [
        (Method::POST, format!("/apps/{id}/exec"), json!({"command": "ls"})),
        (Method::GET, format!("/apps/{id}/env"), Value::Null),
        (Method::POST, format!("/apps/{id}/deploy"), Value::Null),
        (Method::POST, format!("/apps/{id}/jobs/1/run"), Value::Null),
        (Method::GET, format!("/apps/{id}/backups/1/download"), Value::Null),
    ];
    for (m, path, body) in &calls {
        let r = send_as(&viewer, &app, m.clone(), path, body.clone()).await;
        assert_eq!(code(&r), (403, "role_forbidden"), "{m} {path}");
        let r = send_as(&deployer, &app, m.clone(), path, body.clone()).await;
        assert_ne!(r.0, 403, "{m} {path}: {}", r.1);
    }
    // Reading the rest is a viewer's.
    for path in [format!("/apps/{id}"), "/apps".into(), format!("/apps/{id}/jobs")] {
        assert_eq!(send_as(&viewer, &app, Method::GET, &path, Value::Null).await.0, 200, "{path}");
    }
}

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
async fn app_env_is_sealed_and_never_returned() {
    let log = Log::default();
    let writer = log.clone();
    let sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(sub).unwrap();

    let (app, fake) = start_docker().await;
    docker(&fake).create_network("dockfly").await.unwrap();
    let hooks: Arc<dyn dockfly::apps::Hooks> = Arc::new(app.state.clone());
    tokio::spawn(app.state.apps.clone().run(hooks));

    let body = json!({"name": "web", "source": "image", "image": "nginx", "env": {"SECRET": MARKER}, "deploy": true});
    let (status, created) = post(&app, "/apps", body).await;
    assert_eq!(status, 201, "{created}");
    let deployment = created["deployment"]["id"].as_i64().unwrap();
    // Its deploy, to the end (no port: live after 5 s up).
    let path = app.state.apps.log_path(deployment);
    let started = Instant::now();
    let deploy_log = loop {
        let log = std::fs::read_to_string(&path).unwrap_or_default();
        if log.contains("\n✔ ") || log.contains("\n✘ ") {
            break log;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "the deploy never ended: {log}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(deploy_log.contains("\n✔ "), "{deploy_log}");

    let body = json!({"name": "web", "source": "image", "image": "nginx:1", "env": {"SECRET": MARKER, "OTHER": "x"}});
    let (status, updated) = send(&app, Method::PUT, "/apps/1", body).await;
    assert_eq!(status, 200, "{updated}");
    let mut seen = format!("{created}{updated}");
    for path in ["/apps", "/apps/", "/apps/1", "/apps/1/"] {
        let (status, body) = get(&app, path).await;
        assert_eq!(status, 200, "{path}");
        seen += &body.to_string();
    }
    assert_eq!(get(&app, "/apps/1/env").await, (200, json!({"OTHER": "x", "SECRET": MARKER})));
    // Docker does get it: that's where it's used.
    let create = fake.requests_to("/containers/create");
    assert!(create[0].json()["Env"].as_array().unwrap().contains(&json!(format!("SECRET={MARKER}"))));

    let mut db = std::fs::read(app.dir.path().join("dockfly.db")).unwrap();
    db.extend(std::fs::read(app.dir.path().join("dockfly.db-wal")).unwrap_or_default());
    assert!(db.windows(5).any(|w| w == b"nginx"), "the rows are in these files");
    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("/api/apps"), "{logged}");
    assert!(!seen.contains(MARKER), "{seen}");
    assert!(!deploy_log.contains(MARKER), "{deploy_log}");
    assert!(!logged.contains(MARKER), "{logged}");
    assert!(!db.windows(MARKER.len()).any(|w| w == MARKER.as_bytes()), "in the database");
}

#[tokio::test]
async fn logs_and_stats() {
    let (app, fake) = start_docker().await;
    let id = image_app(&app, "web", json!({})).await;
    for path in ["logs", "stats"] {
        assert_eq!(code(&get(&app, &format!("/apps/{id}/{path}")).await), (409, "app_not_deployed"), "{path}");
    }
    let container = live(&app, &fake, id).await;

    // `á` is split between two frames: no event holds half of it.
    let mut out = frame(1, b"ol\xc3");
    out.extend(frame(2, b"\xa1\n"));
    fake.set_exec_output(out);
    // Stopped, the followed log ends after its output.
    docker(&fake).stop_container(&container, Duration::from_secs(1)).await.unwrap();
    let mut events = Events::open(&app, &format!("/apps/{id}/logs")).await;
    let mut text = String::new();
    let end = loop {
        match events.next().await.expect("an event") {
            (name, data) if name == "log" => {
                let data = data.as_str().unwrap();
                assert!(!data.contains('\u{fffd}'), "{data:?}");
                text += data;
            }
            (name, data) => {
                assert_eq!(name, "end");
                break data;
            }
        }
    };
    assert_eq!((text.as_str(), end), ("olá\n", Value::Null));
    assert_eq!(events.next().await, None);

    // Go's ContainerUsage, the float as Go writes it.
    let r = app.client.get(format!("{}/api/apps/{id}/stats", app.base)).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let raw = r.text().await.unwrap();
    assert!(raw.contains(r#""cpu_percent":25,"#), "{raw}");
    assert_eq!(serde_json::from_str::<Value>(&raw).unwrap(), json!({"cpu_percent": 25, "mem_used": 400, "mem_limit": 2000}));

    // Docker's errors.
    docker(&fake).remove_container(&container).await.unwrap();
    for path in ["logs", "stats"] {
        let r = get(&app, &format!("/apps/{id}/{path}")).await;
        assert_eq!(code(&r), (502, "unexpected_error"), "{path}: {}", r.1);
        assert!(r.1["error"].as_str().unwrap().contains("No such container"), "{path}: {}", r.1);
    }
}

#[tokio::test]
async fn deployment_log_stream() {
    let app = start().await;
    let st = &app.state.store;
    let id = image_app(&app, "web", json!({})).await;
    let write = |deployment: i64, data: &str| {
        let path = app.state.apps.log_path(deployment);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::options().create(true).append(true).open(&path).unwrap().write_all(data.as_bytes()).unwrap();
    };
    let row = |status: &str| AppDeployment { app_id: id, status: status.into(), trigger: "manual".into(), ..Default::default() };

    // Finished, with its last line: everything and the end.
    let mut done = row(store::DEPLOY_LIVE);
    st.create_app_deployment(&mut done).await.unwrap();
    write(done.id, "▶ Pulling nginx\n✔ Deployed in 3s\n");
    let mut events = Events::open(&app, &format!("/app-deployments/{}/logs", done.id)).await;
    assert_eq!(events.expect("status").await["status"], "live");
    assert_eq!(events.expect("log").await, "▶ Pulling nginx\n✔ Deployed in 3s\n");
    assert_eq!(events.expect("end").await["id"], json!(done.id));
    assert_eq!(events.next().await, None);

    // Followed: the status turns final before the last line, which marks the end.
    let mut d = row(store::DEPLOY_RUNNING);
    st.create_app_deployment(&mut d).await.unwrap();
    let mut events = Events::open(&app, &format!("/app-deployments/{}/logs", d.id)).await;
    assert_eq!(events.expect("status").await["status"], "running");
    write(d.id, "▶ Pulling nginx\n");
    assert_eq!(events.expect("log").await, "▶ Pulling nginx\n");
    assert!(st.finish_app_deployment(d.id, store::DEPLOY_FAILED, "boom").await.unwrap());
    let failed = events.expect("status").await;
    assert_eq!((&failed["status"], &failed["error"]), (&json!("failed"), &json!("boom")));
    assert!(events.within(Duration::from_millis(1200)).await.is_none(), "no end before the last line");
    write(d.id, "✘ boom\n");
    assert_eq!(events.expect("log").await, "✘ boom\n");
    assert_eq!(events.expect("end").await["status"], "failed");
    assert_eq!(events.next().await, None);
}

#[tokio::test]
async fn jobs_api() {
    let (app, fake) = start_docker().await;
    let st = &app.state.store;
    let web = image_app(&app, "web", json!({})).await;
    let other = image_app(&app, "other", json!({})).await;
    let job = |command: &str, schedule: &str| json!({"command": command, "schedule": schedule, "enabled": true});

    assert_eq!(code(&post(&app, "/apps/1/jobs", job(" \n", "* * * * *")).await), (400, "job_command_required"));
    for (schedule, detail) in [
        ("every hour", "expected 5 fields (minute hour day month weekday), got 2"),
        ("60 * * * *", r#"minute: "60" is outside 0-59"#),
        ("*/0 * * * *", r#"minute: the step "0" must be a number greater than 0"#),
        ("a * * * *", r#"minute: "a" is not a number"#),
    ] {
        let r = post(&app, "/apps/1/jobs", job("ls", schedule)).await;
        assert_eq!(code(&r), (400, "job_schedule_invalid"), "{schedule}");
        assert_eq!((&r.1["params"]["detail"], &r.1["error"]), (&json!(detail), &json!(format!("Invalid schedule: {detail}"))));
    }
    assert_eq!(code(&post(&app, "/apps/1/jobs", json!({"command": "ls", "schedule": "* * * * *", "x": 1})).await), (400, "invalid_json"));
    let (status, created) = post(&app, &format!("/apps/{web}/jobs"), job("echo done", "* * * * *")).await;
    assert_eq!((status, &created["app_id"], &created["last_exit_code"]), (201, &json!(web), &Value::Null), "{created}");
    assert_eq!(get(&app, &format!("/apps/{web}/jobs")).await, (200, json!([created])));
    assert_eq!(get(&app, &format!("/apps/{other}/jobs")).await, (200, json!([])));

    // Another app's job, or no job at all.
    for (m, path, body) in [
        (Method::PUT, format!("/apps/{other}/jobs/1"), job("ls", "* * * * *")),
        (Method::DELETE, format!("/apps/{other}/jobs/1"), Value::Null),
        (Method::POST, format!("/apps/{other}/jobs/1/run"), Value::Null),
        (Method::DELETE, format!("/apps/{web}/jobs/x"), Value::Null),
        (Method::DELETE, format!("/apps/{web}/jobs/9"), Value::Null),
    ] {
        assert_eq!(code(&send(&app, m.clone(), &path, body).await), (404, "job_not_found"), "{m} {path}");
    }

    // Only while the app runs.
    let run = format!("/apps/{web}/jobs/1/run");
    assert_eq!(code(&post(&app, &run, Value::Null).await), (409, "job_app_not_running"));
    live(&app, &fake, web).await;
    st.set_app_stopped(web, true).await.unwrap();
    assert_eq!(code(&post(&app, &run, Value::Null).await), (409, "job_app_not_running"));
    st.set_app_stopped(web, false).await.unwrap();

    // Answered at once; the job goes on after the request ended, and its result is saved.
    fake.set_exec_output(frame(1, b"done\n"));
    fake.hold_streams();
    let asked = Instant::now();
    assert_eq!(post(&app, &run, Value::Null).await, (202, Value::Null));
    assert!(asked.elapsed() < Duration::from_secs(5));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(st.get_app_job(1).await.unwrap().unwrap().last_exit_code, None, "still running");
    fake.release_streams();
    let started = Instant::now();
    loop {
        let j = st.get_app_job(1).await.unwrap().unwrap();
        if j.last_exit_code.is_some() {
            assert_eq!((j.last_exit_code, j.last_output.as_str()), (Some(0), "done\n"));
            assert!(j.last_run_at.is_some());
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "the job never finished");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (status, updated) = send(&app, Method::PUT, &format!("/apps/{web}/jobs/1"), json!({"command": " ls ", "schedule": " 0  3 * * * "})).await;
    assert_eq!((status, &updated["command"], &updated["schedule"], &updated["enabled"]), (200, &json!("ls"), &json!("0 3 * * *"), &json!(false)));
    assert_eq!(send(&app, Method::DELETE, &format!("/apps/{web}/jobs/1"), Value::Null).await.0, 204);
    assert_eq!(get(&app, &format!("/apps/{web}/jobs")).await, (200, json!([])));
}

/// The webhook calls FakeGit got, without the API prefix.
fn hook_calls(git: &FakeGit) -> Vec<String> {
    let seen = git.requests().into_iter().filter(|r| r.path.contains("/hooks"));
    seen.map(|r| format!("{} {}", r.method, r.path.trim_start_matches("/api/v3"))).collect()
}

#[tokio::test]
async fn delete_app() {
    let (app, fake) = start_docker().await;
    let git = fake_git::start().await;
    assert_eq!(post(&app, "/git/connections", json!({"provider": "github", "base_url": git.url(), "token": "good"})).await.0, 201);
    assert_eq!(send(&app, Method::PUT, "/settings", json!({"public_url": "https://dockfly.example.com"})).await.0, 200);
    let body = json!({"name": "api", "source": "git", "connection_id": 1, "repo": "oswa/web", "branch": "main",
        "port": 8080, "domains": ["api.test"], "volumes": [{"name": "data", "path": "/data"}]});
    let (status, res) = post(&app, "/apps", body).await;
    assert_eq!((status, &res["webhook_warning"]), (201, &Value::Null), "{res}");
    assert_eq!(hook_calls(&git), ["POST /repos/oswa/web/hooks"]);
    let api = res["app"]["id"].as_i64().unwrap();
    let db = image_app(&app, "db", json!({"volumes": [{"name": "data", "path": "/var/lib/data"}]})).await;
    let dc = docker(&fake);
    let mut containers = Vec::new();
    for (id, volume) in [(api, "dockfly-app-api-data"), (db, "dockfly-app-db-data")] {
        containers.push(live(&app, &fake, id).await);
        dc.create_volume(volume, HashMap::new()).await.unwrap();
    }
    app.state.apply().await.unwrap();
    assert!(routed(&app, api));

    // Without `?data=1` the data stays.
    assert_eq!(send(&app, Method::DELETE, &format!("/apps/{api}"), Value::Null).await, (204, Value::Null));
    assert!(!fake.containers().contains(&containers[0]));
    assert!(fake.volume_exists("dockfly-app-api-data"));
    assert_eq!(hook_calls(&git).last().unwrap(), "DELETE /repos/oswa/web/hooks/42");
    assert!(!routed(&app, api));
    assert_eq!(code(&get(&app, &format!("/apps/{api}")).await), (404, "app_not_found"));

    assert_eq!(send(&app, Method::DELETE, &format!("/apps/{db}?data=1"), Value::Null).await.0, 204);
    assert!(!fake.containers().contains(&containers[1]));
    assert!(!fake.volume_exists("dockfly-app-db-data"));
    assert!(fake.volume_exists("dockfly-app-api-data"), "another app's data stays");
    assert_eq!(get(&app, "/apps").await, (200, json!([])));
}
