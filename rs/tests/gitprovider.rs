//! The GitHub and GitLab clients against local servers.

mod common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use common::fake_git::{self, FakeGit, Recorded};
use dockfly::gitprovider::github_app::{self, App, Manifest};
use dockfly::gitprovider::{Error, GITHUB, GITLAB, Options, Provider, State, Status, gitlab_oauth, new_provider};
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaKeyPair, UnparsedPublicKey};
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::pki_types::pem::PemObject;
use serde_json::Value;

const PKCS8: &str = include_str!("fixtures/certs/rsa.key");
const PKCS1: &str = include_str!("fixtures/certs/rsa-pkcs1.key");

fn client(provider: &str, base: &str, token: &str) -> Arc<dyn Provider> {
    new_provider(provider, base, token, Options::default()).unwrap()
}

fn gitlab(g: &FakeGit) -> Arc<dyn Provider> {
    client(GITLAB, &format!("{}/api/v4", g.url()), "tok")
}

fn header<'a>(r: &'a Recorded, name: &str) -> Option<&'a str> {
    r.headers.get(name).map(|v| v.to_str().unwrap())
}

fn json_body(r: &Recorded) -> Value {
    serde_json::from_slice(&r.body).unwrap()
}

/// What `FakeGit` cannot do: a server that answers every request with `answer`.
async fn serve(answer: impl Fn(&Recorded) -> Response<Body> + Clone + Send + Sync + 'static) -> (String, Arc<Mutex<Vec<Recorded>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    let app = Router::new().fallback(move |req: Request<Body>| {
        let (seen, answer) = (seen.clone(), answer.clone());
        async move {
            let (parts, body) = req.into_parts();
            let r = Recorded {
                method: parts.method.to_string(),
                path: parts.uri.to_string(),
                headers: parts.headers,
                body: to_bytes(body, 1 << 20).await.unwrap().to_vec(),
            };
            let resp = answer(&r);
            seen.lock().unwrap().push(r);
            resp
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, log)
}

fn respond(status: u16, location: Option<&str>, body: impl Into<Body>) -> Response<Body> {
    let mut r = Response::builder().status(status);
    if let Some(l) = location {
        r = r.header("location", l);
    }
    r.body(body.into()).unwrap()
}

#[tokio::test]
async fn github_client() {
    let g = fake_git::start().await;
    g.set_tarball(b"TARBALL".to_vec());
    let p = client(GITHUB, g.url(), "tok");
    assert_eq!(p.current_user().await.unwrap(), "oswa");
    let first = &g.requests()[0];
    assert_eq!(header(first, "authorization"), Some("Bearer tok"));
    assert_eq!(header(first, "accept"), Some("application/vnd.github+json"));
    assert_eq!(header(first, "x-github-api-version"), Some("2022-11-28"));
    assert_eq!(header(first, "user-agent"), Some("Dockfly"));

    let repos = p.list_repos("WEB").await.unwrap();
    assert_eq!((repos.len(), repos[0].full_name.as_str(), repos[0].private), (1, "oswa/web", true));
    assert_eq!(repos[0].web_url, "https://github.com/oswa/web");
    assert!(p.list_repos("nothing").await.unwrap().is_empty());
    assert_eq!(p.list_branches("oswa/web").await.unwrap(), ["main"]);
    let c = p.latest_commit("oswa/web", "main").await.unwrap();
    assert_eq!((c.sha.as_str(), c.message.as_str()), ("abc123", "Fix the menu"));
    assert_eq!(&p.tarball("oswa/web", "abc123").await.unwrap().bytes().await.unwrap()[..], b"TARBALL");

    assert_eq!(p.create_webhook("oswa/web", "https://x/hook", "s").await.unwrap(), "42");
    let hook = json_body(g.requests().last().unwrap());
    assert_eq!(hook["config"], serde_json::json!({"url": "https://x/hook", "content_type": "json", "secret": "s", "insecure_ssl": "0"}));
    assert_eq!((hook["events"][0].as_str(), hook["active"].as_bool()), (Some("push"), Some(true)));
    p.delete_webhook("oswa/web", "999").await.unwrap(); // already gone

    let st = Status { state: State::Failure, name: "dockfly/web".into(), description: "é".repeat(200), url: String::new() };
    p.set_status("oswa/web", "abc123", &st).await.unwrap();
    let sent = json_body(g.requests().last().unwrap());
    assert_eq!((sent["state"].as_str(), sent["description"].as_str().unwrap().len()), (Some("failure"), 140));
    assert!(sent.get("target_url").is_none());

    let err = client(GITHUB, g.url(), "invalid").current_user().await.unwrap_err();
    assert_eq!(err.to_string(), "invalid or expired token");
    assert!(new_provider("bitbucket", g.url(), "t", Options::default()).is_err());
}

#[tokio::test]
async fn gitlab_client_keeps_the_encoded_project_id() {
    let g = fake_git::start().await;
    g.set_repo("group/sub/web", &["main"]);
    g.set_tarball(b"TGZ".to_vec());
    let p = gitlab(&g);
    assert_eq!(p.current_user().await.unwrap(), "oswa");
    assert_eq!(header(&g.requests()[0], "private-token"), Some("tok"));
    assert_eq!(header(&g.requests()[0], "authorization"), None);
    let c = p.latest_commit("group/sub/web", "main").await.unwrap();
    assert_eq!((c.sha.as_str(), c.message.as_str()), ("abc123", "First commit"));
    assert_eq!(&p.tarball("group/sub/web", "abc123").await.unwrap().bytes().await.unwrap()[..], b"TGZ");
    assert_eq!(p.list_branches("group/sub/web").await.unwrap(), ["main"]);
    let repos = p.list_repos("my web").await.unwrap();
    assert_eq!((repos[0].full_name.as_str(), repos[0].private), ("group/sub/web", true));
    let paths: Vec<String> = g.requests().into_iter().skip(1).map(|r| r.path).collect();
    assert_eq!(
        paths,
        [
            "/api/v4/projects/group%2Fsub%2Fweb/repository/commits/main",
            "/api/v4/projects/group%2Fsub%2Fweb/repository/archive.tar.gz?sha=abc123",
            "/api/v4/projects/group%2Fsub%2Fweb/repository/branches?per_page=100",
            "/api/v4/projects?membership=true&order_by=last_activity_at&per_page=100&search=my+web&simple=true",
        ]
    );
    assert_eq!(p.create_webhook("group/sub/web", "https://x/hook", "s").await.unwrap(), "42");
    assert_eq!(json_body(g.requests().last().unwrap())["token"], "s");
    p.delete_webhook("group/sub/web", "999").await.unwrap();
    let st = Status { state: State::Pending, name: "n".into(), description: "x".repeat(300), url: "https://panel".into() };
    p.set_status("group/sub/web", "abc123", &st).await.unwrap();
    let sent = json_body(g.requests().last().unwrap());
    assert_eq!((sent["state"].as_str(), sent["description"].as_str().unwrap().len()), (Some("running"), 255));
    assert_eq!(sent["target_url"], "https://panel");
}

#[tokio::test]
async fn lists_up_to_three_full_pages() {
    let page = format!("[{}]", vec![r#"{"full_name":"a/b","default_branch":null}"#; 100].join(","));
    let (url, log) = serve(move |_| respond(200, None, page.clone())).await;
    assert_eq!(client(GITHUB, &url, "tok").list_repos("").await.unwrap().len(), 300);
    assert!(log.lock().unwrap()[2].path.ends_with("&page=3"));
}

/// Verifies the signature with the public key, as GitHub does, and returns the claims.
fn verify_jwt(token: &str) -> Value {
    let key = RsaKeyPair::from_pkcs8(PrivatePkcs8KeyDer::from_pem_slice(PKCS8.as_bytes()).unwrap().secret_pkcs8_der()).unwrap();
    let (input, sig) = token.rsplit_once('.').unwrap();
    let decode = |s: &str| URL_SAFE_NO_PAD.decode(s).unwrap();
    UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, key.public().as_ref()).verify(input.as_bytes(), &decode(sig)).unwrap();
    let (head, claims) = input.split_once('.').unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&decode(head)).unwrap()["alg"], "RS256");
    serde_json::from_slice(&decode(claims)).unwrap()
}

#[test]
fn jwt_verifies() {
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    for pem in [PKCS8, PKCS1] {
        let claims = verify_jwt(&App::new("http://x", 4242, pem.as_bytes()).unwrap().jwt(now).unwrap());
        assert_eq!(claims, serde_json::json!({"iss": "4242", "iat": 1_800_000_000 - 60, "exp": 1_800_000_000 + 540}));
    }
    let err = App::new("http://x", 1, b"garbage").err().unwrap();
    assert_eq!(err.to_string(), "invalid GitHub App private key");
}

#[tokio::test]
async fn manifest_and_app_api() {
    let g = fake_git::start().await;
    g.set_pem(PKCS1);
    let creds = github_app::convert_manifest(g.url(), "CODE1").await.unwrap();
    assert_eq!((creds.id, creds.slug.as_str(), creds.owner.login.as_str()), (77, "dockfly-oswa", "oswa"));
    let sent = &g.requests()[0];
    assert_eq!((sent.path.as_str(), header(sent, "authorization")), ("/app-manifests/CODE1/conversions", None));

    let app = App::new(g.url(), creds.id, creds.pem.as_bytes()).unwrap();
    let inst = app.installation(9).await.unwrap();
    assert_eq!((inst.id, inst.account.as_str(), inst.account_type.as_str()), (9, "my-org", "Organization"));
    let bearer = header(g.requests().last().unwrap(), "authorization").unwrap().to_string();
    assert_eq!(verify_jwt(bearer.strip_prefix("Bearer ").unwrap())["iss"], "77");
    let (token, expires) = app.installation_token(9).await.unwrap();
    assert!(token == "ghs_1" && expires > Utc::now());
    app.update_webhook("https://pub/api/hooks/github-app", "new").await.unwrap();
    let sent = g.requests().pop().unwrap();
    assert_eq!((sent.method.as_str(), json_body(&sent)["url"].as_str()), ("PATCH", Some("https://pub/api/hooks/github-app")));

    // With an installation token, the list is the installation's.
    let p = new_provider(GITHUB, g.url(), &token, Options { installation: true, ..Default::default() }).unwrap();
    assert_eq!(p.list_repos("").await.unwrap()[0].full_name, "oswa/web");
    let sent = g.requests().pop().unwrap();
    assert_eq!((sent.path.as_str(), header(&sent, "authorization")), ("/installation/repositories?per_page=100&page=1", Some("Bearer ghs_1")));

    g.delete_installation(9);
    assert!(app.installation(9).await.unwrap_err().is_not_found());
    g.fail_conversion();
    assert!(github_app::convert_manifest(g.url(), "CODE1").await.err().unwrap().is_not_found());
}

#[test]
fn manifest() {
    let m = serde_json::to_value(Manifest::new("Dockfly", "http://localhost:81", "")).unwrap();
    assert!(m.get("hook_attributes").is_none(), "with no public URL, the app must not declare a webhook");
    assert_eq!(m["redirect_url"], "http://localhost:81/api/git/github/manifest");
    assert_eq!(m["setup_url"], "http://localhost:81/api/git/github/setup");
    assert_eq!(m["default_permissions"], serde_json::json!({"contents": "read", "metadata": "read", "statuses": "write"}));
    assert!(m["public"].as_bool().unwrap() && m["setup_on_update"].as_bool().unwrap());
    let m = Manifest::new("Dockfly", "http://x", "https://pub/api/hooks/github-app");
    assert!(m.hook_attributes.unwrap().active);

    assert_eq!(
        github_app::manifest_form_url("https://github.com", "my org", "s t"),
        "https://github.com/organizations/my%20org/settings/apps/new?state=s+t"
    );
    assert_eq!(github_app::manifest_form_url("https://github.com", "", "s"), "https://github.com/settings/apps/new?state=s");
    assert_eq!(github_app::install_url("https://github.com", "a", ""), "https://github.com/apps/a/installations/new");
    assert_eq!(github_app::install_url("https://github.com", "a", "s"), "https://github.com/apps/a/installations/new?state=s");
    let (web, api) = github_app::github_web_urls("https://ghe.mycompany.com/").unwrap();
    assert_eq!((web.as_str(), api.as_str()), ("https://ghe.mycompany.com", "https://ghe.mycompany.com/api/v3"));
    assert_eq!(github_app::github_web_urls("x").unwrap_err().to_string(), "invalid GitHub Enterprise URL: \"x\"");
}

#[tokio::test]
async fn gitlab_oauth_flow() {
    let g = fake_git::start().await;
    let back = "http://localhost:81/api/git/gitlab/callback";
    assert_eq!(
        gitlab_oauth::authorize_url("https://gl", "cid", back, "st"),
        "https://gl/oauth/authorize?client_id=cid&redirect_uri=http%3A%2F%2Flocalhost%3A81%2Fapi%2Fgit%2Fgitlab%2Fcallback&response_type=code&scope=api&state=st"
    );
    let form = |r: &Recorded| url::form_urlencoded::parse(&r.body).into_owned().collect::<std::collections::BTreeMap<_, _>>();

    let tok = gitlab_oauth::exchange_code(g.url(), "cid", "sec", "code1", back).await.unwrap();
    assert_eq!((tok.access_token.as_str(), tok.refresh_token.as_str()), ("at-authorization_code", "rt-1"));
    let left = tok.expires_at.unwrap() - Utc::now();
    assert!(left.num_minutes() > 60 && left.num_minutes() <= 120);
    let sent = form(&g.requests()[0]);
    assert_eq!((sent["code"].as_str(), sent["redirect_uri"].as_str()), ("code1", back));

    // The OAuth token goes as Bearer, not as PRIVATE-TOKEN.
    let api = gitlab_oauth::gitlab_api_url(g.url());
    let p = new_provider(GITLAB, &api, &tok.access_token, Options { oauth: true, ..Default::default() }).unwrap();
    assert_eq!(p.current_user().await.unwrap(), "oswa");
    let sent = g.requests().pop().unwrap();
    assert_eq!((header(&sent, "authorization"), header(&sent, "private-token")), (Some("Bearer at-authorization_code"), None));

    gitlab_oauth::refresh(g.url(), "cid", "sec", "rt-1", "http://x").await.unwrap();
    let sent = form(g.requests().last().unwrap());
    assert_eq!(
        (sent["grant_type"].as_str(), sent["refresh_token"].as_str(), sent["redirect_uri"].as_str()),
        ("refresh_token", "rt-1", "http://x")
    );
    let err = gitlab_oauth::exchange_code(g.url(), "cid", "wrong", "code2", "r").await.err().unwrap();
    assert_eq!(err.to_string(), "GitLab rejected the authorization: Client authentication failed");
    let err = gitlab_oauth::refresh(g.url(), "cid", "sec", "stale", "r").await.err().unwrap();
    assert_eq!(err.to_string(), "GitLab rejected the authorization: invalid_grant");
    let echo = |r: &Recorded| {
        let sent = String::from_utf8(r.body.clone()).unwrap();
        respond(400, None, serde_json::json!({"error": "invalid_grant", "error_description": sent}).to_string())
    };
    let (echo, _) = serve(echo).await;
    let used_code = gitlab_oauth::exchange_code(&echo, "cid", "s3cr3t", "c0d3", "r").await.err().unwrap().to_string();
    assert!(used_code.contains("client_secret=***&code=***&"), "{used_code}");
    let refreshed = gitlab_oauth::refresh(&echo, "cid", "s3cr3t", "rt-0ld", "r").await.err().unwrap().to_string();
    assert!(refreshed.contains("client_secret=***&") && refreshed.ends_with("refresh_token=***"), "{refreshed}");
    let (html, _) = serve(|_| respond(502, None, "<html>")).await;
    let err = gitlab_oauth::refresh(&html, "cid", "sec", "rt", "r").await.err().unwrap();
    assert_eq!(err.to_string(), "invalid response from GitLab (502)");

    assert_eq!(gitlab_oauth::gitlab_web_url("https://gitlab.mycompany.com/api/v4/").unwrap(), "https://gitlab.mycompany.com");
    assert_eq!(gitlab_oauth::gitlab_web_url("").unwrap(), "https://gitlab.com");
    assert_eq!(gitlab_oauth::gitlab_web_url("ftp://x").unwrap_err().to_string(), "invalid GitLab URL: \"ftp://x\"");
}

#[tokio::test]
async fn refuses_link_local_everywhere() {
    let g = fake_git::start().await;
    let p = client(GITHUB, g.url(), "tok");
    for (host, shown) in [
        ("169.254.169.254", "169.254.169.254"),
        ("[fe80::1]", "fe80::1"),
        ("0.0.0.0", "0.0.0.0"),
        ("[::]", "::"),
        ("[::ffff:169.254.169.254]", "169.254.169.254"),
    ] {
        let want = format!("destination not allowed (metadata/link-local): {shown}");
        let base = format!("http://{host}");
        assert_eq!(client(GITHUB, &base, "tok").current_user().await.unwrap_err().to_string(), want);
        assert_eq!(client(GITLAB, &base, "tok").tarball("a/b", "c").await.unwrap_err().to_string(), want);
        assert_eq!(github_app::convert_manifest(&base, "c").await.err().unwrap().to_string(), want);
        assert_eq!(gitlab_oauth::refresh(&base, "i", "s", "r", "u").await.err().unwrap().to_string(), want);

        g.redirect_tarball(Some(&format!("{base}/latest/meta-data")));
        assert_eq!(p.tarball("oswa/web", "abc123").await.unwrap_err().to_string(), want);
    }
    // Loopback stays allowed, also through the resolver.
    g.redirect_tarball(Some(&g.blob_url().replace("127.0.0.1", "localhost")));
    p.tarball("oswa/web", "abc123").await.unwrap();
}

#[tokio::test]
async fn hostile_repo_names_cannot_change_the_endpoint() {
    let g = fake_git::start().await;
    let (hub, lab) = (client(GITHUB, g.url(), "tok"), gitlab(&g));
    let refused = |r: Result<(), Error>| matches!(r, Err(Error::Other(m)) if m.starts_with("invalid name"));

    for repo in ["../../user", "a/..", "./b", ".."] {
        assert!(refused(hub.list_branches(repo).await.map(drop)), "{repo}");
        assert!(refused(hub.tarball(repo, "x").await.map(drop)), "{repo}");
        assert!(refused(hub.create_webhook(repo, "u", "s").await.map(drop)), "{repo}");
        assert!(refused(hub.delete_webhook(repo, "1").await), "{repo}");
    }
    for name in [".", ".."] {
        assert!(refused(hub.latest_commit("a/b", name).await.map(drop)));
        assert!(refused(hub.delete_webhook("a/b", name).await));
        assert!(refused(lab.latest_commit("a/b", name).await.map(drop)));
        assert!(refused(lab.list_branches(name).await.map(drop)));
    }
    assert!(g.requests().is_empty(), "nothing is sent for a refused name");

    for (repo, hub_path, lab_path) in [
        ("a/b?x=1", "/repos/a/b%3Fx=1/", "/api/v4/projects/a%2Fb%3Fx=1/"),
        ("a/b#c", "/repos/a/b%23c/", "/api/v4/projects/a%2Fb%23c/"),
        ("a/%2e%2e", "/repos/a/%252e%252e/", "/api/v4/projects/a%2F%252e%252e/"),
        ("a/b/../c", "/repos/a/b%2F..%2Fc/", "/api/v4/projects/a%2Fb%2F..%2Fc/"),
        ("a/b\\..\\\t\n", "/repos/a/b%5C..%5C%09%0A/", "/api/v4/projects/a%2Fb%5C..%5C%09%0A/"),
    ] {
        for (p, prefix) in [(&hub, hub_path), (&lab, lab_path)] {
            let _ = p.list_branches(repo).await;
            let _ = p.latest_commit(repo, "../../x").await;
            let _ = p.tarball(repo, "../../x?a#b").await;
            let _ = p.delete_webhook(repo, "../1").await;
            let seen = g.requests();
            for r in &seen[seen.len() - 4..] {
                assert!(r.path.starts_with(prefix), "{repo}: {}", r.path);
            }
            assert!(seen[seen.len() - 3].path.ends_with("commits/..%2F..%2Fx"), "{}", seen[seen.len() - 3].path);
            assert!(seen[seen.len() - 1].path.ends_with("hooks/..%2F1"));
        }
    }
    let _ = lab.list_branches("../../user").await;
    assert_eq!(g.requests().last().unwrap().path, "/api/v4/projects/..%2F..%2Fuser/repository/branches?per_page=100");
}

#[test]
fn no_git_process() {
    fn check(dir: &std::path::Path) {
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                check(&path);
            } else if path.extension().is_some_and(|x| x == "rs") {
                assert!(!std::fs::read_to_string(&path).unwrap().contains("Command::new(\"git\")"), "{}", path.display());
            }
        }
    }
    check(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
}

#[tokio::test]
async fn redirects_drop_credentials() {
    let (g, other) = (fake_git::start().await, fake_git::start().await);
    for (p, name, value) in [(client(GITHUB, g.url(), "tok"), "authorization", "Bearer tok"), (gitlab(&g), "private-token", "tok")] {
        // Another port of the same host is another server.
        g.redirect_tarball(Some(&other.blob_url()));
        p.tarball("oswa/web", "abc123").await.unwrap();
        let seen = other.requests().pop().unwrap();
        assert_eq!((seen.path.as_str(), header(&seen, "authorization"), header(&seen, "private-token")), ("/blob/archive.tar.gz", None, None));

        for same in [g.blob_url(), "/blob/archive.tar.gz".into()] {
            g.redirect_tarball(Some(&same));
            p.tarball("oswa/web", "abc123").await.unwrap();
            let seen = g.requests().pop().unwrap();
            assert_eq!((seen.path.as_str(), header(&seen, name)), ("/blob/archive.tar.gz", Some(value)));
        }
    }
}

#[tokio::test]
async fn secrets_in_a_body_stop_at_the_origin() {
    let other = fake_git::start().await;
    let to = format!("{}/oauth/token", other.url());
    let (url, _) = serve(move |_| respond(307, Some(&to), "")).await;
    let err = gitlab_oauth::refresh(&url, "cid", "sec", "rt", "r").await.err().unwrap();
    assert!(err.to_string().contains("another address"), "{err}");
    assert!(client(GITHUB, &url, "tok").create_webhook("a/b", "https://x", "s").await.is_err());
    assert!(other.requests().is_empty());
}

#[tokio::test]
async fn redirect_loops_end() {
    let (url, log) = serve(|_| respond(302, Some("/again"), "")).await;
    let err = client(GITHUB, &url, "tok").current_user().await.unwrap_err();
    assert_eq!(err.to_string(), "stopped after 10 redirects");
    assert_eq!(log.lock().unwrap().len(), 10);
}

#[tokio::test]
async fn answers_are_bounded() {
    let huge = |status| move |_: &Recorded| respond(status, None, format!(r#"{{"message":"m","login":"{}"}}"#, "x".repeat(11 << 20)));
    let (ok, _) = serve(huge(200)).await;
    assert_eq!(client(GITHUB, &ok, "tok").current_user().await.unwrap_err().to_string(), "invalid JSON");
    let (bad, _) = serve(huge(500)).await;
    assert_eq!(client(GITHUB, &bad, "tok").current_user().await.unwrap_err().to_string(), "error 500: ");
}

#[tokio::test]
async fn errors_never_contain_the_token() {
    const TOKEN: &str = "ghp_s3cr3tt0k3n";
    let echo = |status| move |r: &Recorded| {
        let sent = r.headers.get("authorization").or(r.headers.get("private-token")).unwrap().to_str().unwrap();
        respond(status, None, serde_json::json!({"message": format!("you sent {sent}")}).to_string())
    };
    let mut bases = vec!["http://127.0.0.1:1".to_string()]; // refuses the connection
    for status in [401, 403, 404, 500] {
        bases.push(serve(echo(status)).await.0);
    }
    for base in &bases {
        for provider in [GITHUB, GITLAB] {
            let p = client(provider, base, TOKEN);
            for err in [p.current_user().await.unwrap_err(), p.tarball("a/b", "c").await.unwrap_err()] {
                assert!(!format!("{err} {err:?}").contains(TOKEN), "{base}: {err:?}");
            }
        }
    }
    let err = client(GITHUB, &bases[0], TOKEN).current_user().await.unwrap_err().to_string();
    assert!(err.contains("Connection refused"), "{err}");
    let err = client(GITHUB, &bases[0], "bad\ntoken").current_user().await.unwrap_err().to_string();
    assert_eq!(err, "net/http: invalid header field value for \"authorization\"");
}
