//! Database backups and restores, taken inside the database containers (Go's `internal/dbbackup`).
//! Skeleton: filled by the database backups task.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use crate::docker::Docker;
use crate::objstore;
use crate::store::{self, Store};

/// The Docker an app runs on.
pub type DockerFor = Arc<dyn Fn(&store::App) -> Option<Docker> + Send + Sync>;
/// The backup storage configured right now (it can change).
pub type StorageFor = Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<Arc<dyn objstore::Store>>> + Send + Sync>;

pub struct Manager {
    #[allow(dead_code)] // used by the database backups task
    store: Arc<Store>,
    #[allow(dead_code)]
    docker_for: DockerFor,
    #[allow(dead_code)]
    storage: StorageFor,
    #[allow(dead_code)]
    tmp_dir: PathBuf,
}

impl Manager {
    pub fn new(store: Arc<Store>, docker_for: DockerFor, storage: StorageFor, tmp_dir: PathBuf) -> Manager {
        Manager { store, docker_for, storage, tmp_dir }
    }
}

/// The database engine an image runs (`postgres`, `mysql`, `redis`), or `""`.
pub fn engine(_image: &str) -> &'static str {
    ""
}

/// Whether backups of that engine can be restored.
pub fn can_restore(_engine: &str) -> bool {
    false
}

/// The app already has a backup or a restore under way.
#[derive(Debug)]
pub struct Busy;

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("this database already has a backup or a restore under way")
    }
}

impl std::error::Error for Busy {}
