//! `/api/apps/{id}/backups`: database backups (Go's `internal/api/db_backups.go`). Skeleton: filled
//! by the database backups task.

use std::path::Path;
use std::sync::Arc;

use anyhow::bail;
use axum::Router;

use super::AppState;
use crate::objstore;
use crate::secrets::SecretBox;
use crate::store::Store;

pub fn routes() -> Router<AppState> {
    Router::new()
}

/// The backup storage configured right now (the `backup_storage` setting).
pub(super) async fn backup_storage(
    _store: &Store,
    _secrets: &SecretBox,
    _data_dir: &Path,
) -> anyhow::Result<Arc<dyn objstore::Store>> {
    bail!("backup storage is not available yet")
}

impl AppState {
    pub async fn backup_storage(&self) -> anyhow::Result<Arc<dyn objstore::Store>> {
        backup_storage(&self.store, &self.secrets, &self.config.data_dir).await
    }
}
