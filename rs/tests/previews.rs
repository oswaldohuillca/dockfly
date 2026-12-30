//! Previews through the API and the proxy.

mod common;

use common::TestApp;
use dockfly::api::AppState;
use dockfly::api::previews::{preview_slug, preview_url, status_url};
use dockfly::builder::Hooks;
use dockfly::store::{Build, Deployment, DnsProvider, SETTING_PREVIEW_DOMAIN, SETTING_PUBLIC_URL, Site};
use reqwest::Method;
use reqwest::header::HOST;
use serde_json::{Value, json};

async fn send(app: &TestApp, m: Method, path: &str) -> (u16, Value) {
    let r = app.client.request(m, format!("{}{path}", app.base)).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

/// An app with the site `web` (web.test), which has previews on.
async fn started(proxy: bool) -> TestApp {
    let app = common::start_configured(|c| c.proxy = proxy).await;
    let admin = json!({"name": "Admin", "email": "admin@test.com", "password": "secret123"});
    let r = app.client.post(format!("{}/api/setup", app.base)).json(&admin).send().await.unwrap();
    assert_eq!(r.status(), 201);
    let site = json!({"name": "web", "domains": ["web.test"], "previews": true});
    let r = app.client.post(format!("{}/api/sites", app.base)).json(&site).send().await.unwrap();
    assert_eq!(r.status(), 201);
    app
}

/// What a build does: writes a deployment and publishes it.
async fn deploy(st: &AppState, branch: &str, preview: &str, text: &str) -> i64 {
    let mut d = Deployment { site_id: 1, branch: branch.into(), preview: preview.into(), ..Default::default() };
    st.store.create_deployment(&mut d).await.unwrap();
    let mut staging = st.pages.new_staging(1).unwrap();
    staging.add("index.html", &mut text.as_bytes()).unwrap();
    st.pages.commit(staging, 1, d.id).unwrap();
    st.publish(1, d.id).await.unwrap();
    d.id
}

async fn page(app: &TestApp, host: &str) -> (u16, String) {
    let c = reqwest::Client::builder().no_proxy().build().unwrap();
    let r = c.get(format!("http://127.0.0.1:{}/", app.http_port)).header(HOST, host).send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

#[test]
fn preview_slugs() {
    let long = "a".repeat(60);
    let cut_at_dash = format!("{}/b", "a".repeat(39));
    for (branch, want) in [
        ("feature/New_Login", "feature-new-login"),
        ("--weird//branch--", "weird-branch"),
        ("dependabot/npm_and_yarn/vite-5.0.1", "dependabot-npm-and-yarn-vite-5-0-1"),
        ("ñandú", "and"),
        (&long, &long[..40]),
        (&cut_at_dash, &long[..39]),
        ("İx", "ix"), // Go lowers a letter to a single one
        ("///", ""),
    ] {
        assert_eq!(preview_slug(branch), want, "{branch}");
    }
}

#[tokio::test]
async fn previews_are_listed_served_and_deleted() {
    let app = started(true).await;
    let st = &app.state;
    st.store.set_setting(SETTING_PREVIEW_DOMAIN, "pv.test").await.unwrap();
    assert_eq!(send(&app, Method::GET, "/api/sites/1/previews").await, (200, json!([])));
    let live = deploy(st, "main", "", "production").await;
    deploy(st, "feature/login", "feature-login", "old").await;
    let login = deploy(st, "feature/login", "feature-login", "login").await;
    let other = deploy(st, "other", "other", "other").await;

    let (code, list) = send(&app, Method::GET, "/api/sites/1/previews").await;
    assert_eq!((code, list.as_array().unwrap().len()), (200, 2), "{list}");
    let keys: Vec<_> = list[1].as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 4, "{keys:?}");
    assert_eq!((&list[1]["preview"], &list[1]["branch"]), (&json!("feature-login"), &json!("feature/login")));
    assert_eq!((&list[1]["url"], &list[1]["deployment"]["id"]), (&json!("http://feature-login--web.pv.test"), &json!(login)));
    assert_eq!(list[0]["deployment"]["id"], other);
    assert_eq!(page(&app, "feature-login--web.pv.test").await, (200, "login".into()));

    // Previews are neither published to production nor listed with it.
    let (_, site) = send(&app, Method::GET, "/api/sites/1").await;
    assert_eq!((&site["site"]["active_deployment_id"], site["deployments"].as_array().unwrap().len()), (&json!(live), 1));

    assert_eq!(send(&app, Method::DELETE, "/api/sites/1/previews/feature-login").await.0, 204);
    assert_eq!(page(&app, "feature-login--web.pv.test").await.0, 404);
    assert_eq!(page(&app, "other--web.pv.test").await, (200, "other".into()));
    assert_eq!(page(&app, "web.test").await, (200, "production".into()));
    let dir = |id: i64| app.dir.path().join(format!("sites/1/{id}"));
    assert!(!dir(login).exists() && !dir(login - 1).exists() && dir(other).exists() && dir(live).exists());
    // As in Go, deleting one that doesn't exist is fine; an unknown site isn't.
    assert_eq!(send(&app, Method::DELETE, "/api/sites/1/previews/feature-login").await.0, 204);
    for (m, path) in [(Method::GET, "/api/sites/9/previews"), (Method::DELETE, "/api/sites/9/previews/x")] {
        let (code, body) = send(&app, m, path).await;
        assert_eq!((code, &body["code"]), (404, &json!("site_not_found")));
    }
}

#[tokio::test]
async fn three_deployments_are_kept_per_preview() {
    let app = started(false).await;
    let st = &app.state;
    let live = deploy(st, "main", "", "production").await;
    let other = deploy(st, "b", "b", "b").await;
    let mut ids = Vec::new();
    for i in 0..5 {
        ids.insert(0, deploy(st, "a", "a", &format!("a{i}")).await);
    }
    let kept: Vec<i64> = st.store.preview_deployments(1, "a").await.unwrap().iter().map(|d| d.id).collect();
    assert_eq!(kept, ids[..3]);
    let dir = |id: i64| app.dir.path().join(format!("sites/1/{id}"));
    assert_eq!(ids.iter().map(|id| dir(*id).exists()).collect::<Vec<_>>(), [true, true, true, false, false]);
    assert!(dir(live).exists() && dir(other).exists());
}

#[tokio::test]
async fn preview_and_status_urls() {
    let app = started(false).await;
    let st = &app.state;
    let site = st.store.get_site(1).await.unwrap().unwrap();
    let (prod, preview) = (Build::default(), Build { preview: "x".into(), ..Default::default() });

    // Nothing is configured: there is no address to give.
    assert_eq!(preview_url(st, &site, "x").await, "");
    assert_eq!(status_url(st, &site, &preview, Some(1)).await, "");
    assert_eq!(status_url(st, &site, &prod, None).await, "");
    assert_eq!(status_url(st, &site, &prod, Some(1)).await, "http://web.test");

    st.store.set_setting(SETTING_PUBLIC_URL, "https://panel.test").await.unwrap();
    st.store.set_setting(SETTING_PREVIEW_DOMAIN, "pv.test").await.unwrap();
    assert_eq!(status_url(st, &site, &preview, Some(1)).await, "http://x--web.pv.test");
    // A failed build links to the panel, and so does a site with no plain domain.
    assert_eq!(status_url(st, &site, &preview, None).await, "https://panel.test/sites/1");
    let wild = Site { domains: vec!["*.web.test".into()], ..site.clone() };
    assert_eq!(status_url(st, &wild, &prod, Some(1)).await, "https://panel.test/sites/1");
    assert_eq!(status_url(st, &Site { ssl: true, ..site.clone() }, &prod, Some(1)).await, "https://web.test");

    // HTTPS once the wildcard can get a certificate. The builder asks through its hook.
    let mut dns = DnsProvider { provider: "duckdns".into(), zones: vec!["pv.test".into()], ..Default::default() };
    st.store.create_dns_provider(&mut dns).await.unwrap();
    assert_eq!(Hooks::status_url(st, &site, &preview, Some(1)).await, "https://x--web.pv.test");
}

#[tokio::test]
async fn deleting_a_preview_keeps_a_deployment_activated_as_production() {
    let app = started(true).await;
    let st = &app.state;
    st.store.set_setting(SETTING_PREVIEW_DOMAIN, "pv.test").await.unwrap();
    let first = deploy(st, "a", "a", "first").await;
    let active = deploy(st, "a", "a", "second").await;
    let last = deploy(st, "a", "a", "third").await;
    dockfly::api::sites::activate(st, 1, active).await.unwrap();
    assert_eq!(send(&app, Method::DELETE, "/api/sites/1/previews/a").await.0, 204);
    let kept: Vec<i64> = st.store.preview_deployments(1, "a").await.unwrap().iter().map(|d| d.id).collect();
    assert_eq!(kept, [active]);
    assert_eq!(st.store.get_site(1).await.unwrap().unwrap().active_deployment_id, Some(active));
    let dir = |id: i64| app.dir.path().join(format!("sites/1/{id}"));
    assert!(dir(active).exists() && !dir(first).exists() && !dir(last).exists());
}

#[tokio::test]
async fn deleting_the_newest_deployment_of_a_preview_serves_the_one_before() {
    let app = started(true).await;
    let st = &app.state;
    st.store.set_setting(SETTING_PREVIEW_DOMAIN, "pv.test").await.unwrap();
    deploy(st, "main", "", "production").await;
    deploy(st, "a", "a", "old").await;
    let new = deploy(st, "a", "a", "new").await;
    assert_eq!(page(&app, "a--web.pv.test").await, (200, "new".into()));
    assert_eq!(send(&app, Method::DELETE, &format!("/api/sites/1/deployments/{new}")).await.0, 204);
    assert_eq!(page(&app, "a--web.pv.test").await, (200, "old".into()));
}
