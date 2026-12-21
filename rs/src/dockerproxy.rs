//! The least-privilege Docker API proxy the Compose helper talks to (Go's `internal/dockerproxy`).
//! Skeleton: filled by the Compose task.

use crate::docker::Docker;

pub struct Proxy {
    #[allow(dead_code)] // used by the Compose task
    docker: Docker,
    /// Host paths that can never be mounted (Dockfly's own data).
    pub protected: Vec<String>,
    /// Dockfly's shared network, which services may join to receive traffic.
    pub network: String,
}

impl Proxy {
    pub fn new(docker: Docker, protected: Vec<String>, network: String) -> Proxy {
        Proxy { docker, protected, network }
    }
}
