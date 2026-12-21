//! The credential resolver and the repository webhook helpers, against `FakeGit`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::fake_git::{self, FakeGit};
use dockfly::api::AppState;
use dockfly::api::repo_hooks::{self, HookState, HookTarget};
use dockfly::gitauth::{Providers, Resolver};
use dockfly::store::{self, GitConnection, GitHubApp, GitLabApp, Site};
use sea_orm::{ConnectionTrait, DbBackend, Statement};

const PKCS1: &str = include_str!("fixtures/certs/rsa-pkcs1.key");
const SITES_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/go-v0.9.0-sites");

async fn sql(st: &AppState, q: &str, args: Vec<sea_orm::Value>) {
    st.store.db().execute_raw(Statement::from_sql_and_values(DbBackend::Sqlite, q, args)).await.unwrap();
}

async fn github_app(st: &AppState, g: &FakeGit, webhook_active: bool) -> GitHubApp {
    let mut app = GitHubApp {
        web_url: "https://github.com".into(),
        api_url: g.url().into(),
        app_id: 1,
        slug: "d".into(),
        name: "d".into(),
        owner: "o".into(),
        html_url: "h".into(),
        client_id: "c".into(),
        client_secret_enc: st.secrets.seal(b"s"),
        private_key_enc: st.secrets.seal(PKCS1.as_bytes()),
        webhook_active,
        ..Default::default()
    };
    st.store.create_github_app(&mut app).await.unwrap();
    app
}

async fn installation(st: &AppState, g: &FakeGit, app: &GitHubApp) -> GitConnection {
    let mut conn = GitConnection {
        provider: "github".into(),
        auth_type: store::AUTH_GITHUB_APP.into(),
        base_url: g.url().into(),
        username: "org".into(),
        github_app_id: Some(app.id),
        installation_id: Some(9),
        ..Default::default()
    };
    st.store.upsert_installation(&mut conn).await.unwrap();
    conn
}

async fn token_conn(st: &AppState, g: &FakeGit) -> GitConnection {
    let mut conn = GitConnection {
        provider: "github".into(),
        base_url: g.url().into(),
        username: "oswa".into(),
        token_enc: st.secrets.seal(b"ghp_x"),
        ..Default::default()
    };
    st.store.create_git_connection(&mut conn).await.unwrap();
    conn
}

/// A GitLab connection whose token is stored without an expiry, which counts as expired.
async fn gitlab_conn(st: &AppState, g: &FakeGit) -> GitConnection {
    let mut app = GitLabApp { web_url: g.url().into(), client_id: "cid".into(), client_secret_enc: st.secrets.seal(b"sec"), ..Default::default() };
    st.store.save_gitlab_app(&mut app).await.unwrap();
    let mut conn = GitConnection {
        provider: "gitlab".into(),
        auth_type: store::AUTH_GITLAB_OAUTH.into(),
        base_url: format!("{}/api/v4", g.url()),
        username: "oswa".into(),
        token_enc: st.secrets.seal(b"at-old"),
        refresh_token_enc: st.secrets.seal(b"rt-1"),
        gitlab_app_id: Some(app.id),
        redirect_uri: "http://x/cb".into(),
        ..Default::default()
    };
    st.store.create_git_connection(&mut conn).await.unwrap();
    conn
}

async fn stored_refresh(st: &AppState, id: i64) -> String {
    let c = st.store.get_git_connection(id).await.unwrap().unwrap();
    String::from_utf8(st.secrets.open(&c.refresh_token_enc).unwrap()).unwrap()
}

#[tokio::test]
async fn installation_token_is_cached() {
    let (g, app) = (fake_git::start().await, common::start().await);
    let gh = github_app(&app.state, &g, false).await;
    let conn = installation(&app.state, &g, &gh).await;
    // Installing the same account again does not duplicate the connection.
    let mut again = conn.clone();
    again.id = 0;
    app.state.store.upsert_installation(&mut again).await.unwrap();
    assert_eq!(again.id, conn.id);
    assert_eq!(app.state.store.list_git_connections().await.unwrap().len(), 1);

    let r = Resolver::new(app.state.store.clone(), app.state.secrets.clone());
    for _ in 0..2 {
        let p = r.provider(&conn).await.unwrap();
        assert_eq!(p.list_repos("").await.unwrap().len(), 1);
    }
    assert_eq!(g.installation_tokens(), 1, "the installation token must be reused");
    r.forget(conn.id);
    r.provider(&conn).await.unwrap();
    assert_eq!(g.installation_tokens(), 2);
}

#[tokio::test]
async fn gitlab_token_refreshes_once() {
    let (g, app) = (fake_git::start().await, common::start().await);
    let conn = gitlab_conn(&app.state, &g).await;
    let r = Arc::new(Resolver::new(app.state.store.clone(), app.state.secrets.clone()));
    let calls: Vec<_> = (0..10)
        .map(|_| {
            let (r, conn) = (r.clone(), conn.clone());
            tokio::spawn(async move { r.provider(&conn).await.map(|_| ()) })
        })
        .collect();
    for c in calls {
        c.await.unwrap().unwrap();
    }
    assert_eq!(g.refreshes(), 1);
    assert_eq!(stored_refresh(&app.state, conn.id).await, "rt-2");
    let saved = app.state.store.get_git_connection(conn.id).await.unwrap().unwrap();
    assert!(saved.token_expires_at.unwrap().0 > chrono::Utc::now());
}

#[tokio::test]
async fn refresh_is_saved_when_the_caller_is_dropped() {
    let (g, app) = (fake_git::start().await, common::start().await);
    let conn = gitlab_conn(&app.state, &g).await;
    let r = Arc::new(Resolver::new(app.state.store.clone(), app.state.secrets.clone()));
    g.stall_refresh();
    let caller = {
        let (r, conn) = (r.clone(), conn.clone());
        tokio::spawn(async move { r.provider(&conn).await.map(|_| ()) })
    };
    while g.refreshes() == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    g.release();
    for _ in 0..200 {
        if stored_refresh(&app.state, conn.id).await == "rt-2" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(stored_refresh(&app.state, conn.id).await, "rt-2");
    // The lock was released and the saved token is reused.
    r.provider(&conn).await.unwrap();
    assert_eq!(g.refreshes(), 1);
}

#[tokio::test]
async fn opens_go_sealed_credentials() {
    let g = fake_git::start().await;
    let app = common::start_from_dir(std::path::Path::new(SITES_FIXTURE), |_| {}).await;
    let old = "http://127.0.0.1:18190";
    for (table, col) in [("git_connections", "base_url"), ("github_apps", "web_url"), ("github_apps", "api_url"), ("gitlab_apps", "web_url")] {
        let q = format!("UPDATE {table} SET {col} = REPLACE({col}, ?, ?)");
        sql(&app.state, &q, vec![old.into(), g.url().into()]).await;
    }
    let conns = app.state.store.list_git_connections().await.unwrap();
    assert_eq!(conns.len(), 3);
    for c in &conns {
        let p = app.state.git.provider(c).await.unwrap_or_else(|e| panic!("{}: {e:#}", c.username));
        p.current_user().await.unwrap_or_else(|e| panic!("{}: {e}", c.username));
    }
    assert_eq!(g.installation_tokens(), 1);
    assert_eq!(g.refreshes(), 1);
    let gh = app.state.store.get_github_app(1).await.unwrap().unwrap();
    app.state.git.app(&gh).unwrap();
}

fn target(conn: Option<i64>, hook_id: &str) -> HookTarget {
    HookTarget {
        connection_id: conn,
        repo: "oswa/web".into(),
        hook: HookState { id: hook_id.into(), secret: if hook_id.is_empty() { "".into() } else { "kept".into() } },
        path: "7".into(),
    }
}

fn hook_requests(g: &FakeGit) -> Vec<String> {
    g.requests().into_iter().filter(|r| r.path.contains("/hooks")).map(|r| format!("{} {}", r.method, r.path)).collect()
}

#[tokio::test]
async fn ensure_webhook_cases() {
    let (g, app) = (fake_git::start().await, common::start().await);
    let st = &app.state;
    let code = |e: Option<dockfly::api::ApiError>| e.map(|e| e.code);

    // No connection.
    let (h, e) = repo_hooks::ensure_webhook(st, &target(None, "")).await;
    assert!(h.id.is_empty() && e.is_none());

    // A connection that does not exist.
    let (h, e) = repo_hooks::ensure_webhook(st, &target(Some(99), "old")).await;
    assert_eq!(h.id, "old");
    let e = e.unwrap();
    assert_eq!((e.code, e.text().as_str()), ("webhook_create_failed", "Couldn't create the webhook: not found"));

    // GitHub App connections: the app's webhook, or the reason it is not set up.
    let inactive = github_app(st, &g, false).await;
    let conn = installation(st, &g, &inactive).await;
    let (h, e) = repo_hooks::ensure_webhook(st, &target(Some(conn.id), "")).await;
    assert!(h.id.is_empty());
    assert_eq!(code(e), Some("webhook_public_url_missing"));
    sql(st, "UPDATE github_apps SET webhook_active = 1", vec![]).await;
    let (h, e) = repo_hooks::ensure_webhook(st, &target(Some(conn.id), "")).await;
    assert_eq!((h.id.as_str(), h.secret.as_str(), e.is_none()), ("github-app", "", true));

    // A token connection.
    let conn = token_conn(st, &g).await;
    let (h, e) = repo_hooks::ensure_webhook(st, &target(Some(conn.id), "55")).await;
    assert_eq!((h.id.as_str(), h.secret.as_str(), e.is_none()), ("55", "kept", true), "an own webhook is kept");
    assert!(hook_requests(&g).is_empty());
    let (h, e) = repo_hooks::ensure_webhook(st, &target(Some(conn.id), "")).await;
    assert!(h.id.is_empty());
    assert_eq!(code(e), Some("webhook_public_url_missing"));

    st.store.set_setting("public_url", "https://d.example.com").await.unwrap();
    g.fail_webhooks();
    let (h, e) = repo_hooks::ensure_webhook(st, &target(Some(conn.id), "")).await;
    assert!(h.id.is_empty());
    let e = e.unwrap();
    assert_eq!(e.code, "webhook_create_failed");
    assert!(e.text().contains("error 500"), "{}", e.text());

    // A webhook of the app and one stored as "github-app" are not own: a new one is created.
    let ok = fake_git::start().await;
    let conn = token_conn(st, &ok).await;
    let (h, e) = repo_hooks::ensure_webhook(st, &target(Some(conn.id), "github-app")).await;
    assert!(e.is_none());
    assert_eq!(h.id, "42");
    assert_eq!(h.secret.len(), 64);
    let req = ok.requests().into_iter().find(|r| r.method == "POST").unwrap();
    assert_eq!(req.path, "/repos/oswa/web/hooks");
    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(body["config"]["url"], "https://d.example.com/api/hooks/github/7");
    assert_eq!(body["config"]["secret"], h.secret.as_str());

    // Removing: own webhooks only, and a failure does not matter.
    repo_hooks::remove_webhook(st, &target(Some(conn.id), "github-app")).await;
    repo_hooks::remove_webhook(st, &target(Some(conn.id), "")).await;
    assert!(!ok.requests().iter().any(|r| r.method == "DELETE"));
    repo_hooks::remove_webhook(st, &target(Some(conn.id), "42")).await;
    assert!(ok.requests().iter().any(|r| r.method == "DELETE" && r.path == "/repos/oswa/web/hooks/42"));
    repo_hooks::remove_webhook(st, &target(Some(conn.id), "999")).await; // 404 from the fake
    repo_hooks::remove_webhook(st, &target(Some(12345), "42")).await;
}

#[tokio::test]
async fn problem_and_site_hook() {
    assert!(repo_hooks::problem(None).is_null());
    let e = repo_hooks::WEBHOOK_CREATE.with("detail", "boom");
    assert_eq!(
        repo_hooks::problem(Some(&e)),
        serde_json::json!({"error": "Couldn't create the webhook: boom", "code": "webhook_create_failed", "params": {"detail": "boom"}})
    );
    let no_params = repo_hooks::problem(Some(&repo_hooks::WEBHOOK_NO_PUBLIC_URL));
    assert!(no_params.get("params").is_none());
    let mut site = Site { id: 4, ..Default::default() };
    site.git.git_connection_id = Some(2);
    site.git.repo = "a/b".into();
    site.git.webhook_id = "9".into();
    let t = repo_hooks::site_hook(&site);
    assert_eq!((t.connection_id, t.repo.as_str(), t.hook.id.as_str(), t.path.as_str()), (Some(2), "a/b", "9", "4"));
    let (a, b) = (repo_hooks::random_hex(32), repo_hooks::random_hex(32));
    assert!(a.len() == 64 && a != b && a.bytes().all(|c| c.is_ascii_hexdigit()));
}

#[tokio::test]
async fn in_use_counts_apps() {
    let (g, app) = (fake_git::start().await, common::start().await);
    let st = &app.state;
    let conn = token_conn(st, &g).await;
    repo_hooks::refuse_if_in_use(st, &[conn.id]).await.unwrap();
    repo_hooks::refuse_if_in_use(st, &[]).await.unwrap();

    sql(
        st,
        "INSERT INTO apps (name, source, git_connection_id, created_at, updated_at) VALUES ('worker', 'git', ?, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        vec![conn.id.into()],
    )
    .await;
    let e = repo_hooks::refuse_if_in_use(st, &[conn.id]).await.unwrap_err();
    assert_eq!((e.status.as_u16(), e.code), (409, "git_connection_in_use"));
    assert_eq!(e.params["sites"], "worker");

    let mut site = Site { name: "blog".into(), domains: vec!["blog.test".into()], ..Default::default() };
    st.store.create_site(&mut site).await.unwrap();
    let mut git = site.git.clone();
    git.git_connection_id = Some(conn.id);
    st.store.update_site_git(site.id, &git).await.unwrap();
    let e = repo_hooks::refuse_if_in_use(st, &[conn.id]).await.unwrap_err();
    assert_eq!(e.params["sites"], "blog, worker");
    assert_eq!(e.text(), "These sites and apps use it; disconnect them first: blog, worker");
}
