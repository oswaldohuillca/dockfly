//! Long-running app containers: deploys, lifecycle, the console and scheduled jobs (Go's
//! `internal/apps`). Skeleton: the bodies come with the apps manager task.

pub mod compose;
pub mod cron;
pub mod deploy;
pub mod jobs;
pub mod lifecycle;

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;

use crate::docker::Docker;
use crate::dockerproxy;
use crate::gitauth::Providers;
use crate::secrets::SecretBox;
use crate::store::{self, Store};

pub use compose::compose_project;
pub use cron::Schedule;
pub use lifecycle::split_command;

/// Labels of the app containers.
pub const LABEL_APP: &str = "dockfly.app";
pub const LABEL_DEPLOYMENT: &str = "dockfly.app.deployment";

pub struct Config {
    pub store: Arc<Store>,
    /// The local Docker; `None` without one.
    pub docker: Option<Docker>,
    pub secrets: Arc<SecretBox>,
    pub providers: Arc<dyn Providers>,
    pub log_dir: PathBuf,
    /// Dockfly's network: the proxy and the apps meet there.
    pub network: String,
    /// The least-privilege Docker proxy the Compose helper talks to, when there is one.
    pub compose_proxy: Option<Arc<dockerproxy::Proxy>>,
    /// Dockfly's own container, which joins the internal network of every Compose run.
    pub self_container: String,
    /// The Docker socket's path on the host, which the Compose helper mounts without the proxy.
    pub host_docker_socket: String,
}

/// What the API provides to the apps manager.
#[async_trait]
pub trait Hooks: Send + Sync {
    /// Regenerates the routes.
    async fn apply(&self) -> anyhow::Result<()>;
    /// Called when each deployment finishes (notifications).
    async fn on_finish(&self, deployment_id: i64);
    /// Called when a scheduled job ends badly.
    async fn on_job_failed(&self, app: &store::App, job: &store::AppJob, exit_code: i64);
}

pub struct Manager {
    cfg: Config,
}

impl Manager {
    pub fn new(cfg: Config) -> Manager {
        Manager { cfg }
    }

    /// The Docker where the app runs: the local one, or `None` (remote servers come later).
    pub fn docker_for(&self, app: &store::App) -> Option<Docker> {
        app.server_id.is_none().then(|| self.cfg.docker.clone()).flatten()
    }

    pub fn log_path(&self, deployment_id: i64) -> PathBuf {
        self.cfg.log_dir.join(format!("app-{deployment_id}.log"))
    }
}

/// What a command run in an app's container leaves behind.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ExecResult {
    pub exit_code: i64,
    pub output: String,
    pub truncated: bool,
    /// The image has no sh: the command ran directly, with no pipes, quotes or variables.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_shell: bool,
}

/// The app has no container yet to run anything in.
#[derive(Debug)]
pub struct ErrNotDeployed;

impl fmt::Display for ErrNotDeployed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the app is not deployed")
    }
}

impl std::error::Error for ErrNotDeployed {}

/// The container name of a deployment. Each has its own: during a zero-downtime deploy the old and
/// the new coexist.
pub fn container_name(app: &store::App, deployment_id: i64) -> String {
    format!("dockfly-app-{}-{deployment_id}", app.name)
}

/// The Docker volume behind an app volume, kept across deployments: the data lives there.
pub fn volume_name(app: &store::App, volume: &store::AppVolume) -> String {
    format!("dockfly-app-{}-{}", app.name, volume.name)
}
