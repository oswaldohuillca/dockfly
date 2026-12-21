//! The public webhook endpoints (`/hooks/...`): pushes from GitHub and GitLab, the GitHub App's
//! events and the deploy hooks (Go's `git.go`, `apps.go` and `oauth.go`).

use std::time::Duration;

use axum::body::Body;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::handler::Handler;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

use super::builds::SITE_NOT_LINKED;
use super::errors::{ApiError, internal};
use super::git::unexpected;
use super::json::read_limited;
use super::previews::{preview_domain, preview_slug, remove_preview};
use super::rate_limit::{RateLimit, limit};
use super::users::path_id;
use super::AppState;
use crate::gitprovider::webhook::{
    WebhookError, parse_github, parse_github_installation_deleted, parse_github_push, parse_gitlab, verify_github,
};
use crate::gitprovider::{Commit, GITHUB, GITLAB, Push};
use crate::store::{APP_SOURCE_IMAGE, Site, TRIGGER_HOOK, TRIGGER_PUSH};

const BODY_TOO_LARGE: ApiError =
    ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "webhook_body_too_large", "Body too large");
/// The same answer for every webhook that can't be verified: a caller without the secret can't
/// find out which sites exist.
const BAD_SIGNATURE: ApiError = ApiError::new(StatusCode::UNAUTHORIZED, "webhook_bad_signature", "Invalid signature");
const BAD_PAYLOAD: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "webhook_bad_payload", "Invalid payload");
const APP_UNKNOWN: ApiError = ApiError::new(StatusCode::NOT_FOUND, "github_app_unknown", "Unknown app");
const DEPLOY_HOOK_NOT_FOUND: ApiError = ApiError::new(
    StatusCode::NOT_FOUND,
    "deploy_hook_not_found",
    "This deploy hook doesn't exist or was regenerated",
);

/// A push is a few KB.
const MAX_BODY: usize = 5 << 20;
const BODY_TIMEOUT: Duration = Duration::from_secs(15);

pub fn public_routes() -> Router<AppState> {
    // Looser than the login's: a busy repository can push several times a minute.
    let limit = from_fn_with_state(RateLimit::per_ip(120, Duration::from_secs(60)), limit);
    Router::new()
        .route("/hooks/github-app", post(github_app.layer(limit.clone())))
        .route("/hooks/deploy/{token}", post(deploy.layer(limit.clone())))
        .route("/hooks/{provider}/apps/{id}", post(app.layer(limit.clone())))
        .route("/hooks/{provider}/{id}", post(site.layer(limit)))
}

type Answer = Result<(StatusCode, Json<Value>), ApiError>;

fn done(status: &str) -> Answer {
    Ok((StatusCode::OK, Json(json!({"status": status}))))
}

/// Reads the body with a size cap and a deadline, so that a slow caller can't hold on to the
/// connection or the memory. It comes before any lookup: a 413 must not depend on what exists.
async fn read_body(body: Body) -> Result<Vec<u8>, ApiError> {
    let read = tokio::time::timeout(BODY_TIMEOUT, read_limited(body, MAX_BODY)).await;
    read.ok().and_then(Result::ok).ok_or(BODY_TOO_LARGE)
}

fn webhook_error(e: WebhookError) -> ApiError {
    match e {
        WebhookError::BadSignature => BAD_SIGNATURE,
        WebhookError::BadBody => BAD_PAYLOAD,
    }
}

/// Pushes from a repository with a webhook of its own.
async fn site(
    State(st): State<AppState>,
    path: Result<Path<(String, String)>, PathRejection>,
    headers: HeaderMap,
    body: Body,
) -> Answer {
    let body = read_body(body).await?;
    // A path that isn't UTF-8 names no site either.
    let Ok(Path((provider, id))) = path else { return Err(BAD_SIGNATURE) };
    let id = path_id(&id).map_err(|_| BAD_SIGNATURE)?;
    let site = st.store.get_site(id).await.map_err(internal)?.ok_or(BAD_SIGNATURE)?;
    let conn = site.git.git_connection_id.filter(|_| !site.git.webhook_secret.is_empty()).ok_or(BAD_SIGNATURE)?;
    let conn = st.store.get_git_connection(conn).await.map_err(internal)?;
    if conn.is_none_or(|c| c.provider != provider) {
        return Err(BAD_SIGNATURE);
    }
    let secret = &site.git.webhook_secret;
    let push = match provider.as_str() {
        GITHUB => parse_github(&headers, &body, secret),
        GITLAB => parse_gitlab(&headers, &body, secret),
        _ => Err(WebhookError::BadSignature),
    };
    // The providers retry without a 2xx, so the events that don't matter get one too.
    let Some(push) = push.map_err(webhook_error)? else { return done("ignored") };
    match site_push(&st, &site, push).await? {
        (Some(id), status) => Ok((StatusCode::ACCEPTED, Json(json!({"status": status, "build_id": id})))),
        (None, status) => done(&status),
    }
}

/// Pushes from the repository of an app with a webhook of its own. Like the sites', every push
/// that can't be verified gets the same answer.
async fn app(
    State(st): State<AppState>,
    path: Result<Path<(String, String)>, PathRejection>,
    headers: HeaderMap,
    body: Body,
) -> Answer {
    let body = read_body(body).await?;
    let Ok(Path((provider, id))) = path else { return Err(BAD_SIGNATURE) };
    let id = path_id(&id).map_err(|_| BAD_SIGNATURE)?;
    let app = st.store.get_app(id).await.map_err(internal)?.ok_or(BAD_SIGNATURE)?;
    let conn = app.git_connection_id.filter(|_| !app.webhook_secret.is_empty() && app.source != APP_SOURCE_IMAGE);
    let conn = st.store.get_git_connection(conn.ok_or(BAD_SIGNATURE)?).await.map_err(internal)?;
    if conn.is_none_or(|c| c.provider != provider) {
        return Err(BAD_SIGNATURE);
    }
    let secret = &app.webhook_secret;
    let push = match provider.as_str() {
        GITHUB => parse_github(&headers, &body, secret),
        GITLAB => parse_gitlab(&headers, &body, secret),
        _ => Err(WebhookError::BadSignature),
    };
    let push = push.map_err(webhook_error)?.filter(|p| !p.deleted && p.branch == app.branch);
    let Some(push) = push else { return done("ignored") };
    let d = st.apps.enqueue(app.id, TRIGGER_PUSH, push.commit, "").await;
    let d = d.map_err(|e| unexpected(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")))?;
    Ok((StatusCode::ACCEPTED, Json(json!({"status": "queued", "deployment_id": d.id}))))
}

/// Decides what to do with a push to one of a site's branches: build production, build (or delete)
/// its preview, or nothing. Returns the build, if there is one, and what was done.
async fn site_push(st: &AppState, site: &Site, push: Push) -> Result<(Option<i64>, String), ApiError> {
    let production = push.branch == site.git.branch;
    let preview = if production { String::new() } else { preview_slug(&push.branch) };
    if production {
        if push.deleted {
            return Ok((None, "ignored: the production branch was deleted".into()));
        }
    } else {
        let domain = preview_domain(st).await.map_err(|e| unexpected(StatusCode::SERVICE_UNAVAILABLE, e))?;
        // An empty preview would mean the production deployments.
        if !site.previews || domain.is_empty() || preview.is_empty() {
            return Ok((None, format!("ignored: branch {} is not deployed", push.branch)));
        }
        if push.deleted {
            remove_preview(st, site.id, &preview).await?;
            return Ok((None, "preview deleted".into()));
        }
    }
    let build = st.builds.enqueue(site.id, TRIGGER_PUSH, &push.branch, &preview, push.commit).await;
    let build = build.map_err(|e| unexpected(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")))?;
    Ok((Some(build.id), if production { "queued" } else { "queued (preview)" }.into()))
}

/// The events of every installation of a GitHub App: a single webhook for all of its repositories.
async fn github_app(State(st): State<AppState>, headers: HeaderMap, body: Body) -> Answer {
    let body = read_body(body).await?;
    let app_id = headers.get("x-github-hook-installation-target-id").and_then(|v| v.to_str().ok()?.parse().ok());
    let app = st.store.github_app_by_app_id(app_id.unwrap_or_default()).await.map_err(internal)?;
    let app = app.filter(|a| !a.webhook_secret_enc.is_empty()).ok_or(APP_UNKNOWN)?;
    let secret = st.secrets.open(&app.webhook_secret_enc).map_err(internal)?;
    let secret = String::from_utf8(secret).map_err(internal)?;
    verify_github(&headers, &body, &secret).map_err(|_| BAD_SIGNATURE)?;

    // Without the installation, its accounts are of no use.
    if let Some(installation) = parse_github_installation_deleted(&headers, &body) {
        for conn in st.store.connections_by_installation(app.id, installation).await.map_err(internal)? {
            // As in Go, GitHub gets its 2xx anyway: it would not send the event again.
            if let Err(e) = st.store.delete_git_connection(conn.id).await {
                tracing::error!(connection = conn.id, "removing an uninstalled account: {e}");
            }
            st.git.forget(conn.id);
        }
        return done("installation deleted");
    }

    let Some(push) = parse_github_push(&headers, &body).map_err(webhook_error)? else { return done("ignored") };
    let conns = st.store.connections_by_installation(app.id, push.installation_id).await.map_err(internal)?;
    let ids: Vec<i64> = conns.iter().map(|c| c.id).collect();
    let mut builds = Vec::new();
    // First the apps of that repository and branch (an image app has none), as Go.
    for a in st.store.list_apps().await.map_err(internal)? {
        let linked = a.git_connection_id.is_some_and(|c| ids.contains(&c));
        if push.deleted || a.source == APP_SOURCE_IMAGE || !linked || a.repo != push.repo || a.branch != push.branch {
            continue;
        }
        let d = st.apps.enqueue(a.id, TRIGGER_PUSH, push.commit.clone(), "").await;
        builds.push(d.map_err(|e| unexpected(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")))?.id);
    }
    let mut handled = false;
    for site in st.store.sites_using_connections(&ids).await.map_err(internal)? {
        if site.git.repo != push.repo {
            continue;
        }
        match site_push(&st, &site, push.clone()).await? {
            (Some(id), _) => builds.push(id),
            (None, _) => handled |= push.deleted,
        }
    }
    if !builds.is_empty() {
        return Ok((StatusCode::ACCEPTED, Json(json!({"status": "queued", "build_ids": builds}))));
    }
    if handled {
        return done("branch deleted");
    }
    done(&format!("ignored: no site deploys {}@{}", push.repo, push.branch))
}

/// Builds the site that owns the secret in the URL. The body is read but not looked at: every
/// CMS sends its own, and closing the connection with it unread could lose the answer.
async fn deploy(State(st): State<AppState>, token: Result<Path<String>, PathRejection>, body: Body) -> Answer {
    let _ = read_body(body).await;
    let Ok(Path(token)) = token else { return Err(DEPLOY_HOOK_NOT_FOUND) };
    let site = st.store.get_site_by_deploy_hook(&token).await.map_err(internal)?.ok_or(DEPLOY_HOOK_NOT_FOUND)?;
    if site.git.repo.is_empty() {
        return Err(SITE_NOT_LINKED);
    }
    let build = st.builds.enqueue(site.id, TRIGGER_HOOK, &site.git.branch, "", Commit::default()).await;
    let build = build.map_err(|e| unexpected(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")))?;
    Ok((StatusCode::ACCEPTED, Json(json!({"status": "queued", "build_id": build.id}))))
}
