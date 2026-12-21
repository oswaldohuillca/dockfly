//! The build queue and publishing (Go's `internal/builder`). Task 9 fills in the bodies.
//!
//! Docker-free in this phase: a site with no install and no build command is published
//! straight from the repository. Phase 4 passes a `ContainerBuild` for the rest.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::gitauth::Providers;
use crate::gitprovider::{Commit, Provider};
use crate::pages::{Staging, Storage};
use crate::secrets::SecretBox;
use crate::store::{self, Store};

/// What the API provides to the builder.
#[async_trait]
pub trait Hooks: Send + Sync {
    /// Activates a freshly created deployment.
    async fn publish(&self, site_id: i64, deployment_id: i64) -> anyhow::Result<()>;
    /// The link of the commit status: the published site on success, the panel otherwise.
    async fn status_url(&self, site: &store::Site, build: &store::Build, deployment_id: Option<i64>) -> String;
    /// Called when each build finishes.
    async fn on_finish(&self, build_id: i64);
}

/// The Docker half of a build: runs the install and build commands in a container.
#[async_trait]
pub trait ContainerBuild: Send + Sync {
    /// Cleans up what a previous run left behind.
    async fn recover(&self);
    async fn build(&self, job: ContainerJob<'_>) -> anyhow::Result<()>;
    async fn clear_cache(&self, site_id: i64) -> anyhow::Result<()>;
}

/// One build handed to a `ContainerBuild`.
pub struct ContainerJob<'a> {
    pub site: &'a store::Site,
    pub build: &'a store::Build,
    pub commit: &'a Commit,
    pub provider: &'a dyn Provider,
    pub env: BTreeMap<String, String>,
    pub staging: &'a mut Staging,
    pub log: &'a mut CappedWriter,
    pub cancel: CancellationToken,
}

/// The build log: it stops growing at a cap. Task 9 fills this in.
pub struct CappedWriter {}

pub struct BuilderConfig {
    pub store: Arc<Store>,
    pub secrets: Arc<SecretBox>,
    pub providers: Arc<dyn Providers>,
    pub pages: Arc<Storage>,
    pub log_dir: PathBuf,
    pub timeout: Duration,
    pub concurrency: usize,
    /// `None` until phase 4.
    pub container: Option<Arc<dyn ContainerBuild>>,
}

pub struct Manager {
    config: BuilderConfig,
}

impl Manager {
    pub fn new(config: BuilderConfig) -> Manager {
        Manager { config }
    }

    /// Runs the queue until the process ends. Task 9 fills this in; until then it returns at once.
    pub async fn run(self: Arc<Self>, _hooks: Arc<dyn Hooks>) {}

    pub async fn enqueue(
        &self,
        _site_id: i64,
        _trigger: &str,
        _branch: &str,
        _preview: &str,
        _commit: Commit,
    ) -> anyhow::Result<store::Build> {
        anyhow::bail!("not implemented yet")
    }

    pub async fn cancel(&self, _build_id: i64) -> anyhow::Result<()> {
        anyhow::bail!("not implemented yet")
    }

    pub fn log_path(&self, build_id: i64) -> PathBuf {
        self.config.log_dir.join(format!("{build_id}.log"))
    }

    /// Drops the site's build cache: the container builder's, or nothing without one.
    pub async fn clear_cache(&self, site_id: i64) -> anyhow::Result<()> {
        match &self.config.container {
            Some(c) => c.clear_cache(site_id).await,
            None => Ok(()),
        }
    }
}

/// The environment of a site's builds, opened. Task 9 fills this in.
pub fn site_env(_secrets: &SecretBox, _site: &store::Site) -> anyhow::Result<BTreeMap<String, String>> {
    anyhow::bail!("not implemented yet")
}

/// Deletes the logs older than `max_age`. Task 9 fills this in.
pub fn prune_logs(_dir: &Path, _max_age: Duration) {}
