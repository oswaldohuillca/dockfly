//! Connects the panel with the agents on remote servers without opening any port on them: the
//! agent keeps a control channel open towards the panel and, when the panel needs the server's
//! Docker or the agent API, it asks the agent to open a data connection, which the agent also
//! initiates. The bytes are Go's, so a Go agent works with this panel and the other way round.

mod agent;
mod hub;

use serde::{Deserialize, Serialize};
use std::time::Duration;

pub use agent::{Agent, Opener, Targets};
pub use hub::{Conn, DialError, Hub, Info};

/// The Docker socket of the remote server.
pub const TARGET_DOCKER: &str = "docker";
/// The agent's own HTTP API.
pub const TARGET_AGENT: &str = "agent";
/// The metrics of Go's Traefik; the Rust agent does not offer it and nothing asks for it.
pub const TARGET_METRICS: &str = "metrics";
/// The `Upgrade` value of the data connections.
pub const PROTOCOL: &str = "dockfly-tunnel";
/// How often the panel writes on the control channel, so proxies and NAT keep it open.
pub const KEEPALIVE: Duration = Duration::from_secs(20);

/// One JSON line of the control channel; empty fields are omitted, key order as Go's.
#[derive(Serialize, Deserialize, Default)]
pub(crate) struct Message {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub open: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ping: bool,
}
