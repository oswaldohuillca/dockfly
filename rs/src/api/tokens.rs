//! API tokens: `Authorization: Bearer dfy_...`. They act on behalf of their
//! user with, at most, the role they were given when they were created.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth_layer::{CurrentUser, TOKEN_PREFIX, hash_token, role_rank};
use super::errors::{ApiError, internal};
use super::session::go_time;
use super::users::{UNKNOWN_ROLE, path_id};
use super::{AppState, JsonBody};
use crate::store::api_token;

const NAME_REQUIRED: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "token_name_required", "Give it a name (e.g. \"GitHub Actions\")");
const ROLE_TOO_HIGH: ApiError =
    ApiError::new(StatusCode::FORBIDDEN, "token_role_too_high", "A token can't have more permissions than your user");
const EXPIRY: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "token_expiry_out_of_range", "Expiry must be between 0 (never) and {max} days");
const NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "token_not_found", "Token not found");

const MAX_DAYS: i64 = 3650;

/// The token as the API shows it (never the hash).
fn token_json(t: &api_token::Model) -> Value {
    json!({
        "id": t.id, "user_id": t.user_id, "name": t.name, "prefix": t.prefix, "role": t.role,
        "last_used_at": t.last_used_at.map(|t| go_time(t.0)), "expires_at": t.expires_at.map(|t| go_time(t.0)),
        "created_at": go_time(t.created_at.0),
    })
}

pub async fn list(State(st): State<AppState>, cur: CurrentUser) -> Result<Json<Vec<Value>>, ApiError> {
    Ok(Json(st.store.list_api_tokens(cur.user.id).await.map_err(internal)?.iter().map(token_json).collect()))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct CreateInput {
    name: String,
    role: String,
    /// Days until it expires; 0 = never.
    expires_days: i64,
}

pub async fn create(
    State(st): State<AppState>,
    cur: CurrentUser,
    JsonBody(input): JsonBody<CreateInput>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(NAME_REQUIRED);
    }
    if role_rank(&input.role) == 0 {
        return Err(UNKNOWN_ROLE);
    }
    if role_rank(&input.role) > role_rank(&cur.user.role) {
        return Err(ROLE_TOO_HIGH);
    }
    if !(0..=MAX_DAYS).contains(&input.expires_days) {
        return Err(EXPIRY.with_num("max", MAX_DAYS));
    }
    let mut raw = [0u8; 24];
    rand::fill(&mut raw[..]);
    let token = format!("{TOKEN_PREFIX}{}", raw.iter().map(|b| format!("{b:02x}")).collect::<String>());
    let prefix = &token[..TOKEN_PREFIX.len() + 6];
    let t = st
        .store
        .create_api_token(cur.user.id, name, &hash_token(&token), prefix, &input.role, input.expires_days)
        .await
        .map_err(internal)?;
    Ok((StatusCode::CREATED, Json(json!({"token": token, "api_token": token_json(&t)}))))
}

pub async fn remove(State(st): State<AppState>, cur: CurrentUser, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let id = path_id(&id)?;
    match st.store.delete_api_token(cur.user.id, id).await {
        Ok(()) => {}
        Err(sea_orm::DbErr::RecordNotFound(_)) => return Err(NOT_FOUND),
        Err(e) => return Err(internal(e)),
    }
    st.touched.lock().unwrap().remove(&id);
    Ok(StatusCode::NO_CONTENT)
}
