use axum::body::Body;
use axum::extract::{FromRequest, Request};
use futures_util::StreamExt;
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
        let bytes = read_limited(req.into_body(), MAX_BODY).await.map_err(|e| INVALID_JSON.with("detail", e))?;
        let v = serde_json::from_slice(&bytes).map_err(|e| INVALID_JSON.with("detail", e))?;
        Ok(JsonBody(v))
    }
}

/// Reads a body into one buffer, failing as soon as it passes `limit` bytes. Unlike `to_bytes`,
/// which keeps every chunk apart, a body of tiny chunks costs no more than its size.
pub async fn read_limited(body: Body, limit: usize) -> Result<Vec<u8>, String> {
    let mut chunks = body.into_data_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        if chunk.len() > limit - buf.len() {
            return Err("length limit exceeded".into());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// `deserialize_with` for input fields: an explicit `null` leaves the default, as Go's decoder does.
pub fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + serde::Deserialize<'de>,
{
    Ok(<Option<T> as serde::Deserialize>::deserialize(d)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Bytes;
    use futures_util::{StreamExt, stream};

    use super::*;

    /// `n` chunks of one byte, then, with `stall`, nothing ever again.
    fn tiny_chunks(n: usize, stall: bool) -> Body {
        let bytes = stream::iter((0..n).map(|_| Ok::<_, std::io::Error>(Bytes::from_static(b"x"))));
        let tail = stream::once(async move {
            if stall {
                std::future::pending::<()>().await;
            }
            Ok(Bytes::new())
        });
        Body::from_stream(bytes.chain(tail))
    }

    #[tokio::test]
    async fn tiny_chunks_share_one_buffer() {
        let buf = read_limited(tiny_chunks(1000, false), 1000).await.unwrap();
        // One buffer: what to_bytes would keep as 1000 separate chunks.
        assert!(buf.len() == 1000 && buf.capacity() < 2000, "{} {}", buf.len(), buf.capacity());
        // Over the limit it stops at once, without waiting for the rest.
        let over = tokio::time::timeout(Duration::from_secs(5), read_limited(tiny_chunks(1001, true), 1000)).await;
        assert_eq!(over.expect("it must not wait for the end"), Err("length limit exceeded".to_string()));
    }
}
