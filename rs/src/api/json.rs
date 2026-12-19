use axum::body::{Body, to_bytes};
use axum::extract::{FromRequest, Request};
use serde::de::DeserializeOwned;

use super::errors::{ApiError, INVALID_JSON};

/// Request bodies are capped at 1 MiB.
const MAX_BODY: usize = 1 << 20;

/// A JSON request body. Request structs should carry
/// `#[serde(deny_unknown_fields)]`; any failure becomes `invalid_json` (400).
pub struct JsonBody<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for JsonBody<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request<Body>, _: &S) -> Result<Self, ApiError> {
        let bytes = to_bytes(req.into_body(), MAX_BODY)
            .await
            .map_err(|e| INVALID_JSON.with("detail", e))?;
        let v = serde_json::from_slice(&bytes).map_err(|e| INVALID_JSON.with("detail", e))?;
        Ok(JsonBody(v))
    }
}
