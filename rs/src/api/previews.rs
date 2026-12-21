//! Previews publish every branch of a site other than production on its own URL:
//! `<branch>--<site>.<preview domain>`. They all hang off a single wildcard, so one DNS record
//! and one wildcard certificate are enough (Go's `previews.go`).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use sea_orm::DbErr;
use serde_json::{Value, json};

use super::errors::{ApiError, internal};
use super::sites::{load_site, remove_files};
use super::proxy_hosts::apply;
use super::AppState;
use crate::routing::preview_host;
use crate::store::{Build, SETTING_PREVIEW_DOMAIN, SETTING_PUBLIC_URL, Site};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/sites/{id}/previews", get(list))
        .route("/sites/{id}/previews/{preview}", delete(remove))
}

/// Turns a branch name into a DNS label: `feature/New_Login` becomes `feature-new-login`.
pub fn preview_slug(branch: &str) -> String {
    let mut slug = String::new();
    // Like Go, a letter lowers to a single one.
    for c in branch.chars().filter_map(|c| c.to_lowercase().next()) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(40);
    slug.truncate(slug.trim_end_matches('-').len());
    slug
}

/// `""` when previews have no domain.
pub async fn preview_domain(st: &AppState) -> Result<String, DbErr> {
    st.store.get_setting(SETTING_PREVIEW_DOMAIN).await
}

/// The public address of a preview (`""` when there is no domain).
pub async fn preview_url(st: &AppState, site: &Site, preview: &str) -> String {
    let domain = preview_domain(st).await.unwrap_or_default();
    if domain.is_empty() {
        return domain;
    }
    let secure = st.load_cert_plan().await.is_ok_and(|p| !p.resolver(&[format!("*.{domain}")]).is_empty());
    let scheme = if secure { "https" } else { "http" };
    format!("{scheme}://{}", preview_host(&domain, &site.name, preview))
}

/// The link for the commit status: the published site if the build succeeded and, failing that,
/// the site in the panel (when the public URL is known).
pub async fn status_url(st: &AppState, site: &Site, build: &Build, deployment_id: Option<i64>) -> String {
    if deployment_id.is_some() {
        if !build.preview.is_empty() {
            return preview_url(st, site, &build.preview).await;
        }
        if let Some(domain) = site.domains.first().filter(|d| !d.starts_with("*.")) {
            return format!("{}://{domain}", if site.ssl { "https" } else { "http" });
        }
    }
    match st.store.get_setting(SETTING_PUBLIC_URL).await {
        Ok(url) if !url.is_empty() => format!("{url}/sites/{}", site.id),
        _ => String::new(),
    }
}

/// Deletes every deployment of a preview and stops serving it.
pub async fn remove_preview(st: &AppState, site_id: i64, preview: &str) -> Result<(), ApiError> {
    let deps = st.store.preview_deployments(site_id, preview).await.map_err(internal)?;
    // One that was activated as production stays: the store refuses to delete the active one.
    let mut deleted = Vec::new();
    for d in &deps {
        match st.store.delete_deployment(site_id, d.id).await {
            Ok(()) => deleted.push(d.id),
            Err(DbErr::RecordNotFound(_)) => {}
            Err(e) => return Err(internal(e)),
        }
    }
    // Stop serving it first, and only then delete the files.
    apply(st).await?;
    for id in deleted {
        remove_files(st, site_id, id).await;
    }
    Ok(())
}

async fn list(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Vec<Value>>, ApiError> {
    let site = load_site(&st, &id).await?;
    let mut out = Vec::new();
    for d in st.store.list_previews(site.id).await.map_err(internal)? {
        let url = preview_url(&st, &site, &d.preview).await;
        out.push(json!({"preview": d.preview, "branch": d.branch, "url": url, "deployment": d}));
    }
    Ok(Json(out))
}

async fn remove(State(st): State<AppState>, Path((id, preview)): Path<(String, String)>) -> Result<StatusCode, ApiError> {
    let site = load_site(&st, &id).await?;
    remove_preview(&st, site.id, &preview).await?;
    Ok(StatusCode::NO_CONTENT)
}
