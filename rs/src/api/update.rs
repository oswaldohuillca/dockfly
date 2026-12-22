//! Self-update of the panel (Go's `api/update.go`).

use std::time::Duration;

use axum::extract::State;
use axum::handler::Handler;
use axum::http::StatusCode;
use axum::middleware::from_fn_with_state;
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;

use super::auth_layer::CurrentUser;
use super::errors::ApiError;
use super::rate_limit::{self, RateLimit};
use super::two_factor::require_password;
use super::{AppState, JsonBody};
use crate::selfupdate::{Info, StartError};

const UPDATE_BUSY: ApiError =
    ApiError::new(StatusCode::CONFLICT, "update_in_progress", "An update is already in progress");
const UPDATE_FAILED: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "update_failed", "The update couldn't start: {detail}");

pub fn routes() -> Router<AppState> {
    // Go's `accountLimit`: it asks for the password.
    let limit = from_fn_with_state(RateLimit::per_ip(10, Duration::from_secs(60)), rate_limit::limit);
    Router::new().route("/system/update", get(get_update).post(start_update.layer(limit)))
}

/// Whether there is a new version and whether it can be updated from the panel.
async fn get_update(State(st): State<AppState>) -> Json<Info> {
    Json(st.updater.info().await)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct StartInput {
    password: String,
}

/// Updates Dockfly (admin only, with their password). The panel stops responding for a few
/// seconds while the container is recreated.
async fn start_update(
    State(st): State<AppState>,
    cur: CurrentUser,
    JsonBody(input): JsonBody<StartInput>,
) -> Result<(StatusCode, Json<Info>), ApiError> {
    require_password(&cur.user, input.password).await?;
    match st.updater.start().await {
        Ok(()) => {}
        Err(StartError::Busy) => return Err(UPDATE_BUSY),
        Err(StartError::Other(detail)) => return Err(UPDATE_FAILED.with("detail", detail)),
    }
    tracing::info!(by = %cur.user.email, "Dockfly update started");
    Ok((StatusCode::ACCEPTED, Json(st.updater.info().await)))
}
