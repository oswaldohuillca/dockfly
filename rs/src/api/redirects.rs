//! Redirect hosts.

use axum::Json;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::StatusCode;
use sea_orm::DbErr;
use serde::Deserialize;

use super::domains::normalize_domains;
use super::errors::{ApiError, internal};
use super::proxy_hosts::{OWNER_REDIRECT, apply, check_domains, check_ssl};
use super::users::path_id;
use super::json::null_default;
use super::{AppState, JsonBody};
use crate::store::RedirectHost;

const TARGET_INVALID: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "redirect_target_invalid",
    "The target must be a full URL, e.g. https://new.com",
);
const TARGET_DOLLAR: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "redirect_target_dollar", "The target can't contain \"$\"");
const LOOP: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "redirect_loop",
    "The target can't be the domain itself: it would be a redirect loop",
);
const NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "redirect_not_found", "Redirect not found");

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct RedirectInput {
    #[serde(deserialize_with = "null_default")]
    domains: Vec<String>,
    #[serde(deserialize_with = "null_default")]
    target: String,
    permanent: Option<bool>,
    preserve_path: Option<bool>,
    #[serde(deserialize_with = "null_default")]
    ssl: bool,
    enabled: Option<bool>,
}

impl RedirectInput {
    fn into_redirect(self) -> Result<RedirectHost, ApiError> {
        let domains = normalize_domains(&self.domains)?;
        let target = self.target.trim().trim_end_matches('/').to_string();
        // Go's url.Parse rejects what the WHATWG parser would strip or keep: control bytes
        // and malformed escapes.
        if target.contains(|c: char| c.is_ascii_control()) || !valid_escapes(&target) {
            return Err(TARGET_INVALID);
        }
        let u = url::Url::parse(&target).map_err(|_| TARGET_INVALID)?;
        // Go's url.Parse leaves `https:new.com` without a host.
        let has_authority = target[u.scheme().len()..].starts_with("://");
        if !matches!(u.scheme(), "http" | "https") || !has_authority || u.host_str().is_none_or(str::is_empty) {
            return Err(TARGET_INVALID);
        }
        // "$" is meaningful in the redirect's replacement.
        if target.contains('$') {
            return Err(TARGET_DOLLAR);
        }
        let host = u.host_str().unwrap_or_default();
        if u.path() == "/" && domains.iter().any(|d| d.eq_ignore_ascii_case(host)) {
            return Err(LOOP);
        }
        Ok(RedirectHost {
            domains,
            target,
            ssl: self.ssl,
            permanent: self.permanent.unwrap_or(true),
            preserve_path: self.preserve_path.unwrap_or(true),
            enabled: self.enabled.unwrap_or(true),
            ..Default::default()
        })
    }
}

/// Whether every `%` is followed by two hex digits.
fn valid_escapes(s: &str) -> bool {
    s.split('%').skip(1).all(|rest| rest.len() >= 2 && rest.as_bytes()[..2].iter().all(u8::is_ascii_hexdigit))
}

pub async fn list(State(st): State<AppState>) -> Result<Json<Vec<RedirectHost>>, ApiError> {
    Ok(Json(st.store.list_redirects().await.map_err(internal)?))
}

async fn read(st: &AppState, req: Request, self_id: i64) -> Result<RedirectHost, ApiError> {
    let JsonBody(input) = JsonBody::<RedirectInput>::from_request(req, &()).await?;
    let rd = input.into_redirect()?;
    check_domains(st, &rd.domains, OWNER_REDIRECT, self_id).await?;
    check_ssl(st, &rd.domains, rd.ssl).await?;
    Ok(rd)
}

pub async fn create(State(st): State<AppState>, req: Request) -> Result<(StatusCode, Json<RedirectHost>), ApiError> {
    let mut rd = read(&st, req, 0).await?;
    st.store.create_redirect(&mut rd).await.map_err(internal)?;
    st.tracker.request_retry(&rd.domains);
    apply(&st).await?;
    Ok((StatusCode::CREATED, Json(rd)))
}

pub async fn update(
    State(st): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Result<Json<RedirectHost>, ApiError> {
    let id = path_id(&id)?;
    let existing = st.store.get_redirect(id).await.map_err(internal)?.ok_or(NOT_FOUND)?;
    let mut rd = read(&st, req, id).await?;
    (rd.id, rd.created_at) = (id, existing.created_at);
    st.store.update_redirect(&mut rd).await.map_err(internal)?;
    st.tracker.request_retry(&rd.domains);
    apply(&st).await?;
    Ok(Json(rd))
}

pub async fn remove(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    match st.store.delete_redirect(path_id(&id)?).await {
        Err(DbErr::RecordNotFound(_)) => return Err(NOT_FOUND),
        r => r.map_err(internal)?,
    }
    apply(&st).await?;
    Ok(StatusCode::NO_CONTENT)
}
