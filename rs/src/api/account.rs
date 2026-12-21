//! Invitation and password-change links, and changing your own password.

use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::header::HOST;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::errors::{ApiError, internal};
use super::session::{MFA_TICKET_TTL, MIN_PASSWORD, PASSWORD_TOO_SHORT, is_https, start_session, user_json};
use super::two_factor::{MFA_TICKET_PURPOSE, require_password};
use super::auth_layer::CurrentUser;
use super::{AppState, JsonBody};
use crate::auth::hash_password;
use crate::store::user;

const INVITE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const RESET_TTL: Duration = Duration::from_secs(24 * 3600);
const INVITE_PATH: &str = "/invite/";

const INVITE_LINK_INVALID: ApiError = ApiError::new(
    StatusCode::NOT_FOUND,
    "invite_link_invalid",
    "The link is invalid or has expired; ask an administrator for a new one",
);

/// Ties the link to the current password: as soon as it is used (and the
/// password changes) it stops working. Single use, nothing stored.
fn link_purpose(u: &user::Model) -> String {
    let sum = Sha256::digest(format!("dockfly-link:{}", u.password_hash));
    format!("pw-{}", sum[..8].iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// A fresh invitation (no password yet) or password-reset link for `u`, and when it expires.
pub(super) async fn password_link(st: &AppState, headers: &HeaderMap, uri: &Uri, u: &user::Model) -> Result<(String, DateTime<Utc>), ApiError> {
    let ttl = if u.password_hash.is_empty() { INVITE_TTL } else { RESET_TTL };
    let token = st.signer.issue_ticket(&link_purpose(u), u.id, ttl);
    let mut base = st.store.get_setting("public_url").await.map_err(internal)?;
    if base.is_empty() {
        let scheme = if is_https(headers) { "https" } else { "http" };
        // HTTP/2 has no Host header; the authority is in the URI.
        let host = headers.get(HOST).and_then(|h| h.to_str().ok()).or_else(|| uri.authority().map(|a| a.as_str())).unwrap_or_default();
        base = format!("{scheme}://{host}");
    }
    Ok((format!("{base}{INVITE_PATH}{token}"), Utc::now() + ttl))
}

/// Validates an invitation or password-change link.
async fn link_user(st: &AppState, token: &str) -> Result<user::Model, ApiError> {
    // "purpose.id.expiry.signature": the purpose depends on the user, so the
    // user is looked up first and the signature verified afterwards.
    let parts: Vec<&str> = token.split('.').collect();
    let id = match parts.as_slice() {
        [_, id, _, _] => id.parse::<i64>().map_err(|_| INVITE_LINK_INVALID)?,
        _ => return Err(INVITE_LINK_INVALID),
    };
    let u = st.store.user_by_id(id).await.map_err(internal)?.ok_or(INVITE_LINK_INVALID)?;
    st.signer.verify_ticket(&link_purpose(&u), token).map_err(|_| INVITE_LINK_INVALID)?;
    Ok(u)
}

pub async fn get_invite(State(st): State<AppState>, Path(token): Path<String>) -> Result<Json<Value>, ApiError> {
    let u = link_user(&st, &token).await?;
    Ok(Json(json!({"name": u.name, "email": u.email, "new": u.password_hash.is_empty()})))
}

/// Hashes off the async threads. Passwords over 72 bytes fail, as in Go (a 500).
async fn hash_blocking(password: String) -> Result<String, ApiError> {
    tokio::task::spawn_blocking(move || hash_password(&password)).await.map_err(internal)?.map_err(internal)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct AcceptInput {
    password: String,
}

/// Sets the password and opens the session.
pub async fn accept_invite(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(token): Path<String>,
    JsonBody(input): JsonBody<AcceptInput>,
) -> Result<Response, ApiError> {
    let mut u = link_user(&st, &token).await?;
    if input.password.len() < MIN_PASSWORD {
        return Err(PASSWORD_TOO_SHORT.with_num("min", MIN_PASSWORD as i64));
    }
    let hash = hash_blocking(input.password).await?;
    u.session_version = st.store.set_password(u.id, &hash).await.map_err(internal)?;
    u.password_hash = hash;
    if u.totp_enabled {
        // Resetting the password does not get around the second factor.
        let ticket = st.signer.issue_ticket(MFA_TICKET_PURPOSE, u.id, MFA_TICKET_TTL);
        return Ok(Json(json!({"two_factor": true, "ticket": ticket})).into_response());
    }
    Ok(start_session(&st, &headers, &u, Json(user_json(&u))))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct ChangePasswordInput {
    current: String,
    new: String,
}

/// Changes your own password and closes the other sessions.
pub async fn change_password(
    State(st): State<AppState>,
    headers: HeaderMap,
    cur: CurrentUser,
    JsonBody(input): JsonBody<ChangePasswordInput>,
) -> Result<Response, ApiError> {
    let mut u = cur.user;
    require_password(&u, input.current).await?;
    if input.new.len() < MIN_PASSWORD {
        return Err(PASSWORD_TOO_SHORT.with_num("min", MIN_PASSWORD as i64));
    }
    let hash = hash_blocking(input.new).await?;
    u.session_version = st.store.set_password(u.id, &hash).await.map_err(internal)?;
    Ok(start_session(&st, &headers, &u, StatusCode::NO_CONTENT))
}
