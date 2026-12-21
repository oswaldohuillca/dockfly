//! Compose apps, run by a helper container (Go's `compose.go`). Skeleton: filled by the Compose
//! task.

use crate::store;

/// The Compose project of an app.
pub fn compose_project(app: &store::App) -> String {
    format!("dockfly-{}", app.name)
}
