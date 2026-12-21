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
