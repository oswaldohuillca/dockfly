//! Sites and previews served for real: through the proxy's ports, the static server and the binary.

mod common;

use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use dockfly::api::AppState;
use dockfly::api::proxy_hosts::{OWNER_PROXY_HOST, OWNER_REDIRECT, OWNER_SITE, check_domains};
use dockfly::config::Config;
use dockfly::store::{
    AccessList, Deployment, DnsProvider, LOCATION_ACCESS_LIST, LOCATION_ACCESS_PUBLIC, ProxyHost, ProxyLocation, RedirectHost, SETTING_PREVIEW_DOMAIN, Site,
};
use reqwest::header::{HOST, LOCATION};
use reqwest::{Method, Response};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SITES_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/go-v0.9.0-sites");
const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;

fn client() -> reqwest::Client {
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().build().unwrap()
}

/// GET `path` of `host` on a local port, as the user `ana` if `auth`.
async fn visit(port: u16, host: &str, path: &str, auth: bool) -> Response {
    let mut r = client().get(format!("http://127.0.0.1:{port}{path}")).header(HOST, host);
    if auth {
        r = r.basic_auth("ana", Some("secret1"));
    }
    r.send().await.unwrap()
}

async fn page(port: u16, host: &str, path: &str) -> (u16, String) {
    let r = visit(port, host, path, false).await;
    (r.status().as_u16(), r.text().await.unwrap())
}

async fn send(app: &common::TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    let r = app.client.request(m, format!("{}{path}", app.base)).json(&body).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn started(proxy: bool) -> common::TestApp {
    let app = common::start_configured(|c| c.proxy = proxy).await;
    let r = app.client.post(format!("{}/api/setup", app.base)).header("content-type", "application/json").body(ADMIN);
    assert_eq!(r.send().await.unwrap().status(), 201);
    app
}

fn site(name: &str) -> Site {
    Site { name: name.into(), domains: vec![format!("{name}.test")], ..Default::default() }
}

/// Writes a deployment whose index.html is `text`, without activating it.
async fn deploy(st: &AppState, site: i64, preview: &str, text: &str) -> i64 {
    let mut d = Deployment { site_id: site, preview: preview.into(), ..Default::default() };
    st.store.create_deployment(&mut d).await.unwrap();
    let mut staging = st.pages.new_staging(site).unwrap();
    staging.add("index.html", &mut text.as_bytes()).unwrap();
    staging.finish().unwrap();
    st.pages.commit(staging, site, d.id).unwrap();
    d.id
}

#[tokio::test]
async fn upgrade_serves_go_sites() {
    let app = common::start_from_dir(Path::new(SITES_FIXTURE), |c| c.proxy = true).await;
    let port = app.http_port;

    // Rolled back to version 1: about.html only exists in version 2.
    let (code, body) = page(port, "docs.example.com", "/").await;
    assert_eq!(code, 200);
    assert!(body.contains("docs v1"), "{body}");
    assert_eq!(page(port, "docs.example.com", "/css/site.css").await.0, 200);
    assert_eq!(page(port, "docs.example.com", "/about.html").await.0, 404);

    let (code, body) = page(port, "empty.example.com", "/").await;
    assert_eq!(code, 404);
    assert!(body.contains("This site has no deployments yet"), "{body}");

    let (code, body) = page(port, "blog.example.com", "/").await;
    assert_eq!((code, body.contains("fixture main")), (200, true), "{body}");
    let (code, body) = page(port, "feature-login--blog.previews.example.com", "/").await;
    assert_eq!((code, body.contains("fixture feature/login")), (200, true), "{body}");
    assert_eq!(page(port, "other--blog.previews.example.com", "/").await.0, 404);

    // The list only lets 10.0.0.0/8 in; from a permitted address it still asks for the password.
    assert_eq!(visit(port, "app2.example.com", "/", true).await.status(), 403);
    let mut list = app.state.store.get_access_list(1).await.unwrap().unwrap();
    list.allow_ips.push("127.0.0.1".into());
    app.state.store.update_access_list(&list).await.unwrap();
    app.state.apply().await.unwrap();
    assert_eq!(visit(port, "app2.example.com", "/", false).await.status(), 401);
    let r = visit(port, "app2.example.com", "/", true).await;
    assert_eq!((r.status().as_u16(), &r.headers()["x-fixture"]), (200, &"app".parse().unwrap()));
    assert!(r.text().await.unwrap().contains("id=app"));
    let r = visit(port, "app2.example.com", "/old", true).await;
    assert_eq!((r.status().as_u16(), r.headers()[LOCATION].to_str().unwrap()), (301, "/new"));

    let docs = app.dir.path().join("sites/1");
    assert!(!docs.join(".staging-leftover").exists());
    assert!(docs.join("1/index.html").exists() && docs.join("2/index.html").exists());
}

#[tokio::test]
async fn only_the_active_deployment_and_the_newest_preview_are_served() {
    let app = common::start_configured(|c| c.proxy = true).await;
    let (st, port) = (&app.state, app.http_port);
    st.store.set_setting(SETTING_PREVIEW_DOMAIN, "pv.test").await.unwrap();
    let (mut a, mut b) = (Site { previews: true, ..site("a") }, site("b"));
    st.store.create_site(&mut a).await.unwrap();
    st.store.create_site(&mut b).await.unwrap();
    let v1 = deploy(st, a.id, "", "a v1").await;
    let v2 = deploy(st, a.id, "", "a v2").await;
    let other = deploy(st, b.id, "", "b v1").await;
    deploy(st, a.id, "x", "a preview old").await;
    deploy(st, a.id, "x", "a preview new").await;
    // Site b has previews off: its preview exists on disk but is not published.
    deploy(st, b.id, "x", "b preview").await;
    // An upload in progress.
    let mut staging = st.pages.new_staging(a.id).unwrap();
    staging.add("index.html", &mut "unfinished".as_bytes()).unwrap();

    st.store.set_active_deployment(a.id, Some(v1)).await.unwrap();
    st.store.set_active_deployment(b.id, Some(other)).await.unwrap();
    st.apply().await.unwrap();
    assert_eq!(page(port, "a.test", "/").await, (200, "a v1".into()));
    assert_eq!(page(port, "b.test", "/").await, (200, "b v1".into()));
    assert_eq!(page(port, "x--a.pv.test", "/").await, (200, "a preview new".into()));
    assert_eq!(page(port, "x--b.pv.test", "/").await.0, 404);

    // Publishing is live, and the deployment folders are not reachable from the site.
    st.store.set_active_deployment(a.id, Some(v2)).await.unwrap();
    st.apply().await.unwrap();
    assert_eq!(page(port, "a.test", "/").await, (200, "a v2".into()));
    for path in [format!("/{v1}/index.html"), format!("/%2e%2e/{v1}/index.html"), format!("/..%2f..%2f{}/{other}/index.html", b.id)] {
        assert_eq!(page(port, "a.test", &path).await.0, 404, "{path}");
    }

    // Turning previews off stops serving them.
    st.store.update_site(&mut Site { previews: false, ..a.clone() }).await.unwrap();
    st.apply().await.unwrap();
    assert_eq!(page(port, "x--a.pv.test", "/").await.0, 404);
    st.store.delete_site(a.id).await.unwrap();
    st.apply().await.unwrap();
    assert_eq!(page(port, "a.test", "/").await.0, 404);
}

/// An upstream that answers with the request's head.
async fn echo() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {n}\r\nConnection: close\r\n\r\n");
                let _ = s.write_all(&[head.as_bytes(), &buf[..n]].concat()).await;
            });
        }
    });
    port
}

#[tokio::test]
async fn site_locations_reach_their_backend() {
    let app = common::start_configured(|c| c.proxy = true).await;
    let mut s = Site {
        locations: vec![ProxyLocation {
            path: "/api".into(),
            forward_scheme: "http".into(),
            forward_host: "127.0.0.1".into(),
            forward_port: echo().await.into(),
            strip_prefix: true,
            access: LOCATION_ACCESS_PUBLIC.into(),
            ..Default::default()
        }],
        ..site("web")
    };
    app.state.store.create_site(&mut s).await.unwrap();
    let id = deploy(&app.state, s.id, "", "front").await;
    app.state.store.set_active_deployment(s.id, Some(id)).await.unwrap();
    app.state.apply().await.unwrap();
    assert_eq!(page(app.http_port, "web.test", "/").await, (200, "front".into()));
    let (code, head) = page(app.http_port, "web.test", "/api/users").await;
    let head = head.to_lowercase();
    assert_eq!(code, 200);
    assert!(head.starts_with("get /users ") && head.contains("host: web.test"), "{head}");
}

#[tokio::test]
async fn site_domains_conflict_both_ways() {
    let app = started(false).await;
    let st = &app.state;
    let mut s = site("web");
    st.store.create_site(&mut s).await.unwrap();

    // A site's domain can't become a proxy host's or a redirect's.
    let host = json!({"domains": ["web.test"], "target_type": "external", "forward_host": "10.0.0.1", "forward_port": 80});
    let redirect = json!({"domains": ["web.test"], "target": "https://new.test"});
    for (path, body) in [("/api/proxy-hosts", host), ("/api/redirects", redirect)] {
        let (code, res) = send(&app, Method::POST, path, body).await;
        assert_eq!((code, &res["code"]), (409, &json!("domain_in_use")), "{path}: {res}");
        assert_eq!(res["params"], json!({"domain": "web.test", "kind": "site"}), "{path}");
    }

    // ...nor theirs a site's (the sites API makes this same check).
    st.store.create_proxy_host(&mut ProxyHost { domains: vec!["h.test".into()], ..Default::default() }).await.unwrap();
    st.store.create_redirect(&mut RedirectHost { domains: vec!["r.test".into(), "web.test".into()], ..Default::default() }).await.unwrap();
    let check = async |domain: &str, id: i64| check_domains(st, &[domain.to_string()], OWNER_SITE, id).await.map_err(|e| e.params["kind"].clone());
    assert_eq!(check("h.test", 0).await, Err(json!(OWNER_PROXY_HOST)));
    assert_eq!(check("r.test", 0).await, Err(json!(OWNER_REDIRECT)));
    // Go's order: sites are looked at before redirects.
    assert_eq!(check("web.test", 0).await, Err(json!(OWNER_SITE)));
    assert_eq!(check("free.test", 0).await, Ok(()));
    // Editing a site with its own domain isn't a conflict.
    let mut own = site("own");
    st.store.create_site(&mut own).await.unwrap();
    assert_eq!(check("own.test", own.id).await, Ok(()));
}

#[tokio::test]
async fn certificates_list_sites() {
    let app = started(false).await;
    app.state.store.create_site(&mut Site { ssl: true, ..site("secure") }).await.unwrap();
    app.state.store.create_site(&mut site("plain")).await.unwrap();
    app.state.apply().await.unwrap();
    let (code, certs) = send(&app, Method::GET, "/api/certificates", Value::Null).await;
    assert_eq!(code, 200);
    let domains: Vec<_> = certs.as_array().unwrap().iter().map(|c| &c["domain"]).collect();
    assert_eq!(domains, ["secure.test"], "{certs}");
    // The ACME manager is asked for it too.
    let wanted = app.state.acme_wanted.borrow().0.clone();
    assert_eq!(wanted.iter().map(|c| c.domains.clone()).collect::<Vec<_>>(), [["secure.test"]]);
}

#[tokio::test]
async fn access_list_used_by_a_site_cannot_be_deleted() {
    let app = started(false).await;
    for name in ["site", "location"] {
        let (code, res) = send(&app, Method::POST, "/api/access-lists", json!({"name": name, "allow_ips": ["10.0.0.0/8"]})).await;
        assert_eq!(code, 201, "{res}");
    }
    let location = ProxyLocation { path: "/api".into(), access: LOCATION_ACCESS_LIST.into(), access_list_id: Some(2), ..Default::default() };
    let mut s = Site { access_list_id: Some(1), locations: vec![location], ..site("web") };
    app.state.store.create_site(&mut s).await.unwrap();
    for id in [1, 2] {
        let (code, res) = send(&app, Method::DELETE, &format!("/api/access-lists/{id}"), Value::Null).await;
        assert_eq!((code, &res["code"]), (409, &json!("access_list_in_use")), "list {id}: {res}");
    }
    app.state.store.delete_site(s.id).await.unwrap();
    assert_eq!(send(&app, Method::DELETE, "/api/access-lists/1", Value::Null).await.0, 204);
}

/// The real binary, killed on drop.
struct Binary(Child);

impl Binary {
    fn start(data: &Path, env: &[(&str, &str)]) -> Binary {
        let child = Command::new(env!("CARGO_BIN_EXE_dockfly"))
            .env_clear()
            .env("DOCKFLY_DATA_DIR", data)
            .env("DOCKFLY_LISTEN", "127.0.0.1:0")
            .env("DOCKFLY_DOCKER_SOCKET", common::docker_socket(data))
            .envs(env.iter().copied())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Binary(child)
    }

    fn terminate(&self) {
        // SAFETY: a plain signal to a child that has not been waited for.
        assert_eq!(unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) }, 0);
    }

    /// The exit code and the log, waiting up to 15 seconds.
    async fn finish(mut self) -> (Option<i32>, String) {
        for _ in 0..300 {
            if let Some(status) = self.0.try_wait().unwrap() {
                let log = std::io::read_to_string(self.0.stdout.take().unwrap()).unwrap();
                return (status.code(), log);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("dockfly is still running");
    }
}

impl Drop for Binary {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Waits until a local port accepts connections (or stops accepting them).
async fn wait_listening(port: u16, listening: bool) {
    for _ in 0..600 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() == listening {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("port {port}: listening is not {listening}");
}

#[tokio::test]
async fn static_server_runs_without_the_proxy() {
    let dir = tempfile::tempdir().unwrap();
    common::copy_dir(Path::new(SITES_FIXTURE), dir.path());
    let port = common::free_port();
    let dockfly = Binary::start(dir.path(), &[("DOCKFLY_PROXY", "off"), ("DOCKFLY_STATIC_ADDR", &format!("127.0.0.1:{port}"))]);
    wait_listening(port, true).await;
    let (code, body) = page(port, "docs.example.com", "/").await;
    assert_eq!((code, body.contains("docs v1")), (200, true), "{body}");
    assert!(!dir.path().join("sites/1/.staging-leftover").exists());

    // SIGTERM stops it like the panel, closing the database.
    dockfly.terminate();
    let (code, log) = dockfly.finish().await;
    assert_eq!(code, Some(0), "{log}");
    assert!(log.contains("dockfly stopped"), "{log}");
}

#[tokio::test]
async fn static_bind_failure_stops_startup() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap().to_string();
    let dir = tempfile::tempdir().unwrap();
    let (code, log) = Binary::start(dir.path(), &[("DOCKFLY_PROXY", "off"), ("DOCKFLY_STATIC_ADDR", &addr)]).finish().await;
    assert_eq!(code, Some(1), "{log}");
    assert!(log.contains("exited with an error") && log.contains(&addr), "{log}");
}

#[tokio::test]
async fn sites_answer_while_the_proxy_drains() {
    dockfly::install_crypto_provider();
    // An upstream that takes the request and never answers.
    let slow = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: dir.path().into(),
        database_path: dir.path().join("dockfly.db"),
        docker_socket: common::docker_socket(dir.path()),
        ..Default::default()
    };
    let st = AppState::open(config).await.unwrap();
    let mut web = site("web");
    st.store.create_site(&mut web).await.unwrap();
    let id = deploy(&st, web.id, "", "front").await;
    st.store.set_active_deployment(web.id, Some(id)).await.unwrap();
    let mut host = ProxyHost {
        domains: vec!["slow.test".into()],
        forward_scheme: "http".into(),
        forward_host: "127.0.0.1".into(),
        forward_port: slow.local_addr().unwrap().port().into(),
        enabled: true,
        ..Default::default()
    };
    st.store.create_proxy_host(&mut host).await.unwrap();
    st.store.db().clone().close().await.unwrap();

    let [panel, http, https, sites] = std::array::from_fn(|_| common::free_port());
    let addr = |port: u16| format!("127.0.0.1:{port}");
    let dockfly = Binary::start(
        dir.path(),
        &[
            ("DOCKFLY_LISTEN", &addr(panel)),
            ("DOCKFLY_HTTP_ADDR", &addr(http)),
            ("DOCKFLY_HTTPS_ADDR", &addr(https)),
            ("DOCKFLY_STATIC_ADDR", &addr(sites)),
        ],
    );
    wait_listening(http, true).await;
    assert_eq!(page(http, "web.test", "/").await, (200, "front".into()));
    let pending = tokio::spawn(async move { client().get(format!("http://127.0.0.1:{http}/")).header(HOST, "slow.test").send().await });
    let _in_flight = slow.accept().await.unwrap();

    let stopped = Instant::now();
    dockfly.terminate();
    // The panel closing its port shows that the signal was handled.
    wait_listening(panel, false).await;
    for _ in 0..3 {
        assert_eq!(page(http, "web.test", "/").await, (200, "front".into()));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (code, log) = dockfly.finish().await;
    assert_eq!(code, Some(0), "{log}");
    assert!(stopped.elapsed() < Duration::from_secs(10), "{:?}", stopped.elapsed());
    pending.abort();
}

#[tokio::test]
async fn preview_of_a_protected_site_needs_its_list() {
    let app = common::start_from_dir(Path::new(SITES_FIXTURE), |c| c.proxy = true).await;
    let (st, host) = (&app.state, "feature-login--blog.previews.example.com");
    // The fixture's password, without its address restriction.
    let users = st.store.get_access_list(1).await.unwrap().unwrap().users;
    let mut list = AccessList { name: "blog".into(), users, ..Default::default() };
    st.store.create_access_list(&mut list).await.unwrap();
    let blog = st.store.get_site(4).await.unwrap().unwrap();
    st.store.update_site(&mut Site { access_list_id: Some(list.id), ..blog }).await.unwrap();
    st.apply().await.unwrap();
    assert_eq!(visit(app.http_port, host, "/", false).await.status(), 401);
    let r = visit(app.http_port, host, "/", true).await;
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains("fixture feature/login"));

    // With a certificate for the preview wildcard, plain HTTP only redirects.
    let mut dns = DnsProvider { provider: "duckdns".into(), zones: vec!["previews.example.com".into()], ..Default::default() };
    st.store.create_dns_provider(&mut dns).await.unwrap();
    st.apply().await.unwrap();
    let r = visit(app.http_port, host, "/", false).await;
    assert_eq!(r.status(), 301);
    assert!(r.headers()[LOCATION].to_str().unwrap().starts_with(&format!("https://{host}")), "{r:?}");
}
