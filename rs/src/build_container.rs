//! Site builds in Docker containers: phase 3's `ContainerBuild` (Go's `buildInContainer`,
//! `cache.go`). Skeleton: filled by the container builds task.

use anyhow::bail;
use async_trait::async_trait;

use crate::builder::{ContainerBuild, ContainerJob};
use crate::docker::Docker;

/// Limits and network of the build containers.
#[derive(Clone, Debug, Default)]
pub struct BuildLimits {
    pub memory_mb: i64,
    pub cpus: f64,
    /// The internal build network, when builds go through the egress proxy.
    pub network: Option<String>,
    /// The egress proxy's URL (`http://dockfly-egress:3128`).
    pub egress_proxy: Option<String>,
}

pub struct DockerBuild {
    #[allow(dead_code)] // used by the container builds task
    docker: Docker,
    #[allow(dead_code)]
    limits: BuildLimits,
}

impl DockerBuild {
    pub fn new(docker: Docker, limits: BuildLimits) -> DockerBuild {
        DockerBuild { docker, limits }
    }
}

#[async_trait]
impl ContainerBuild for DockerBuild {
    async fn recover(&self) {}

    async fn build(&self, _job: ContainerJob<'_>) -> anyhow::Result<()> {
        bail!("builds in containers are not available yet")
    }

    async fn clear_cache(&self, _site_id: i64) -> anyhow::Result<()> {
        Ok(())
    }
}
