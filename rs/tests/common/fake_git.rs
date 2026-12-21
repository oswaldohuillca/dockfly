//! A local server that plays GitHub (at `/`), GitHub Enterprise (at `/api/v3`) and GitLab
//! (at `/api/v4` and `/oauth/token`), so tests never contact the real ones.
//! Any token is accepted except `invalid`, which gets a 401.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::watch;

/// One request the server saw. `path` is the raw (still escaped) path plus the query.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

struct Inner {
    requests: Mutex<Vec<Recorded>>,
    tarball: Mutex<Vec<u8>>,
    repos: Mutex<BTreeMap<String, Vec<String>>>,
    sha: Mutex<String>,
    pem: Mutex<String>,
    hold_tarball: watch::Sender<bool>,
    hold_refresh: watch::Sender<bool>,
    installation_tokens: AtomicUsize,
    refreshes: AtomicUsize,
    conversions: AtomicUsize,
}

pub struct FakeGit {
    url: String,
    inner: Arc<Inner>,
}

/// Starts the server on 127.0.0.1 with one repository, `oswa/web`, on branch `main`.
pub async fn start() -> FakeGit {
    let inner = Arc::new(Inner {
        requests: Mutex::default(),
        tarball: Mutex::new(b"TARBALL".to_vec()),
        repos: Mutex::new(BTreeMap::from([("oswa/web".to_string(), vec!["main".to_string()])])),
        sha: Mutex::new("abc123".into()),
        pem: Mutex::default(),
        hold_tarball: watch::Sender::new(false),
        hold_refresh: watch::Sender::new(false),
        installation_tokens: AtomicUsize::new(0),
        refreshes: AtomicUsize::new(0),
        conversions: AtomicUsize::new(0),
    });
    let state = inner.clone();
    let app = Router::new().fallback(move |req: Request<Body>| handle(state.clone(), req));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    FakeGit { url, inner }
}

impl FakeGit {
    /// The server's root, e.g. `http://127.0.0.1:41234`.
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.inner.requests.lock().unwrap().clone()
    }

    pub fn set_tarball(&self, bytes: Vec<u8>) {
        *self.inner.tarball.lock().unwrap() = bytes;
    }

    /// Replaces the repositories: `name` (`user/repo`) with its branches.
    pub fn set_repo(&self, name: &str, branches: &[&str]) {
        let mut repos = self.inner.repos.lock().unwrap();
        repos.clear();
        repos.insert(name.to_string(), branches.iter().map(|b| b.to_string()).collect());
    }

    /// The SHA that every branch's latest commit has.
    pub fn set_sha(&self, sha: &str) {
        *self.inner.sha.lock().unwrap() = sha.to_string();
    }

    /// The private key (PEM) that a manifest conversion returns.
    pub fn set_pem(&self, pem: &str) {
        *self.inner.pem.lock().unwrap() = pem.to_string();
    }

    /// Tarball downloads wait until `release`.
    pub fn stall_tarball(&self) {
        self.inner.hold_tarball.send_replace(true);
    }

    /// GitLab token refreshes wait until `release`.
    pub fn stall_refresh(&self) {
        self.inner.hold_refresh.send_replace(true);
    }

    /// Lets every stalled answer go.
    pub fn release(&self) {
        self.inner.hold_tarball.send_replace(false);
        self.inner.hold_refresh.send_replace(false);
    }

    /// GitHub App installation tokens issued.
    pub fn installation_tokens(&self) -> usize {
        self.inner.installation_tokens.load(Ordering::SeqCst)
    }

    /// GitLab `/oauth/token` calls that were not an authorization code exchange.
    pub fn refreshes(&self) -> usize {
        self.inner.refreshes.load(Ordering::SeqCst)
    }

    /// GitHub App manifest conversions.
    pub fn conversions(&self) -> usize {
        self.inner.conversions.load(Ordering::SeqCst)
    }
}

fn json_response(status: StatusCode, v: Value) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
}

fn not_found() -> Response {
    json_response(StatusCode::NOT_FOUND, json!({"message": "Not Found"}))
}

async fn handle(st: Arc<Inner>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let body: Bytes = to_bytes(body, 1 << 20).await.unwrap_or_default();
    let target = parts.uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
    st.requests.lock().unwrap().push(Recorded {
        method: parts.method.to_string(),
        path: target,
        headers: parts.headers.clone(),
        body: body.to_vec(),
    });

    let token = parts
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim_start_matches("Bearer ").trim_start_matches("token ").to_string())
        .or_else(|| parts.headers.get("private-token").and_then(|v| v.to_str().ok()).map(String::from));
    let path = parts.uri.path();
    // Manifest conversions and the OAuth token endpoint carry no token of their own.
    let open = path.starts_with("/app-manifests/") || path == "/oauth/token";
    if !open && token.as_deref() == Some("invalid") {
        return json_response(StatusCode::UNAUTHORIZED, json!({"message": "Bad credentials"}));
    }

    let path = path.strip_prefix("/api/v3").unwrap_or(path);
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let m = &parts.method;
    let sha = st.sha.lock().unwrap().clone();
    let repos = st.repos.lock().unwrap().clone();
    let page1 = !parts.uri.query().unwrap_or("").split('&').any(|q| q.starts_with("page=") && q != "page=1");
    let repo_json = |full: &str| json!({"full_name": full, "default_branch": repos[full].first().cloned().unwrap_or_default(), "private": true});
    let branches = |full: &str| json!(repos.get(full).map(|b| b.iter().map(|n| json!({"name": n})).collect::<Vec<_>>()));
    let archive = |held: &watch::Sender<bool>, st: &Inner| {
        let mut rx = held.subscribe();
        let data = st.tarball.lock().unwrap().clone();
        async move {
            let _ = rx.wait_for(|h| !*h).await;
            (StatusCode::OK, [(header::CONTENT_TYPE, "application/gzip")], data).into_response()
        }
    };

    match (m, segs.as_slice()) {
        // --- GitHub ---
        (&Method::GET, ["user"]) => json_response(StatusCode::OK, json!({"login": "oswa", "username": "oswa"})),
        (&Method::GET, ["user", "repos"]) => {
            let list: Vec<Value> = if page1 { repos.keys().map(|k| repo_json(k)).collect() } else { vec![] };
            json_response(StatusCode::OK, json!(list))
        }
        (&Method::GET, ["installation", "repositories"]) => {
            let list: Vec<Value> = if page1 { repos.keys().map(|k| repo_json(k)).collect() } else { vec![] };
            json_response(StatusCode::OK, json!({"total_count": list.len(), "repositories": list}))
        }
        (&Method::GET, ["repos", o, n, "branches"]) => json_response(StatusCode::OK, branches(&format!("{o}/{n}"))),
        (&Method::GET, ["repos", o, n, "commits", _]) if repos.contains_key(&format!("{o}/{n}")) => json_response(
            StatusCode::OK,
            json!({"sha": sha, "commit": {"message": "Fix the menu\n\nLong details"}}),
        ),
        (&Method::GET, ["repos", _, _, "tarball", _]) => archive(&st.hold_tarball, &st).await,
        (&Method::POST, ["repos", _, _, "hooks"]) => json_response(StatusCode::CREATED, json!({"id": 42})),
        (&Method::DELETE, ["repos", _, _, "hooks", _]) => StatusCode::NO_CONTENT.into_response(),
        (&Method::POST, ["repos", _, _, "statuses", _]) => json_response(StatusCode::CREATED, json!({})),
        (&Method::POST, ["app-manifests", _, "conversions"]) => {
            st.conversions.fetch_add(1, Ordering::SeqCst);
            json_response(
                StatusCode::CREATED,
                json!({"id": 77, "slug": "dockfly-oswa", "name": "Dockfly (oswa)",
                    "html_url": "https://github.com/apps/dockfly-oswa", "client_id": "Iv1.abc",
                    "client_secret": "csecret", "webhook_secret": "wsecret",
                    "pem": st.pem.lock().unwrap().clone(), "owner": {"login": "oswa"}}),
            )
        }
        (&Method::GET, ["app", "installations", id]) => json_response(
            StatusCode::OK,
            json!({"id": id.parse::<i64>().unwrap_or(0), "account": {"login": "my-org", "type": "Organization"},
                "html_url": format!("https://github.com/organizations/my-org/settings/installations/{id}")}),
        ),
        (&Method::POST, ["app", "installations", _, "access_tokens"]) => {
            let n = st.installation_tokens.fetch_add(1, Ordering::SeqCst) + 1;
            let expires = chrono::Utc::now() + chrono::Duration::hours(1);
            json_response(
                StatusCode::CREATED,
                json!({"token": format!("ghs_{n}"), "expires_at": expires.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)}),
            )
        }
        (&Method::PATCH, ["app", "hook", "config"]) => json_response(StatusCode::OK, json!({})),

        // --- GitLab ---
        (&Method::GET, ["api", "v4", "user"]) => json_response(StatusCode::OK, json!({"username": "oswa"})),
        (&Method::GET, ["api", "v4", "projects"]) => {
            let list: Vec<Value> = if page1 {
                repos
                    .iter()
                    .map(|(k, b)| json!({"path_with_namespace": k, "default_branch": b.first(), "visibility": "private",
                        "web_url": format!("https://gitlab.example/{k}")}))
                    .collect()
            } else {
                vec![]
            };
            json_response(StatusCode::OK, json!(list))
        }
        (&Method::GET, ["api", "v4", "projects", p, "repository", "branches"]) => {
            json_response(StatusCode::OK, branches(&p.replace("%2F", "/")))
        }
        (&Method::GET, ["api", "v4", "projects", p, "repository", "commits", _]) if repos.contains_key(&p.replace("%2F", "/")) => {
            json_response(StatusCode::OK, json!({"id": sha, "message": "First commit\n"}))
        }
        (&Method::GET, ["api", "v4", "projects", _, "repository", "archive.tar.gz"]) => archive(&st.hold_tarball, &st).await,
        (&Method::POST, ["api", "v4", "projects", _, "hooks"]) => json_response(StatusCode::CREATED, json!({"id": 42})),
        (&Method::DELETE, ["api", "v4", "projects", _, "hooks", _]) => StatusCode::NO_CONTENT.into_response(),
        (&Method::POST, ["api", "v4", "projects", _, "statuses", _]) => json_response(StatusCode::CREATED, json!({})),
        (&Method::POST, ["oauth", "token"]) => {
            let form: BTreeMap<String, String> = url::form_urlencoded::parse(&body).into_owned().collect();
            let grant = form.get("grant_type").cloned().unwrap_or_default();
            if grant == "refresh_token" {
                let n = st.refreshes.fetch_add(1, Ordering::SeqCst) + 1;
                let mut rx = st.hold_refresh.subscribe();
                let _ = rx.wait_for(|h| !*h).await;
                return json_response(
                    StatusCode::OK,
                    json!({"access_token": format!("at-{n}"), "refresh_token": format!("rt-{}", n + 1),
                        "expires_in": 7200, "created_at": chrono::Utc::now().timestamp()}),
                );
            }
            json_response(
                StatusCode::OK,
                json!({"access_token": format!("at-{grant}"), "refresh_token": "rt-1",
                    "expires_in": 7200, "created_at": chrono::Utc::now().timestamp()}),
            )
        }
        _ => not_found(),
    }
}
