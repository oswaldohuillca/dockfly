//! The egress proxy builds reach the network through: it refuses internal addresses (Go's
//! `internal/egress`). Skeleton: filled by the container builds task.

use std::net::IpAddr;

use anyhow::bail;

use crate::docker::Docker;

/// The internal network of the builds.
pub const NETWORK: &str = "dockfly-build";
/// The network with internet access the proxy sits on.
pub const OUT_NETWORK: &str = "dockfly-egress";
/// The proxy's container.
pub const CONTAINER: &str = "dockfly-egress";
pub const PORT: &str = "3128";

/// Whether an address may be reached from a build.
pub fn public(_ip: IpAddr) -> bool {
    false
}

/// The proxy server (`dockfly egress`).
pub struct Proxy {}

/// Serves the proxy on `addr`.
pub async fn serve(_addr: &str) -> anyhow::Result<()> {
    bail!("the egress proxy is not available yet")
}

/// Prepares the build network and (re)creates the proxy container from `image`. Returns the proxy
/// URL.
pub async fn start(_docker: &Docker, _image: &str) -> anyhow::Result<String> {
    bail!("the egress proxy is not available yet")
}
