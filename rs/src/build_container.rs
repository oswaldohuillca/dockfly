//! Site builds in Docker containers: phase 3's `ContainerBuild` (Go's `buildInContainer`,
//! `cache.go`). Skeleton: filled by the container builds task.

use std::sync::Arc;

use anyhow::bail;
use arc_swap::ArcSwap;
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
    /// Swappable: the egress proxy is set at startup, after the state is open.
    limits: ArcSwap<BuildLimits>,
}

impl DockerBuild {
    pub fn new(docker: Docker, limits: BuildLimits) -> DockerBuild {
        DockerBuild { docker, limits: ArcSwap::from_pointee(limits) }
    }

    /// The current limits and network.
    pub fn limits(&self) -> Arc<BuildLimits> {
        self.limits.load_full()
    }

    /// Sends the builds through the egress proxy at `proxy`, on `network`.
    pub fn set_egress(&self, network: &str, proxy: String) {
        let mut limits = BuildLimits::clone(&self.limits.load());
        (limits.network, limits.egress_proxy) = (Some(network.to_owned()), Some(proxy));
        self.limits.store(Arc::new(limits));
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
