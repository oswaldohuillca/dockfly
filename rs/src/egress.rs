//! Gives builds access to the internet, and only to the internet (Go's `internal/egress`).
//!
//! Build containers run on an internal Docker network (with no route out) and reach the outside
//! through an HTTP proxy that runs in its own container on that network. The proxy only connects
//! to public addresses: a build script cannot read the cloud credentials (169.254.169.254), nor
//! reach the host, the local network or other containers.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::Context;
use http_body_util::{Either, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode, Uri};
use hyper_util::rt::{TokioIo, TokioTimer};
use ipnet::IpNet;
use tokio::net::{TcpListener, TcpStream};

use crate::docker::{ContainerSpec, Docker, SelfInfo};

/// The internal network of the builds.
pub const NETWORK: &str = "dockfly-build";
/// The network with internet access the proxy sits on.
pub const OUT_NETWORK: &str = "dockfly-egress";
/// The proxy's container.
pub const CONTAINER: &str = "dockfly-egress";
/// The proxy's port inside the build network.
pub const PORT: &str = "3128";

const DIAL_TIMEOUT: Duration = Duration::from_secs(30);
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(120);
const NOT_PUBLIC: &str = "destination not allowed: builds can only connect to the internet";

/// The ranges that are not the internet even though Go does not mark them as private.
static BLOCKED: LazyLock<Vec<IpNet>> = LazyLock::new(|| {
    [
        "0.0.0.0/8",
        "100.64.0.0/10", // CGNAT (and Alibaba Cloud metadata)
        "192.0.0.0/24",
        "192.0.2.0/24",
        "198.18.0.0/15",
        "198.51.100.0/24",
        "203.0.113.0/24",
        "240.0.0.0/4",
        "64:ff9b::/96",   // NAT64: may wrap a private IPv4
        "64:ff9b:1::/48", // local NAT64
        "2002::/16",      // 6to4: same
        "2001:db8::/32",
        "100::/64",
    ]
    .iter()
    .map(|n| n.parse().expect("a valid range"))
    .collect()
});

/// Whether `ip` is an internet address (Go's `Public`).
pub fn public(ip: IpAddr) -> bool {
    let ip = ip.to_canonical(); // ::ffff:10.0.0.1 is 10.0.0.1
    // Go's `IsGlobalUnicast() && !IsPrivate()`: no loopback, link-local, multicast, unspecified,
    // broadcast or private address.
    let global_unicast = match ip {
        IpAddr::V4(v4) => {
            !(v4.is_unspecified() || v4.is_broadcast() || v4.is_loopback() || v4.is_multicast() || v4.is_link_local() || v4.is_private())
        }
        IpAddr::V6(v6) => {
            !(v6.is_unspecified() || v6.is_loopback() || v6.is_multicast() || v6.is_unicast_link_local() || v6.is_unique_local())
        }
    };
    global_unicast && !BLOCKED.iter().any(|net| net.contains(&ip))
}

/// A connection the proxy refused to open: the address is not on the internet.
#[derive(Debug)]
pub struct Denied(SocketAddr);

impl fmt::Display for Denied {
    // Go's `net.OpError` around `fmt.Errorf("%s: %w", address, errNotPublic)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "dial tcp {0}: {0}: {NOT_PUBLIC}", self.0)
    }
}

impl std::error::Error for Denied {}

fn is_denied(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<Denied>())
}

/// Connects to `host_port` if it is on the internet. The name is resolved first and each answer
/// is checked right before connecting to it, so a DNS that answers with an internal IP does not
/// get through either. A refusal is an error carrying `Denied`.
pub async fn dial(host_port: &str) -> io::Result<TcpStream> {
    dial_with(host_port, public).await
}

async fn dial_with(host_port: &str, allow: fn(IpAddr) -> bool) -> io::Result<TcpStream> {
    let dial = async {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host(host_port).await?.collect();
        connect_checked(&addrs, allow).await
    };
    match tokio::time::timeout(DIAL_TIMEOUT, dial).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, format!("dial tcp {host_port}: i/o timeout"))),
    }
}

/// Tries each address in turn, as Go's dialer, and returns the first error when none works.
async fn connect_checked(addrs: &[SocketAddr], allow: fn(IpAddr) -> bool) -> io::Result<TcpStream> {
    let mut first = None;
    for &addr in addrs {
        let attempt = match allow(addr.ip()) {
            // Always to the checked address, never to the name.
            true => TcpStream::connect(addr).await.map_err(|e| io::Error::new(e.kind(), format!("dial tcp {addr}: {e}"))),
            false => Err(io::Error::new(io::ErrorKind::PermissionDenied, Denied(addr))),
        };
        match attempt {
            Ok(stream) => return Ok(stream),
            Err(e) => {
                first.get_or_insert(e);
            }
        }
    }
    Err(first.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no addresses to connect to")))
}

type Body = Either<Incoming, Full<Bytes>>;

/// An outbound HTTP proxy: CONNECT tunnels (HTTPS, git…) and absolute `http://` requests.
#[derive(Clone, Copy)]
pub struct Proxy {
    allow: fn(IpAddr) -> bool,
}

impl Default for Proxy {
    fn default() -> Proxy {
        Proxy { allow: public }
    }
}

impl Proxy {
    /// A proxy that connects to the addresses `allow` accepts (Go's `allow`, which tests override).
    pub fn allowing(allow: fn(IpAddr) -> bool) -> Proxy {
        Proxy { allow }
    }

    /// Serves the proxy on `listener`, forever.
    pub async fn run(self, listener: TcpListener) {
        let mut http = hyper::server::conn::http1::Builder::new();
        // It also closes a keep-alive connection idle that long: stricter than Go's 1 min idle timeout.
        http.timer(TokioTimer::new()).header_read_timeout(HEADER_TIMEOUT);
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let service = hyper::service::service_fn(move |req| async move { Ok::<_, Infallible>(self.handle(req).await) });
            let conn = http.serve_connection(TokioIo::new(stream), service).with_upgrades();
            tokio::spawn(async move {
                let _ = conn.await;
            });
        }
    }

    async fn handle(self, req: Request<Incoming>) -> Response<Body> {
        if req.method() == Method::CONNECT {
            return self.tunnel(req).await;
        }
        let Some(authority) = req.uri().authority().filter(|_| req.uri().scheme_str() == Some("http")).cloned() else {
            return text(StatusCode::BAD_REQUEST, "this is a proxy: use CONNECT or an absolute http:// URL");
        };
        let host = authority.as_str().rsplit('@').next().unwrap_or_default().to_string();
        let host_port = format!("{}:{}", authority.host(), authority.port_u16().unwrap_or(80));
        match self.forward(req, &host, &host_port).await {
            Ok(resp) => resp,
            Err(e) => deny(&host, &e),
        }
    }

    async fn tunnel(self, mut req: Request<Incoming>) -> Response<Body> {
        let host = req.uri().authority().map(|a| a.to_string()).unwrap_or_default();
        let mut up = match dial_with(&host, self.allow).await {
            Ok(up) => up,
            Err(e) => return deny(&host, &e),
        };
        let upgrade = hyper::upgrade::on(&mut req);
        tokio::spawn(async move {
            // Whatever the client sent after the CONNECT header comes first out of `down`.
            let Ok(down) = upgrade.await else { return };
            // Each direction closes the other's write side when it ends (half-close).
            let _ = tokio::io::copy_bidirectional(&mut TokioIo::new(down), &mut up).await;
        });
        Response::new(Either::Right(Full::default()))
    }

    /// Sends the request to `host_port` over a connection of its own (Go's reverse proxy).
    async fn forward(self, mut req: Request<Incoming>, host: &str, host_port: &str) -> io::Result<Response<Body>> {
        let stream = dial_with(host_port, self.allow).await?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.map_err(io::Error::other)?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let path = req.uri().path_and_query().cloned().unwrap_or_else(|| "/".parse().expect("a valid path"));
        *req.uri_mut() = Uri::from(path);
        strip_hop_by_hop(req.headers_mut());
        for h in ["x-forwarded-for", "x-forwarded-host", "x-forwarded-proto"] {
            req.headers_mut().remove(h);
        }
        let host = HeaderValue::from_str(host).map_err(io::Error::other)?;
        req.headers_mut().insert(header::HOST, host);
        let mut resp = match tokio::time::timeout(RESPONSE_HEADER_TIMEOUT, sender.send_request(req)).await {
            Ok(resp) => resp.map_err(io::Error::other)?,
            Err(_) => return Err(io::Error::new(io::ErrorKind::TimedOut, "net/http: timeout awaiting response headers")),
        };
        strip_hop_by_hop(resp.headers_mut());
        Ok(resp.map(Either::Left))
    }
}

/// Removes the headers that only concern one hop, as Go's reverse proxy.
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for h in [
        "connection",
        "proxy-connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(h);
    }
}

/// 403 for a refused destination, 502 for any other failure, with the error's text.
fn deny(host: &str, e: &io::Error) -> Response<Body> {
    if is_denied(e) {
        tracing::warn!(destination = host, "build: connection blocked");
        return text(StatusCode::FORBIDDEN, &e.to_string());
    }
    text(StatusCode::BAD_GATEWAY, &e.to_string())
}

/// Go's `http.Error`.
fn text(status: StatusCode, message: &str) -> Response<Body> {
    let mut resp = Response::new(Either::Right(Full::new(Bytes::from(format!("{message}\n")))));
    *resp.status_mut() = status;
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    resp
}

/// Serves the proxy on `addr` (the `dockfly egress` subcommand). Returns only if it cannot listen.
pub async fn serve(addr: &str) -> anyhow::Result<()> {
    let listener = TcpListener::bind(addr).await.with_context(|| format!("listening on {addr}"))?;
    Proxy::default().run(listener).await;
    Ok(())
}

/// Prepares the build network and (re)creates the proxy container, with Dockfly's image,
/// straddling that network and one with internet access. Dockfly does not join the build network:
/// that way builds cannot reach the panel or the proxy over a private IP. Returns the proxy URL.
///
/// The image is taken by ID, not by tag: a tag can be replaced on this host (a Compose project's
/// build, say), the ID of the image Dockfly runs cannot.
pub async fn start(docker: &Docker, me: &SelfInfo) -> anyhow::Result<String> {
    if me.image_id.is_empty() {
        anyhow::bail!("Docker gave no image ID for Dockfly's container");
    }
    let labels = HashMap::from([("dockfly.role".to_string(), "build".to_string())]);
    match docker.create_internal_network(NETWORK, labels).await {
        Err(e) if e.status() != Some(409) => return Err(e).with_context(|| format!("creating the {NETWORK} network")),
        _ => {}
    }
    docker.create_network(OUT_NETWORK).await.with_context(|| format!("creating the {OUT_NETWORK} network"))?;
    // Recreated on every startup, so that it runs the current Dockfly version.
    docker.remove_container(CONTAINER).await?;
    let spec = ContainerSpec {
        name: CONTAINER.into(),
        image: me.image_id.clone(),
        cmd: vec!["egress".into()],
        user: "65534:65534".into(),
        labels: HashMap::from([("dockfly.role".to_string(), "egress".to_string())]),
        memory_mb: 256,
        cpus: 1.0,
        pids_limit: 256,
        network: OUT_NETWORK.into(),
        restart: "unless-stopped".into(),
        read_only: true,
        no_healthcheck: true,
        ..Default::default()
    };
    let id = docker.create_container(&spec).await.with_context(|| format!("creating the {CONTAINER} container"))?;
    docker.connect_network(NETWORK, &id).await.with_context(|| format!("connecting {CONTAINER} to {NETWORK}"))?;
    docker.start_container(&id).await.with_context(|| format!("starting {CONTAINER}"))?;
    // By name: Docker's DNS resolves it inside the build network even if its IP changes.
    Ok(format!("http://{CONTAINER}:{PORT}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_ports_go() {
        let cases = [
            ("1.1.1.1", true),
            ("140.82.112.3", true),
            ("2606:4700::1111", true),
            ("169.254.169.254", false),
            ("127.0.0.1", false),
            ("10.0.0.5", false),
            ("172.17.0.1", false),
            ("192.168.1.1", false),
            ("100.100.100.200", false),
            ("0.0.0.0", false),
            ("255.255.255.255", false),
            ("::1", false),
            ("fd00:ec2::254", false),
            ("fe80::1", false),
            ("::ffff:10.0.0.1", false),
            ("::ffff:169.254.169.254", false),
            ("::ffff:1.1.1.1", true),
            ("64:ff9b::a00:1", false),
            ("2002:a00:1::", false),
            ("224.0.0.1", false),
            ("::", false),
            ("ff02::1", false),
            // Every range of Go's `blocked`.
            ("0.1.2.3", false),
            ("100.64.0.1", false),
            ("192.0.0.1", false),
            ("192.0.2.1", false),
            ("198.18.0.1", false),
            ("198.19.255.1", false),
            ("198.51.100.1", false),
            ("203.0.113.1", false),
            ("240.0.0.1", false),
            ("64:ff9b:1::1", false),
            ("2002::1", false),
            ("2001:db8::1", false),
            ("100::1", false),
            // Right outside them.
            ("100.128.0.1", true),
            ("198.20.0.1", true),
        ];
        for (ip, want) in cases {
            assert_eq!(public(ip.parse().unwrap()), want, "{ip}");
        }
    }

    #[tokio::test]
    async fn dns_answers_are_checked_per_address() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let internal: SocketAddr = format!("10.0.0.1:{port}").parse().unwrap();
        let reachable: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        // Loopback stands in for the internet here: it is the only address a test can listen on.
        let allow: fn(IpAddr) -> bool = |ip| ip.is_loopback();

        let stream = connect_checked(&[internal, reachable], allow).await.unwrap();
        assert_eq!(stream.peer_addr().unwrap(), reachable);

        let e = connect_checked(&[internal], allow).await.unwrap_err();
        assert!(is_denied(&e), "{e}");
        assert_eq!(e.to_string(), format!("dial tcp {internal}: {internal}: {NOT_PUBLIC}"));

        // A literal goes through the same check.
        let e = dial(&reachable.to_string()).await.unwrap_err();
        assert!(is_denied(&e), "{e}");
    }
}
