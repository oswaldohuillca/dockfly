//! The public webhooks: pushes from GitHub and GitLab, the GitHub App's events and deploy hooks.

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::TestApp;
use common::fake_git::{self, FakeGit, make_tarball};
use data_encoding::HEXLOWER;
use dockfly::gitauth::Providers;
use dockfly::store::{
    AUTH_GITHUB_APP, Deployment, GitConnection, GitHubApp, SETTING_PREVIEW_DOMAIN, SETTING_PUBLIC_URL, Site, SiteGit,
};
use axum::body::Bytes;
use futures_util::{StreamExt, stream};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::header::HOST;
use reqwest::{Client, Method};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PKCS1: &str = include_str!("fixtures/certs/rsa-pkcs1.key");
const PUSH: &str = r#"{"ref":"refs/heads/main","after":"sha1","head_commit":{"id":"sha1","message":"Hello\n\nmore"}}"#;
const LIMIT: usize = 5 << 20;

async fn send(app: &TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    let mut r = app.client.request(m, format!("{}/api{path}", app.base));
    if !body.is_null() {
        r = r.json(&body);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn get(app: &TestApp, path: &str) -> Value {
    let (status, body) = send(app, Method::GET, path, Value::Null).await;
    assert_eq!(status, 200, "{path}: {body}");
    body
}

/// Calls a webhook like a provider does: without a session. Returns the body as it came.
async fn call(app: &TestApp, path: &str, headers: &[(&str, &str)], body: impl Into<reqwest::Body>) -> (u16, String) {
    let mut r = Client::new().post(format!("{}/api/hooks/{path}", app.base)).header("content-type", "application/json");
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let r = r.body(body).send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

fn parsed((status, body): (u16, String)) -> (u16, Value) {
    (status, serde_json::from_str(&body).unwrap())
}

fn sign(secret: &str, body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    format!("sha256={}", HEXLOWER.encode(&mac.finalize().into_bytes()))
}

/// An event of GitHub for site 1, signed with its secret.
async fn github(app: &TestApp, event: &str, body: &str) -> (u16, Value) {
    let signature = sign(&secret(app, 1).await, body);
    parsed(call(app, "github/1", &[("x-github-event", event), ("x-hub-signature-256", &signature)], body.to_string()).await)
}

async fn secret(app: &TestApp, site: i64) -> String {
    app.state.store.get_site(site).await.unwrap().unwrap().git.webhook_secret
}

/// An app with its administrator logged in, a GitHub account (1) and a GitLab one (2), and the
/// site `web` (1), with previews on and linked to `oswa/web` with a webhook of its own.
async fn start(proxy: bool) -> (TestApp, FakeGit) {
    let (app, git) = (common::start_configured(|c| c.proxy = proxy).await, fake_git::start().await);
    let admin = json!({"name": "Admin", "email": "admin@test.com", "password": "secret123"});
    assert_eq!(send(&app, Method::POST, "/setup", admin).await.0, 201);
    for provider in ["github", "gitlab"] {
        let conn = json!({"provider": provider, "base_url": git.url(), "token": "good"});
        assert_eq!(send(&app, Method::POST, "/git/connections", conn).await.0, 201);
    }
    app.state.store.set_setting(SETTING_PUBLIC_URL, "https://dockfly.example.com").await.unwrap();
    create_site(&app, "web").await;
    link(&app, 1, 1).await;
    (app, git)
}

async fn create_site(app: &TestApp, name: &str) {
    let site = json!({"name": name, "domains": [format!("{name}.test")], "previews": true});
    assert_eq!(send(app, Method::POST, "/sites", site).await.0, 201);
}

async fn link(app: &TestApp, site: i64, connection: i64) {
    let git = json!({"connection_id": connection, "repo": "oswa/web", "branch": "main"});
    let (status, body) = send(app, Method::PUT, &format!("/sites/{site}/git"), git).await;
    assert_eq!(status, 200, "{body}");
}

/// Waits for a build to finish.
async fn finished(app: &TestApp, id: &Value) -> Value {
    for _ in 0..600 {
        let b = app.state.store.get_build(id.as_i64().unwrap()).await.unwrap().unwrap();
        if b.finished() {
            return json!(b);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("build {id} never finished");
}

async fn page(app: &TestApp, host: &str) -> (u16, String) {
    let c = Client::builder().no_proxy().build().unwrap();
    let r = c.get(format!("http://127.0.0.1:{}/", app.http_port)).header(HOST, host).send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

#[tokio::test]
async fn a_signed_push_publishes_the_site() {
    let (app, git) = start(true).await;
    git.set_tarball(make_tarball("web-sha1", &[("index.html", "from git")]));
    assert_eq!(github(&app, "ping", r#"{"zen":"x"}"#).await, (200, json!({"status": "ignored"})));

    let (status, body) = github(&app, "push", PUSH).await;
    assert_eq!((status, &body), (202, &json!({"status": "queued", "build_id": 1})));
    let b = finished(&app, &body["build_id"]).await;
    assert_eq!((&b["status"], &b["trigger"], &b["branch"]), (&json!("success"), &json!("push"), &json!("main")), "{b}");
    assert_eq!((&b["commit_sha"], &b["commit_message"]), (&json!("sha1"), &json!("Hello")));
    assert_eq!(page(&app, "web.test").await, (200, "from git".into()));

    // After unlinking, the old webhook is refused.
    let (old, signature) = (secret(&app, 1).await, sign(&secret(&app, 1).await, PUSH));
    assert_eq!(old.len(), 64);
    assert_eq!(send(&app, Method::DELETE, "/sites/1/git", Value::Null).await.0, 204);
    let headers = [("x-github-event", "push"), ("x-hub-signature-256", signature.as_str())];
    assert_eq!(call(&app, "github/1", &headers, PUSH).await.0, 401);
}

#[tokio::test]
async fn gitlab_pushes() {
    let (app, _git) = start(false).await;
    create_site(&app, "lab").await;
    link(&app, 2, 2).await;
    let token = secret(&app, 2).await;
    let headers = [("x-gitlab-event", "Push Hook"), ("x-gitlab-token", token.as_str())];
    let push = r#"{"ref":"refs/heads/main","checkout_sha":"b2","commits":[{"id":"b2","message":"Last"}]}"#;
    let (status, body) = parsed(call(&app, "gitlab/2", &headers, push).await);
    assert_eq!((status, &body["status"]), (202, &json!("queued")));
    let b = finished(&app, &body["build_id"]).await;
    assert_eq!((&b["status"], &b["site_id"], &b["commit_sha"]), (&json!("success"), &json!(2), &json!("b2")), "{b}");
    let (status, body) = parsed(call(&app, "gitlab/2", &headers, "{").await);
    assert_eq!((status, &body["code"], &body["error"]), (400, &json!("webhook_bad_payload"), &json!("Invalid payload")));
}

#[tokio::test]
async fn unverifiable_webhooks_look_the_same() {
    let (app, _git) = start(false).await;
    create_site(&app, "unlinked").await;
    // Linked, but without a webhook of its own.
    app.state.store.set_setting(SETTING_PUBLIC_URL, "").await.unwrap();
    create_site(&app, "nosecret").await;
    link(&app, 3, 1).await;
    assert_eq!(secret(&app, 3).await, "");

    let (real, valid, empty, wrong) = {
        let s = secret(&app, 1).await;
        (s.clone(), sign(&s, PUSH), sign("", PUSH), sign("wrong", PUSH))
    };
    let want = json!({"error": "Invalid signature", "code": "webhook_bad_signature"}).to_string();
    for (case, path, signature, token) in [
        ("wrong signature", "github/1", &wrong, "x"),
        ("no signature", "github/1", &String::new(), ""),
        ("unknown site", "github/999", &valid, &real),
        ("not a number", "github/abc", &valid, &real),
        ("zero", "github/0", &valid, &real),
        ("too large a number", "github/99999999999999999999", &valid, &real),
        ("unlinked site", "github/2", &empty, ""),
        ("no stored secret", "github/3", &empty, ""),
        ("another provider", "gitlab/1", &valid, &real),
        ("unknown provider", "other/1", &valid, &real),
        ("ID not UTF-8", "github/%FF", &valid, &real),
        ("provider not UTF-8", "%FF/1", &valid, &real),
        ("app", "github/apps/1", &valid, &real),
        ("app, not a number", "other/apps/x", &valid, &real),
    ] {
        let headers = [
            ("x-github-event", "push"),
            ("x-gitlab-event", "Push Hook"),
            ("x-hub-signature-256", signature.as_str()),
            ("x-gitlab-token", token),
        ];
        let (status, body) = call(&app, path, &headers, PUSH).await;
        assert_eq!((status, &body), (401, &want), "{case}");
    }
    assert_eq!(get(&app, "/sites/1/builds").await, json!([]));

    // The GitHub App's webhook says which app it does not know, like Go.
    for id in ["", "x", "5"] {
        let r = parsed(call(&app, "github-app", &[("x-github-hook-installation-target-id", id)], PUSH).await);
        assert_eq!(r, (404, json!({"error": "Unknown app", "code": "github_app_unknown"})), "{id:?}");
    }
}

#[tokio::test]
async fn webhook_body_limit() {
    let (app, _git) = start(false).await;
    let paths = ["github/1", "github/999", "github/x", "github/apps/1", "github-app"];
    let want = json!({"error": "Body too large", "code": "webhook_body_too_large"});
    for path in paths {
        assert_eq!(parsed(call(&app, path, &[], vec![b' '; LIMIT + 1]).await), (413, want.clone()), "{path}");
    }
    assert_eq!(call(&app, "github/1", &[], vec![b' '; LIMIT]).await.0, 401);

    // Many tiny chunks: accepted under the limit (the signature is checked), refused over it. The
    // memory they cost is the unit test `tiny_chunks_share_one_buffer` in json.rs.
    let tiny = |n: usize, then: usize| {
        let bytes = stream::iter((0..n).map(|_| Bytes::from_static(b" ")).chain(std::iter::once(Bytes::from(vec![b' '; then]))));
        reqwest::Body::wrap_stream(bytes.map(Ok::<_, std::io::Error>))
    };
    assert_eq!(call(&app, "github/1", &[], tiny(64 << 10, 0)).await.0, 401);
    assert_eq!(parsed(call(&app, "github/1", &[], tiny(64 << 10, LIMIT)).await), (413, want.clone()));

    // From here on, time jumps to the next timer whenever everything is waiting.
    tokio::time::pause();
    for path in paths {
        let start = tokio::time::Instant::now();
        let mut c = tokio::net::TcpStream::connect(app.base.trim_start_matches("http://")).await.unwrap();
        let head = format!("POST /api/hooks/{path} HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{{");
        c.write_all(head.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        c.read_to_end(&mut answer).await.unwrap();
        let answer = String::from_utf8(answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 413 ") && answer.ends_with(&want.to_string()), "{path}: {answer}");
        let waited = start.elapsed().as_secs();
        assert!((15..20).contains(&waited), "{path}: {waited} s");
    }
}

/// As in Go, only a body needs the JSON type (a deploy hook is usually called without one).
#[tokio::test]
async fn webhooks_need_no_json_header_or_session() {
    let (app, _git) = start(false).await;
    app.state.store.set_site_deploy_hook(1, "tok").await.unwrap();
    let c = Client::new();
    for path in ["github-app", "deploy/tok", "github/1", "github/apps/1"] {
        let url = format!("{}/api/hooks/{path}", app.base);
        let want = match path {
            "deploy/tok" => 202,
            "github-app" => 404,
            _ => 401,
        };
        let r = c.post(&url).send().await.unwrap();
        assert_eq!(r.status(), want, "{path}");
        let r: Value = {
            let r = c.post(&url).header("content-type", "text/plain").body("x").send().await.unwrap();
            assert_eq!(r.status(), 415, "{path}");
            r.json().await.unwrap()
        };
        assert_eq!(r["code"], "json_required");
        assert_eq!(c.get(&url).send().await.unwrap().status(), 405, "{path}");
    }
}

#[tokio::test]
async fn webhook_rate_limit() {
    let (app, _git) = start(false).await;
    let paths = ["deploy/none", "github/999", "github/apps/1", "github-app"];
    for i in 0..120 {
        let (status, body) = call(&app, paths[i % 4], &[], "{}").await;
        assert!(matches!(status, 401 | 404), "{i}: {status} {body}");
    }
    for path in paths {
        let (status, body) = parsed(call(&app, path, &[], "{}").await);
        assert_eq!((status, &body["code"]), (429, &json!("too_many_attempts")), "{path}");
    }
    // The rest of the API does not count.
    assert_eq!(send(&app, Method::GET, "/sites", Value::Null).await.0, 200);
}

#[tokio::test]
async fn push_statuses() {
    let (app, git) = start(true).await;
    git.set_tarball(make_tarball("web-sha1", &[("index.html", "from git")]));
    let pushed = |branch: &str| json!({"ref": format!("refs/heads/{branch}"), "head_commit": {"id": "sha1", "message": "m"}}).to_string();
    let deleted = |branch: &str| json!({"ref": format!("refs/heads/{branch}"), "deleted": true, "head_commit": null}).to_string();
    let status = |s: &str| (200, json!({"status": s}));

    assert_eq!(github(&app, "ping", "{}").await, status("ignored"));
    assert_eq!(github(&app, "push", r#"{"ref":"refs/tags/v1","head_commit":{"id":"a"}}"#).await, status("ignored"));
    assert_eq!(github(&app, "push", "{").await.1["code"], "webhook_bad_payload");
    let (code, body) = github(&app, "push", &pushed("main")).await;
    assert_eq!((code, &body["status"]), (202, &json!("queued")));
    finished(&app, &body["build_id"]).await;
    assert_eq!(github(&app, "push", &deleted("main")).await, status("ignored: the production branch was deleted"));

    // Without a preview domain, the other branches are ignored.
    let ignored = status("ignored: branch feature/login is not deployed");
    assert_eq!(github(&app, "push", &pushed("feature/login")).await, ignored);
    assert_eq!(send(&app, Method::PUT, "/settings", json!({"preview_domain": "pv.test"})).await.0, 200);
    let (code, body) = github(&app, "push", &pushed("feature/login")).await;
    assert_eq!((code, &body["status"]), (202, &json!("queued (preview)")));
    let b = finished(&app, &body["build_id"]).await;
    assert_eq!((&b["status"], &b["preview"]), (&json!("success"), &json!("feature-login")), "{b}");
    assert_eq!(page(&app, "feature-login--web.pv.test").await, (200, "from git".into()));
    let previews = get(&app, "/sites/1/previews").await;
    assert_eq!((&previews[0]["branch"], &previews[0]["url"]), (&json!("feature/login"), &json!("http://feature-login--web.pv.test")));

    assert_eq!(github(&app, "push", &deleted("feature/login")).await, status("preview deleted"));
    assert_eq!(page(&app, "feature-login--web.pv.test").await.0, 404);
    assert_eq!(get(&app, "/sites/1/previews").await, json!([]));

    // A name without a letter or a digit has no preview: its slug would mean production.
    for body in [pushed("---"), deleted("---")] {
        assert_eq!(github(&app, "push", &body).await, status("ignored: branch --- is not deployed"));
    }
    assert_eq!(get(&app, "/sites/1").await["deployments"].as_array().unwrap().len(), 1);
    assert_eq!(page(&app, "web.test").await, (200, "from git".into()));

    // Previews turned off on the site.
    assert_eq!(send(&app, Method::PUT, "/sites/1", json!({"name": "web", "domains": ["web.test"]})).await.0, 200);
    for body in [pushed("feature/login"), deleted("feature/login")] {
        assert_eq!(github(&app, "push", &body).await, ignored);
    }
}

/// An event of the GitHub App 77.
async fn app_event(app: &TestApp, event: &str, secret: &str, body: Value) -> (u16, Value) {
    let body = body.to_string();
    let headers = [
        ("x-github-event", event),
        ("x-github-hook-installation-target-id", "77"),
        ("x-hub-signature-256", &sign(secret, &body)),
    ];
    parsed(call(app, "github-app", &headers, body.clone()).await)
}

/// A site linked through the GitHub App.
async fn app_site(app: &TestApp, name: &str, connection: i64, repo: &str, branch: &str) -> i64 {
    let mut site = Site { name: name.into(), previews: true, ..Default::default() };
    app.state.store.create_site(&mut site).await.unwrap();
    let git = SiteGit {
        git_connection_id: Some(connection),
        repo: repo.into(),
        branch: branch.into(),
        webhook_id: "github-app".into(),
        ..Default::default()
    };
    app.state.store.update_site_git(site.id, &git).await.unwrap();
    site.id
}

#[tokio::test]
async fn github_app_push() {
    let (app, git) = start(false).await;
    let st = &app.state;
    let mut gh = GitHubApp {
        api_url: git.url().into(),
        app_id: 77,
        private_key_enc: st.secrets.seal(PKCS1.as_bytes()),
        ..Default::default()
    };
    st.store.create_github_app(&mut gh).await.unwrap();
    let mut conns = Vec::new();
    for installation in [9, 9, 10] {
        let mut c = GitConnection {
            provider: "github".into(),
            auth_type: AUTH_GITHUB_APP.into(),
            base_url: git.url().into(),
            username: format!("org-{}", conns.len()),
            github_app_id: Some(gh.id),
            installation_id: Some(installation),
            ..Default::default()
        };
        st.store.create_git_connection(&mut c).await.unwrap();
        conns.push(c);
    }
    let [nine, nine_too, ten] = &conns[..] else { unreachable!() };
    let a = app_site(&app, "a", nine.id, "my-org/web", "main").await;
    let b = app_site(&app, "b", nine_too.id, "my-org/web", "main").await;
    app_site(&app, "c", nine.id, "my-org/other", "main").await;
    app_site(&app, "d", nine.id, "my-org/web", "dev").await;
    let e = app_site(&app, "e", ten.id, "my-org/web", "main").await;
    let push = |installation: i64, repo: &str, branch: &str| {
        json!({"ref": format!("refs/heads/{branch}"), "head_commit": {"id": "c1", "message": "Initial"},
            "repository": {"full_name": repo}, "installation": {"id": installation}})
    };

    // An app without a webhook secret can't be verified.
    let r = app_event(&app, "push", "", push(9, "my-org/web", "main")).await;
    assert_eq!((r.0, &r.1["code"]), (404, &json!("github_app_unknown")));
    (gh.webhook_secret_enc, gh.webhook_active) = (st.secrets.seal(b"wsecret"), true);
    st.store.update_github_app_webhook(&gh).await.unwrap();
    let r = app_event(&app, "push", "other", push(9, "my-org/web", "main")).await;
    assert_eq!((r.0, &r.1["code"]), (401, &json!("webhook_bad_signature")));
    let r = app_event(&app, "installation", "other", json!({"action": "deleted", "installation": {"id": 9}})).await;
    assert_eq!(r.0, 401);

    assert_eq!(app_event(&app, "ping", "wsecret", json!({})).await, (200, json!({"status": "ignored"})));
    let r = app_event(&app, "push", "wsecret", json!("x")).await;
    assert_eq!((r.0, &r.1["code"]), (400, &json!("webhook_bad_payload")));
    for (installation, repo, branch) in [(11, "my-org/web", "main"), (0, "my-org/web", "main"), (9, "my-org/none", "main"), (9, "my-org/web", "x")] {
        let want = format!("ignored: no site deploys {repo}@{branch}");
        assert_eq!(app_event(&app, "push", "wsecret", push(installation, repo, branch)).await, (200, json!({"status": want})));
    }

    for (installation, sites) in [(9, vec![a, b]), (10, vec![e])] {
        let (code, body) = app_event(&app, "push", "wsecret", push(installation, "my-org/web", "main")).await;
        assert_eq!((code, &body["status"]), (202, &json!("queued")), "{body}");
        let mut built = Vec::new();
        for id in body["build_ids"].as_array().unwrap() {
            let b = finished(&app, id).await;
            assert_eq!((&b["status"], &b["commit_sha"]), (&json!("success"), &json!("c1")), "{b}");
            built.push(b["site_id"].as_i64().unwrap());
        }
        assert_eq!(built, sites);
    }

    // A deleted branch takes its preview with it.
    st.store.set_setting(SETTING_PREVIEW_DOMAIN, "pv.test").await.unwrap();
    st.store.create_deployment(&mut Deployment { site_id: a, preview: "x".into(), ..Default::default() }).await.unwrap();
    let mut gone = push(9, "my-org/web", "x");
    gone["deleted"] = json!(true);
    assert_eq!(app_event(&app, "push", "wsecret", gone).await, (200, json!({"status": "branch deleted"})));
    assert!(st.store.list_previews(a).await.unwrap().is_empty());

    // Uninstalling the app removes its accounts, with their tokens kept in memory.
    let tokens = git.installation_tokens();
    for conn in [nine, nine_too] {
        st.git.provider(conn).await.unwrap();
    }
    assert_eq!(git.installation_tokens(), tokens, "still cached");
    let removed = json!({"action": "deleted", "installation": {"id": 9}});
    for _ in 0..2 {
        assert_eq!(app_event(&app, "installation", "wsecret", removed.clone()).await, (200, json!({"status": "installation deleted"})));
    }
    let left: Vec<_> = st.store.list_git_connections().await.unwrap().into_iter().filter(|c| c.auth_type == AUTH_GITHUB_APP).collect();
    assert_eq!(left.iter().map(|c| c.id).collect::<Vec<_>>(), [ten.id]);
    for conn in [nine, nine_too] {
        st.git.provider(conn).await.unwrap();
    }
    assert_eq!(git.installation_tokens(), tokens + 2);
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
async fn deploy_hook() {
    let log = Log::default();
    let writer = log.clone();
    let sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    // For the whole binary: see `tokens_are_sealed_and_never_returned` in git.rs.
    tracing::subscriber::set_global_default(sub).unwrap();

    let (app, _git) = start(false).await;
    let path = "/sites/1/deploy-hook";
    assert_eq!(get(&app, path).await, json!({"token": ""}));
    let create = async || {
        let (status, body) = send(&app, Method::POST, path, Value::Null).await;
        assert_eq!(status, 200, "{body}");
        body["token"].as_str().unwrap().to_string()
    };
    let old = create().await;
    assert!(old.len() == 48 && old.bytes().all(|b| b.is_ascii_hexdigit()), "{old}");
    assert_eq!(get(&app, path).await, json!({"token": old}));

    let (status, body) = parsed(call(&app, &format!("deploy/{old}"), &[], r#"{"event":"entry.publish"}"#).await);
    assert_eq!((status, &body), (202, &json!({"status": "queued", "build_id": 1})));
    let b = finished(&app, &body["build_id"]).await;
    assert_eq!((&b["status"], &b["trigger"], &b["commit_sha"]), (&json!("success"), &json!("hook"), &json!("abc123")), "{b}");

    // A new one replaces it; editing the site keeps it.
    let new = create().await;
    assert_ne!(new, old);
    let unknown = (404, json!({"error": "This deploy hook doesn't exist or was regenerated", "code": "deploy_hook_not_found"}));
    assert_eq!(parsed(call(&app, &format!("deploy/{old}"), &[], "").await), unknown);
    assert_eq!(send(&app, Method::PUT, "/sites/1", json!({"name": "web", "domains": ["web.test"]})).await.0, 200);
    assert_eq!(get(&app, path).await, json!({"token": new}));
    // Opening the address in a browser only says that it takes a POST.
    let r = Client::new().get(format!("{}/api/hooks/deploy/{new}", app.base)).send().await.unwrap();
    assert_eq!(r.status(), 405);

    // A path that isn't text names no hook.
    assert_eq!(parsed(call(&app, "deploy/%FF", &[], "").await), unknown);
    // A large body, sent in pieces, is read and the answer arrives.
    let pieces = stream::iter(0..64).then(|i| async move {
        tokio::time::sleep(Duration::from_millis(2)).await;
        let piece = if i == 0 { format!("{{\"pad\":\"{}", "x".repeat(16 << 10)) } else { "x".repeat(16 << 10) };
        Ok::<_, std::io::Error>(Bytes::from(if i == 63 { piece + "\"}" } else { piece }))
    });
    let (status, body) = parsed(call(&app, &format!("deploy/{new}"), &[], reqwest::Body::wrap_stream(pieces)).await);
    assert_eq!((status, &body["status"]), (202, &json!("queued")), "{body}");
    finished(&app, &body["build_id"]).await;

    // Without a repository there is nothing to build.
    assert_eq!(send(&app, Method::DELETE, "/sites/1/git", Value::Null).await.0, 204);
    let (status, body) = parsed(call(&app, &format!("deploy/{new}"), &[], "").await);
    assert_eq!((status, &body["code"]), (400, &json!("site_not_linked")));

    assert_eq!(send(&app, Method::DELETE, path, Value::Null).await, (200, json!({"token": ""})));
    assert_eq!(parsed(call(&app, &format!("deploy/{new}"), &[], "").await), unknown);
    let (status, body) = send(&app, Method::POST, "/sites/9/deploy-hook", Value::Null).await;
    assert_eq!((status, &body["code"]), (404, &json!("site_not_found")));

    // An invitation's link is a secret too.
    let user = json!({"name": "Mira", "email": "mira@test.com", "role": "viewer"});
    let (_, inv) = send(&app, Method::POST, "/users", user).await;
    let invite = inv["link"].as_str().unwrap().split("/invite/").nth(1).unwrap().to_string();
    let c = Client::new();
    assert_eq!(c.get(format!("{}/api/invite/{invite}", app.base)).send().await.unwrap().status(), 200);
    let accept = c.post(format!("{}/api/invite/{invite}", app.base)).json(&json!({"password": "short"})).send().await.unwrap();
    assert_eq!(accept.status(), 400);

    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("/api/hooks/deploy/***") && logged.contains("/api/invite/***"), "{logged}");
    for secret in [&old, &new, &invite] {
        assert!(!logged.contains(secret.as_str()), "a token in the log: {secret}");
    }
}
