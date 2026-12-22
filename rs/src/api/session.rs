//! Setup, login, logout, `me` and the session cookie.

use std::time::{Duration, SystemTime};

use axum::Json;
use axum::extract::State;
use axum::http::header::{HeaderValue, SET_COOKIE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth_layer::{ADMIN, CurrentUser, session_user};
use super::errors::{ApiError, TOO_MANY_ATTEMPTS, internal};
use super::rate_limit::LOGIN_MAX_FAILURES;
use super::two_factor::MFA_TICKET_PURPOSE;
use super::{AppState, JsonBody};
use crate::auth::{check_password, dummy_hash, hash_password};
use crate::store::user;

pub(super) const MIN_PASSWORD: usize = 8;
pub(super) const MFA_TICKET_TTL: Duration = Duration::from_secs(5 * 60);

pub(super) const NAME_REQUIRED: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "name_required", "Name is required");
pub(super) const INVALID_EMAIL: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "invalid_email", "Invalid email");
pub(super) const PASSWORD_TOO_SHORT: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "password_too_short",
    "The password must be at least {min} characters long",
);
const ALREADY_SET_UP: ApiError =
    ApiError::new(StatusCode::CONFLICT, "already_set_up", "This installation is already set up");
const BAD_CREDENTIALS: ApiError =
    ApiError::new(StatusCode::UNAUTHORIZED, "bad_credentials", "Wrong email or password");
const SETUP_TOKEN_INVALID: ApiError = ApiError::new(
    StatusCode::FORBIDDEN,
    "setup_token_invalid",
    "Wrong setup code: find it in Dockfly's logs (docker logs dockfly) or in /data/setup-token",
);

/// Whether the request came over HTTPS, as the proxy in front says.
pub fn is_https(headers: &HeaderMap) -> bool {
    headers.get("x-forwarded-proto").is_some_and(|v| v == "https")
}

/// With the proxy on (production) the cookie uses the `__Host-` prefix, which requires
/// Secure, Path=/ and no Domain. In development it uses the bare name, so it works over HTTP.
pub fn cookie_name(proxy: bool) -> &'static str {
    if proxy { "__Host-dockfly_session" } else { "dockfly_session" }
}

fn http_date(t: SystemTime) -> String {
    DateTime::<Utc>::from(t).format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// A `Set-Cookie` header like Go's `http.SetCookie`. `expires: None` clears the cookie.
fn set_cookie(st: &AppState, headers: &HeaderMap, value: &str, expires: Option<SystemTime>) -> (axum::http::HeaderName, HeaderValue) {
    let secure = st.config.proxy || is_https(headers);
    let mut c = format!("{}={value}; Path=/", cookie_name(st.config.proxy));
    match expires {
        Some(t) => c.push_str(&format!("; Expires={}", http_date(t))),
        None => c.push_str("; Max-Age=0"),
    }
    c.push_str("; HttpOnly");
    if secure {
        c.push_str("; Secure");
    }
    c.push_str("; SameSite=Strict");
    (SET_COOKIE, HeaderValue::from_str(&c).expect("cookie is ASCII"))
}

/// Starts a session for `u`: the response carries its cookie.
pub fn start_session(st: &AppState, headers: &HeaderMap, u: &user::Model, body: impl IntoResponse) -> Response {
    let (token, exp) = st.signer.issue(u.id, u.session_version);
    ([set_cookie(st, headers, &token, Some(exp))], body).into_response()
}

pub use crate::store::go_time::rfc3339 as go_time;

/// The user as the API shows it (no hashes, secrets or session version).
pub fn user_json(u: &user::Model) -> Value {
    json!({
        "id": u.id, "email": u.email, "name": u.name, "role": u.role,
        "created_at": go_time(u.created_at.0), "totp_enabled": u.totp_enabled,
    })
}

pub async fn setup_status(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let n = st.store.count_users().await.map_err(internal)?;
    let required = !st.setup_token.lock().unwrap().is_empty();
    Ok(Json(json!({"needs_setup": n == 0, "setup_code_required": n == 0 && required})))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Credentials {
    name: String,
    email: String,
    password: String,
    /// The setup code (only used by the initial signup).
    setup_token: String,
}

/// Verifies a password off the async threads: bcrypt takes tens of milliseconds.
pub async fn check_password_blocking(hash: String, password: String) -> bool {
    tokio::task::spawn_blocking(move || check_password(&hash, &password)).await.unwrap_or(false)
}

/// Creates the first administrator. It only works while there are no users.
pub async fn setup(
    State(st): State<AppState>,
    headers: HeaderMap,
    JsonBody(input): JsonBody<Credentials>,
) -> Result<Response, ApiError> {
    let email = input.email.trim().to_lowercase();
    let name = input.name.trim();
    if name.is_empty() {
        return Err(NAME_REQUIRED);
    }
    if !email.contains('@') {
        return Err(INVALID_EMAIL);
    }
    if input.password.len() < MIN_PASSWORD {
        return Err(PASSWORD_TOO_SHORT.with_num("min", MIN_PASSWORD as i64));
    }

    // Serializes setup, so that two simultaneous requests can't create two administrators.
    let _guard = st.setup_lock.lock().await;
    if st.store.count_users().await.map_err(internal)? > 0 {
        return Err(ALREADY_SET_UP);
    }
    if !st.check_setup_token(&input.setup_token) {
        return Err(SETUP_TOKEN_INVALID);
    }
    let password = input.password;
    // Passwords over 72 bytes fail here, as in Go (a 500, not a silent truncation).
    let hash = tokio::task::spawn_blocking(move || hash_password(&password))
        .await
        .map_err(internal)?
        .map_err(internal)?;
    let u = st.store.create_user(&email, name, &hash, ADMIN).await.map_err(internal)?;
    st.clear_setup_token();
    Ok(start_session(&st, &headers, &u, (StatusCode::CREATED, Json(user_json(&u)))))
}

pub fn login_key(email: &str) -> String {
    email.trim().to_lowercase()
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct LoginInput {
    email: String,
    password: String,
    // The panel's form sends the setup fields too (Go decodes into the same struct): ignored.
    #[allow(dead_code)]
    name: String,
    #[allow(dead_code)]
    setup_token: String,
}

pub async fn login(
    State(st): State<AppState>,
    headers: HeaderMap,
    JsonBody(input): JsonBody<LoginInput>,
) -> Result<Response, ApiError> {
    let key = login_key(&input.email);
    if st.login_fail.blocked(&key, LOGIN_MAX_FAILURES) {
        return Err(TOO_MANY_ATTEMPTS);
    }
    let u = st.store.user_by_email(&key).await.map_err(internal)?;
    // If the user doesn't exist (or hasn't accepted the invitation yet) we
    // compare against a dummy hash anyway: the response then takes just as
    // long and doesn't reveal which emails are registered or pending.
    let hash = match &u {
        Some(u) if !u.password_hash.is_empty() => u.password_hash.clone(),
        _ => dummy_hash().to_string(),
    };
    let ok = check_password_blocking(hash, input.password).await;
    let Some(u) = u.filter(|u| ok && !u.password_hash.is_empty()) else {
        st.login_fail.fail(&key);
        return Err(BAD_CREDENTIALS);
    };
    st.login_fail.reset(&key);
    if u.totp_enabled {
        let ticket = st.signer.issue_ticket(MFA_TICKET_PURPOSE, u.id, MFA_TICKET_TTL);
        return Ok(Json(json!({"two_factor": true, "ticket": ticket})).into_response());
    }
    Ok(start_session(&st, &headers, &u, Json(user_json(&u))))
}

pub async fn logout(State(st): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    // Bumping the session version invalidates the cookie on the server (a
    // stolen cookie stops working). It closes every session of that user.
    if let Some(u) = session_user(&st, &headers).await?
        && let Err(e) = st.store.bump_session_version(u.id).await
    {
        tracing::error!(error = %e, "bumping the session version");
    }
    Ok(([set_cookie(&st, &headers, "", None)], StatusCode::NO_CONTENT).into_response())
}

pub async fn me(cur: CurrentUser) -> Json<Value> {
    Json(user_json(&cur.user))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_formatted_like_go() {
        let t = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        assert_eq!(go_time(t("2026-12-18T10:00:00Z")), "2026-12-18T10:00:00Z");
        assert_eq!(go_time(t("2026-12-18T10:00:00.120000Z")), "2026-12-18T10:00:00.12Z");
        assert_eq!(go_time(t("2026-12-18T10:00:00.123456Z")), "2026-12-18T10:00:00.123456Z");
    }

    #[test]
    fn login_accepts_name_and_setup_token() {
        // The panel sends one form for both; an unknown field would be a 400.
        let body = r#"{"email":"a@b.c","password":"x","name":"Ana","setup_token":"t"}"#;
        assert!(serde_json::from_str::<LoginInput>(body).is_ok());
        assert!(serde_json::from_str::<LoginInput>(r#"{"email":"a@b.c","other":1}"#).is_err());
    }
}
