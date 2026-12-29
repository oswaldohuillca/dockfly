//! The GitHub App and GitLab OAuth flows (Go's `oauth_test.go`), against `FakeGit`.

mod common;

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::routing::{get, post};
use common::fake_git::{self, FakeGit};
use common::{TestApp, while_held};
use dockfly::api::oauth::{Kind, OAuthState, StateStore, sync_github_webhooks};
use dockfly::gitauth::Providers;
use dockfly::store::{GitConnection, GitHubApp, SETTING_PUBLIC_URL};
use reqwest::{Client, Method};
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use serde_json::{Value, json};
use url::Url;

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;
const PKCS1: &str = include_str!("fixtures/certs/rsa-pkcs1.key");

async fn send(app: &TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    send_as(&app.client, app, m, path, body).await
}

async fn send_as(c: &Client, app: &TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    let mut r = c.request(m, format!("{}/api{path}", app.base));
    if !body.is_null() {
        r = r.json(&body);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

/// An app with its administrator logged in, and the provider with a usable private key.
async fn start() -> (TestApp, FakeGit) {
    let (app, git) = (common::start().await, fake_git::start().await);
    git.set_pem(PKCS1);
    assert_eq!(send(&app, Method::POST, "/setup", serde_json::from_str(ADMIN).unwrap()).await.0, 201);
    (app, git)
}

struct Page {
    status: u16,
    location: String,
    headers: reqwest::header::HeaderMap,
    body: String,
}

/// The popup window: no session cookie (SameSite=Strict does not travel on navigations from another
/// site) and no redirects followed, so they can be inspected.
async fn browse(url: String) -> Page {
    let c = Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    let r = c.get(url).header("sec-fetch-site", "cross-site").send().await.unwrap();
    let (status, headers) = (r.status().as_u16(), r.headers().clone());
    let location = headers.get("location").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
    Page { status, location, headers, body: r.text().await.unwrap() }
}

fn param(url: &str, name: &str) -> String {
    let u = Url::parse(url).unwrap();
    u.query_pairs().find(|(k, _)| k == name).unwrap_or_else(|| panic!("no {name} in {url}")).1.into_owned()
}

/// Asks for the manifest and returns the state GitHub would send back.
async fn manifest_state(app: &TestApp, git: &FakeGit) -> String {
    let (code, start) = send(app, Method::POST, "/git/github/manifest", json!({"panel_url": app.base, "enterprise_url": git.url()})).await;
    assert_eq!(code, 200, "{start}");
    param(start["action"].as_str().unwrap(), "state")
}

/// Creates the GitHub App and returns the state for installing it.
async fn create_app(app: &TestApp, git: &FakeGit) -> String {
    let state = manifest_state(app, git).await;
    let p = browse(format!("{}/api/git/github/manifest?code=CODE1&state={state}", app.base)).await;
    assert_eq!(p.status, 302, "{}", p.body);
    param(&p.location, "state")
}

async fn save_gitlab_app(app: &TestApp, url: &str) -> Value {
    let (code, saved) =
        send(app, Method::PUT, "/git/gitlab/apps", json!({"web_url": url, "client_id": " cid ", "client_secret": "gl-app-secret"})).await;
    assert_eq!(code, 200, "{saved}");
    saved
}

async fn gitlab_state(app: &TestApp) -> String {
    let (code, res) = send(app, Method::POST, "/git/gitlab/authorize", json!({"app_id": 1, "panel_url": app.base})).await;
    assert_eq!(code, 200, "{res}");
    param(res["url"].as_str().unwrap(), "state")
}

async fn conns(app: &TestApp) -> Vec<GitConnection> {
    app.state.store.list_git_connections().await.unwrap()
}

#[tokio::test]
async fn github_app_flow() {
    let (app, git) = start().await;
    app.state.store.set_setting(SETTING_PUBLIC_URL, "https://dockfly.example.com").await.unwrap();

    // 1. The panel asks for the manifest and posts it to GitHub.
    let (code, start) = send(
        &app,
        Method::POST,
        "/git/github/manifest",
        json!({"panel_url": format!("{}/", app.base), "organization": " my org ", "enterprise_url": git.url()}),
    )
    .await;
    assert_eq!(code, 200, "{start}");
    assert_eq!(start["webhook"], true);
    let action = start["action"].as_str().unwrap();
    assert!(action.starts_with(&format!("{}/organizations/my%20org/settings/apps/new?state=", git.url())), "{action}");
    let manifest: Value = serde_json::from_str(start["manifest"].as_str().unwrap()).unwrap();
    assert_eq!(manifest["redirect_url"], format!("{}/api/git/github/manifest", app.base));
    assert_eq!(manifest["hook_attributes"]["url"], "https://dockfly.example.com/api/hooks/github-app");
    let name = manifest["name"].as_str().unwrap().strip_prefix("Dockfly ").unwrap();
    assert!(name.len() == 6 && name.bytes().all(|b| b.is_ascii_hexdigit()), "{name}");

    // 2. GitHub creates the app and comes back with a code: Dockfly sends the user to install it.
    let callback = format!("{}/api/git/github/manifest?code=CODE1&state={}", app.base, param(action, "state"));
    let p = browse(callback.clone()).await;
    assert_eq!(p.status, 302, "{}", p.body);
    assert!(p.location.starts_with(&format!("{}/apps/dockfly-oswa/installations/new?state=", git.url())), "{}", p.location);
    let install = param(&p.location, "state");
    let p = browse(callback).await;
    assert_eq!(p.status, 400);
    assert!(p.body.contains("The link expired or was already used. Click “Connect with GitHub” again."), "{}", p.body);
    assert_eq!(git.conversions(), 1);

    // 3. The user picks the organization and comes back: it ends up connected.
    let setup = format!("{}/api/git/github/setup", app.base);
    let p = browse(format!("{setup}?installation_id=9&setup_action=install&state={install}")).await;
    assert_eq!(p.status, 200, "{}", p.body);
    assert!(p.body.contains("GitHub connected: my-org") && p.body.contains("postMessage"), "{}", p.body);
    let list = conns(&app).await;
    assert_eq!(list.len(), 1);
    let c = &list[0];
    assert_eq!((c.provider.as_str(), c.auth_type.as_str(), c.username.as_str()), ("github", "github_app", "my-org"));
    assert_eq!((c.github_app_id, c.installation_id, c.account_type.as_str()), (Some(1), Some(9), "Organization"));
    assert_eq!(c.base_url, format!("{}/api/v3", git.url()));
    assert!(c.settings_url.contains("installations/9") && c.token_enc.is_empty());

    // The link for another account carries a state of its own.
    let (code, res) = send(&app, Method::POST, "/git/github/apps/1/install-url", json!({"panel_url": app.base})).await;
    assert_eq!(code, 200, "{res}");
    let state = param(res["url"].as_str().unwrap(), "state");
    assert_ne!(state, install);
    assert_eq!(browse(format!("{setup}?installation_id=10&state={state}")).await.status, 200);
    assert_eq!(conns(&app).await.len(), 2);

    // The app is listed without its secrets, and goes away with its accounts.
    let (code, apps) = send(&app, Method::GET, "/git/apps", Value::Null).await;
    assert_eq!((code, &apps["gitlab"]), (200, &json!([])));
    assert_eq!(apps["github"][0]["slug"], "dockfly-oswa");
    assert_eq!((&apps["github"][0]["webhook_active"], &apps["github"][0]["owner"]), (&json!(true), &json!("oswa")));
    assert_eq!(send(&app, Method::DELETE, "/git/github/apps/1", Value::Null).await.0, 204);
    assert!(conns(&app).await.is_empty());
    let (code, res) = send(&app, Method::DELETE, "/git/github/apps/1", Value::Null).await;
    assert_eq!((code, res["code"].as_str()), (404, Some("git_app_not_found")));
}

#[tokio::test]
async fn github_callback_failures() {
    let (app, git) = start().await;
    let setup = format!("{}/api/git/github/setup", app.base);
    let p = browse(format!("{setup}?setup_action=request")).await;
    assert_eq!(p.status, 200);
    assert!(p.body.contains("The installation was requested from an organization administrator. It will show up here once they approve it."));
    for q in ["", "?installation_id=x", "?installation_id=0"] {
        let p = browse(format!("{setup}{q}")).await;
        assert_eq!(p.status, 400);
        assert!(p.body.contains("GitHub didn&#39;t say which installation it was."), "{}", p.body);
    }

    // The installation is not one of the app's.
    let state = create_app(&app, &git).await;
    git.delete_installation(12345);
    let p = browse(format!("{setup}?installation_id=12345&state={state}")).await;
    assert_eq!(p.status, 400);
    assert!(p.body.contains("This installation doesn&#39;t belong to any GitHub App of this Dockfly."), "{}", p.body);

    // GitHub does not hand over the credentials.
    git.fail_conversion();
    let state = manifest_state(&app, &git).await;
    let p = browse(format!("{}/api/git/github/manifest?code=CODE2&state={state}", app.base)).await;
    assert_eq!(p.status, 400);
    assert!(p.body.contains("GitHub didn&#39;t return the app: not found, or the token has no access"), "{}", p.body);
    assert_eq!(app.state.store.list_github_apps().await.unwrap().len(), 1);
}

#[tokio::test]
async fn gitlab_oauth_flow() {
    let (app, git) = start().await;
    let (code, res) = send(&app, Method::POST, "/git/gitlab/authorize", json!({"app_id": 1, "panel_url": app.base})).await;
    assert_eq!((code, res["code"].as_str()), (404, Some("gitlab_app_not_configured")));
    let saved = save_gitlab_app(&app, git.url()).await;
    assert_eq!((&saved["id"], &saved["client_id"]), (&json!(1), &json!("cid")));
    assert!(saved.get("client_secret_enc").is_none());

    let (_, res) = send(&app, Method::POST, "/git/gitlab/authorize", json!({"app_id": 1, "panel_url": app.base})).await;
    let url = res["url"].as_str().unwrap();
    let callback = format!("{}/api/git/gitlab/callback", app.base);
    assert!(url.starts_with(&format!("{}/oauth/authorize?", git.url())), "{url}");
    assert_eq!((param(url, "redirect_uri"), param(url, "scope")), (callback.clone(), "api".into()));

    // Canceling in the GitLab window.
    let p = browse(format!("{callback}?error=access_denied&state={}", gitlab_state(&app).await)).await;
    assert_eq!(p.status, 400);
    assert!(p.body.contains("You canceled the authorization."), "{}", p.body);
    // A code that GitLab refuses.
    let p = browse(format!("{callback}?code=bad&state={}", gitlab_state(&app).await)).await;
    assert_eq!(p.status, 400);
    assert!(p.body.contains("GitLab rejected the authorization: invalid_grant"), "{}", p.body);
    assert!(conns(&app).await.is_empty());

    // Authorizing, twice: the account is not duplicated.
    for _ in 0..2 {
        let p = browse(format!("{callback}?code=C1&state={}", gitlab_state(&app).await)).await;
        assert_eq!(p.status, 200, "{}", p.body);
        assert!(p.body.contains("GitLab connected: oswa"), "{}", p.body);
    }
    let list = conns(&app).await;
    assert_eq!(list.len(), 1);
    let c = &list[0];
    assert_eq!((c.auth_type.as_str(), c.username.as_str(), c.gitlab_app_id), ("gitlab_oauth", "oswa", Some(1)));
    assert_eq!(c.base_url, format!("{}/api/v4", git.url()));
    assert_eq!(c.settings_url, format!("{}/-/user_settings/applications", git.url()));
    assert_eq!(c.redirect_uri, callback);
    assert!(c.token_expires_at.is_some());

    // The application is gone by the time the user comes back.
    let state = gitlab_state(&app).await;
    assert_eq!(send(&app, Method::DELETE, "/git/gitlab/apps/1", Value::Null).await.0, 204);
    assert!(conns(&app).await.is_empty());
    let p = browse(format!("{callback}?code=C1&state={state}")).await;
    assert_eq!(p.status, 400);
    assert!(p.body.contains("The GitLab application no longer exists."), "{}", p.body);
    let (code, res) = send(&app, Method::DELETE, "/git/gitlab/apps/1", Value::Null).await;
    assert_eq!((code, res["code"].as_str()), (404, Some("git_app_not_found")));
}

#[tokio::test]
async fn invalid_input() {
    let (app, _git) = start().await;
    let panel = &app.base;
    for (m, path, body, status, code) in [
        (Method::POST, "/git/github/manifest", json!({"panel_url": "ftp://x"}), 400, "invalid_panel_url"),
        (Method::POST, "/git/github/manifest", json!({"panel_url": panel, "enterprise_url": "nope"}), 400, "unexpected_error"),
        (Method::POST, "/git/github/manifest", json!({"panel_url": panel, "other": 1}), 400, "invalid_json"),
        (Method::POST, "/git/github/apps/1/install-url", json!({"panel_url": "x"}), 400, "invalid_panel_url"),
        (Method::POST, "/git/github/apps/1/install-url", json!({"panel_url": panel}), 404, "git_app_not_found"),
        (Method::POST, "/git/github/apps/0/install-url", json!({"panel_url": panel}), 400, "invalid_id"),
        (Method::DELETE, "/git/github/apps/x", Value::Null, 400, "invalid_id"),
        (Method::DELETE, "/git/gitlab/apps/-1", Value::Null, 400, "invalid_id"),
        (Method::PUT, "/git/gitlab/apps", json!({"web_url": "nope", "client_id": "a", "client_secret": "b"}), 400, "unexpected_error"),
        (Method::PUT, "/git/gitlab/apps", json!({"web_url": null, "client_id": " ", "client_secret": "b"}), 400, "gitlab_app_credentials_required"),
        (Method::PUT, "/git/gitlab/apps", json!({"client_id": "a", "client_secret": " "}), 400, "gitlab_app_credentials_required"),
        (Method::POST, "/git/gitlab/authorize", json!({"app_id": 1, "panel_url": ""}), 400, "invalid_panel_url"),
    ] {
        let (got, res) = send(&app, m.clone(), path, body.clone()).await;
        assert_eq!((got, res["code"].as_str()), (status, Some(code)), "{m} {path} {body}: {res}");
    }
}

#[tokio::test]
async fn an_app_in_use_is_not_deleted() {
    let (app, git) = start().await;
    let install = create_app(&app, &git).await;
    browse(format!("{}/api/git/github/setup?installation_id=9&state={install}", app.base)).await;
    save_gitlab_app(&app, git.url()).await;
    browse(format!("{}/api/git/gitlab/callback?code=C1&state={}", app.base, gitlab_state(&app).await)).await;
    let db = app.state.store.db();
    for (path, conn) in [("/git/github/apps/1", 1), ("/git/gitlab/apps/1", 2)] {
        let mut site = dockfly::store::Site { name: format!("web{conn}"), ..Default::default() };
        app.state.store.create_site(&mut site).await.unwrap();
        let sql = "UPDATE sites SET git_connection_id = ? WHERE id = ?";
        db.execute_raw(Statement::from_sql_and_values(DbBackend::Sqlite, sql, [conn.into(), site.id.into()])).await.unwrap();
        let (code, res) = send(&app, Method::DELETE, path, Value::Null).await;
        assert_eq!((code, res["code"].as_str()), (409, Some("git_connection_in_use")), "{res}");
        assert_eq!(res["params"]["sites"], format!("web{conn}"));
    }
    assert_eq!(conns(&app).await.len(), 2);
}

/// Serves the same data again with a clock that the test moves.
async fn serve_with_clock(app: &TestApp) -> (String, Arc<AtomicU64>, Arc<StateStore>) {
    let (secs, start) = (Arc::new(AtomicU64::new(0)), Instant::now());
    let clock = secs.clone();
    let states = Arc::new(StateStore::with_clock(move || start + Duration::from_secs(clock.load(Ordering::SeqCst))));
    let mut st = app.state.clone();
    st.oauth_states = states.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, dockfly::api::router(st)).await.unwrap() });
    (base, secs, states)
}

#[tokio::test]
async fn oauth_state_is_single_use_and_bound_to_its_kind() {
    let (app, git) = start().await;
    let install = create_app(&app, &git).await;
    save_gitlab_app(&app, git.url()).await;
    let (base, clock, states) = serve_with_clock(&app).await;
    let state = |kind| {
        let api_url = format!("{}/api/v3", git.url());
        // Not the first app's `web_url`: GitHub's IDs are unique per instance.
        states.issue(OAuthState { kind, app_id: 1, web_url: "http://ghe.test".into(), api_url, redirect_uri: "r".into(), ..Default::default() })
    };
    assert!(install.len() == 48 && install.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')), "{install}");

    let routes = [
        ("/api/git/github/manifest?code=C", Kind::GithubManifest),
        ("/api/git/gitlab/callback?code=C", Kind::Gitlab),
        ("/api/git/github/setup?installation_id=9", Kind::GithubInstall),
    ];
    for (path, kind) in routes {
        let expired = state(kind);
        clock.fetch_add(15 * 60 + 1, Ordering::SeqCst);
        let mut bad = vec![String::new(), "0".repeat(48), expired];
        bad.extend(routes.iter().filter(|(_, k)| *k != kind).map(|(_, k)| state(*k)));
        // A state shown to the wrong callback is spent.
        bad.push(bad[3].clone());
        for s in bad {
            let p = browse(format!("{base}{path}&state={s}")).await;
            assert_eq!(p.status, 400, "{path} {s}: {}", p.body);
        }
    }
    assert_eq!(git.conversions(), 1);
    assert_eq!(app.state.store.list_github_apps().await.unwrap().len(), 1);
    assert!(conns(&app).await.is_empty());
    assert!(!git.requests().iter().any(|r| r.path == "/oauth/token"));

    // Up to 15 minutes a state works, once.
    for (path, kind) in routes {
        let s = state(kind);
        clock.fetch_add(15 * 60, Ordering::SeqCst);
        let p = browse(format!("{base}{path}&state={s}")).await;
        assert!(matches!(p.status, 200 | 302), "{path}: {} {}", p.status, p.body);
        assert!(states.take(&s, kind).is_none());
    }
}

#[tokio::test]
async fn setup_without_state_only_refreshes() {
    let (app, git) = start().await;
    let install = create_app(&app, &git).await;
    let setup = format!("{}/api/git/github/setup", app.base);
    // The app is public: a stranger installing it lands here without the panel's state.
    let p = browse(format!("{setup}?installation_id=10&setup_action=install")).await;
    assert_eq!(p.status, 400);
    assert!(p.body.contains("Add this account from the Dockfly panel: Integrations → Add account or organization."), "{}", p.body);
    assert!(conns(&app).await.is_empty());

    browse(format!("{setup}?installation_id=9&state={install}")).await;
    let mut c = conns(&app).await.remove(0);
    let token = |c: GitConnection| {
        let st = app.state.clone();
        async move {
            use dockfly::gitauth::Providers;
            st.git.provider(&c).await.map(drop).unwrap()
        }
    };
    token(c.clone()).await;
    c.username = "old-name".into();
    app.state.store.upsert_installation(&mut c).await.unwrap();

    let p = browse(format!("{setup}?installation_id=9&setup_action=update")).await;
    assert_eq!(p.status, 200, "{}", p.body);
    let list = conns(&app).await;
    assert_eq!((list.len(), list[0].username.as_str()), (1, "my-org"));
    // The visible repositories may have changed: the cached token was dropped.
    token(list[0].clone()).await;
    assert_eq!(git.installation_tokens(), 2);
}

#[tokio::test]
async fn callback_page_escapes_its_message() {
    let (app, git) = start().await;
    save_gitlab_app(&app, git.url()).await;
    let evil = "%3C/script%3E%3Cscript%3Ealert('x')%3C/script%3E";
    let state = gitlab_state(&app).await;
    let p = browse(format!("{}/api/git/gitlab/callback?error=server_error&error_description={evil}&state={state}", app.base)).await;
    assert_eq!(p.status, 400);
    assert_eq!(p.headers["cache-control"], "no-store");
    assert_eq!(p.headers["content-type"], "text/html; charset=utf-8");
    assert!(p.headers["content-security-policy"].to_str().unwrap().contains("script-src 'self';"));
    assert!(!p.body.contains("<script>alert"), "{}", p.body);
    assert_eq!(p.body.matches("</script>").count(), 1, "{}", p.body);
    assert!(p.body.contains("<p>GitLab returned an error: &lt;/script&gt;&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;</p>"), "{}", p.body);
    let script = r#"message: "GitLab returned an error: \u003c/script\u003e\u003cscript\u003ealert('x')\u003c/script\u003e"}"#;
    assert!(p.body.contains(script), "{}", p.body);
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
async fn app_secrets_are_sealed_and_never_returned() {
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

    let (app, git) = start().await;
    let mut seen = String::new();
    let state = manifest_state(&app, &git).await;
    let p = browse(format!("{}/api/git/github/manifest?code=CODE1&state={state}", app.base)).await;
    let install = param(&p.location, "state");
    seen += &format!("{} {}", p.location, p.body);
    seen += &browse(format!("{}/api/git/github/setup?installation_id=9&state={install}", app.base)).await.body;
    seen += &save_gitlab_app(&app, git.url()).await.to_string();
    let gl_state = gitlab_state(&app).await;
    seen += &browse(format!("{}/api/git/gitlab/callback?code=C1&state={gl_state}", app.base)).await.body;
    seen += &send(&app, Method::GET, "/git/apps", Value::Null).await.1.to_string();
    let list = conns(&app).await;
    assert_eq!(list.len(), 2);
    seen += &serde_json::to_string(&list).unwrap();

    // What fails is logged, without the codes.
    let gl_failed = gitlab_state(&app).await;
    assert_eq!(browse(format!("{}/api/git/gitlab/callback?code=bad&state={gl_failed}", app.base)).await.status, 400);
    git.fail_conversion();
    let gh_failed = manifest_state(&app, &git).await;
    assert_eq!(browse(format!("{}/api/git/github/manifest?code=CODE-marker&state={gh_failed}", app.base)).await.status, 400);

    let ghapp = app.state.store.get_github_app(1).await.unwrap().unwrap();
    let glapp = app.state.store.get_gitlab_app(1).await.unwrap().unwrap();
    let mut db = std::fs::read(app.dir.path().join("dockfly.db")).unwrap();
    db.extend(std::fs::read(app.dir.path().join("dockfly.db-wal")).unwrap_or_default());
    assert!(db.windows(12).any(|w| w == b"dockfly-oswa"), "the rows are in these files");
    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("/api/git/github/manifest"), "{logged}");
    for line in ["GitLab rejected the authorization: invalid_grant", "not found, or the token has no access"] {
        assert!(logged.lines().any(|l| l.contains("WARN") && l.contains(line)), "{line} in {logged}");
    }
    for (sealed, plain) in [
        (&ghapp.client_secret_enc, "csecret"),
        (&ghapp.webhook_secret_enc, "wsecret"),
        (&ghapp.private_key_enc, PKCS1),
        (&glapp.client_secret_enc, "gl-app-secret"),
        (&list[1].token_enc, "at-authorization_code"),
        (&list[1].refresh_token_enc, "rt-1"),
    ] {
        assert_eq!(app.state.secrets.open(sealed).unwrap(), plain.as_bytes());
        // A line of the private key is enough to find it.
        let marker = plain.lines().nth(1).unwrap_or(plain);
        assert!(!seen.contains(marker), "{marker} in {seen}");
        assert!(!logged.contains(marker), "{marker} in {logged}");
        assert!(!db.windows(marker.len()).any(|w| w == marker.as_bytes()), "{marker} in the database");
    }
    for state in [state, install, gl_state, gl_failed, gh_failed, "CODE-marker".into()] {
        assert!(!logged.contains(&state), "a state in {logged}");
    }
}

/// As `PUT /settings` does: save the URL, then sync.
async fn sync(st: &dockfly::api::AppState, url: &str) -> Vec<String> {
    st.store.set_setting(SETTING_PUBLIC_URL, url).await.unwrap();
    sync_github_webhooks(st, url).await
}

#[tokio::test]
async fn public_url_change_updates_app_webhooks() {
    let (app, git) = start().await;
    create_app(&app, &git).await;
    let st = &app.state;
    assert!(sync_github_webhooks(st, "").await.is_empty());
    let patches = || git.requests().into_iter().filter(|r| r.method == "PATCH").collect::<Vec<_>>();
    assert!(patches().is_empty(), "nothing to do without a public URL");

    assert!(sync(st, "https://new.example.com").await.is_empty());
    let sent = patches();
    assert_eq!((sent.len(), sent[0].path.as_str()), (1, "/api/v3/app/hook/config"));
    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body["url"], "https://new.example.com/api/hooks/github-app");
    let secret = body["secret"].as_str().unwrap();
    assert_eq!(secret.len(), 64);
    let stored = || async { st.store.get_github_app(1).await.unwrap().unwrap() };
    let saved: GitHubApp = stored().await;
    assert!(saved.webhook_active);
    assert_eq!(st.secrets.open(&saved.webhook_secret_enc).unwrap(), secret.as_bytes());

    git.fail_app_webhook();
    assert_eq!(
        sync(st, "https://other.example.com").await,
        ["couldn't update the webhook of app Dockfly (oswa): enable it at https://github.com/apps/dockfly-oswa with the URL \
          https://other.example.com/api/hooks/github-app (error 500: Server Error)"]
    );
    assert_eq!(stored().await.webhook_secret_enc, saved.webhook_secret_enc, "the secret GitHub still uses is kept");
}

/// Interleaved, they would leave GitHub with the secret of one and the database with the other's.
#[tokio::test]
async fn two_webhook_syncs_do_not_interleave() {
    let (app, git) = start().await;
    create_app(&app, &git).await;
    let st = &app.state;
    let patches = || git.requests().into_iter().filter(|r| r.method == "PATCH").collect::<Vec<_>>();
    let during = async {
        let second = sync(st, "https://b.example.com");
        // The first call is still held when this ends.
        let count = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            patches().len()
        };
        tokio::join!(second, count)
    };
    let (first, (second, count)) = while_held(&git, "/app/hook/config", sync(st, "https://a.example.com"), during).await;
    assert!(first.is_empty() && second.is_empty(), "{first:?} {second:?}");
    assert_eq!(count, 1, "the second sync waits for the first");
    let sent = patches();
    assert_eq!(sent.len(), 2);
    let last: Value = serde_json::from_slice(&sent[1].body).unwrap();
    let saved = st.store.get_github_app(1).await.unwrap().unwrap();
    assert_eq!(st.secrets.open(&saved.webhook_secret_enc).unwrap(), last["secret"].as_str().unwrap().as_bytes());
}

#[tokio::test]
async fn deleting_an_app_forgets_its_tokens() {
    let (app, git) = start().await;
    let install = create_app(&app, &git).await;
    browse(format!("{}/api/git/github/setup?installation_id=9&state={install}", app.base)).await;
    let conn = conns(&app).await.remove(0);
    app.state.git.provider(&conn).await.unwrap();
    assert_eq!(send(&app, Method::DELETE, "/git/github/apps/1", Value::Null).await.0, 204);
    // With its token still cached, the account would go on working.
    assert!(app.state.git.provider(&conn).await.is_err());
    assert_eq!(git.installation_tokens(), 1);
}

#[tokio::test]
async fn only_an_admin_changes_the_apps() {
    let (app, _git) = start().await;
    for role in ["viewer", "deployer"] {
        let user = json!({"name": role, "email": format!("{role}@test.com"), "role": role});
        let (_, inv) = send(&app, Method::POST, "/users", user).await;
        let token = inv["link"].as_str().unwrap().split("/invite/").nth(1).unwrap();
        let c = Client::builder().cookie_store(true).build().unwrap();
        assert_eq!(send_as(&c, &app, Method::POST, &format!("/invite/{token}"), json!({"password": "user-secret"})).await.0, 200);
        assert_eq!(send_as(&c, &app, Method::GET, "/git/apps", Value::Null).await.0, 200, "{role}");
        for (m, path) in [
            (Method::POST, "/git/github/manifest"),
            (Method::POST, "/git/github/apps/1/install-url"),
            (Method::DELETE, "/git/github/apps/1"),
            (Method::PUT, "/git/gitlab/apps"),
            (Method::DELETE, "/git/gitlab/apps/1"),
            (Method::POST, "/git/gitlab/authorize"),
        ] {
            let (status, body) = send_as(&c, &app, m.clone(), path, json!({})).await;
            assert_eq!((status, &body["code"]), (403, &json!("role_forbidden")), "{role} {m} {path}");
        }
    }
}

#[tokio::test]
async fn the_public_setup_page_is_rate_limited() {
    let (app, _git) = start().await;
    let setup = || browse(format!("{}/api/git/github/setup?setup_action=request", app.base));
    for _ in 0..10 {
        assert_eq!(setup().await.status, 200);
    }
    let p = setup().await;
    assert!(p.status == 429 && p.body.contains("too_many_attempts"), "{} {}", p.status, p.body);
    // The other return trips have their own fate.
    assert_eq!(browse(format!("{}/api/git/gitlab/callback", app.base)).await.status, 400);
}

#[tokio::test]
async fn post_and_get_manifest_do_not_mix() {
    let (app, _git) = start().await;
    let url = format!("{}/api/git/github/manifest", app.base);
    let anonymous = Client::new();
    let r = anonymous.post(&url).json(&json!({"panel_url": app.base})).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let r = anonymous.get(&url).send().await.unwrap();
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("The link expired"));
    assert_eq!(anonymous.put(&url).json(&json!({})).send().await.unwrap().status(), 405);
    // HEAD must not spend a state.
    let state = app.state.oauth_states.issue(OAuthState::default());
    assert_eq!(anonymous.head(format!("{url}?state={state}")).send().await.unwrap().status(), 405);
    assert!(app.state.oauth_states.take(&state, Kind::GithubManifest).is_some());
    let (code, res) = send(&app, Method::POST, "/git/github/manifest", json!({"panel_url": app.base})).await;
    assert_eq!(code, 200);
    assert_eq!(res["webhook"], false);
    assert!(res["action"].as_str().unwrap().starts_with("https://github.com/settings/apps/new?state="));
    assert!(!res["manifest"].as_str().unwrap().contains("hook_attributes"));
}

/// GitLab may give no expiry (stored as NULL), and a closed window must not lose the tokens.
#[tokio::test]
async fn gitlab_tokens_are_saved_even_if_the_window_closes() {
    let (app, _git) = start().await;
    let (asked, go) = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
    let (asked2, go2) = (asked.clone(), go.clone());
    let token = post(move || async move {
        asked2.notify_one();
        go2.notified().await;
        Json(json!({"access_token": "a", "refresh_token": "r"}))
    });
    let gitlab = axum::Router::new()
        .route("/oauth/token", token)
        .route("/api/v4/user", get(|| async { Json(json!({"username": "ana"})) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, gitlab).await.unwrap() });

    save_gitlab_app(&app, &url).await;
    let window = tokio::spawn(browse(format!("{}/api/git/gitlab/callback?code=C&state={}", app.base, gitlab_state(&app).await)));
    asked.notified().await;
    window.abort();
    tokio::time::sleep(Duration::from_millis(200)).await; // lets the server see the closed connection
    go.notify_one();
    for _ in 0..100 {
        if !conns(&app).await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let list = conns(&app).await;
    assert_eq!(list.len(), 1, "the account was not saved");
    assert_eq!((list[0].username.as_str(), list[0].token_expires_at), ("ana", None));
}
