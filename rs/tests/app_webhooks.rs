//! The apps' push webhooks: their own (`/hooks/{provider}/apps/{id}`) and the GitHub App's.

mod common;

use common::TestApp;
use common::fake_docker::{self, FakeDocker};
use common::fake_git::{self, FakeGit};
use data_encoding::HEXLOWER;
use dockfly::store::{self, AUTH_GITHUB_APP, App, GitConnection, GitHubApp, SETTING_PUBLIC_URL};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::{Client, Method};
use serde_json::{Value, json};
use sha2::Sha256;

const PKCS1: &str = include_str!("fixtures/certs/rsa-pkcs1.key");
const LIMIT: usize = 5 << 20;

async fn send(app: &TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    let mut r = app.client.request(m, format!("{}/api{path}", app.base));
    if !body.is_null() {
        r = r.json(&body);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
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

async fn secret(app: &TestApp, id: i64) -> String {
    app.state.store.get_app(id).await.unwrap().unwrap().webhook_secret
}

/// A GitHub event for the app `id`, signed with its secret.
async fn github(app: &TestApp, id: i64, event: &str, body: &str) -> (u16, Value) {
    let signature = sign(&secret(app, id).await, body);
    let headers = [("x-github-event", event), ("x-hub-signature-256", signature.as_str())];
    parsed(call(app, &format!("github/apps/{id}"), &headers, body.to_string()).await)
}

/// Docker (enqueuing needs one), the administrator logged in, a GitHub account (1) and a GitLab
/// one (2), the public URL, and the app `api` (1) on `oswa/web@main` with a webhook of its own.
async fn start() -> (TestApp, FakeGit, FakeDocker) {
    let (fake, git) = (fake_docker::start().await, fake_git::start().await);
    let app = common::start_with_docker(&fake).await;
    let admin = json!({"name": "Admin", "email": "admin@test.com", "password": "secret123"});
    assert_eq!(send(&app, Method::POST, "/setup", admin).await.0, 201);
    for provider in ["github", "gitlab"] {
        let conn = json!({"provider": provider, "base_url": git.url(), "token": "good"});
        assert_eq!(send(&app, Method::POST, "/git/connections", conn).await.0, 201);
    }
    app.state.store.set_setting(SETTING_PUBLIC_URL, "https://dockfly.example.com").await.unwrap();
    let body = json!({"name": "api", "source": "git", "connection_id": 1, "repo": "oswa/web", "branch": "main", "port": 8080});
    let (status, res) = send(&app, Method::POST, "/apps", body).await;
    assert_eq!((status, &res["webhook_warning"]), (201, &Value::Null), "{res}");
    assert_eq!(secret(&app, 1).await.len(), 64);
    (app, git, fake)
}

/// An app stored as it is, without going through the API's checks.
async fn stored(app: &TestApp, a: App) -> i64 {
    let mut a = a;
    app.state.store.create_app(&mut a).await.unwrap();
    a.id
}

fn git_app(name: &str, source: &str, connection: i64, repo: &str, branch: &str) -> App {
    App {
        name: name.into(),
        source: source.into(),
        image: if source == store::APP_SOURCE_IMAGE { "nginx".into() } else { String::new() },
        git_connection_id: Some(connection),
        repo: repo.into(),
        branch: branch.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn unverifiable_app_webhooks_look_the_same() {
    let (app, _git, _fake) = start().await;
    let push = r#"{"ref":"refs/heads/main","head_commit":{"id":"sha1","message":"m"}}"#;
    // An image app with a secret (a state the API never leaves), and a git app without one.
    let image = stored(&app, App { webhook_id: "1".into(), webhook_secret: "imgsecret".into(), ..git_app("img", "image", 1, "oswa/web", "main") }).await;
    let bare = stored(&app, git_app("bare", "git", 1, "oswa/web", "main")).await;

    let real = secret(&app, 1).await;
    let r = real.as_str();
    let (valid, empty, wrong, image_signed) = (sign(&real, push), sign("", push), sign("wrong", push), sign("imgsecret", push));
    let want = json!({"error": "Invalid signature", "code": "webhook_bad_signature"}).to_string();
    for (case, path, signature, token) in [
        ("unknown app", "github/apps/999".to_string(), &valid, r),
        ("not a number", "github/apps/abc".into(), &valid, r),
        ("zero", "github/apps/0".into(), &valid, r),
        ("image app", format!("github/apps/{image}"), &image_signed, "imgsecret"),
        ("empty stored secret", format!("github/apps/{bare}"), &empty, ""),
        ("another provider", "gitlab/apps/1".into(), &valid, r),
        ("unknown provider", "other/apps/1".into(), &valid, r),
        ("wrong signature", "github/apps/1".into(), &wrong, "x"),
        ("no signature", "github/apps/1".into(), &String::new(), ""),
    ] {
        let headers = [
            ("x-github-event", "push"),
            ("x-gitlab-event", "Push Hook"),
            ("x-hub-signature-256", signature.as_str()),
            ("x-gitlab-token", token),
        ];
        let (status, body) = call(&app, &path, &headers, push).await;
        assert_eq!((status, &body), (401, &want), "{case}");
    }
    // The body is read before anything is looked up: too large is too large for every app.
    for path in ["github/apps/1", "github/apps/999", "other/apps/x"] {
        let r = parsed(call(&app, path, &[], vec![b' '; LIMIT + 1]).await);
        assert_eq!(r, (413, json!({"error": "Body too large", "code": "webhook_body_too_large"})), "{path}");
    }
    for id in [1, image, bare] {
        assert!(app.state.store.list_app_deployments(id, 10).await.unwrap().is_empty(), "{id}");
    }
}

#[tokio::test]
async fn app_push_statuses() {
    let (app, git, _fake) = start().await;
    let st = &app.state.store;
    let pushed = |branch: &str| json!({"ref": format!("refs/heads/{branch}"), "head_commit": {"id": "sha1", "message": "Fix\n\nmore"}}).to_string();
    let deleted = |branch: &str| json!({"ref": format!("refs/heads/{branch}"), "deleted": true, "head_commit": null}).to_string();
    let ignored = (200, json!({"status": "ignored"}));

    assert_eq!(github(&app, 1, "ping", r#"{"zen":"x"}"#).await, ignored);
    assert_eq!(github(&app, 1, "push", r#"{"ref":"refs/tags/v1","head_commit":{"id":"a"}}"#).await, ignored);
    assert_eq!(github(&app, 1, "push", &deleted("main")).await, ignored);
    assert_eq!(github(&app, 1, "push", &pushed("dev")).await, ignored);
    assert_eq!(github(&app, 1, "push", "{").await.1["code"], "webhook_bad_payload");
    assert!(st.list_app_deployments(1, 10).await.unwrap().is_empty());

    assert_eq!(github(&app, 1, "push", &pushed("main")).await, (202, json!({"status": "queued", "deployment_id": 1})));
    let d = st.get_app_deployment(1).await.unwrap().unwrap();
    assert_eq!((d.app_id, d.status.as_str(), d.trigger.as_str()), (1, "queued", "push"));
    assert_eq!((d.commit_sha.as_str(), d.commit_message.as_str()), ("sha1", "Fix"));

    // After the repository changes, the old webhook goes and the old secret no longer works.
    let (old, signature) = (secret(&app, 1).await, sign(&secret(&app, 1).await, &pushed("main")));
    let body = json!({"name": "api", "source": "git", "connection_id": 1, "repo": "oswa/other", "branch": "main", "port": 8080});
    assert_eq!(send(&app, Method::PUT, "/apps/1", body).await.0, 200);
    assert_ne!(secret(&app, 1).await, old);
    let headers = [("x-github-event", "push"), ("x-hub-signature-256", signature.as_str())];
    assert_eq!(call(&app, "github/apps/1", &headers, pushed("main")).await.0, 401);
    let hooks: Vec<String> = git.requests().into_iter().filter(|r| r.path.contains("/hooks")).map(|r| format!("{} {}", r.method, r.path.trim_start_matches("/api/v3"))).collect();
    assert_eq!(hooks, ["POST /repos/oswa/web/hooks", "DELETE /repos/oswa/web/hooks/42", "POST /repos/oswa/other/hooks"]);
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

#[tokio::test]
async fn github_app_pushes_deploy_apps() {
    let (app, git, _fake) = start().await;
    let st = &app.state;
    let mut gh = GitHubApp { api_url: git.url().into(), app_id: 77, private_key_enc: st.secrets.seal(PKCS1.as_bytes()), ..Default::default() };
    st.store.create_github_app(&mut gh).await.unwrap();
    (gh.webhook_secret_enc, gh.webhook_active) = (st.secrets.seal(b"wsecret"), true);
    st.store.update_github_app_webhook(&gh).await.unwrap();
    let mut conns = Vec::new();
    for installation in [9, 10] {
        let mut c = GitConnection {
            provider: "github".into(),
            auth_type: AUTH_GITHUB_APP.into(),
            base_url: git.url().into(),
            username: format!("org-{installation}"),
            github_app_id: Some(gh.id),
            installation_id: Some(installation),
            ..Default::default()
        };
        st.store.create_git_connection(&mut c).await.unwrap();
        conns.push(c.id);
    }
    let (nine, ten) = (conns[0], conns[1]);
    let hooked = |a: App| App { webhook_id: "github-app".into(), ..a };
    let web = stored(&app, hooked(git_app("web", "git", nine, "my-org/web", "main"))).await;
    let stack = stored(&app, hooked(git_app("stack", "compose", nine, "my-org/web", "main"))).await;
    let image = stored(&app, hooked(git_app("img", "image", nine, "my-org/web", "main"))).await;
    let dev = stored(&app, hooked(git_app("dev", "git", nine, "my-org/web", "dev"))).await;
    let other = stored(&app, hooked(git_app("other", "git", nine, "my-org/other", "main"))).await;
    let elsewhere = stored(&app, hooked(git_app("elsewhere", "git", ten, "my-org/web", "main"))).await;
    let push = |installation: i64, branch: &str| {
        json!({"ref": format!("refs/heads/{branch}"), "head_commit": {"id": "c1", "message": "Initial"},
            "repository": {"full_name": "my-org/web"}, "installation": {"id": installation}})
    };

    let (status, body) = app_event(&app, "push", "wsecret", push(9, "main")).await;
    assert_eq!((status, &body["status"]), (202, &json!("queued")), "{body}");
    let mut deployed = Vec::new();
    for id in body["build_ids"].as_array().unwrap() {
        let d = st.store.get_app_deployment(id.as_i64().unwrap()).await.unwrap().unwrap();
        assert_eq!((d.trigger.as_str(), d.commit_sha.as_str()), ("push", "c1"));
        deployed.push(d.app_id);
    }
    assert_eq!(deployed, [web, stack]);
    for id in [image, dev, other, elsewhere] {
        assert!(st.store.list_app_deployments(id, 10).await.unwrap().is_empty(), "{id}");
    }

    // Installation 10's push deploys its app only; a deleted branch deploys nothing.
    let (status, body) = app_event(&app, "push", "wsecret", push(10, "main")).await;
    assert_eq!(status, 202, "{body}");
    let d = st.store.get_app_deployment(body["build_ids"][0].as_i64().unwrap()).await.unwrap().unwrap();
    assert_eq!((d.app_id, body["build_ids"].as_array().unwrap().len()), (elsewhere, 1));
    let mut gone = push(9, "main");
    gone["deleted"] = json!(true);
    let r = app_event(&app, "push", "wsecret", gone).await;
    assert_eq!(r, (200, json!({"status": "ignored: no site deploys my-org/web@main"})));
    assert_eq!(st.store.list_app_deployments(web, 10).await.unwrap().len(), 1);
}
