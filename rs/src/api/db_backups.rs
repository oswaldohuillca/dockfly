//! `/api/apps/{id}/backups`: database backups (Go's `internal/api/db_backups.go`). The backup
//! storage settings (`/backup-storage`) come with S3, in phase 5.

use std::path::Path as FsPath;
use std::sync::Arc;

use anyhow::{anyhow, bail};
use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::json;
use tokio_util::io::ReaderStream;

use super::errors::{ApiError, INVALID_JSON, UNEXPECTED, internal};
use super::users::path_id;
use super::AppState;
use crate::dbbackup::{self, StartError};
use crate::objstore;
use crate::secrets::SecretBox;
use crate::store::{self, DB_BACKUP_RUNNING, Store};

const SETTING_BACKUP_STORAGE: &str = "backup_storage";

const NO_DOCKER: ApiError =
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "db_backups_docker_unavailable", "Docker isn't available");
const UNSUPPORTED: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "db_backup_unsupported",
    "Automatic backups are for database apps from an image (postgres, mysql, mariadb, redis)",
);
const POLICY_INVALID: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "db_backup_policy_invalid",
    "The interval must be between 1 hour and 30 days, and you can keep 1 to 365 backups",
);
const BUSY: ApiError =
    ApiError::new(StatusCode::CONFLICT, "db_backup_busy", "A backup or restore is already running for this database");
const INVALID_BACKUP_ID: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "db_backup_invalid_id", "Invalid backup ID");
const BACKUP_NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "db_backup_not_found", "Backup not found");
const RESTORE_FAILED: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "db_backup_restore_failed", "Couldn't restore: {detail}");
const STILL_RUNNING: ApiError = ApiError::new(StatusCode::CONFLICT, "db_backup_running", "The backup is still running");
const APP_NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "app_not_found", "App not found");

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/apps/{id}/backups", get(list).post(start))
        .route("/apps/{id}/backups/policy", put(put_policy))
        .route("/apps/{id}/backups/{backup_id}/download", get(download))
        .route("/apps/{id}/backups/{backup_id}/restore", post(restore))
        .route("/apps/{id}/backups/{backup_id}", delete(remove))
}

/// The backup storage configured right now (the sealed `backup_storage` setting): the folder
/// `<data>/db-backups`, unless S3 was chosen, which is not available until phase 5.
pub(super) async fn backup_storage(
    store: &Store,
    secrets: &SecretBox,
    data_dir: &FsPath,
) -> anyhow::Result<Arc<dyn objstore::Store>> {
    #[derive(Deserialize)]
    struct Config {
        #[serde(rename = "type", default)]
        kind: String,
    }
    let raw = store.get_setting(SETTING_BACKUP_STORAGE).await?;
    if !raw.is_empty() {
        let plain = secrets.open(&STANDARD.decode(raw)?).map_err(|e| anyhow!("{e}"))?;
        if serde_json::from_slice::<Config>(&plain)?.kind == "s3" {
            bail!("S3 backup storage is not available yet");
        }
    }
    Ok(Arc::new(objstore::Local { dir: data_dir.join("db-backups") }))
}

impl AppState {
    pub async fn backup_storage(&self) -> anyhow::Result<Arc<dyn objstore::Store>> {
        backup_storage(&self.store, &self.secrets, &self.config.data_dir).await
    }
}

/// The backups' manager, or 503 when there is no Docker (the backups are taken inside the
/// containers).
fn manager(st: &AppState) -> Result<&Arc<dbbackup::Manager>, ApiError> {
    st.db_backups.as_ref().ok_or(NO_DOCKER)
}

async fn load_app(st: &AppState, id: &str) -> Result<store::App, ApiError> {
    st.store.get_app(path_id(id)?).await.map_err(internal)?.ok_or(APP_NOT_FOUND)
}

/// Like `load_app`, for the routes that only database apps have.
async fn load_db_app(st: &AppState, id: &str) -> Result<store::App, ApiError> {
    manager(st)?;
    let app = load_app(st, id).await?;
    if dbbackup::engine(&app.image).is_empty() || app.source == store::APP_SOURCE_COMPOSE {
        return Err(UNSUPPORTED);
    }
    Ok(app)
}

async fn load_backup(st: &AppState, id: &str, backup_id: &str) -> Result<(store::App, store::DBBackup), ApiError> {
    manager(st)?;
    let app = load_app(st, id).await?;
    let backup_id = backup_id.parse::<i64>().map_err(|_| INVALID_BACKUP_ID)?;
    let b = st.store.get_db_backup(app.id, backup_id).await.map_err(internal)?.ok_or(BACKUP_NOT_FOUND)?;
    Ok((app, b))
}

fn with_detail(status: StatusCode, e: ApiError, detail: impl ToString) -> ApiError {
    let mut e = e.with("detail", detail);
    e.status = status;
    e
}

async fn list(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<serde_json::Value>, ApiError> {
    let app = load_app(&st, &id).await?;
    let engine = if app.source == store::APP_SOURCE_COMPOSE { "" } else { dbbackup::engine(&app.image) };
    let policy = st.store.get_db_backup_policy(app.id).await.map_err(internal)?;
    let backups = st.store.list_db_backups(app.id).await.map_err(internal)?;
    let storage = st.backup_storage().await.map_err(internal)?;
    Ok(Json(json!({
        "engine": engine,
        "can_restore": dbbackup::can_restore(engine),
        "policy": policy,
        "backups": backups,
        "location": storage.describe(),
    })))
}

async fn put_policy(
    State(st): State<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<store::DBBackupPolicy>, ApiError> {
    // Parsed after the app is checked, as Go (503, 404 and unsupported come first), and with
    // Go's strictness: an unknown field is refused.
    let app = load_db_app(&st, &id).await?;
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields, default)]
    struct Input {
        #[allow(dead_code)]
        app_id: serde_json::Value,
        enabled: bool,
        interval_hours: i64,
        keep: i64,
        #[allow(dead_code)]
        updated_at: serde_json::Value,
    }
    impl Default for Input {
        fn default() -> Self {
            Input { app_id: Default::default(), enabled: false, interval_hours: 0, keep: 0, updated_at: Default::default() }
        }
    }
    let input: Input = serde_json::from_slice(&body).map_err(|e| INVALID_JSON.with("detail", e))?;
    let mut policy =
        store::DBBackupPolicy { enabled: input.enabled, interval_hours: input.interval_hours, keep: input.keep, ..Default::default() };
    if !(1..=24 * 30).contains(&policy.interval_hours) || !(1..=365).contains(&policy.keep) {
        return Err(POLICY_INVALID);
    }
    policy.app_id = app.id;
    st.store.save_db_backup_policy(&mut policy).await.map_err(internal)?;
    Ok(Json(policy))
}

async fn start(State(st): State<AppState>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let app = load_db_app(&st, &id).await?;
    match manager(&st)?.start(&app, "manual").await {
        Ok(b) => Ok((StatusCode::ACCEPTED, Json(b)).into_response()),
        Err(StartError::Busy) => Err(BUSY),
        Err(e) => Err(with_detail(StatusCode::BAD_REQUEST, UNEXPECTED, e)),
    }
}

/// Sends the backup as it is stored (compressed), a chunk at a time.
async fn download(State(st): State<AppState>, Path((id, backup_id)): Path<(String, String)>) -> Result<Response, ApiError> {
    let (_, b) = load_backup(&st, &id, &backup_id).await?;
    let file = manager(&st)?.open(&b).await.map_err(|e| with_detail(StatusCode::CONFLICT, UNEXPECTED, e))?;
    let name = b.object_key.rsplit('/').next().unwrap_or_default().replace(['"', '\\'], "_");
    let mut res = Response::builder()
        .header(header::CONTENT_TYPE, "application/gzip")
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\""));
    if b.size > 0 {
        res = res.header(header::CONTENT_LENGTH, b.size);
    }
    res.body(Body::from_stream(ReaderStream::new(file))).map_err(internal)
}

async fn restore(State(st): State<AppState>, Path((id, backup_id)): Path<(String, String)>) -> Result<StatusCode, ApiError> {
    let (app, b) = load_backup(&st, &id, &backup_id).await?;
    match manager(&st)?.restore(&app, &b).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(StartError::Busy) => Err(BUSY),
        Err(e) => Err(with_detail(StatusCode::BAD_REQUEST, RESTORE_FAILED, e)),
    }
}

async fn remove(State(st): State<AppState>, Path((id, backup_id)): Path<(String, String)>) -> Result<StatusCode, ApiError> {
    let (_, b) = load_backup(&st, &id, &backup_id).await?;
    if b.status == DB_BACKUP_RUNNING {
        return Err(STILL_RUNNING);
    }
    manager(&st)?.delete(&b).await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}
