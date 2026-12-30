//! Access lists.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

use axum::Json;
use bcrypt::BcryptError;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::StatusCode;
use ipnet::IpNet;
use sea_orm::DbErr;
use serde::Deserialize;
use serde_json::{Value, json};

use super::errors::{ApiError, UNEXPECTED, internal};
use super::proxy_hosts::apply;
use super::users::path_id;
use super::json::null_default;
use super::{AppState, JsonBody};
use crate::auth::hash_password;
use crate::routing;
use crate::store::{AccessList, AccessUser};

const NAME_REQUIRED: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "access_list_name_required", "Give the list a name");
const USER_INVALID: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "access_list_user_invalid", "Invalid or duplicate user: \"{username}\"");
const PASSWORD_SHORT: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "access_list_password_too_short",
    "The password for {username} must be at least {min} characters long",
);
const PASSWORD_MISSING: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "access_list_password_missing", "The password for {username} is missing");
const IP_INVALID: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "access_list_ip_invalid",
    "Invalid IP or range: \"{ip}\" (e.g. 203.0.113.7 or 192.168.1.0/24)",
);
const EMPTY: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "access_list_empty", "Add at least one user or allowed IP");
const NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "access_list_not_found", "List not found");
const IN_USE: ApiError = ApiError::new(
    StatusCode::CONFLICT,
    "access_list_in_use",
    "{count} hosts, sites or apps use it: remove it from them first",
);
const MISSING: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "access_list_missing", "The chosen access list doesn't exist");

const MIN_PASSWORD: usize = 6;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct AccessListInput {
    #[serde(deserialize_with = "null_default")]
    name: String,
    #[serde(deserialize_with = "null_default")]
    users: Vec<UserInput>,
    #[serde(deserialize_with = "null_default")]
    allow_ips: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct UserInput {
    #[serde(deserialize_with = "null_default")]
    username: String,
    /// Empty when editing = keep the current one.
    #[serde(deserialize_with = "null_default")]
    password: String,
}

impl AccessListInput {
    fn build(self, previous: Option<&AccessList>) -> Result<AccessList, ApiError> {
        let name = self.name.trim().to_string();
        if name.is_empty() {
            return Err(NAME_REQUIRED);
        }
        let old: HashMap<&str, &str> = previous
            .map(|p| p.users.iter().map(|u| (u.username.as_str(), u.password_hash.as_str())).collect())
            .unwrap_or_default();
        let mut seen = HashSet::new();
        let mut users = Vec::new();
        for u in &self.users {
            let username = u.username.trim();
            if username.is_empty() || username.contains([':', ' ']) || !seen.insert(username) {
                return Err(USER_INVALID.with("username", &u.username));
            }
            let mut hash = old.get(username).copied().unwrap_or_default().to_string();
            if !u.password.is_empty() {
                if u.password.len() < MIN_PASSWORD {
                    return Err(PASSWORD_SHORT.with("username", username).with_num("min", MIN_PASSWORD as i64));
                }
                hash = hash_password(&u.password).map_err(|e| {
                    let detail = match e {
                        BcryptError::Truncation(_) => "bcrypt: password length exceeds 72 bytes".to_string(),
                        e => e.to_string(),
                    };
                    ApiError { status: StatusCode::BAD_REQUEST, ..UNEXPECTED.with("detail", detail) }
                })?;
            }
            if hash.is_empty() {
                return Err(PASSWORD_MISSING.with("username", username));
            }
            users.push(AccessUser { username: username.to_string(), password_hash: hash });
        }
        let mut allow_ips = Vec::new();
        for ip in self.allow_ips.iter().map(|ip| ip.trim()).filter(|ip| !ip.is_empty()) {
            // A bare IP becomes a /32 (or /128); a range drops its host bits.
            let net = match ip.parse::<IpAddr>() {
                Ok(addr) => IpNet::from(addr),
                Err(_) => ip.parse::<IpNet>().map_err(|_| IP_INVALID.with("ip", ip))?.trunc(),
            };
            allow_ips.push(net.to_string());
        }
        if users.is_empty() && allow_ips.is_empty() {
            return Err(EMPTY);
        }
        Ok(AccessList { name, users, allow_ips, ..Default::default() })
    }
}

/// How many things use each list (see `routing::access_list_usage`).
async fn usage(st: &AppState) -> Result<HashMap<i64, usize>, ApiError> {
    Ok(routing::access_list_usage(&st.snapshot().await.map_err(internal)?))
}

pub async fn list(State(st): State<AppState>) -> Result<Json<Vec<Value>>, ApiError> {
    let lists = st.store.list_access_lists().await.map_err(internal)?;
    let used = usage(&st).await?;
    Ok(Json(
        lists
            .iter()
            .map(|l| {
                // Names only: the hashes never leave the server.
                let users: Vec<&str> = l.users.iter().map(|u| u.username.as_str()).collect();
                json!({
                    "id": l.id, "name": l.name, "users": users, "allow_ips": l.allow_ips,
                    "used_by": used.get(&l.id).copied().unwrap_or(0),
                })
            })
            .collect(),
    ))
}

pub async fn create(
    State(st): State<AppState>,
    JsonBody(input): JsonBody<AccessListInput>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let mut l = input.build(None)?;
    st.store.create_access_list(&mut l).await.map_err(internal)?;
    Ok((StatusCode::CREATED, Json(json!({"id": l.id}))))
}

pub async fn update(State(st): State<AppState>, Path(id): Path<String>, req: Request) -> Result<Json<Value>, ApiError> {
    let id = path_id(&id)?;
    let prev = st.store.get_access_list(id).await.map_err(internal)?.ok_or(NOT_FOUND)?;
    let JsonBody(input) = JsonBody::<AccessListInput>::from_request(req, &()).await?;
    let mut l = input.build(Some(&prev))?;
    l.id = id;
    st.store.update_access_list(&l).await.map_err(internal)?;
    apply(&st).await?;
    Ok(Json(json!({"id": id})))
}

pub async fn remove(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let id = path_id(&id)?;
    // Deleting it would make every host it protects public at once: better to let the
    // user decide host by host.
    if let Some(&count) = usage(&st).await?.get(&id).filter(|c| **c > 0) {
        return Err(IN_USE.with_num("count", count as i64));
    }
    match st.store.delete_access_list(id).await {
        Err(DbErr::RecordNotFound(_)) => Err(NOT_FOUND),
        r => r.map(|_| StatusCode::NO_CONTENT).map_err(internal),
    }
}

/// 400 if `id` points to a list that doesn't exist.
pub async fn check_access_list(st: &AppState, id: Option<i64>) -> Result<(), ApiError> {
    let Some(id) = id else { return Ok(()) };
    match st.store.get_access_list(id).await {
        Ok(Some(_)) => Ok(()),
        _ => Err(MISSING),
    }
}
