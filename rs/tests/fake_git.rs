mod common;

use common::fake_git;
use serde_json::Value;

#[tokio::test]
async fn plays_github_enterprise_and_gitlab() {
    dockfly::install_crypto_provider();
    let g = fake_git::start().await;
    g.set_repo("group/sub/web", &["main", "dev"]);
    let get = |p: &str| reqwest::get(format!("{}{p}", g.url()));

    let u: Value = get("/api/v3/user").await.unwrap().json().await.unwrap();
    assert_eq!(u["login"], "oswa");
    let c: Value = get("/api/v4/projects/group%2Fsub%2Fweb/repository/commits/main").await.unwrap().json().await.unwrap();
    assert_eq!(c["id"], "abc123");
    let b: Value = get("/api/v4/projects/group%2Fsub%2Fweb/repository/branches").await.unwrap().json().await.unwrap();
    assert_eq!(b[1]["name"], "dev");
    assert_eq!(get("/api/v4/nope").await.unwrap().status(), 404);
    assert_eq!(g.requests().last().unwrap().path, "/api/v4/nope");
}

#[tokio::test]
async fn counts_tokens_and_holds_downloads() {
    dockfly::install_crypto_provider();
    let g = fake_git::start().await;
    g.set_tarball(b"TGZ".to_vec());
    let http = reqwest::Client::new();
    http.post(format!("{}/app/installations/9/access_tokens", g.url())).send().await.unwrap();
    assert_eq!(g.installation_tokens(), 1);

    g.stall_tarball();
    let url = format!("{}/repos/oswa/web/tarball/abc123", g.url());
    let pending = tokio::spawn(async move { reqwest::get(url).await.unwrap().bytes().await.unwrap() });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!pending.is_finished());
    g.release();
    assert_eq!(&pending.await.unwrap()[..], b"TGZ");
}

#[tokio::test]
async fn commit_routes_follow_the_branch_list() {
    dockfly::install_crypto_provider();
    let g = fake_git::start().await;
    g.set_repo("oswa/web", &["main", "feature/login"]);
    let status = |p: &str| {
        let url = format!("{}{p}", g.url());
        async move { reqwest::get(url).await.unwrap().status().as_u16() }
    };
    assert_eq!(status("/repos/oswa/web/commits/feature%2Flogin").await, 200);
    assert_eq!(status("/repos/oswa/web/commits/abc123").await, 200); // the known SHA
    assert_eq!(status("/repos/oswa/web/commits/nope").await, 422);
    assert_eq!(status("/api/v4/projects/oswa%2Fweb/repository/commits/feature%2Flogin").await, 200);
    assert_eq!(status("/api/v4/projects/oswa%2Fweb/repository/commits/nope").await, 404);
    assert_eq!(status("/repos/other/repo/branches").await, 404);
    let repos: Value = reqwest::get(format!("{}/user/repos", g.url())).await.unwrap().json().await.unwrap();
    assert_eq!(repos[0]["html_url"], "https://github.com/oswa/web");
}

#[tokio::test]
async fn failure_switches() {
    dockfly::install_crypto_provider();
    let g = fake_git::start().await;
    let http = reqwest::Client::new();
    let code = |m: reqwest::Method, p: &str, body: &str| {
        let r = http.request(m, format!("{}{p}", g.url())).body(body.to_string());
        async move { r.send().await.unwrap().status().as_u16() }
    };
    use reqwest::Method as M;
    assert_eq!(code(M::DELETE, "/repos/oswa/web/hooks/999", "").await, 404);
    assert_eq!(code(M::POST, "/repos/oswa/web/hooks", "{}").await, 201);
    g.fail_webhooks();
    assert_eq!(code(M::POST, "/repos/oswa/web/hooks", "{}").await, 500);
    assert_eq!(code(M::POST, "/api/v4/projects/a%2Fb/hooks", "{}").await, 500);
    assert_eq!(code(M::GET, "/user", "").await, 200);

    assert_eq!(code(M::PATCH, "/app/hook/config", "{}").await, 200);
    g.fail_app_webhook();
    assert_eq!(code(M::PATCH, "/app/hook/config", "{}").await, 500);

    assert_eq!(code(M::GET, "/app/installations/9", "").await, 200);
    g.delete_installation(9);
    assert_eq!(code(M::GET, "/app/installations/9", "").await, 404);
    assert_eq!(code(M::POST, "/app/installations/9/access_tokens", "").await, 404);
    assert_eq!(g.installation_tokens(), 0);

    g.fail_statuses();
    assert_eq!(code(M::POST, "/repos/oswa/web/statuses/abc123", "{}").await, 500);
    g.fail_conversion();
    assert_eq!(code(M::POST, "/app-manifests/C/conversions", "").await, 404);

    // The OAuth endpoint: a bad client secret has Go's error shape; stale tokens are refused.
    let r = http.post(format!("{}/oauth/token", g.url())).form(&[("client_secret", "wrong")]).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let b: Value = r.json().await.unwrap();
    assert_eq!((b["error"].as_str(), b["error_description"].as_str()), (Some("invalid_client"), Some("Client authentication failed")));
    let r = http
        .post(format!("{}/oauth/token", g.url()))
        .form(&[("grant_type", "refresh_token"), ("refresh_token", "stale"), ("client_secret", "sec")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(g.refreshes(), 0);
}

#[tokio::test]
async fn tarball_redirects_and_stalls() {
    dockfly::install_crypto_provider();
    let g = fake_git::start().await;
    let no_follow = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    g.redirect_tarball(Some(&g.blob_url()));
    let r = no_follow.get(format!("{}/repos/oswa/web/tarball/abc123", g.url())).send().await.unwrap();
    assert_eq!((r.status().as_u16(), r.headers()["location"].to_str().unwrap()), (302, g.blob_url().as_str()));
    let whole = reqwest::get(g.blob_url()).await.unwrap().bytes().await.unwrap();
    assert_eq!(&whole[..2], &[0x1f, 0x8b], "a gzip stream");
    g.redirect_tarball(None);

    // Stalled mid-body: the headers and the first bytes arrive, the rest waits.
    g.stall_tarball();
    let mut r = reqwest::get(format!("{}/repos/oswa/web/tarball/abc123", g.url())).await.unwrap();
    assert_eq!(r.status(), 200);
    let first = r.chunk().await.unwrap().unwrap();
    assert!(first.len() < whole.len());
    let rest = tokio::spawn(async move { r.bytes().await.unwrap() });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!rest.is_finished());
    g.release();
    assert_eq!(first.len() + rest.await.unwrap().len(), whole.len());

    // Stalled before the headers.
    g.stall_tarball_headers();
    let url = format!("{}/repos/oswa/web/tarball/abc123", g.url());
    let pending = tokio::spawn(async move { reqwest::get(url).await.unwrap().status() });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!pending.is_finished());
    g.release();
    assert_eq!(pending.await.unwrap(), 200);
}
