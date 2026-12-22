//! Builds and their log, the site's deploy hook and the build cache (Go's `git.go`).

use std::convert::Infallible;
use std::io::SeekFrom;
use std::path::PathBuf;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::sse::{Event, Sse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::stream;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::mpsc;

use super::errors::{ApiError, internal};
use super::git::unexpected;
use super::repo_hooks::random_hex;
use super::sites::load_site;
use super::users::path_id;
use super::{AppState, collection};
use crate::gitprovider::Commit;
use crate::store::{AppDeployment, Build, TRIGGER_MANUAL};

pub(super) const SITE_NOT_LINKED: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "site_not_linked", "The site isn't linked to any repository");
const INVALID_ID: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "build_invalid_id", "Invalid build ID");
const NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "build_not_found", "Build not found");
const CACHE_CLEAR_FAILED: ApiError = ApiError::new(
    StatusCode::CONFLICT,
    "build_cache_clear_failed",
    "Couldn't clear the cache (is a build running?): {detail}",
);

/// How often a followed log looks for news.
const LOG_POLL: Duration = Duration::from_millis(300);
const LOG_CHUNK: usize = 32 << 10;

pub fn routes() -> Router<AppState> {
    collection(Router::new(), "/builds/{buildID}", get(detail))
        .route("/builds/{buildID}/logs", get(logs))
        .route("/builds/{buildID}/cancel", post(cancel))
        .route("/sites/{id}/builds", get(list).post(trigger))
        .route("/sites/{id}/deploy-hook", get(get_deploy_hook).post(create_deploy_hook).delete(delete_deploy_hook))
        .route("/sites/{id}/cache", delete(clear_cache))
}

async fn list(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Vec<Build>>, ApiError> {
    let site = load_site(&st, &id).await?;
    Ok(Json(st.store.list_builds(site.id, 20).await.map_err(internal)?))
}

/// Builds the latest commit of the site's branch.
async fn trigger(State(st): State<AppState>, Path(id): Path<String>) -> Result<(StatusCode, Json<Build>), ApiError> {
    let site = load_site(&st, &id).await?;
    if site.git.repo.is_empty() {
        return Err(SITE_NOT_LINKED);
    }
    let build = st.builds.enqueue(site.id, TRIGGER_MANUAL, &site.git.branch, "", Commit::default()).await;
    let build = build.map_err(|e| unexpected(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")))?;
    Ok((StatusCode::ACCEPTED, Json(build)))
}

async fn load_build(st: &AppState, id: &str) -> Result<Build, ApiError> {
    let id = path_id(id).map_err(|_| INVALID_ID)?;
    st.store.get_build(id).await.map_err(internal)?.ok_or(NOT_FOUND)
}

async fn detail(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Build>, ApiError> {
    Ok(Json(load_build(&st, &id).await?))
}

async fn cancel(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let build = load_build(&st, &id).await?;
    st.builds.cancel(build.id).await.map_err(|e| unexpected(StatusCode::CONFLICT, format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Streams the log over Server-Sent Events: first whatever is already there, then whatever gets
/// written, until the build finishes. Events: `log` (text), `status` (the build changed) and `end`
/// (it finished).
async fn logs(State(st): State<AppState>, Path(id): Path<String>) -> Result<impl IntoResponse, ApiError> {
    let build = load_build(&st, &id).await?;
    let (path, id) = (st.builds.log_path(build.id), build.id);
    Ok(stream_log(path, build, false, move || {
        let st = st.clone();
        async move { st.store.get_build(id).await.ok().flatten() }
    }))
}

/// What a followed log belongs to: a build or an app deployment.
pub(super) trait Followed: Serialize + Send + Sync + 'static {
    /// Nothing more will be written (but an app deployment's last line).
    fn finished(&self) -> bool;
    /// Whether the panel has to hear about the new state.
    fn changed(&self, before: &Self) -> bool;
}

impl Followed for Build {
    fn finished(&self) -> bool {
        Build::finished(self)
    }

    /// A manual build only knows its commit once it starts.
    fn changed(&self, before: &Self) -> bool {
        self.status != before.status || self.commit_sha != before.commit_sha
    }
}

impl Followed for AppDeployment {
    fn finished(&self) -> bool {
        AppDeployment::finished(self)
    }

    fn changed(&self, before: &Self) -> bool {
        self.status != before.status
    }
}

/// Streams the log at `path` of `first`, reading its state again with `reload` (`None` stops).
/// With `last_line`, the end also waits for the log's final `✔`/`✘` line: an app deployment is
/// final before its cleanup is done.
pub(super) fn stream_log<T, F, Fut>(path: PathBuf, first: T, last_line: bool, reload: F) -> impl IntoResponse
where
    T: Followed,
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = Option<T>> + Send + 'static,
{
    sse(move |tx| async move { follow(path, first, last_line, reload, &tx).await })
}

/// An SSE response whose events `work` sends; it stops when the client leaves.
pub(super) fn sse<Fut>(work: impl FnOnce(mpsc::Sender<Event>) -> Fut) -> impl IntoResponse
where
    Fut: Future<Output = Option<()>> + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel(1);
    let work = work(tx.clone());
    tokio::spawn(async move {
        tokio::select! {
            () = tx.closed() => {} // the client left
            _ = work => {}
        }
    });
    let events = stream::poll_fn(move |cx| rx.poll_recv(cx).map(|e| e.map(Ok::<_, Infallible>)));
    ([("x-accel-buffering", "no")], Sse::new(events))
}

/// `None` when it stops early.
async fn follow<T: Followed, Fut: Future<Output = Option<T>>>(
    path: PathBuf,
    mut cur: T,
    last_line: bool,
    mut reload: impl FnMut() -> Fut,
    tx: &mpsc::Sender<Event>,
) -> Option<()> {
    // The client may hold an old state (the one of a list, say).
    send(tx, "status", &cur).await?;
    let mut file = None;
    let mut buf = vec![0; LOG_CHUNK];
    let mut held = 0; // the bytes at the start of `buf` that wait for the rest of their character
    loop {
        // Decided before reading: if it is over by now, what is read next is everything.
        let done = cur.finished() && (!last_line || log_done(&path).await);
        // A queued build has no log yet.
        if file.is_none() {
            file = tokio::fs::File::open(&path).await.ok();
        }
        if let Some(f) = &mut file {
            loop {
                let n = f.read(&mut buf[held..]).await.ok()?;
                if n == 0 {
                    break;
                }
                let end = held + n;
                let text = end - incomplete_tail(&buf[..end]);
                if text > 0 {
                    send(tx, "log", &String::from_utf8_lossy(&buf[..text])).await?;
                }
                buf.copy_within(text..end, 0);
                held = end - text;
            }
        }
        if done {
            if held > 0 {
                send(tx, "log", &String::from_utf8_lossy(&buf[..held])).await?;
            }
            return send(tx, "end", &cur).await;
        }
        tokio::time::sleep(LOG_POLL).await;
        let now = reload().await?;
        if now.changed(&cur) {
            send(tx, "status", &now).await?;
        }
        cur = now;
    }
}

/// Whether the log already has its final line (`✔` or `✘`) in its last 512 bytes (Go's `logDone`).
async fn log_done(path: &std::path::Path) -> bool {
    let Ok(mut f) = tokio::fs::File::open(path).await else { return false };
    let Ok(len) = f.metadata().await.map(|m| m.len()) else { return false };
    let n = len.min(512);
    if n == 0 || f.seek(SeekFrom::Start(len - n)).await.is_err() {
        return false;
    }
    let mut tail = Vec::new();
    if f.take(n).read_to_end(&mut tail).await.is_err() {
        return false;
    }
    let tail = String::from_utf8_lossy(&tail);
    tail.contains("\n✔ ") || tail.contains("\n✘ ")
}

pub(super) async fn send(tx: &mpsc::Sender<Event>, name: &str, data: &(impl Serialize + ?Sized)) -> Option<()> {
    tx.send(Event::default().event(name).json_data(data).ok()?).await.ok()
}

/// How many bytes at the end of `b` are the beginning of a character whose rest is missing.
pub(super) fn incomplete_tail(b: &[u8]) -> usize {
    let cut = |n: &usize| std::str::from_utf8(&b[b.len() - n..]).is_err_and(|e| e.valid_up_to() == 0 && e.error_len().is_none());
    (1..=b.len().min(3)).find(cut).unwrap_or(0)
}

// --- Deploy hook ---
//
// A secret URL per site that builds its branch: to rebuild when a CMS's content changes, from a
// cron job... That is all it can do, and only for that site; if it leaks, regenerate it.

async fn get_deploy_hook(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    let site = load_site(&st, &id).await?;
    Ok(Json(json!({"token": site.git.deploy_hook})))
}

/// Creates the hook or, if there is one, replaces it (the old URL stops working).
async fn create_deploy_hook(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    set_deploy_hook(&st, &id, &random_hex(24)).await
}

async fn delete_deploy_hook(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    set_deploy_hook(&st, &id, "").await
}

async fn set_deploy_hook(st: &AppState, id: &str, token: &str) -> Result<Json<Value>, ApiError> {
    let site = load_site(st, id).await?;
    st.store.set_site_deploy_hook(site.id, token).await.map_err(internal)?;
    Ok(Json(json!({"token": token})))
}

/// Empties the site's dependency cache (a corrupt one causes odd build errors).
async fn clear_cache(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let site = load_site(&st, &id).await?;
    st.builds.clear_cache(site.id).await.map_err(|e| CACHE_CLEAR_FAILED.with("detail", format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}
