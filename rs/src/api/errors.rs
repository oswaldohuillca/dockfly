use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

/// An API error with a stable code (translated by the panel) and an English
/// message that names its data inside braces: "an upload can't exceed {max_mb} MiB".
///
/// Body: `{"error": "<message>", "code": "<code>", "params": {...}}`.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: &'static str,
    pub params: BTreeMap<String, Value>,
}

impl ApiError {
    pub const fn new(status: StatusCode, code: &'static str, message: &'static str) -> Self {
        ApiError { status, code, message, params: BTreeMap::new() }
    }

    /// Adds data for the message and the `params` field.
    pub fn with(mut self, key: &str, value: impl ToString) -> Self {
        self.params.insert(key.to_string(), Value::String(value.to_string()));
        self
    }

    /// Like `with`, for a value the panel receives as a number (`min`, `max`, `port`...).
    pub fn with_num(mut self, key: &str, value: i64) -> Self {
        self.params.insert(key.to_string(), Value::from(value));
        self
    }

    /// The English message with the params filled in.
    pub fn text(&self) -> String {
        self.params
            .iter()
            .fold(self.message.to_string(), |m, (k, v)| match v {
                Value::String(s) => m.replace(&format!("{{{k}}}"), s),
                v => m.replace(&format!("{{{k}}}"), &v.to_string()),
            })
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({"error": self.text(), "code": self.code});
        if !self.params.is_empty() {
            body["params"] = Value::from_iter(self.params.clone());
        }
        (self.status, Json(body)).into_response()
    }
}

// Errors common to the whole API (same codes and messages as errors.go).
pub const INTERNAL: ApiError = ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal error");
pub const INVALID_JSON: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "invalid_json", "Invalid JSON: {detail}");
pub const ROUTE_NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "route_not_found", "Route not found");
pub const METHOD_NOT_ALLOWED: ApiError =
    ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "Method not allowed");
pub const TOO_MANY_ATTEMPTS: ApiError =
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_attempts", "Too many attempts, wait a minute");
pub const JSON_REQUIRED: ApiError =
    ApiError::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "json_required", "application/json is required");
pub const UNAUTHENTICATED: ApiError =
    ApiError::new(StatusCode::UNAUTHORIZED, "unauthenticated", "Not authenticated or session expired");
pub const INVALID_API_TOKEN: ApiError =
    ApiError::new(StatusCode::UNAUTHORIZED, "invalid_api_token", "Invalid, expired or revoked API token");
pub const INVALID_ID: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "invalid_id", "Invalid ID");
/// Logs an unexpected failure and hides it behind a generic 500.
pub fn internal(err: impl std::fmt::Display) -> ApiError {
    tracing::error!(error = %err, "internal error");
    INTERNAL
}

/// Wraps errors with no code of their own (Docker, GitHub...); callers pick the status.
pub const UNEXPECTED: ApiError = ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "unexpected_error", "{detail}");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_params_into_the_message() {
        let e = INVALID_JSON.with("detail", "bad");
        assert_eq!(e.text(), "Invalid JSON: bad");
        assert_eq!(e.params["detail"], "bad");
    }

    #[test]
    fn with_num_keeps_numbers() {
        let e = ApiError::new(StatusCode::BAD_REQUEST, "x", "at least {min}").with_num("min", 8);
        assert_eq!(e.text(), "at least 8");
        assert_eq!(e.params["min"], 8);
    }
}
