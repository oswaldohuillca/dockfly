use dockfly::store::*;
use sea_orm::{ConnectionTrait, DbBackend, EntityTrait, Statement};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/go-v0.9.0-sites/dockfly.db");

async fn go_store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dockfly.db");
    std::fs::copy(FIXTURE, &path).unwrap();
    (Store::open(&path).await.unwrap(), dir)
}

async fn fresh() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("new.db")).await.unwrap(), dir)
}

async fn text(s: &Store, sql: &str) -> String {
    let row = s.db().query_one_raw(Statement::from_string(DbBackend::Sqlite, sql)).await.unwrap().unwrap();
    row.try_get_by_index(0).unwrap()
}

fn site(name: &str) -> Site {
    Site { name: name.into(), domains: vec![format!("{name}.com")], ..Default::default() }
}

#[tokio::test]
async fn update_site_keeps_git_config() {
    let (s, _d) = fresh().await;
    let mut conn = GitConnection { provider: "github".into(), base_url: "https://api.github.com".into(), username: "oswa".into(), token_enc: vec![1], ..Default::default() };
    s.create_git_connection(&mut conn).await.unwrap();
    assert_eq!(conn.auth_type, AUTH_TOKEN);
    let mut st = site("web");
    s.create_site(&mut st).await.unwrap();
    let git = SiteGit {
        git_connection_id: Some(conn.id),
        repo: "oswa/web".into(),
        branch: "main".into(),
        build_command: "bun run build".into(),
        output_dir: "dist".into(),
        build_env_enc: b"encrypted".to_vec(),
        webhook_secret: "s3cr3t".into(),
        ..Default::default()
    };
    s.update_site_git(st.id, &git).await.unwrap();
    s.set_site_deploy_hook(st.id, "hook").await.unwrap();

    let created = text(&s, "SELECT created_at FROM sites").await;
    // Editing the site from the form (no git fields) must not wipe them.
    let mut edit = Site { id: st.id, name: "web-2".into(), domains: vec!["web.com".into()], ..Default::default() };
    s.update_site(&mut edit).await.unwrap();
    let got = s.get_site(st.id).await.unwrap().unwrap();
    assert_eq!(got.updated_at, edit.updated_at);
    assert_eq!(got.name, "web-2");
    assert_eq!(text(&s, "SELECT created_at FROM sites").await, created);
    assert_eq!(got.git.repo, "oswa/web");
    assert_eq!(got.git.build_command, "bun run build");
    assert_eq!(got.git.build_env_enc, b"encrypted");
    assert_eq!(got.git.webhook_secret, "s3cr3t");
    assert_eq!(got.git.deploy_hook, "hook");

    // Deleting the account unlinks the site but keeps it.
    s.delete_git_connection(conn.id).await.unwrap();
    assert_eq!(s.get_site(st.id).await.unwrap().unwrap().git.git_connection_id, None);

    // An empty SiteGit unlinks the repository and stores NULL for the env.
    s.update_site_git(st.id, &SiteGit::default()).await.unwrap();
    let got = s.get_site(st.id).await.unwrap().unwrap();
    assert!(got.git.repo.is_empty() && got.git.build_env_enc.is_empty());
    assert_eq!(text(&s, "SELECT typeof(build_env_enc) FROM sites").await, "null");
    assert!(matches!(s.update_site_git(999, &SiteGit::default()).await, Err(sea_orm::DbErr::RecordNotFound(_))));
}

#[tokio::test]
async fn build_lifecycle() {
    let (s, _d) = fresh().await;
    let mut st = site("web");
    s.create_site(&mut st).await.unwrap();
    let new_build = |preview: &str| Build { site_id: st.id, status: BUILD_QUEUED.into(), trigger: TRIGGER_PUSH.into(), branch: "main".into(), preview: preview.into(), ..Default::default() };
    let mk = |b: Build| async {
        let mut b = b;
        s.create_build(&mut b).await.unwrap();
        b.id
    };

    let b = mk(new_build("")).await;
    assert!(s.mark_build_started(b).await.unwrap());
    assert!(!s.mark_build_started(b).await.unwrap());
    assert!(s.finish_build(b, BUILD_SUCCESS, "", Some(7)).await.unwrap());
    let got = s.get_build(b).await.unwrap().unwrap();
    assert_eq!((got.status.as_str(), got.deployment_id), (BUILD_SUCCESS, Some(7)));
    assert!(got.started_at.is_some() && got.finished_at.is_some() && got.finished());

    // A canceled build can neither finish as a success nor start.
    let c = mk(new_build("")).await;
    assert!(s.finish_build(c, BUILD_CANCELED, "canceled", None).await.unwrap());
    assert!(!s.finish_build(c, BUILD_SUCCESS, "", None).await.unwrap());
    assert!(!s.mark_build_started(c).await.unwrap());

    // Only the last queued build of the same preview survives; other previews are left alone.
    let (q1, q2, q3) = (mk(new_build("")).await, mk(new_build("")).await, mk(new_build("")).await);
    let other = mk(new_build("feat")).await;
    let ids = s.supersede_queued(st.id, q3).await.unwrap();
    assert_eq!(ids, [q1, q2]);
    for id in [q1, q2] {
        let b = s.get_build(id).await.unwrap().unwrap();
        assert_eq!((b.status.as_str(), b.error.as_str()), (BUILD_CANCELED, "superseded by a more recent commit"));
    }
    assert_eq!(s.get_build(q3).await.unwrap().unwrap().status, BUILD_QUEUED);
    assert_eq!(s.get_build(other).await.unwrap().unwrap().status, BUILD_QUEUED);
    let list = s.list_builds(st.id, 3).await.unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[0].id, other);
    assert_eq!(s.list_builds_by_status(BUILD_QUEUED).await.unwrap().len(), 2);

    s.set_build_commit(q3, "abc", "msg").await.unwrap();
    assert_eq!(s.get_build(q3).await.unwrap().unwrap().commit_sha, "abc");
}

#[tokio::test]
async fn settings() {
    let (s, _d) = fresh().await;
    assert_eq!(s.get_setting(SETTING_PUBLIC_URL).await.unwrap(), "");
    s.set_setting(SETTING_PUBLIC_URL, "https://a.com").await.unwrap();
    s.set_setting(SETTING_PUBLIC_URL, "https://b.com").await.unwrap();
    assert_eq!(s.get_setting(SETTING_PUBLIC_URL).await.unwrap(), "https://b.com");
}

#[tokio::test]
async fn site_json_matches_go() {
    let (s, _d) = go_store().await;
    let empty = serde_json::to_string(&s.get_site(3).await.unwrap().unwrap()).unwrap();
    let keys = r#""id":3,"name":"empty","domains":["empty.example.com"],"ssl":false,"force_https":false,"hsts":false,"spa":false,"previews":false,"access_list_id":null,"locations":[],"active_deployment_id":null,"created_at":"#;
    assert!(empty.starts_with(&format!("{{{keys}")), "{empty}");
    assert!(empty.contains(r#","git_connection_id":null,"repo":"","branch":"","root_dir":"","install_command":"","build_command":"","output_dir":"","build_image":"","webhook_id":""}"#), "{empty}");
    assert!(!empty.contains("active_deployment\""));

    let blog = s.get_site(4).await.unwrap().unwrap();
    assert!(!blog.git.build_env_enc.is_empty());
    assert_eq!(blog.active_deployment.as_ref().unwrap().id, 4);
    let json = serde_json::to_string(&blog).unwrap();
    for hidden in ["build_env_enc", "webhook_secret", "deploy_hook", "803934b2", "429203f4"] {
        assert!(!json.contains(hidden), "{hidden} leaked");
    }
    assert!(json.contains(r#""webhook_id":"1""#) && json.ends_with(r#""preview":""}}"#), "{json}");
    assert_eq!(s.list_sites().await.unwrap().len(), 4);
    assert_eq!(s.get_site(2).await.unwrap().unwrap().locations[0].path, "/api");
}

#[tokio::test]
async fn hidden_columns_stay_hidden() {
    let (s, _d) = go_store().await;
    let conns = serde_json::to_string(&s.list_git_connections().await.unwrap()).unwrap();
    let gh = serde_json::to_string(&s.list_github_apps().await.unwrap()).unwrap();
    let gl = serde_json::to_string(&s.list_gitlab_apps().await.unwrap()).unwrap();
    for j in [&conns, &gh, &gl] {
        for k in ["_enc", "redirect_uri", "token_expires_at"] {
            assert!(!j.contains(k), "{k} in {j}");
        }
    }
    assert!(conns.contains("fixture-user") && gh.contains("dockfly-fixture-app") && gl.contains("fixture-gl-client"));
    let c3 = s.get_git_connection(3).await.unwrap().unwrap();
    assert!(!c3.refresh_token_enc.is_empty() && c3.token_expires_at.is_some());
    assert!(s.get_git_connection(2).await.unwrap().unwrap().token_enc.is_empty());
    assert_eq!(s.github_app_by_app_id(4242).await.unwrap().unwrap().id, 1);
}

#[tokio::test]
async fn go_reads_what_rust_wrote() {
    let (s, _d) = fresh().await;
    let mut st = site("web");
    st.domains = vec!["a.test".into(), "b.test".into()];
    s.create_site(&mut st).await.unwrap();
    assert_eq!(text(&s, "SELECT domains FROM sites").await, r#"["a.test","b.test"]"#);
    assert_eq!(text(&s, "SELECT locations FROM sites").await, "[]");
    let re = regex::Regex::new(r"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d(\.\d*[1-9])?\+00:00$").unwrap();
    assert!(re.is_match(&text(&s, "SELECT created_at FROM sites").await));
    let mut d = Deployment { site_id: st.id, source: SOURCE_UPLOAD.into(), file_count: 1, total_bytes: 2, ..Default::default() };
    s.create_deployment(&mut d).await.unwrap();
    assert!(re.is_match(&text(&s, "SELECT created_at FROM deployments").await));
    s.set_active_deployment(st.id, Some(d.id)).await.unwrap();
    assert_eq!(s.get_site(st.id).await.unwrap().unwrap().active_deployment.unwrap().id, d.id);
    let mut b = Build { site_id: st.id, status: BUILD_QUEUED.into(), trigger: TRIGGER_MANUAL.into(), ..Default::default() };
    s.create_build(&mut b).await.unwrap();
    s.mark_build_started(b.id).await.unwrap();
    assert!(re.is_match(&text(&s, "SELECT started_at FROM builds").await));
    assert_eq!(text(&s, "SELECT typeof(finished_at) FROM builds").await, "null");
}

#[tokio::test]
async fn empty_deploy_hook_matches_nothing() {
    let (s, _d) = fresh().await;
    let mut st = site("web");
    s.create_site(&mut st).await.unwrap();
    assert!(s.get_site_by_deploy_hook("").await.unwrap().is_none());
    s.set_site_deploy_hook(st.id, "tok").await.unwrap();
    assert_eq!(s.get_site_by_deploy_hook("tok").await.unwrap().unwrap().id, st.id);
    s.set_site_deploy_hook(st.id, "").await.unwrap();
    assert!(s.get_site_by_deploy_hook("").await.unwrap().is_none());
    assert!(s.get_site_by_deploy_hook("tok").await.unwrap().is_none());
}

#[tokio::test]
async fn deployments_and_previews() {
    let (s, _d) = go_store().await;
    let prod: Vec<_> = s.list_deployments(4).await.unwrap().iter().map(|d| d.id).collect();
    assert_eq!(prod, [4]);
    assert_eq!(s.list_previews(4).await.unwrap()[0].preview, "feature-login");
    assert_eq!(s.preview_deployments(4, "feature-login").await.unwrap().len(), 1);
    assert!(s.get_deployment(1, 4).await.unwrap().is_none());
    assert_eq!(s.get_deployment(4, 4).await.unwrap().unwrap().commit_sha.len(), 40);
    // Never the active one, even if it was activated a moment ago.
    s.set_active_deployment(4, Some(5)).await.unwrap();
    assert!(matches!(s.delete_deployment(4, 5).await, Err(sea_orm::DbErr::RecordNotFound(_))));
    assert!(s.get_deployment(4, 5).await.unwrap().is_some());
    s.set_active_deployment(4, Some(4)).await.unwrap();
    s.delete_deployment(4, 5).await.unwrap();
    assert!(s.delete_deployment(4, 5).await.is_err());
}

#[tokio::test]
async fn git_accounts() {
    let (s, _d) = go_store().await;
    // Installing the same account twice updates the row.
    let mut c = GitConnection { provider: "github".into(), auth_type: AUTH_GITHUB_APP.into(), username: "renamed".into(), github_app_id: Some(1), installation_id: Some(777), ..Default::default() };
    s.upsert_installation(&mut c).await.unwrap();
    assert_eq!(c.id, 2);
    assert_eq!(s.get_git_connection(2).await.unwrap().unwrap().username, "renamed");
    assert_eq!(s.connections_by_installation(1, 777).await.unwrap().len(), 1);
    let mut n = GitConnection { provider: "github".into(), auth_type: AUTH_GITHUB_APP.into(), username: "new".into(), github_app_id: Some(1), installation_id: Some(888), ..Default::default() };
    s.upsert_installation(&mut n).await.unwrap();
    assert_eq!(text(&s, "SELECT typeof(token_enc) FROM git_connections WHERE id = last_insert_rowid()").await, "blob");

    // GitLab: the same user authorizing again keeps the row and refreshes the tokens.
    let mut g = GitConnection { provider: "gitlab".into(), username: "fixture-gl-user".into(), gitlab_app_id: Some(1), token_enc: vec![9], ..Default::default() };
    s.save_gitlab_connection(&mut g).await.unwrap();
    assert_eq!(g.id, 3);
    let got = s.get_git_connection(3).await.unwrap().unwrap();
    assert_eq!((got.token_enc, got.refresh_token_enc.is_empty(), got.token_expires_at), (vec![9], true, None));
    g.token_enc = vec![5];
    s.update_connection_tokens(&g).await.unwrap();

    assert_eq!(s.sites_using_connections(&[1, 3]).await.unwrap()[0].id, 4);
    assert!(s.sites_using_connections(&[]).await.unwrap().is_empty());
    assert!(s.app_names_using_connections(&[1]).await.unwrap().is_empty());

    let mut a = GitLabApp { web_url: "http://127.0.0.1:18190".into(), client_id: "new".into(), client_secret_enc: vec![1], ..Default::default() };
    s.save_gitlab_app(&mut a).await.unwrap();
    assert_eq!((a.id, s.list_gitlab_apps().await.unwrap().len()), (1, 1));
    assert_eq!(s.get_gitlab_app(1).await.unwrap().unwrap().client_id, "new");

    let mut app = s.get_github_app(1).await.unwrap().unwrap();
    app.webhook_active = false;
    app.webhook_secret_enc = vec![];
    s.update_github_app_webhook(&app).await.unwrap();
    assert_eq!(text(&s, "SELECT typeof(webhook_secret_enc) FROM github_apps").await, "null");
    s.delete_github_app(1).await.unwrap();
    // The app's installations go with it (ON DELETE CASCADE).
    assert!(s.get_git_connection(2).await.unwrap().is_none());
}

#[tokio::test]
async fn supersede_ignores_other_sites_and_needs_the_kept_build() {
    let (s, _d) = fresh().await;
    let (mut a, mut b) = (site("a"), site("b"));
    s.create_site(&mut a).await.unwrap();
    s.create_site(&mut b).await.unwrap();
    let mk = |site_id| Build { site_id, status: BUILD_QUEUED.into(), trigger: TRIGGER_PUSH.into(), ..Default::default() };
    let (mut a1, mut a2, mut b1) = (mk(a.id), mk(a.id), mk(b.id));
    for x in [&mut a1, &mut a2, &mut b1] {
        s.create_build(x).await.unwrap();
    }
    assert_eq!(s.supersede_queued(a.id, a2.id).await.unwrap(), [a1.id]);
    assert_eq!(s.get_build(b1.id).await.unwrap().unwrap().status, BUILD_QUEUED);
    // Two enqueues at once: the older one must not cancel the newer one.
    let mut newer = mk(b.id);
    s.create_build(&mut newer).await.unwrap();
    assert!(s.supersede_queued(b.id, b1.id).await.unwrap().is_empty());
    assert_eq!(s.get_build(newer.id).await.unwrap().unwrap().status, BUILD_QUEUED);
    assert!(matches!(s.supersede_queued(a.id, 999).await, Err(sea_orm::DbErr::RecordNotFound(_))));
}

#[tokio::test]
async fn deploy_hook_finds_the_right_site() {
    let (s, _d) = fresh().await;
    let (mut a, mut b) = (site("a"), site("b"));
    s.create_site(&mut a).await.unwrap();
    s.create_site(&mut b).await.unwrap();
    s.set_site_deploy_hook(a.id, "tok-a").await.unwrap();
    s.set_site_deploy_hook(b.id, "tok-b").await.unwrap();
    assert_eq!(s.get_site_by_deploy_hook("tok-b").await.unwrap().unwrap().id, b.id);
    assert_eq!(s.get_site_by_deploy_hook("tok-a").await.unwrap().unwrap().id, a.id);
    assert!(s.get_site_by_deploy_hook("tok-c").await.unwrap().is_none());
}

#[tokio::test]
async fn delete_site_removes_builds_and_deployments() {
    let (s, _d) = fresh().await;
    let (mut a, mut b) = (site("a"), site("b"));
    s.create_site(&mut a).await.unwrap();
    s.create_site(&mut b).await.unwrap();
    for id in [a.id, b.id] {
        let mut d = Deployment { site_id: id, source: SOURCE_UPLOAD.into(), ..Default::default() };
        s.create_deployment(&mut d).await.unwrap();
        let mut bu = Build { site_id: id, status: BUILD_QUEUED.into(), trigger: TRIGGER_PUSH.into(), ..Default::default() };
        s.create_build(&mut bu).await.unwrap();
    }
    s.delete_site(a.id).await.unwrap();
    assert!(s.list_deployments(a.id).await.unwrap().is_empty() && s.list_builds(a.id, 10).await.unwrap().is_empty());
    assert_eq!((s.list_deployments(b.id).await.unwrap().len(), s.list_builds(b.id, 10).await.unwrap().len()), (1, 1));
    assert!(s.delete_site(a.id).await.is_err());
}

#[tokio::test]
async fn a_site_row_prints_no_secrets() {
    let (s, _d) = fresh().await;
    s.create_site(&mut site("web")).await.unwrap();
    s.update_site_git(1, &SiteGit { webhook_secret: "hook-marker".into(), ..Default::default() }).await.unwrap();
    s.set_site_deploy_hook(1, "deploy-marker").await.unwrap();
    let row = entities::site::Entity::find_by_id(1).one(s.db()).await.unwrap().unwrap();
    assert_eq!((row.webhook_secret.as_str(), row.deploy_hook.as_str()), ("hook-marker", "deploy-marker"));
    let text = format!("{row:?}");
    assert!(text.contains("web") && !text.contains("marker"), "{text}");
}

#[tokio::test]
async fn only_an_existing_deployment_of_the_site_can_be_activated() {
    let (s, _d) = fresh().await;
    s.create_site(&mut site("web")).await.unwrap();
    s.create_site(&mut site("other")).await.unwrap();
    let mut d = Deployment { site_id: 1, ..Default::default() };
    s.create_deployment(&mut d).await.unwrap();
    // Deleted by a cleanup a moment ago, or somebody else's: not found, and the pointer stays.
    s.set_active_deployment(1, Some(d.id)).await.unwrap();
    for (site_id, deployment) in [(1, d.id + 1), (2, d.id)] {
        assert!(matches!(s.set_active_deployment(site_id, Some(deployment)).await, Err(sea_orm::DbErr::RecordNotFound(_))));
    }
    assert_eq!(s.get_site(1).await.unwrap().unwrap().active_deployment_id, Some(d.id));
    assert_eq!(s.get_site(2).await.unwrap().unwrap().active_deployment_id, None);
    s.set_active_deployment(1, None).await.unwrap();
    assert_eq!(s.get_site(1).await.unwrap().unwrap().active_deployment_id, None);
}
