//! Two-step verification: after the password, login returns a short-lived
//! ticket that is exchanged for the session with a TOTP code (or a recovery code).

use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use qrcode::{Color, EcLevel, QrCode};
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth_layer::CurrentUser;
use super::errors::{ApiError, internal};
use super::rate_limit::MFA_MAX_FAILURES;
use super::session::{check_password_blocking, start_session, user_json};
use super::{AppState, JsonBody};
use crate::auth::totp;
use crate::store::{recovery_codes, user};

pub const MFA_TICKET_PURPOSE: &str = "mfa";
const RECOVERY_CODES: usize = 10;

const LOGIN_EXPIRED: ApiError =
    ApiError::new(StatusCode::UNAUTHORIZED, "login_expired", "Your sign-in has expired; enter your password again");
const TOO_MANY_CODES: ApiError =
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_wrong_codes", "Too many wrong codes; wait a few minutes");
const WRONG_CODE: ApiError = ApiError::new(StatusCode::UNAUTHORIZED, "wrong_2fa_code", "Wrong code");
pub(super) const WRONG_PASSWORD: ApiError = ApiError::new(StatusCode::FORBIDDEN, "wrong_password", "Wrong password");
const ALREADY_ENABLED: ApiError =
    ApiError::new(StatusCode::CONFLICT, "two_factor_already_enabled", "Two-step verification is already enabled");
const SETUP_REQUIRED: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "two_factor_setup_required", "Generate the QR code first");
const WRONG_SETUP_CODE: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "two_factor_wrong_setup_code",
    "Wrong code: check that your phone's clock is correct",
);
const NOT_ENABLED: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "two_factor_not_enabled", "Two-step verification isn't enabled");

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Accepts either a TOTP code or a recovery code. Returns (valid, was a recovery code).
async fn check_second_factor(st: &AppState, u: &user::Model, code: &str) -> Result<(bool, bool), ApiError> {
    let Some(enc) = u.totp_secret_enc.as_deref().filter(|e| u.totp_enabled && !e.is_empty()) else {
        return Ok((false, false));
    };
    let code = code.trim();
    if code.contains('-') || code.replace(' ', "").len() > 6 {
        let ok = st.store.use_recovery_code(u.id, &totp::hash_recovery_code(code)).await.map_err(internal)?;
        return Ok((ok, ok));
    }
    let secret = st.secrets.open(enc).map_err(internal)?;
    let secret = String::from_utf8_lossy(&secret);
    let Some(step) = totp::verify(&secret, code, unix_now(), u.totp_last_step) else { return Ok((false, false)) };
    let ok = st.store.advance_totp_step(u.id, step).await.map_err(internal)?;
    Ok((ok, false))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct SecondStep {
    ticket: String,
    code: String,
}

pub async fn login_2fa(
    State(st): State<AppState>,
    headers: HeaderMap,
    JsonBody(input): JsonBody<SecondStep>,
) -> Result<Response, ApiError> {
    let id = st.signer.verify_ticket(MFA_TICKET_PURPOSE, &input.ticket).map_err(|_| LOGIN_EXPIRED)?;
    if st.mfa_fail.blocked(&id, MFA_MAX_FAILURES) {
        return Err(TOO_MANY_CODES);
    }
    let u = st.store.user_by_id(id).await.map_err(internal)?.ok_or(LOGIN_EXPIRED)?;
    let (ok, recovery) = check_second_factor(&st, &u, &input.code).await?;
    if !ok {
        st.mfa_fail.fail(&id);
        return Err(WRONG_CODE);
    }
    st.mfa_fail.reset(&id);
    let mut left = 0;
    if recovery && let Ok(Some(fresh)) = st.store.user_by_id(u.id).await {
        left = recovery_codes(&fresh).len();
    }
    let body = Json(json!({"user": user_json(&u), "used_recovery_code": recovery, "recovery_codes_left": left}));
    Ok(start_session(&st, &headers, &u, body))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct PasswordInput {
    password: String,
}

/// Checks the password of the session's user: operations on the second
/// factor ask for it even when there is a session.
pub(super) async fn require_password(u: &user::Model, password: String) -> Result<(), ApiError> {
    if check_password_blocking(u.password_hash.clone(), password).await { Ok(()) } else { Err(WRONG_PASSWORD) }
}

pub async fn get(cur: CurrentUser) -> Json<Value> {
    let u = cur.user;
    Json(json!({"enabled": u.totp_enabled, "recovery_codes_left": recovery_codes(&u).len()}))
}

/// Generates a new secret (pending until it is confirmed with a code) and
/// returns the QR code to scan.
pub async fn setup(
    State(st): State<AppState>,
    cur: CurrentUser,
    JsonBody(input): JsonBody<PasswordInput>,
) -> Result<Json<Value>, ApiError> {
    let mut u = cur.user;
    require_password(&u, input.password).await?;
    if u.totp_enabled {
        return Err(ALREADY_ENABLED);
    }
    let secret = totp::new_secret();
    u.totp_secret_enc = Some(st.secrets.seal(secret.as_bytes()));
    st.store.set_user_totp(&u).await.map_err(internal)?;
    let uri = totp_uri(&secret, &u.email, "Dockfly");
    let svg = qr_svg(&uri).map_err(internal)?;
    Ok(Json(json!({"secret": secret, "uri": uri, "qr_svg": svg})))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct CodeInput {
    code: String,
}

/// Turns the second factor on if the code for the pending secret is correct,
/// and returns the recovery codes (this one time only).
pub async fn enable(
    State(st): State<AppState>,
    cur: CurrentUser,
    JsonBody(input): JsonBody<CodeInput>,
) -> Result<Json<Value>, ApiError> {
    let mut u = cur.user;
    if u.totp_enabled {
        return Err(ALREADY_ENABLED);
    }
    let Some(enc) = u.totp_secret_enc.clone().filter(|e| !e.is_empty()) else { return Err(SETUP_REQUIRED) };
    let secret = st.secrets.open(&enc).map_err(internal)?;
    let step = totp::verify(&String::from_utf8_lossy(&secret), &input.code, unix_now(), 0).ok_or(WRONG_SETUP_CODE)?;
    let codes = totp::new_recovery_codes(RECOVERY_CODES);
    (u.totp_enabled, u.totp_last_step, u.recovery_codes) = (true, step, hash_codes(&codes));
    st.store.set_user_totp(&u).await.map_err(internal)?;
    Ok(Json(json!({"recovery_codes": codes})))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct DisableInput {
    password: String,
    code: String,
}

pub async fn disable(
    State(st): State<AppState>,
    cur: CurrentUser,
    JsonBody(input): JsonBody<DisableInput>,
) -> Result<Response, ApiError> {
    let mut u = cur.user;
    require_password(&u, input.password).await?;
    // Disabling 2FA also demands a valid code (TOTP or recovery), so that a
    // stolen password is not enough to take the second factor off.
    if st.mfa_fail.blocked(&u.id, MFA_MAX_FAILURES) {
        return Err(TOO_MANY_CODES);
    }
    let (valid, _) = check_second_factor(&st, &u, &input.code).await?;
    if !valid {
        st.mfa_fail.fail(&u.id);
        return Err(WRONG_CODE);
    }
    st.mfa_fail.reset(&u.id);
    clear_totp(&mut u);
    st.store.set_user_totp(&u).await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub async fn regenerate_recovery_codes(
    State(st): State<AppState>,
    cur: CurrentUser,
    JsonBody(input): JsonBody<PasswordInput>,
) -> Result<Json<Value>, ApiError> {
    let mut u = cur.user;
    require_password(&u, input.password).await?;
    if !u.totp_enabled {
        return Err(NOT_ENABLED);
    }
    let codes = totp::new_recovery_codes(RECOVERY_CODES);
    u.recovery_codes = hash_codes(&codes);
    st.store.set_user_totp(&u).await.map_err(internal)?;
    Ok(Json(json!({"recovery_codes": codes})))
}

fn hash_codes(codes: &[String]) -> String {
    let hashes: Vec<_> = codes.iter().map(|c| totp::hash_recovery_code(c)).collect();
    serde_json::to_string(&hashes).expect("strings serialize")
}

fn clear_totp(u: &mut user::Model) {
    (u.totp_secret_enc, u.totp_enabled, u.totp_last_step, u.recovery_codes) = (None, false, 0, "[]".into());
}

/// Turns off a user's two-step verification. The `reset-2fa` subcommand uses
/// it when someone loses both their phone and their codes.
pub async fn reset_2fa(store: &crate::store::Store, email: &str) -> anyhow::Result<()> {
    let Some(mut u) = store.user_by_email(&email.trim().to_lowercase()).await? else {
        anyhow::bail!("there is no user with that email");
    };
    clear_totp(&mut u);
    store.set_user_totp(&u).await?;
    Ok(())
}

/// Escapes like Go's `url.PathEscape` (`kept` are the extra bytes left as they are) or, with
/// `query`, like `url.QueryEscape` (a space becomes `+`).
fn escape(s: &str, query: bool) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b'$' | b'&' | b'+' | b'=' | b':' | b'@' if !query => out.push(b as char),
            b' ' if query => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The otpauth:// link that is shown as a QR code.
fn totp_uri(secret: &str, account: &str, issuer: &str) -> String {
    // Query parameters sorted by key, like Go's `url.Values.Encode`.
    let query = format!(
        "algorithm=SHA1&digits=6&issuer={}&period=30&secret={}",
        escape(issuer, true),
        escape(secret, true)
    );
    format!("otpauth://totp/{}:{}?{query}", escape(issuer, false), escape(account, false))
}

/// Draws `text` as a QR code in SVG, with the same layout as the Go server's (black modules on
/// white, a 4-module quiet zone, one path segment per horizontal run).
fn qr_svg(text: &str) -> Result<String, qrcode::types::QrError> {
    use std::fmt::Write;
    let code = QrCode::with_error_correction_level(text, EcLevel::M)?;
    let (n, quiet) = (code.width(), 4);
    let size = n + 2 * quiet;
    let mut s = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {size} {size}" shape-rendering="crispEdges"><rect width="{size}" height="{size}" fill="#fff"/><path fill="#000" d=""##
    );
    let dark = |x: usize, y: usize| code[(x, y)] == Color::Dark;
    for y in 0..n {
        let mut x = 0;
        while x < n {
            if !dark(x, y) {
                x += 1;
                continue;
            }
            let mut run = 1;
            while x + run < n && dark(x + run, y) {
                run += 1;
            }
            let _ = write!(s, "M{} {}h{run}v1h-{run}z", x + quiet, y + quiet);
            x += run;
        }
    }
    s.push_str(r#""/></svg>"#);
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_matches_go() {
        assert_eq!(
            totp_uri("ABC234", "admin@test.com", "Dockfly"),
            "otpauth://totp/Dockfly:admin@test.com?algorithm=SHA1&digits=6&issuer=Dockfly&period=30&secret=ABC234"
        );
        assert_eq!(escape("a b/c", false), "a%20b%2Fc");
        assert_eq!(escape("a b/c", true), "a+b%2Fc");
    }

    #[test]
    fn qr_svg_has_the_expected_shape() {
        let svg = qr_svg("otpauth://totp/Dockfly:a@b.c?secret=ABC").unwrap();
        assert!(svg.starts_with(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 "#));
        assert!(svg.ends_with(r#""/></svg>"#) && svg.contains(r##"fill="#fff"/><path fill="#000" d="M"##));
    }
}
