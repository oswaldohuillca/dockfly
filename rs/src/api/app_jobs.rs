//! `/api/apps/{id}/jobs`: an app's scheduled tasks, a command in its container driven by a cron
//! expression in UTC (Go's `internal/api/app_jobs.go`).

use axum::extract::{FromRequest, Path, Request, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;

use super::apps::load_app;
use super::errors::{ApiError, internal};
use super::json::null_default;
use super::{AppState, JsonBody};
use crate::apps::Schedule;
use crate::store::{App, AppJob};

const NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "job_not_found", "Scheduled task not found");
const COMMAND_REQUIRED: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "job_command_required", "Type the command to run");
const SCHEDULE_INVALID: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "job_schedule_invalid", "Invalid schedule: {detail}");
const NOT_RUNNING: ApiError = ApiError::new(
    StatusCode::CONFLICT,
    "job_app_not_running",
    "The app must be deployed and running to run the task",
);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/apps/{id}/jobs", get(list).post(create))
        .route("/apps/{id}/jobs/{jobID}", put(update).delete(remove))
        .route("/apps/{id}/jobs/{jobID}/run", post(run))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct JobInput {
    #[serde(deserialize_with = "null_default")]
    command: String,
    #[serde(deserialize_with = "null_default")]
    schedule: String,
    #[serde(deserialize_with = "null_default")]
    enabled: bool,
}

/// Decodes, normalizes and validates the body.
async fn read(req: Request) -> Result<JobInput, ApiError> {
    let JsonBody(mut input) = JsonBody::<JobInput>::from_request(req, &()).await?;
    input.command = input.command.trim().into();
    input.schedule = input.schedule.split_whitespace().collect::<Vec<_>>().join(" ");
    if input.command.is_empty() {
        return Err(COMMAND_REQUIRED);
    }
    Schedule::parse(&input.schedule).map_err(|e| SCHEDULE_INVALID.with("detail", e))?;
    Ok(input)
}

/// The task `{jobID}`, which must belong to the app `{id}`.
async fn load_job(st: &AppState, id: &str, job: &str) -> Result<(App, AppJob), ApiError> {
    let app = load_app(st, id).await?;
    let job = st.store.get_app_job(job.parse().unwrap_or(0)).await.map_err(internal)?;
    let job = job.filter(|j| j.app_id == app.id).ok_or(NOT_FOUND)?;
    Ok((app, job))
}

async fn list(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Vec<AppJob>>, ApiError> {
    let app = load_app(&st, &id).await?;
    Ok(Json(st.store.list_app_jobs(app.id).await.map_err(internal)?))
}

async fn create(State(st): State<AppState>, Path(id): Path<String>, req: Request) -> Result<(StatusCode, Json<AppJob>), ApiError> {
    let app = load_app(&st, &id).await?;
    let input = read(req).await?;
    let mut job = AppJob { app_id: app.id, command: input.command, schedule: input.schedule, enabled: input.enabled, ..Default::default() };
    st.store.create_app_job(&mut job).await.map_err(internal)?;
    Ok((StatusCode::CREATED, Json(job)))
}

async fn update(
    State(st): State<AppState>,
    Path((id, job)): Path<(String, String)>,
    req: Request,
) -> Result<Json<AppJob>, ApiError> {
    let (_, mut job) = load_job(&st, &id, &job).await?;
    let input = read(req).await?;
    (job.command, job.schedule, job.enabled) = (input.command, input.schedule, input.enabled);
    st.store.update_app_job(&job).await.map_err(internal)?;
    Ok(Json(job))
}

async fn remove(State(st): State<AppState>, Path((id, job)): Path<(String, String)>) -> Result<StatusCode, ApiError> {
    let (_, job) = load_job(&st, &id, &job).await?;
    st.store.delete_app_job(job.id).await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Runs the task now, without waiting for its schedule. It answers right away: the result shows
/// up on the task once it finishes.
async fn run(State(st): State<AppState>, Path((id, job)): Path<(String, String)>) -> Result<StatusCode, ApiError> {
    let (app, job) = load_job(&st, &id, &job).await?;
    if app.stopped || app.current.as_ref().is_none_or(|c| c.container.is_empty()) {
        return Err(NOT_RUNNING);
    }
    tokio::spawn(st.apps.clone().run_job(job));
    Ok(StatusCode::ACCEPTED)
}
