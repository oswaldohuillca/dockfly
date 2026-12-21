//! Git accounts, the panel's settings and the link of a site to its repository, against `FakeGit`.

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};

use common::fake_git::{self, FakeGit};
use common::{TestApp, while_held};
use dockfly::builder::Hooks;
use dockfly::gitauth::Providers;
use dockfly::store::{AUTH_GITHUB_APP, Deployment, GitConnection, GitHubApp, SiteGit};
use reqwest::header::HOST;
use reqwest::{Client, Method};
use sea_orm::ConnectionTrait;
use serde_json::{Value, json};

const PKCS1: &str = include_str!("fixtures/certs/rsa-pkcs1.key");
const TOKEN: &str = "ghp_marker-7731";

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

/// The status and the error code of an answer.
fn code(answer: &(u16, Value)) -> (u16, &str) {
    (answer.0, answer.1["code"].as_str().unwrap_or_default())
}

/// An app with its administrator logged in, and the provider.
async fn start(proxy: bool) -> (TestApp, FakeGit) {
    let (app, git) = (common::start_configured(|c| c.proxy = proxy).await, fake_git::start().await);
    let admin = json!({"name": "Admin", "email": "admin@test.com", "password": "secret123"});
    assert_eq!(send(&app, Method::POST, "/setup", admin).await.0, 201);
    (app, git)
}

async fn create_site(app: &TestApp, name: &str) {
    let site = json!({"name": name, "domains": [format!("{name}.test")], "previews": true});
    assert_eq!(send(app, Method::POST, "/sites", site).await.0, 201);
}

async fn connect(app: &TestApp, git: &FakeGit) -> Value {
    let input = json!({"provider": "github", "base_url": git.url(), "token": format!(" {TOKEN}\n")});
    let (code, conn) = send(app, Method::POST, "/git/connections", input).await;
    assert_eq!(code, 201, "{conn}");
    conn
}

/// The site `web` (1) and the account 1.
async fn start_ready() -> (TestApp, FakeGit) {
    let (app, git) = start(false).await;
    connect(&app, &git).await;
    create_site(&app, "web").await;
    (app, git)
}

/// The usual link, with the fields of `extra` changed.
fn link(extra: Value) -> Value {
    let mut v = json!({"connection_id": 1, "repo": "oswa/web", "branch": "main"});
    v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    v
}

async fn put_link(app: &TestApp, extra: Value) -> (u16, Value) {
    send(app, Method::PUT, "/sites/1/git", link(extra)).await
}

async fn stored(app: &TestApp) -> SiteGit {
    app.state.store.get_site(1).await.unwrap().unwrap().git
}

/// The requests about webhooks that the provider got.
fn hook_calls(git: &FakeGit) -> Vec<String> {
    let seen = git.requests().into_iter().filter(|r| r.path.contains("/hooks"));
    seen.map(|r| format!("{} {}", r.method, r.path.trim_start_matches("/api/v3"))).collect()
}

async fn invite(app: &TestApp, role: &str) -> Client {
    let user = json!({"name": role, "email": format!("{role}@test.com"), "role": role});
    let (_, inv) = send(app, Method::POST, "/users", user).await;
    let token = inv["link"].as_str().unwrap().split("/invite/").nth(1).unwrap();
    let c = Client::builder().cookie_store(true).build().unwrap();
    assert_eq!(send_as(&c, app, Method::POST, &format!("/invite/{token}"), json!({"password": "user-secret"})).await.0, 200);
    c
}

async fn public_url(app: &TestApp, url: &str) -> (u16, Value) {
    send(app, Method::PUT, "/settings", json!({"public_url": url})).await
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

#[tokio::test]
async fn tokens_are_sealed_and_never_returned() {
    let log = Log::default();
    let writer = log.clone();
    let sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    // For the whole binary: with a per-thread subscriber, the tests running in parallel can switch
    // off the log lines this test looks at.
    tracing::subscriber::set_global_default(sub).unwrap();

    let (app, git) = start(false).await;
    create_site(&app, "web").await;
    public_url(&app, "https://dockfly.example.com").await;
    let conn = connect(&app, &git).await;
    assert_eq!((&conn["id"], &conn["username"], &conn["auth_type"]), (&json!(1), &json!("oswa"), &json!("token")));
    assert_eq!(conn["base_url"], format!("{}/api/v3", git.url()));
    let env_marker = "env-marker-5512";
    let (status, linked) = put_link(&app, json!({"env": {"KEY": env_marker}})).await;
    assert_eq!(status, 200, "{linked}");
    git.fail_webhooks();
    let mut seen = format!("{conn}{linked}");
    for path in ["/git/connections", "/git/connections/", "/git/connections/1/repos", "/git/connections/1/branches?repo=oswa/web", "/sites/1", "/sites"] {
        let (status, body) = get(&app, path).await;
        assert_eq!(status, 200, "{path}: {body}");
        seen += &body.to_string();
    }
    // A provider error, with the token in use.
    seen += &put_link(&app, json!({"branch": "nope"})).await.1.to_string();

    let row = app.state.store.get_git_connection(1).await.unwrap().unwrap();
    assert_eq!(app.state.secrets.open(&row.token_enc).unwrap(), TOKEN.as_bytes());
    let site = stored(&app).await;
    assert_eq!(app.state.secrets.open(&site.build_env_enc).unwrap(), json!({"KEY": env_marker}).to_string().as_bytes());
    assert_eq!(site.webhook_secret.len(), 64);
    let mut db = std::fs::read(app.dir.path().join("dockfly.db")).unwrap();
    db.extend(std::fs::read(app.dir.path().join("dockfly.db-wal")).unwrap_or_default());
    assert!(db.windows(8).any(|w| w == b"oswa/web"), "the rows are in these files");
    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("/api/git/connections"), "{logged}");
    for marker in [TOKEN, env_marker] {
        assert!(!seen.contains(marker), "{marker} in {seen}");
        assert!(!logged.contains(marker), "{marker} in {logged}");
        assert!(!db.windows(marker.len()).any(|w| w == marker.as_bytes()), "{marker} in the database");
    }
    // As in Go, the webhook secret is not sealed.
    assert!(!seen.contains(&site.webhook_secret) && !logged.contains(&site.webhook_secret));
}

#[tokio::test]
async fn connection_errors() {
    let (app, git) = start(false).await;
    let create = |provider: &str, url: &str, token: &str| {
        let body = json!({"provider": provider, "base_url": url, "token": token});
        let app = &app;
        async move { send(app, Method::POST, "/git/connections", body).await }
    };
    assert_eq!(code(&create("bitbucket", "", "").await), (400, "git_invalid_provider"));
    assert_eq!(code(&create("github", "", "  ").await), (400, "git_token_required"));
    let r = create("github", "ftp://x", "t").await;
    assert_eq!((code(&r), &r.1["error"]), ((400, "unexpected_error"), &json!("invalid URL: \"ftp://x\"")));
    for provider in ["github", "gitlab"] {
        let r = create(provider, git.url(), "invalid").await;
        assert_eq!(code(&r), (400, "git_token_check_failed"));
        assert_eq!(r.1["error"], "Couldn't verify the token: invalid or expired token");
    }
    let r = create("github", "http://169.254.169.254", "t").await;
    assert_eq!(code(&r), (400, "git_token_check_failed"));
    assert!(r.1["params"]["detail"].as_str().unwrap().contains("destination not allowed"), "{}", r.1);
    assert_eq!(code(&send(&app, Method::POST, "/git/connections", json!({"tokn": "x"})).await), (400, "invalid_json"));
    assert_eq!(get(&app, "/git/connections").await, (200, json!([])));

    for path in ["/git/connections/7/repos", "/git/connections/7/branches"] {
        assert_eq!(code(&get(&app, path).await), (404, "git_connection_not_found"));
    }
    assert_eq!(code(&send(&app, Method::DELETE, "/git/connections/7", Value::Null).await), (404, "git_connection_not_found"));
    assert_eq!(code(&send(&app, Method::DELETE, "/git/connections/x", Value::Null).await), (400, "invalid_id"));

    connect(&app, &git).await;
    let (status, repos) = get(&app, "/git/connections/1/repos?q=WEB").await;
    assert_eq!((status, &repos[0]["full_name"], &repos[0]["default_branch"]), (200, &json!("oswa/web"), &json!("main")));
    assert_eq!(get(&app, "/git/connections/1/repos?q=zzz&q=web&x=%ff").await, (200, json!([])));
    assert_eq!(get(&app, "/git/connections/1/branches?repo=oswa/web").await, (200, json!(["main"])));
    let r = get(&app, "/git/connections/1/branches?repo=oswa/none").await;
    assert_eq!((code(&r), &r.1["error"]), ((502, "unexpected_error"), &json!("not found, or the token has no access")));
}

#[tokio::test]
async fn a_connection_in_use_is_not_deleted() {
    let (app, git) = start_ready().await;
    assert_eq!(put_link(&app, json!({})).await.0, 200);
    let sql = "INSERT INTO apps (name, source, git_connection_id, created_at, updated_at) VALUES ('api', 'git', 1, '2026-01-01 00:00:00+00:00', '2026-01-01 00:00:00+00:00')";
    app.state.store.db().execute_unprepared(sql).await.unwrap();
    for (users, unlink) in [("web, api", "/sites/1/git"), ("api", "")] {
        let r = send(&app, Method::DELETE, "/git/connections/1", Value::Null).await;
        assert_eq!((code(&r), &r.1["params"]["sites"]), ((409, "git_connection_in_use"), &json!(users)));
        if !unlink.is_empty() {
            assert_eq!(send(&app, Method::DELETE, unlink, Value::Null).await.0, 204);
        }
    }
    app.state.store.db().execute_unprepared("DELETE FROM apps").await.unwrap();
    assert_eq!(send(&app, Method::DELETE, "/git/connections/1", Value::Null).await.0, 204);
    assert_eq!(get(&app, "/git/connections").await.1, json!([]));
    assert!(hook_calls(&git).is_empty());
}

#[tokio::test]
async fn deleting_a_connection_forgets_its_token() {
    let (app, git) = start(false).await;
    let conn = app_connection(&app, &git, true).await;
    for _ in 0..2 {
        assert_eq!(get(&app, "/git/connections/1/repos").await.0, 200);
    }
    assert_eq!(git.installation_tokens(), 1);
    assert_eq!(send(&app, Method::DELETE, "/git/connections/1", Value::Null).await.0, 204);
    app.state.git.provider(&conn).await.unwrap();
    assert_eq!(git.installation_tokens(), 2);
}

/// A GitHub App (`active`: with its webhook) and the connection of its installation 9.
async fn app_connection(app: &TestApp, git: &FakeGit, active: bool) -> GitConnection {
    let st = &app.state;
    let mut gh = GitHubApp {
        api_url: git.url().into(),
        app_id: 77,
        name: "Dockfly".into(),
        private_key_enc: st.secrets.seal(PKCS1.as_bytes()),
        webhook_active: active,
        ..Default::default()
    };
    st.store.create_github_app(&mut gh).await.unwrap();
    let mut conn = GitConnection {
        provider: "github".into(),
        auth_type: AUTH_GITHUB_APP.into(),
        base_url: git.url().into(),
        github_app_id: Some(gh.id),
        installation_id: Some(9),
        ..Default::default()
    };
    st.store.create_git_connection(&mut conn).await.unwrap();
    conn
}

#[tokio::test]
async fn site_link_validation() {
    let (app, _git) = start_ready().await;
    for (extra, want, param) in [
        (json!({"connection_id": 0, "repo": ""}), "git_connection_required", None),
        (json!({"connection_id": null}), "git_connection_required", None),
        (json!({"repo": "/web/"}), "git_repo_required", None),
        (json!({"branch": "  "}), "git_branch_required", None),
        (json!({"build_image": "node; rm"}), "git_invalid_build_image", Some(json!({"image": "node; rm"}))),
        (json!({"root_dir": "../etc"}), "git_root_dir_dotdot", None),
        (json!({"output_dir": "a/../b"}), "git_output_dir_dotdot", None),
        (json!({"env": {"1BAD": "x"}}), "git_invalid_env_name", Some(json!({"name": "1BAD"}))),
        (json!({"env": {"A\n": "x"}}), "git_invalid_env_name", Some(json!({"name": "A\n"}))),
        (json!({"connection_id": 9}), "git_connection_missing", None),
    ] {
        let r = put_link(&app, extra.clone()).await;
        assert_eq!(code(&r), (400, want), "{extra}");
        assert_eq!(r.1.get("params"), param.as_ref(), "{extra}");
    }
    let r = put_link(&app, json!({"branch": "nope"})).await;
    assert_eq!(code(&r), (400, "git_branch_unreachable"));
    assert_eq!(r.1["error"], "Couldn't access oswa/web (nope): error 422: No commit found for the ref nope");
    assert_eq!(code(&put_link(&app, json!({"repo": "../web"})).await), (400, "git_branch_unreachable"));
    // The site comes before the body.
    assert_eq!(code(&send(&app, Method::PUT, "/sites/7/git", json!({"x": 1})).await), (404, "site_not_found"));
    assert_eq!(code(&put_link(&app, json!({"x": 1})).await), (400, "invalid_json"));
    assert_eq!(stored(&app).await.repo, "");

    // What is accepted is cleaned up.
    let (status, body) = put_link(
        &app,
        json!({"repo": " /oswa/web/ ", "branch": " main ", "root_dir": " ./site//docs/ ", "output_dir": ".",
            "install_command": " npm ci ", "build_command": "npm run build\n", "build_image": " node:22-alpine ", "env": null}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    for (key, want) in [
        ("repo", "oswa/web"), ("branch", "main"), ("root_dir", "site/docs"), ("output_dir", ""),
        ("install_command", "npm ci"), ("build_command", "npm run build"), ("build_image", "node:22-alpine"),
    ] {
        assert_eq!(body["site"][key], want, "{key}");
    }
    assert_eq!((&body["site"]["name"], &body["site"]["git_connection_id"]), (&json!("web"), &json!(1)));
}

#[tokio::test]
async fn linking_warnings() {
    let (app, git) = start_ready().await;
    let (status, body) = put_link(&app, json!({})).await;
    assert_eq!((status, &body["webhook_warning"]["code"]), (200, &json!("webhook_public_url_missing")));
    assert_eq!(stored(&app).await.webhook_id, "");

    assert_eq!(public_url(&app, "https://dockfly.example.com/").await.0, 200);
    let (status, body) = put_link(&app, json!({})).await;
    assert_eq!((status, body.get("webhook_warning")), (200, Some(&Value::Null)));
    assert_eq!(body["site"]["webhook_id"], "42");
    let first = stored(&app).await;
    let sent = git.requests().into_iter().find(|r| r.method == "POST").unwrap();
    let sent: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(sent["config"]["url"], "https://dockfly.example.com/api/hooks/github/1");
    assert_eq!(sent["config"]["secret"], first.webhook_secret);

    // Changing the build keeps the webhook; another repository gets its own.
    assert_eq!(put_link(&app, json!({"build_command": "make"})).await.0, 200);
    assert_eq!(stored(&app).await.webhook_secret, first.webhook_secret);
    git.set_repo("oswa/other", &["main"]);
    assert_eq!(put_link(&app, json!({"repo": "oswa/other"})).await.0, 200);
    let second = stored(&app).await;
    assert_eq!((second.repo.as_str(), second.webhook_id.as_str()), ("oswa/other", "42"));
    assert_ne!(second.webhook_secret, first.webhook_secret);
    assert_eq!(hook_calls(&git), ["POST /repos/oswa/web/hooks", "DELETE /repos/oswa/web/hooks/42", "POST /repos/oswa/other/hooks"]);

    // The old webhook goes away even if the new one can't be created, here through another account.
    connect(&app, &git).await;
    git.fail_webhooks();
    let (status, body) = put_link(&app, json!({"repo": "oswa/other", "connection_id": 2})).await;
    assert_eq!((status, &body["webhook_warning"]["code"]), (200, &json!("webhook_create_failed")));
    assert_eq!(body["webhook_warning"]["error"], "Couldn't create the webhook: error 500: Server Error");
    assert_eq!(hook_calls(&git)[3..], ["DELETE /repos/oswa/other/hooks/42", "POST /repos/oswa/other/hooks"]);
    let g = stored(&app).await;
    assert_eq!((g.git_connection_id, g.webhook_id.as_str(), g.webhook_secret.as_str()), (Some(2), "", ""));

    // With a GitHub App the pushes arrive through the app's webhook.
    app_connection(&app, &git, true).await;
    let (status, body) = put_link(&app, json!({"repo": "oswa/other", "connection_id": 3})).await;
    assert_eq!((status, &body["webhook_warning"], &body["site"]["webhook_id"]), (200, &Value::Null, &json!("github-app")));
}

/// Two changes to the link of one site run one after the other.
#[tokio::test]
async fn two_first_links_create_one_webhook() {
    let (app, git) = start_ready().await;
    public_url(&app, "https://dockfly.example.com").await;
    let (a, b) = while_held(&git, "/hooks", put_link(&app, json!({})), put_link(&app, json!({}))).await;
    assert_eq!((a.0, b.0), (200, 200));
    assert_eq!(hook_calls(&git), ["POST /repos/oswa/web/hooks"]);
    let sent = git.requests().into_iter().find(|r| r.method == "POST").unwrap();
    let sent: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(sent["config"]["secret"], stored(&app).await.webhook_secret);
}

#[tokio::test]
async fn unlinking_during_a_save_leaves_no_webhook() {
    let (app, git) = start_ready().await;
    public_url(&app, "https://dockfly.example.com").await;
    assert_eq!(put_link(&app, json!({})).await.0, 200);
    let unlink = send(&app, Method::DELETE, "/sites/1/git", Value::Null);
    let (a, b) = while_held(&git, "/commits/", put_link(&app, json!({})), unlink).await;
    assert_eq!((a.0, b.0), (200, 204));
    let g = stored(&app).await;
    assert_eq!((g.repo.as_str(), g.webhook_id.as_str()), ("", ""));
    assert_eq!(hook_calls(&git), ["POST /repos/oswa/web/hooks", "DELETE /repos/oswa/web/hooks/42"]);
}

#[tokio::test]
async fn deleting_a_site_during_a_link_leaves_no_webhook() {
    let (app, git) = start_ready().await;
    public_url(&app, "https://dockfly.example.com").await;
    let delete = send(&app, Method::DELETE, "/sites/1", Value::Null);
    let (a, b) = while_held(&git, "/hooks", put_link(&app, json!({})), delete).await;
    assert_eq!((a.0, b.0), (200, 204));
    assert_eq!(hook_calls(&git), ["POST /repos/oswa/web/hooks", "DELETE /repos/oswa/web/hooks/42"]);
}

#[tokio::test]
async fn unlinking_keeps_the_deployments() {
    let (app, git) = start_ready().await;
    public_url(&app, "https://dockfly.example.com").await;
    let st = &app.state;
    assert_eq!(put_link(&app, json!({"env": {"A": "1"}})).await.0, 200);
    st.store.set_site_deploy_hook(1, "hook-token").await.unwrap();
    st.store.create_deployment(&mut Deployment { site_id: 1, ..Default::default() }).await.unwrap();

    assert_eq!(send(&app, Method::DELETE, "/sites/1/git", Value::Null).await, (204, Value::Null));
    assert_eq!(hook_calls(&git).last().unwrap(), "DELETE /repos/oswa/web/hooks/42");
    let (_, body) = get(&app, "/sites/1").await;
    assert_eq!((&body["site"]["repo"], &body["site"]["git_connection_id"]), (&json!(""), &Value::Null));
    assert_eq!(body["deployments"].as_array().unwrap().len(), 1);
    let g = stored(&app).await;
    assert!(g.webhook_id.is_empty() && g.webhook_secret.is_empty() && g.build_env_enc.is_empty());
    assert_eq!(g.deploy_hook, "hook-token");
    assert_eq!(get(&app, "/sites/1/git/env").await, (200, json!({})));
    assert_eq!(code(&send(&app, Method::DELETE, "/sites/7/git", Value::Null).await), (404, "site_not_found"));
}

#[tokio::test]
async fn deployer_cannot_link_repos() {
    let (app, git) = start_ready().await;
    create_site(&app, "other").await;
    connect(&app, &git).await;
    assert_eq!(put_link(&app, json!({})).await.0, 200);
    let (dev, viewer) = (invite(&app, "deployer").await, invite(&app, "viewer").await);

    for c in [&dev, &viewer] {
        assert_eq!(send_as(c, &app, Method::GET, "/git/connections/1/repos", Value::Null).await.0, 403);
        assert_eq!(send_as(c, &app, Method::GET, "/git/connections/1/branches?repo=oswa/web", Value::Null).await.0, 403);
        assert_eq!(send_as(c, &app, Method::PUT, "/settings", json!({"public_url": ""})).await.0, 403);
    }
    for (site, extra) in [(2, json!({})), (1, json!({"repo": "oswa/other"})), (1, json!({"connection_id": 2})), (1, json!({"connection_id": 9}))] {
        let r = send_as(&dev, &app, Method::PUT, &format!("/sites/{site}/git"), link(extra.clone())).await;
        assert_eq!(code(&r), (403, "repo_link_admin_only"), "{site} {extra}");
    }
    let (status, body) = send_as(&dev, &app, Method::PUT, "/sites/1/git", link(json!({"build_command": "echo hello"}))).await;
    assert_eq!((status, &body["site"]["build_command"]), (200, &json!("echo hello")));

    // An administrator's deployer token has the deployer's limits.
    let (_, token) = send(&app, Method::POST, "/tokens", json!({"name": "ci", "role": "deployer"})).await;
    let r = Client::new().put(format!("{}/api/sites/2/git", app.base)).bearer_auth(token["token"].as_str().unwrap());
    let r = r.json(&link(json!({}))).send().await.unwrap();
    assert_eq!(code(&(r.status().as_u16(), r.json().await.unwrap())), (403, "repo_link_admin_only"));
}

#[tokio::test]
async fn env_is_for_deployers() {
    let (app, _git) = start_ready().await;
    let env = json!({"API_URL": "https://x/?a=1&b=<2>", "EMPTY": null});
    assert_eq!(put_link(&app, json!({"env": env})).await.0, 200);
    let want = json!({"API_URL": "https://x/?a=1&b=<2>", "EMPTY": ""});
    let (dev, viewer) = (invite(&app, "deployer").await, invite(&app, "viewer").await);
    assert_eq!(send_as(&dev, &app, Method::GET, "/sites/1/git/env", Value::Null).await, (200, want.clone()));
    let r = send_as(&viewer, &app, Method::GET, "/sites/1/git/env", Value::Null).await;
    assert_eq!(code(&r), (403, "role_forbidden"));

    // Without `env` the stored one stays; an empty one clears it.
    assert_eq!(put_link(&app, json!({})).await.0, 200);
    assert_eq!(get(&app, "/sites/1/git/env").await.1, want);
    assert_eq!(put_link(&app, json!({"env": {}})).await.0, 200);
    assert_eq!(get(&app, "/sites/1/git/env").await, (200, json!({})));
    assert_eq!(code(&get(&app, "/sites/7/git/env").await), (404, "site_not_found"));
}

async fn put_settings(app: &TestApp, body: Value) -> (u16, Value) {
    send(app, Method::PUT, "/settings", body).await
}

/// What a visitor gets from the preview `dev` of `web`.
async fn preview(app: &TestApp, domain: &str) -> u16 {
    let c = Client::builder().no_proxy().build().unwrap();
    let r = c.get(format!("http://127.0.0.1:{}/", app.http_port)).header(HOST, format!("dev--web.{domain}"));
    r.send().await.unwrap().status().as_u16()
}

#[tokio::test]
async fn settings_partial_update() {
    let (app, _git) = start(true).await;
    create_site(&app, "web").await;
    let st = &app.state;
    let mut d = Deployment { site_id: 1, branch: "dev".into(), preview: "dev".into(), ..Default::default() };
    st.store.create_deployment(&mut d).await.unwrap();
    let mut staging = st.pages.new_staging(1).unwrap();
    staging.add("index.html", &mut &b"dev"[..]).unwrap();
    st.pages.commit(staging, 1, d.id).unwrap();
    st.publish(1, d.id).await.unwrap();
    let list = json!({"name": "office", "allow_ips": ["10.0.0.0/8"]});
    assert_eq!(send(&app, Method::POST, "/access-lists", list).await.0, 201);

    let empty = json!({"public_url": "", "preview_domain": "", "preview_access_list_id": null, "preview_ssl": false});
    assert_eq!(get(&app, "/settings").await, (200, empty.clone()));
    assert_eq!(put_settings(&app, json!({"public_url": null})).await, (200, json!({"settings": empty, "warnings": null})));
    let (status, body) = public_url(&app, " https://dockfly.example.com// ").await;
    assert_eq!((status, &body["settings"]["public_url"]), (200, &json!("https://dockfly.example.com")));

    // The preview domain changes the routing at once.
    assert_eq!(preview(&app, "pv.test").await, 404);
    let (status, body) = put_settings(&app, json!({"preview_domain": " PV.Test. "})).await;
    let mut want = json!({"public_url": "https://dockfly.example.com", "preview_domain": "pv.test", "preview_access_list_id": null, "preview_ssl": false});
    assert_eq!((status, &body["settings"]), (200, &want));
    assert_eq!(preview(&app, "pv.test").await, 200);

    // So does the access list, which counts as in use.
    for id in [7, -1] {
        assert_eq!(code(&put_settings(&app, json!({"preview_access_list_id": id})).await), (400, "access_list_missing"));
    }
    let (_, body) = put_settings(&app, json!({"preview_access_list_id": 1})).await;
    want["preview_access_list_id"] = json!(1);
    assert_eq!(body["settings"], want);
    assert_eq!(preview(&app, "pv.test").await, 403);
    assert_eq!(get(&app, "/access-lists").await.1[0]["used_by"], 1);
    assert_eq!(send(&app, Method::DELETE, "/access-lists/1", Value::Null).await.0, 409);
    put_settings(&app, json!({"preview_access_list_id": 0})).await;
    want["preview_access_list_id"] = Value::Null;
    assert_eq!(get(&app, "/settings").await.1, want);
    assert_eq!(preview(&app, "pv.test").await, 200);

    for bad in ["*.pv.test", "localhost", "a b.test", "https://pv.test"] {
        assert_eq!(code(&put_settings(&app, json!({"preview_domain": bad})).await), (400, "preview_domain_invalid"), "{bad}");
    }
    for bad in ["dockfly.test", "ftp://x.test", "https://", "https:x.test", "https:///x.test", "https://x.test/panel", "https://x.test/..", "javascript://x", "https:x://y"] {
        assert_eq!(code(&public_url(&app, bad).await), (400, "public_url_invalid"), "{bad}");
    }
    assert_eq!(code(&put_settings(&app, json!({"nope": 1})).await), (400, "invalid_json"));
    assert_eq!(get(&app, "/settings").await.1, want);

    let (_, body) = put_settings(&app, json!({"preview_domain": "", "public_url": ""})).await;
    assert_eq!(body["settings"], json!({"public_url": "", "preview_domain": "", "preview_access_list_id": null, "preview_ssl": false}));
    assert_eq!(preview(&app, "pv.test").await, 404);
}

/// Unlike Go, which has already saved the fields before the wrong one.
#[tokio::test]
async fn refused_settings_save_nothing() {
    let (app, _git) = start(false).await;
    let list = json!({"name": "office", "allow_ips": ["10.0.0.0/8"]});
    assert_eq!(send(&app, Method::POST, "/access-lists", list).await.0, 201);
    let before = get(&app, "/settings").await;
    let mut saved = Vec::new();
    for (domain, list, url, want) in [
        ("pv.test", 7, "https://a.test", "access_list_missing"),
        ("pv.test", 1, "ftp://a.test", "public_url_invalid"),
        ("*.pv.test", 7, "ftp://a.test", "preview_domain_invalid"),
        ("pv.test", 7, "ftp://a.test", "access_list_missing"),
    ] {
        let r = put_settings(&app, json!({"preview_domain": domain, "preview_access_list_id": list, "public_url": url})).await;
        assert_eq!(code(&r), (400, want));
        if get(&app, "/settings").await != before {
            saved.push((domain, list, url));
        }
    }
    assert!(saved.is_empty(), "refused but saved: {saved:?}");
}

#[tokio::test]
async fn settings_ssl_and_warnings() {
    let (app, git) = start(false).await;
    let dns = json!({"provider": "cloudflare", "zones": ["zone.test"], "env": {"CLOUDFLARE_DNS_API_TOKEN": "x"}});
    assert_eq!(send(&app, Method::PUT, "/dns-providers", dns).await.0, 200);
    let (_, body) = put_settings(&app, json!({"preview_domain": "pv.zone.test"})).await;
    assert_eq!(body["settings"]["preview_ssl"], true);

    // The GitHub App's webhook follows the public URL, and what fails is said.
    app_connection(&app, &git, false).await;
    assert_eq!(public_url(&app, "https://a.test").await.1["warnings"], Value::Null);
    assert!(app.state.store.get_github_app(1).await.unwrap().unwrap().webhook_active);
    git.fail_app_webhook();
    let (status, body) = public_url(&app, "https://b.test").await;
    assert_eq!((status, &body["settings"]["public_url"]), (200, &json!("https://b.test")));
    let warnings = body["warnings"].as_array().unwrap();
    assert!(warnings.len() == 1 && warnings[0].as_str().unwrap().contains("https://b.test/api/hooks/github-app"), "{warnings:?}");
}
