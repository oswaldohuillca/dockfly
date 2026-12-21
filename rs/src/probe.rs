//! Whether a container is ready to take traffic (Go's `internal/probe`). Skeleton: filled by the
//! apps manager task.

/// Whether `hostport` accepts connections or, with `path`, answers a GET below 400.
pub async fn ready(_hostport: &str, _path: &str) -> bool {
    false
}
