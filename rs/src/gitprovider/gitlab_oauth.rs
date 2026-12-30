//! GitLab OAuth. GitLab cannot create the application by itself (unlike GitHub's manifest), so the
//! administrator registers it once; after that each user only sees the "Authorize" screen.

use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::Error;
use super::http::{go_json, mask, parse_http_url, post_form, query};

/// `api` is needed to register the push webhooks (`read_repository` is not enough).
const SCOPE: &str = "api";

/// Normalizes the URL of a GitLab instance (empty means gitlab.com).
pub fn gitlab_web_url(raw: &str) -> Result<String, Error> {
    let raw = raw.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Ok("https://gitlab.com".into());
    }
    let mut u = parse_http_url(raw).ok_or_else(|| Error::Other(format!("invalid GitLab URL: {raw:?}")))?;
    let path = u.path().strip_suffix("/api/v4").unwrap_or(u.path()).to_string();
    u.set_path(&path);
    Ok(u.as_str().trim_end_matches('/').into())
}

pub fn gitlab_api_url(web_url: &str) -> String {
    format!("{web_url}/api/v4")
}

/// The GitLab screen where the user authorizes Dockfly.
pub fn authorize_url(web_url: &str, client_id: &str, redirect_uri: &str, state: &str) -> String {
    let q = query(&[
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("response_type", "code"),
        ("scope", SCOPE),
        ("state", state),
    ]);
    format!("{web_url}/oauth/authorize?{q}")
}

/// Never `Debug`: it holds the tokens.
pub struct OAuthToken {
    pub access_token: String,
    pub refresh_token: String,
    /// `None` when GitLab does not say. After the first authorization it is stored as NULL (the token
    /// is used as it is); after a refresh Go stores a zero time, so the next use refreshes again.
    pub expires_at: Option<DateTime<Utc>>,
}

/// Trades the authorization code for a token.
pub async fn exchange_code(web_url: &str, client_id: &str, secret: &str, code: &str, redirect_uri: &str) -> Result<OAuthToken, Error> {
    let form = [
        ("client_id", client_id),
        ("client_secret", secret),
        ("code", code),
        ("grant_type", "authorization_code"),
        ("redirect_uri", redirect_uri),
    ];
    token(web_url, &form).await
}

/// Renews an expired token. GitLab invalidates the refresh token that was used and returns a new
/// one, which has to be stored.
pub async fn refresh(web_url: &str, client_id: &str, secret: &str, refresh_token: &str, redirect_uri: &str) -> Result<OAuthToken, Error> {
    let form = [
        ("client_id", client_id),
        ("client_secret", secret),
        ("grant_type", "refresh_token"),
        ("redirect_uri", redirect_uri),
        ("refresh_token", refresh_token),
    ];
    token(web_url, &form).await
}

async fn token(web_url: &str, form: &[(&str, &str)]) -> Result<OAuthToken, Error> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Raw {
        access_token: String,
        refresh_token: String,
        expires_in: i64,
        created_at: i64,
        error: String,
        error_description: String,
    }
    let (status, body) = post_form(&format!("{web_url}/oauth/token"), query(form)).await?;
    let raw: Raw = go_json(&body).map_err(|_| Error::Other(format!("invalid response from GitLab ({})", status.as_u16())))?;
    if status.as_u16() >= 300 || raw.access_token.is_empty() {
        let msg = [raw.error_description, raw.error].into_iter().find(|m| !m.is_empty()).unwrap_or_else(|| status.to_string());
        let secret = |k: &str| matches!(k, "client_secret" | "code" | "refresh_token");
        let sent: Vec<&str> = form.iter().filter(|(k, _)| secret(k)).map(|(_, v)| *v).collect();
        return Err(Error::Other(format!("GitLab rejected the authorization: {}", mask(&msg, &sent))));
    }
    let created = if raw.created_at > 0 { raw.created_at } else { Utc::now().timestamp() };
    let expires_at = if raw.expires_in > 0 { DateTime::from_timestamp(created.saturating_add(raw.expires_in), 0) } else { None };
    Ok(OAuthToken { access_token: raw.access_token, refresh_token: raw.refresh_token, expires_at })
}
