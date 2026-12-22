//! Connecting, Dockfly's own container, the container list and networks (Go's `client.go` and the
//! network half of `apps.go`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::Path;
use std::sync::Arc;

use bollard::{BollardRequest, ClientVersion};
use futures_util::future::BoxFuture;
use hyper_util::rt::TokioIo;
use bollard::models::{NetworkConnectRequest, NetworkCreateRequest, NetworkDisconnectRequest, PortSummaryTypeEnum};
use bollard::query_parameters::{ListContainersOptions, ListNetworksOptions};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncWrite};

use super::{Error, null_if_empty};

/// Go's client pins this version.
const API_VERSION: ClientVersion = ClientVersion { major_version: 1, minor_version: 44 };
/// bollard's timeout covers the response head only. Quick calls get Go's `http.Client` timeout;
/// the long ones (stop, wait, pull, build, logs, archives, exec) are bounded by their caller.
const SHORT_SECS: u64 = 15;
const LONG_SECS: u64 = 3600;

/// A connection to Docker's API. Cheap to clone.
#[derive(Clone)]
pub struct Docker {
    pub(super) short: bollard::Docker,
    pub(super) long: bollard::Docker,
    socket: Arc<str>,
    /// Opens a connection to the Docker API when it is not a local socket (the agent's tunnel).
    remote: Option<Dial>,
}

/// Opens one raw connection to a remote Docker API.
pub type Dial = Arc<dyn Fn() -> BoxFuture<'static, io::Result<Box<dyn AsyncReadWrite>>> + Send + Sync>;

/// A raw connection to the Docker API.
pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> AsyncReadWrite for T {}

/// What Dockfly needs to know about its own container.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SelfInfo {
    /// The image the container was created from, as named (a tag).
    pub image: String,
    /// That image's ID (`sha256:…`): what runs, whatever the tag points to now.
    pub image_id: String,
    /// IPs per network.
    pub ips: BTreeMap<String, String>,
    /// The host sources of its mounts (paths or volumes).
    pub mounts: Vec<String>,
}

/// A container as `GET /api/docker/containers` lists it, with Go's JSON.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: String,
    pub status: String,
    #[serde(serialize_with = "null_if_empty")]
    pub networks: Vec<String>,
    /// Exposed internal TCP ports.
    #[serde(serialize_with = "null_if_empty")]
    pub ports: Vec<u16>,
    /// Dockfly's own container.
    #[serde(rename = "self")]
    pub is_self: bool,
}

/// Inside Docker, the default hostname is the container's short ID.
pub fn hostname() -> Option<String> {
    let h = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    let h = h.trim();
    (!h.is_empty()).then(|| h.to_string())
}

impl Docker {
    /// Connects to the unix socket at `socket` (`unix://` optional) or to `tcp://host:port`.
    /// Fails when the socket file does not exist.
    pub fn connect(socket: &str) -> Result<Docker, Error> {
        let handle = |secs| match socket.starts_with("tcp://") {
            true => bollard::Docker::connect_with_http(socket, secs, &API_VERSION),
            false => bollard::Docker::connect_with_unix(socket, secs, &API_VERSION),
        };
        Ok(Docker { short: handle(SHORT_SECS)?, long: handle(LONG_SECS)?, socket: socket.into(), remote: None })
    }

    /// A Docker reached through `dial` (the tunnel to a remote server's agent). Every request opens
    /// its own connection, driven with upgrades so exec and attach work. `label` only names it.
    pub fn connect_remote(dial: Dial, label: &str) -> Result<Docker, Error> {
        let handle = |secs| {
            let dial = dial.clone();
            bollard::Docker::connect_with_custom_transport(
                move |req: BollardRequest| request_over(dial.clone(), req),
                Some("http://docker"),
                secs,
                &API_VERSION,
            )
        };
        Ok(Docker { short: handle(SHORT_SECS)?, long: handle(LONG_SECS)?, socket: label.into(), remote: Some(dial) })
    }

    fn unix_path(&self) -> Option<&str> {
        if self.remote.is_some() {
            return None;
        }
        (!self.socket.starts_with("tcp://")).then(|| self.socket.trim_start_matches("unix://"))
    }

    /// Opens a raw connection to the Docker API (for the Compose proxy).
    pub async fn dial(&self) -> io::Result<Box<dyn AsyncReadWrite>> {
        if let Some(dial) = &self.remote {
            return dial().await;
        }
        Ok(match self.unix_path() {
            Some(path) => Box::new(tokio::net::UnixStream::connect(path).await?),
            None => Box::new(tokio::net::TcpStream::connect(self.socket.trim_start_matches("tcp://")).await?),
        })
    }

    /// Whether Docker answers. A missing socket file is `false` without a request.
    pub async fn available(&self) -> bool {
        // A remote Docker has no socket file to look for.
        if let Some(path) = self.unix_path()
            && !Path::new(path).exists()
        {
            return false;
        }
        self.short.ping().await.is_ok()
    }

    async fn inspect_self(&self) -> Option<bollard::models::ContainerInspectResponse> {
        self.short.inspect_container(&hostname()?, None).await.ok()
    }

    /// Inspects Dockfly's container; `None` when it does not run in Docker.
    pub async fn self_info(&self) -> Option<SelfInfo> {
        let raw = self.inspect_self().await?;
        let ips = networks(raw.network_settings.as_ref())
            .map(|(n, e)| (n.clone(), e.ip_address.clone().unwrap_or_default()))
            .collect();
        let mounts = raw.mounts.unwrap_or_default().into_iter().filter_map(|m| m.source.filter(|s| !s.is_empty())).collect();
        let image = raw.config.and_then(|c| c.image).unwrap_or_default();
        Some(SelfInfo { image, image_id: raw.image.unwrap_or_default(), ips, mounts })
    }

    /// The networks of Dockfly's container, sorted.
    pub async fn self_networks(&self) -> Result<Vec<String>, Error> {
        let host = hostname().ok_or_else(|| Error::Other("unknown hostname".into()))?;
        let raw = self.short.inspect_container(&host, None).await?;
        let mut nets: Vec<String> = networks(raw.network_settings.as_ref()).map(|(n, _)| n.clone()).collect();
        nets.sort();
        Ok(nets)
    }

    /// The ports Dockfly's container publishes on the host (`5432/tcp`…); `None` outside Docker.
    pub async fn self_published_ports(&self) -> Option<HashSet<String>> {
        let raw = self.inspect_self().await?;
        let bindings = raw.host_config.and_then(|h| h.port_bindings).unwrap_or_default();
        Some(bindings.into_iter().filter(|(_, b)| b.as_ref().is_some_and(|b| !b.is_empty())).map(|(p, _)| p).collect())
    }

    /// Every container, sorted by name.
    pub async fn list_containers(&self) -> Result<Vec<Container>, Error> {
        let raw = self.short.list_containers(Some(ListContainersOptions { all: true, ..Default::default() })).await?;
        let me = hostname();
        let mut out: Vec<Container> = raw
            .into_iter()
            .map(|r| {
                let id = r.id.unwrap_or_default();
                let mut networks: Vec<String> = r.network_settings.and_then(|n| n.networks).unwrap_or_default().into_keys().collect();
                networks.sort();
                let mut ports: Vec<u16> = r
                    .ports
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|p| p.typ == Some(PortSummaryTypeEnum::TCP))
                    .map(|p| p.private_port)
                    .collect();
                ports.sort();
                ports.dedup();
                Container {
                    is_self: me.as_deref().is_some_and(|h| id.starts_with(h)),
                    id: id.get(..12).unwrap_or(&id).to_string(),
                    name: r.names.unwrap_or_default().first().map(|n| n.trim_start_matches('/').to_string()).unwrap_or_default(),
                    image: r.image.unwrap_or_default(),
                    state: r.state.map(|s| s.to_string()).unwrap_or_default(),
                    status: r.status.unwrap_or_default(),
                    networks,
                    ports,
                }
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Creates the network if it does not exist and attaches Dockfly's container to it. `true` when
    /// it had to be attached now (`false` when it already was, or outside a container).
    pub async fn ensure_self_network(&self, network: &str) -> Result<bool, Error> {
        self.create_network(network).await?;
        let nets = match self.self_networks().await {
            Ok(nets) if !nets.is_empty() => nets,
            _ => return Ok(false), // Dockfly does not run in a container (development)
        };
        if nets.iter().any(|n| n == network) {
            return Ok(false);
        }
        self.connect_network(network, &hostname().unwrap_or_default()).await?;
        Ok(true)
    }

    /// Creates a bridge network. It already existing is not an error.
    pub async fn create_network(&self, name: &str) -> Result<(), Error> {
        let req = NetworkCreateRequest { name: name.into(), ..Default::default() };
        match self.short.create_network(req).await.map_err(Error::from) {
            Err(e) if e.status() == Some(409) => Ok(()),
            r => r.map(|_| ()),
        }
    }

    /// Creates a labelled network with no route out to the internet or the host. It already
    /// existing is an error (409), as in Go: the caller decides.
    pub async fn create_internal_network(&self, name: &str, labels: HashMap<String, String>) -> Result<(), Error> {
        let req = NetworkCreateRequest { name: name.into(), internal: Some(true), labels: Some(labels), ..Default::default() };
        self.short.create_network(req).await?;
        Ok(())
    }

    /// Attaches a container to a network. Already attached is not an error.
    pub async fn connect_network(&self, network: &str, container: &str) -> Result<(), Error> {
        let req = NetworkConnectRequest { container: container.into(), ..Default::default() };
        match self.short.connect_network(network, req).await.map_err(Error::from) {
            Err(Error::Api { status: 403, message }) if message.contains("already exists") => Ok(()),
            r => r,
        }
    }

    /// Takes a container out of a network; not being in it is not an error.
    pub async fn disconnect_network(&self, network: &str, container: &str) -> Result<(), Error> {
        let req = NetworkDisconnectRequest { container: container.into(), force: Some(true) };
        match self.short.disconnect_network(network, req).await.map_err(Error::from) {
            Err(e) if matches!(e.status(), Some(403 | 404)) => Ok(()),
            r => r,
        }
    }

    /// Deletes a network; it not existing is not an error.
    pub async fn remove_network(&self, network: &str) -> Result<(), Error> {
        match self.short.remove_network(network).await.map_err(Error::from) {
            Err(e) if e.is_not_found() => Ok(()),
            r => r,
        }
    }

    /// The names of the networks carrying a label (`key` or `key=value`).
    pub async fn networks_with_label(&self, label: &str) -> Result<Vec<String>, Error> {
        let filters = HashMap::from([("label".to_string(), vec![label.to_string()])]);
        let raw = self.short.list_networks(Some(ListNetworksOptions { filters: Some(filters) })).await?;
        Ok(raw.into_iter().map(|n| n.name.unwrap_or_default()).collect())
    }

    /// A container's IP on a network.
    pub async fn container_ip(&self, container: &str, network: &str) -> Result<String, Error> {
        let raw = self.short.inspect_container(container, None).await?;
        networks(raw.network_settings.as_ref())
            .find(|(n, _)| *n == network)
            .and_then(|(_, e)| e.ip_address.clone())
            .filter(|ip| !ip.is_empty())
            .ok_or_else(|| Error::Other(format!("container {container} has no IP on network {network}")))
    }
}

/// Sends one request over a fresh connection. The connection ends with the response (or, for an
/// upgrade, with the hijacked stream), so nothing is pooled.
async fn request_over(dial: Dial, req: BollardRequest) -> Result<hyper::Response<hyper::body::Incoming>, bollard::errors::Error> {
    use bollard::errors::Error as B;
    let io_err = |e: io::Error| B::IOError { err: e };
    let conn = dial().await.map_err(io_err)?;
    let (mut parts, body) = req.into_parts();
    // HTTP/1 wants the origin form and a Host; bollard gives an absolute URI.
    let target = parts.uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    parts.uri = target.parse::<hyper::Uri>().map_err(|e| B::InvalidURIError { err: e.into() })?;
    parts.headers.entry(hyper::header::HOST).or_insert(hyper::header::HeaderValue::from_static("docker"));
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(conn)).await?;
    tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    });
    sender.ready().await?;
    Ok(sender.send_request(hyper::Request::from_parts(parts, body)).await?)
}

/// The networks of an inspected container.
pub(super) fn networks(
    settings: Option<&bollard::models::NetworkSettings>,
) -> impl Iterator<Item = (&String, &bollard::models::EndpointSettings)> {
    settings.and_then(|s| s.networks.as_ref()).into_iter().flatten()
}
