//! The React panel, embedded in the binary (read from disk in debug builds).

use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "../web/dist"]
struct Panel;

/// Serves the panel's files; any unknown path gets `index.html` (client-side routing).
pub async fn spa(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if let Some(file) = Panel::get(path).filter(|_| !path.is_empty()) {
        let mut res = ([(header::CONTENT_TYPE, file.metadata.mimetype().to_string())], file.data).into_response();
        if path.starts_with("assets/") {
            // Vite hashes these names: they can be cached forever.
            res.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
        }
        return res;
    }
    match Panel::get("index.html") {
        Some(f) => (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")],
            f.data,
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "panel not built").into_response(),
    }
}
