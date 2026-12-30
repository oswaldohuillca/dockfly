//! User management (administrators only; the panel, never an API token).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use sea_orm::{DbErr, SqlErr};
use serde::Deserialize;
use serde_json::{Value, json};

use super::account::password_link;
use super::auth_layer::{ADMIN, CurrentUser, role_rank};
use super::errors::{ApiError, INVALID_ID, internal};
use super::session::{INVALID_EMAIL, NAME_REQUIRED, go_time, user_json};
use super::{AppState, JsonBody};
use crate::store::user;

pub(super) const UNKNOWN_ROLE: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "unknown_role", "Unknown role: use admin, deployer or viewer");
const EMAIL_TAKEN: ApiError =
    ApiError::new(StatusCode::CONFLICT, "user_email_taken", "A user with that email already exists");
const USER_NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "user_not_found", "User not found");
const LAST_ADMIN: ApiError = ApiError::new(
    StatusCode::CONFLICT,
    "last_admin",
    "This is the only administrator: make someone else an administrator first",
);
const DELETE_SELF: ApiError =
    ApiError::new(StatusCode::CONFLICT, "delete_own_account", "You can't delete your own account");

/// The user plus whether they are still pending (invited, without a password).
fn user_view(u: &user::Model) -> Value {
    let mut v = user_json(u);
    v["pending"] = u.password_hash.is_empty().into();
    v
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct UserInput {
    name: String,
    email: String,
    role: String,
}

impl UserInput {
    fn validate(&mut self, with_email: bool) -> Result<(), ApiError> {
        self.name = self.name.trim().to_string();
        self.email = self.email.trim().to_lowercase();
        if self.name.is_empty() {
            Err(NAME_REQUIRED)
        } else if with_email && !self.email.contains('@') {
            Err(INVALID_EMAIL)
        } else if role_rank(&self.role) == 0 {
            Err(UNKNOWN_ROLE)
        } else {
            Ok(())
        }
    }
}

/// The `{id}` of the path, which must be a positive integer.
pub(super) fn path_id(id: &str) -> Result<i64, ApiError> {
    id.parse::<i64>().ok().filter(|id| *id >= 1).ok_or(INVALID_ID)
}

async fn load_user(st: &AppState, id: &str) -> Result<user::Model, ApiError> {
    st.store.user_by_id(path_id(id)?).await.map_err(internal)?.ok_or(USER_NOT_FOUND)
}

/// Whether `u` is the only active administrator: they can neither be demoted
/// nor deleted, or nobody could administer Dockfly.
async fn last_admin(st: &AppState, u: &user::Model) -> Result<bool, ApiError> {
    if u.role != ADMIN || u.password_hash.is_empty() {
        return Ok(false);
    }
    Ok(st.store.count_admins().await.map_err(internal)? <= 1)
}

pub async fn list(State(st): State<AppState>) -> Result<Json<Vec<Value>>, ApiError> {
    Ok(Json(st.store.list_users().await.map_err(internal)?.iter().map(user_view).collect()))
}

/// Creates a user without a password and returns their invitation link, which
/// the administrator shares however they like.
pub async fn invite(
    State(st): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    JsonBody(mut input): JsonBody<UserInput>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    input.validate(true)?;
    let u = match st.store.create_user(&input.email, &input.name, "", &input.role).await {
        Ok(u) => u,
        Err(e @ DbErr::Exec(_) | e @ DbErr::Query(_)) if matches!(e.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) => {
            return Err(EMAIL_TAKEN);
        }
        Err(e) => return Err(internal(e)),
    };
    let (link, exp) = password_link(&st, &headers, &uri, &u).await?;
    Ok((StatusCode::CREATED, Json(json!({"user": user_view(&u), "link": link, "expires_at": go_time(exp)}))))
}

pub async fn update(
    State(st): State<AppState>,
    Path(id): Path<String>,
    JsonBody(mut input): JsonBody<UserInput>,
) -> Result<Json<Value>, ApiError> {
    let mut u = load_user(&st, &id).await?;
    input.validate(false)?;
    if input.role != ADMIN && last_admin(&st, &u).await? {
        return Err(LAST_ADMIN);
    }
    st.store.update_user_profile(u.id, &input.name, &input.role).await.map_err(internal)?;
    (u.name, u.role) = (input.name, input.role);
    Ok(Json(user_view(&u)))
}

pub async fn remove(State(st): State<AppState>, cur: CurrentUser, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let u = load_user(&st, &id).await?;
    if u.id == cur.user.id {
        return Err(DELETE_SELF);
    }
    if last_admin(&st, &u).await? {
        return Err(LAST_ADMIN);
    }
    st.store.delete_user(u.id).await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Generates another link: an invitation if they haven't accepted it yet, or
/// a password reset if they forgot it.
pub async fn link(State(st): State<AppState>, headers: HeaderMap, uri: Uri, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    let u = load_user(&st, &id).await?;
    let (link, exp) = password_link(&st, &headers, &uri, &u).await?;
    Ok(Json(json!({"link": link, "expires_at": go_time(exp)})))
}
