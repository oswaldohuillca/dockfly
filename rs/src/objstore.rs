//! Where database backups are stored: on disk for now (Go's `internal/objstore`, without S3).
//! Skeleton: filled by the database backups task.

use std::path::PathBuf;

use anyhow::bail;
use async_trait::async_trait;
use tokio::io::AsyncRead;

#[async_trait]
pub trait Store: Send + Sync {
    /// Stores `size` bytes of `file` under `key`.
    async fn put(&self, key: &str, file: tokio::fs::File, size: u64) -> anyhow::Result<()>;
    async fn get(&self, key: &str) -> anyhow::Result<Box<dyn AsyncRead + Send + Unpin>>;
    async fn delete(&self, key: &str) -> anyhow::Result<()>;
    /// Checks that writing works.
    async fn check(&self) -> anyhow::Result<()>;
    /// Where the backups are stored.
    fn describe(&self) -> String;
}

/// Objects in a directory.
pub struct Local {
    pub dir: PathBuf,
}

#[async_trait]
impl Store for Local {
    async fn put(&self, _key: &str, _file: tokio::fs::File, _size: u64) -> anyhow::Result<()> {
        bail!("not implemented yet")
    }

    async fn get(&self, _key: &str) -> anyhow::Result<Box<dyn AsyncRead + Send + Unpin>> {
        bail!("not implemented yet")
    }

    async fn delete(&self, _key: &str) -> anyhow::Result<()> {
        bail!("not implemented yet")
    }

    async fn check(&self) -> anyhow::Result<()> {
        bail!("not implemented yet")
    }

    fn describe(&self) -> String {
        self.dir.display().to_string()
    }
}
