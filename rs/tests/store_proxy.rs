use dockfly::store::{AccessList, AccessUser, Certificate, DnsProvider, ProxyHost, ProxyLocation, RedirectHost, Store, Stream};
use sea_orm::{ConnectionTrait, DbBackend, DbErr, Statement};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/go-v0.9.0-proxy/dockfly.db");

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

fn host(domain: &str) -> ProxyHost {
    ProxyHost {
        domains: vec![domain.into()],
        target_type: "external".into(),
        forward_scheme: "http".into(),
        forward_host: "x".into(),
        forward_port: 1,
        enabled: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn reads_go_rows() {
    let (s, _d) = go_store().await;
    let h = s.get_proxy_host(1).await.unwrap().unwrap();
    assert_eq!(h.domains, ["app.example.com"]);
    assert_eq!(h.access_list_id, Some(1));
    let paths: Vec<_> = h.locations.iter().map(|l| l.path.as_str()).collect();
    assert_eq!(paths, ["/api/v2", "/admin", "/api"]);
    assert_eq!(s.list_proxy_hosts().await.unwrap().len(), 5);

    let lists = s.list_access_lists().await.unwrap();
    assert!(lists[0].users[0].password_hash.starts_with("$2a$10$"));
    assert_eq!(lists[0].users[0].username, "ana");

    assert_eq!(s.list_dns_providers().await.unwrap()[0].zones, ["zone.example"]);
    let certs = s.list_certificates().await.unwrap();
    assert_eq!(certs[0].domains, ["own.com", "*.own.com"]);
    assert!(certs[0].not_after.to_string().starts_with("2099"));
    assert!(!certs[0].key_enc.is_empty());

    let ports: Vec<_> = s.list_streams().await.unwrap().iter().map(|x| x.listen_port).collect();
    assert_eq!(ports, [15353, 15432]);
    assert_eq!(s.list_redirects().await.unwrap().len(), 2);
}

#[tokio::test]
async fn writes_gos_text() {
    let (s, _d) = fresh().await;
    let mut h = host("a.test");
    h.locations.push(ProxyLocation {
        path: "/api".into(),
        target_type: "external".into(),
        forward_scheme: "http".into(),
        forward_host: "x".into(),
        forward_port: 1,
        access: "inherit".into(),
        ..Default::default()
    });
    s.create_proxy_host(&mut h).await.unwrap();
    assert_eq!(h.id, 1);
    assert_eq!(text(&s, "SELECT domains FROM proxy_hosts").await, r#"["a.test"]"#);
    assert_eq!(
        text(&s, "SELECT locations FROM proxy_hosts").await,
        r#"[{"path":"/api","target_type":"external","forward_scheme":"http","forward_host":"x","forward_port":1,"strip_prefix":false,"access":"inherit","access_list_id":null}]"#
    );
    let re = regex::Regex::new(r"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d(\.\d{1,6})?\+00:00$").unwrap();
    assert!(re.is_match(&text(&s, "SELECT created_at FROM proxy_hosts").await));
    assert!(re.is_match(&text(&s, "SELECT updated_at FROM proxy_hosts").await));

    let mut l = AccessList {
        name: "t".into(),
        users: vec![AccessUser { username: "ana".into(), password_hash: "$2a$10$x".into() }],
        ..Default::default()
    };
    s.create_access_list(&mut l).await.unwrap();
    assert_eq!(text(&s, "SELECT users FROM access_lists").await, r#"[{"username":"ana","password_hash":"$2a$10$x"}]"#);
    assert_eq!(text(&s, "SELECT allow_ips FROM access_lists").await, "[]");
}

#[tokio::test]
async fn missing_rows_are_not_found() {
    let (s, _d) = fresh().await;
    let nf = |r: Result<(), DbErr>| assert!(matches!(r, Err(DbErr::RecordNotFound(_))), "{r:?}");
    nf(s.update_proxy_host(&mut host("a.test")).await);
    nf(s.delete_proxy_host(9).await);
    nf(s.update_redirect(&mut RedirectHost::default()).await);
    nf(s.delete_redirect(9).await);
    nf(s.update_stream(&Stream::default()).await);
    nf(s.delete_stream(9).await);
    nf(s.update_access_list(&AccessList::default()).await);
    nf(s.delete_access_list(9).await);
    nf(s.update_dns_provider(&DnsProvider::default()).await);
    nf(s.delete_dns_provider(9).await);
    nf(s.delete_certificate(9).await);
    assert!(s.get_proxy_host(9).await.unwrap().is_none());
}

#[tokio::test]
async fn update_keeps_created_at() {
    let (s, _d) = fresh().await;
    let mut h = host("a.test");
    s.create_proxy_host(&mut h).await.unwrap();
    let created = text(&s, "SELECT created_at FROM proxy_hosts").await;
    s.db().execute_unprepared("UPDATE proxy_hosts SET updated_at = '2020-01-01 00:00:00+00:00'").await.unwrap();
    let mut edit = ProxyHost { forward_port: 2, ..h.clone() };
    edit.created_at = Default::default();
    s.update_proxy_host(&mut edit).await.unwrap();
    assert_eq!(text(&s, "SELECT created_at FROM proxy_hosts").await, created);
    let got = s.get_proxy_host(h.id).await.unwrap().unwrap();
    assert_eq!(got.forward_port, 2);
    assert!(got.updated_at.to_string().as_str() > "2020-01-01 00:00:00+00:00" && got.updated_at > "2020-01-01 00:00:00+00:00".parse().unwrap());
}

#[tokio::test]
async fn null_json_reads_empty() {
    let (s, _d) = fresh().await;
    let mut h = host("a.test");
    s.create_proxy_host(&mut h).await.unwrap();
    s.db().execute_unprepared("UPDATE proxy_hosts SET locations = 'null'").await.unwrap();
    assert!(s.get_proxy_host(h.id).await.unwrap().unwrap().locations.is_empty());
}

#[tokio::test]
async fn partial_updates_and_secrets() {
    let (s, _d) = fresh().await;
    let mut p = DnsProvider { provider: "cloudflare".into(), zones: vec!["a.test".into()], env_enc: vec![1, 2], ..Default::default() };
    s.create_dns_provider(&mut p).await.unwrap();
    let json = serde_json::to_string(&p).unwrap();
    assert!(!json.contains("env_enc"), "{json}");
    p.provider = "other".into();
    p.zones = vec!["b.test".into()];
    s.update_dns_provider(&p).await.unwrap();
    let got = &s.list_dns_providers().await.unwrap()[0];
    assert_eq!((got.provider.as_str(), got.zones.clone(), got.env_enc.clone()), ("cloudflare", vec!["b.test".to_string()], vec![1, 2]));

    let mut c = Certificate { name: "c".into(), cert_pem: "PEM".into(), key_enc: vec![9], ..Default::default() };
    s.create_certificate(&mut c).await.unwrap();
    let json = serde_json::to_string(&c).unwrap();
    assert!(!json.contains("PEM") && !json.contains("key_enc"), "{json}");
    assert!(json.contains("\"not_after\""));
}

#[tokio::test]
async fn redirect_and_stream_text_and_access_list_delete() {
    let (s, _d) = fresh().await;
    let mut r = RedirectHost { domains: vec!["old.test".into()], target: "https://new.test".into(), permanent: true, ..Default::default() };
    s.create_redirect(&mut r).await.unwrap();
    assert_eq!(text(&s, "SELECT domains FROM redirect_hosts").await, r#"["old.test"]"#);
    let re = regex::Regex::new(r"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d(\.\d{1,6})?\+00:00$").unwrap();
    assert!(re.is_match(&text(&s, "SELECT updated_at FROM redirect_hosts").await));
    let mut st = Stream { protocol: "tcp".into(), listen_port: 1, forward_host: "h".into(), forward_port: 2, enabled: true, ..Default::default() };
    s.create_stream(&mut st).await.unwrap();
    assert!(re.is_match(&text(&s, "SELECT created_at FROM streams").await));
    assert_eq!(text(&s, "SELECT protocol || listen_port || forward_host || forward_port FROM streams").await, "tcp1h2");

    let mut l = AccessList { name: "t".into(), ..Default::default() };
    s.create_access_list(&mut l).await.unwrap();
    let mut h = host("a.test");
    h.access_list_id = Some(l.id);
    s.create_proxy_host(&mut h).await.unwrap();
    s.delete_access_list(l.id).await.unwrap();
    assert_eq!(s.get_proxy_host(h.id).await.unwrap().unwrap().access_list_id, None);
}
