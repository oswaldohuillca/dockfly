//! Who is calling (session cookie or API token) and what their role allows.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::{FromRequestParts, OriginalUri, Request, State};
use axum::http::header::{AUTHORIZATION, COOKIE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use sha2::{Digest, Sha256};

use super::AppState;
use super::errors::{ApiError, INVALID_API_TOKEN, UNAUTHENTICATED, internal};
use super::session::{cookie_name, is_https};
use crate::store::{api_token, user};

const TOKEN_PREFIX: &str = "dfy_";

pub const PANEL_ONLY: ApiError =
    ApiError::new(StatusCode::FORBIDDEN, "panel_only", "This can only be done from the panel, not with an API token");
pub const ROLE_FORBIDDEN: ApiError =
    ApiError::new(StatusCode::FORBIDDEN, "role_forbidden", "Your role doesn't allow this; ask an administrator");

pub const ADMIN: &str = "admin";
pub const DEPLOYER: &str = "deployer";
pub const VIEWER: &str = "viewer";

/// The caller of an authenticated request: the user and, when an API token
/// was used, the token.
#[derive(Clone)]
pub struct CurrentUser {
    pub user: user::Model,
    pub token: Option<api_token::Model>,
}

impl<S: Send + Sync> FromRequestParts<S> for CurrentUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApiError> {
        parts.extensions.get::<CurrentUser>().cloned().ok_or(UNAUTHENTICATED)
    }
}

/// Orders the roles: a role includes the permissions of the lower-ranked ones.
pub fn role_rank(role: &str) -> u8 {
    match role {
        ADMIN => 3,
        DEPLOYER => 2,
        VIEWER => 1,
        _ => 0,
    }
}

/// The role the request is served with: the user's or, when a token is
/// used, the lower of the token's and the user's.
pub fn effective_role<'a>(u: &'a user::Model, t: Option<&'a api_token::Model>) -> &'a str {
    match t {
        Some(t) if role_rank(&t.role) < role_rank(&u.role) => &t.role,
        _ => &u.role,
    }
}

/// Decides which role a request needs; it all lives here, in a single place:
///  - viewer: reading, except secrets (environment variables) and backups.
///  - deployer: on top of that, everything about sites, apps, builds and deployments.
///  - admin: everything else (proxy hosts, certificates, integrations, settings, users...).
pub fn required_role(method: &Method, path: &str) -> &'static str {
    let path = path.strip_suffix('/').unwrap_or(path);
    // Your own account (2FA, password, tokens) belongs to each user.
    if path.starts_with("/api/auth/") || path == "/api/tokens" || path.starts_with("/api/tokens/") {
        return VIEWER;
    }
    let read = method == Method::GET || method == Method::HEAD;
    // The environment variables, the deploy hook and the database backups carry secrets.
    let secret = path.ends_with("/env")
        || path.ends_with("/deploy-hook")
        || path.ends_with("/download")
        || path == "/api/backup"
        || path.starts_with("/api/users");
    // The repositories of a Git account may be private: listing them is as
    // restricted as linking them.
    if read && path.starts_with("/api/git/connections/") && (path.ends_with("/repos") || path.ends_with("/branches")) {
        return ADMIN;
    }
    let deploy_scope = ["/api/sites", "/api/builds", "/api/apps", "/api/app-deployments"]
        .iter()
        .any(|p| path == *p || path.strip_prefix(p).is_some_and(|r| r.starts_with('/')));
    if path == "/api/backup" || path.starts_with("/api/users") {
        ADMIN
    } else if read && !secret {
        VIEWER
    } else if deploy_scope {
        DEPLOYER
    } else {
        ADMIN
    }
}

/// Accepts either the panel's session cookie or an API token.
pub async fn require_auth(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    let current = if req.headers().get(AUTHORIZATION).is_some_and(|v| !v.is_empty()) {
        match bearer_user(&st, req.headers()).await {
            Ok(Some((user, token))) => CurrentUser { user, token: Some(token) },
            Ok(None) => return INVALID_API_TOKEN.into_response(),
            Err(e) => return e.into_response(),
        }
    } else {
        match session_user(&st, req.headers()).await {
            Ok(Some(user)) => CurrentUser { user, token: None },
            Ok(None) => return UNAUTHENTICATED.into_response(),
            Err(e) => return e.into_response(),
        }
    };
    req.extensions_mut().insert(current);
    next.run(req).await
}

/// Runs after `require_auth`.
pub async fn authorize(OriginalUri(uri): OriginalUri, cur: CurrentUser, req: Request, next: Next) -> Response {
    let path = uri.path();
    // The account (password, 2FA), your own tokens and user management can
    // only be done from the panel: a leaked token can't create more tokens,
    // nor a lasting admin user that would outlive revoking the token.
    if cur.token.is_some()
        && ["/api/auth/", "/api/tokens", "/api/users"].iter().any(|p| path.starts_with(p))
    {
        return PANEL_ONLY.into_response();
    }
    if role_rank(effective_role(&cur.user, cur.token.as_ref())) < role_rank(required_role(req.method(), path)) {
        return ROLE_FORBIDDEN.into_response();
    }
    next.run(req).await
}

/// The user of the session cookie, if it is valid.
pub async fn session_user(st: &AppState, headers: &HeaderMap) -> Result<Option<user::Model>, ApiError> {
    let Some(value) = cookie_value(headers, cookie_name(is_https(headers))) else { return Ok(None) };
    let Ok((id, version)) = st.signer.verify(value) else { return Ok(None) };
    let u = st.store.user_by_id(id).await.map_err(internal)?;
    Ok(u.filter(|u| u.session_version == version && !u.password_hash.is_empty()))
}

/// The first cookie called `name`.
fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|p| p.trim().split_once('='))
        .find_map(|(k, v)| (k == name).then_some(v))
}

fn hash_token(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Authenticates a request with an API token.
async fn bearer_user(st: &AppState, headers: &HeaderMap) -> Result<Option<(user::Model, api_token::Model)>, ApiError> {
    let raw = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    let Some(raw) = raw.filter(|r| r.starts_with(TOKEN_PREFIX)) else { return Ok(None) };
    let Some(t) = st.store.api_token_by_hash(&hash_token(raw.trim())).await.map_err(internal)? else {
        return Ok(None);
    };
    if t.expires_at.is_some_and(|e| Utc::now() > e) {
        return Ok(None);
    }
    let Some(u) = st.store.user_by_id(t.user_id).await.map_err(internal)? else { return Ok(None) };
    if u.password_hash.is_empty() {
        return Ok(None);
    }
    touch_token(st, t.id).await;
    Ok(Some((u, t)))
}

/// Records the last use at most once a minute, so that a script doesn't
/// write to the database on every single request.
async fn touch_token(st: &AppState, id: i64) {
    static TOUCHED: Mutex<Option<HashMap<i64, Instant>>> = Mutex::new(None);
    {
        let mut m = TOUCHED.lock().unwrap();
        let m = m.get_or_insert_with(HashMap::new);
        if m.get(&id).is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
            return;
        }
        m.insert(id, Instant::now());
    }
    if let Err(e) = st.store.touch_api_token(id).await {
        tracing::warn!(error = %e, "recording the API token's last use");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rr(m: &Method, p: &str) -> &'static str {
        required_role(m, p)
    }

    #[test]
    fn required_roles_match_go() {
        let (get, post, put) = (Method::GET, Method::POST, Method::PUT);
        assert_eq!(rr(&get, "/api/auth/me"), VIEWER);
        assert_eq!(rr(&post, "/api/auth/2fa/setup"), VIEWER);
        assert_eq!(rr(&post, "/api/tokens"), VIEWER);
        assert_eq!(rr(&get, "/api/proxy-hosts"), VIEWER);
        assert_eq!(rr(&post, "/api/proxy-hosts"), ADMIN);
        assert_eq!(rr(&post, "/api/sites"), DEPLOYER);
        assert_eq!(rr(&put, "/api/sites/3/"), DEPLOYER);
        assert_eq!(rr(&get, "/api/sites/3"), VIEWER);
        assert_eq!(rr(&get, "/api/sites3"), VIEWER);
        assert_eq!(rr(&post, "/api/sites3"), ADMIN);
        assert_eq!(rr(&get, "/api/apps/1/env"), DEPLOYER);
        assert_eq!(rr(&get, "/api/sites/1/deploy-hook"), DEPLOYER);
        assert_eq!(rr(&get, "/api/db-backups/1/download"), ADMIN);
        assert_eq!(rr(&get, "/api/backup"), ADMIN);
        assert_eq!(rr(&get, "/api/users"), ADMIN);
        assert_eq!(rr(&get, "/api/git/connections/1/repos"), ADMIN);
        assert_eq!(rr(&get, "/api/git/connections"), VIEWER);
    }

    fn user(role: &str) -> user::Model {
        user::Model {
            id: 1, email: String::new(), name: String::new(), password_hash: String::new(), role: role.into(),
            created_at: Utc::now(), session_version: 0, totp_secret_enc: None, totp_enabled: false,
            totp_last_step: 0, recovery_codes: "[]".into(),
        }
    }

    fn token(role: &str) -> api_token::Model {
        api_token::Model {
            id: 1, user_id: 1, name: String::new(), token_hash: String::new(), prefix: String::new(),
            role: role.into(), last_used_at: None, expires_at: None, created_at: Utc::now(),
        }
    }

    #[test]
    fn a_token_never_raises_the_role() {
        assert_eq!(effective_role(&user(ADMIN), Some(&token(VIEWER))), VIEWER);
        assert_eq!(effective_role(&user(VIEWER), Some(&token(ADMIN))), VIEWER);
        assert_eq!(effective_role(&user(DEPLOYER), None), DEPLOYER);
        assert_eq!(role_rank("nonsense"), 0);
    }

    #[test]
    fn cookies_are_found_by_exact_name() {
        let mut h = HeaderMap::new();
        h.append(COOKIE, "a=1; dockfly_session=tok; x=y".parse().unwrap());
        assert_eq!(cookie_value(&h, "dockfly_session"), Some("tok"));
        assert_eq!(cookie_value(&h, "session"), None);
    }
}
