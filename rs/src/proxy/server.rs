// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
// Adapted from Temps (github.com/gotempsh/temps), MIT OR Apache-2.0.

//! The proxy's listeners and lifecycle: one Pingora server on its own thread, with the
//! plain and the TLS entrypoints. The bootstrap, the shutdown bridge, the TLS settings and
//! the bind check come from Temps' `server.rs`.

use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use pingora::listeners::tls::TlsSettings;
use pingora::listeners::TcpSocketOptions;
use pingora::server::configuration::ServerConf;
use pingora::server::{
    ListenFds, RunArgs, Server, ShutdownSignal, ShutdownSignalWatch, ShutdownWatch,
};
use pingora::protocols::TcpKeepalive;
use pingora::services::Service;
use pingora::services::listening::Service as ListeningService;
use serde::Serialize;
use tokio::sync::{oneshot, watch};

use super::idle::{IdleGuard, TagConnection};
use super::service::{DockflyProxy, ProxyShared};
use crate::store::go_time::GoTime;

/// The part of a shutdown kept for Pingora to stop once the requests are drained.
const STOP_MARGIN: Duration = Duration::from_millis(500);
/// How long `start` waits for Pingora to report a listener it could not bind.
const BIND_WAIT: Duration = Duration::from_millis(200);

/// The proxy's state as `/api/status` shows it (Go's Traefik `Status`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ProxyStatus {
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<GoTime>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub last_error: String,
}

pub struct ProxyHandle {
    status: Arc<Mutex<ProxyStatus>>,
    stop: Option<watch::Sender<bool>>,
    stopped: Option<oneshot::Receiver<()>>,
    drain: Duration,
}

impl ProxyHandle {
    pub fn status(&self) -> ProxyStatus {
        self.status.lock().expect("proxy status lock").clone()
    }

    /// Stops accepting once the requests in flight are done; returns within
    /// `Timeouts::drain` even if they or Pingora take longer.
    pub async fn shutdown(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(true);
        }
        if let Some(stopped) = self.stopped.take() {
            let _ = tokio::time::timeout(self.drain, stopped).await;
        }
    }
}

/// Starts the proxy on `http_addr` (plain) and `https_addr` (TLS). A port that cannot be
/// bound is not an error: the status says why and the panel keeps serving.
pub fn start(
    http_addr: &str,
    https_addr: &str,
    shared: ProxyShared,
) -> anyhow::Result<ProxyHandle> {
    let timeouts = shared.timeouts;
    let status = Arc::new(Mutex::new(ProxyStatus::default()));
    let (http_addr, https_addr) = (listen_addr(http_addr), listen_addr(https_addr));
    // Pingora panics inside a task it never joins when it cannot bind, so check first,
    // holding both at once in case they are the same address.
    let bound = bind_or_report(&http_addr, "DOCKFLY_HTTP_ADDR")
        .and_then(|a| Ok((a, bind_or_report(&https_addr, "DOCKFLY_HTTPS_ADDR")?)));
    if let Err(e) = bound {
        tracing::error!("{e:#}");
        status.lock().expect("proxy status lock").last_error = format!("{e:#}");
        return Ok(ProxyHandle {
            status,
            stop: None,
            stopped: None,
            drain: timeouts.drain,
        });
    }
    drop(bound);

    let tls = public_tls_settings(&shared)?;
    let (stop, stop_rx) = watch::channel(false);
    let (stopped_tx, stopped) = oneshot::channel();
    let in_flight = Arc::new(AtomicUsize::new(0));
    let conf = ServerConf {
        threads: std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(4),
        // The drain happens in `ShutdownBridge` (it can stop early), not in a fixed sleep.
        grace_period_seconds: Some(0),
        graceful_shutdown_timeout_seconds: Some(1),
        ..ServerConf::default()
    };
    let bridge = ShutdownBridge {
        stop: stop_rx,
        in_flight: in_flight.clone(),
        drain: timeouts.drain.saturating_sub(STOP_MARGIN),
    };
    let thread_status = status.clone();
    let (failed_tx, failed) = std::sync::mpsc::channel();
    let report = ReportPanic {
        inner: None,
        status: status.clone(),
        failed: failed_tx,
    };
    *status.lock().expect("proxy status lock") = ProxyStatus {
        running: true,
        started_at: Some(GoTime::now()),
        last_error: String::new(),
    };
    std::thread::Builder::new()
        .name("proxy".into())
        .spawn(move || {
            let mut server = Server::new_with_opt_and_conf(None, conf);
            server.bootstrap();
            let proxy = DockflyProxy::new(shared, in_flight);
            let proxy = pingora::proxy::http_proxy(&server.configuration, proxy);
            let app = IdleGuard::new(proxy, timeouts.idle);
            let mut svc = ListeningService::new("Dockfly proxy".into(), app);
            svc.add_tcp_with_settings(&http_addr, sock_opts(&http_addr));
            svc.add_tls_with_settings(&https_addr, Some(sock_opts(&https_addr)), tls);
            server.add_service(ReportPanic {
                inner: Some(svc),
                ..report
            });
            server.run(RunArgs {
                shutdown_signal: Box::new(bridge),
            });
            thread_status.lock().expect("proxy status lock").running = false;
            let _ = stopped_tx.send(());
        })?;
    // Another process can still take a port between the check and Pingora's bind; then
    // `ReportPanic` sets the status. Pingora binds right away, so a short wait shows it.
    let _ = failed.recv_timeout(BIND_WAIT);
    Ok(ProxyHandle {
        status,
        stop: Some(stop),
        stopped: Some(stopped),
        drain: timeouts.drain,
    })
}

/// Pingora's listening service, whose failure to bind (a panic in a task nobody joins) is
/// reported in the status instead of lost. Temps' `ExitOnPanic`, without the exit.
struct ReportPanic<S> {
    inner: Option<S>,
    status: Arc<Mutex<ProxyStatus>>,
    failed: std::sync::mpsc::Sender<String>,
}

#[async_trait]
impl<S: Service + 'static> Service for ReportPanic<S> {
    async fn start_service(
        &mut self,
        fds: Option<ListenFds>,
        shutdown: ShutdownWatch,
        listeners_per_fd: usize,
    ) {
        let Some(mut inner) = self.inner.take() else {
            return;
        };
        let task =
            tokio::spawn(async move { inner.start_service(fds, shutdown, listeners_per_fd).await });
        let Err(e) = task.await else { return };
        let Ok(panic) = e.try_into_panic() else {
            return;
        };
        let msg = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        let msg = format!("Cannot start the proxy: {msg}");
        tracing::error!("{msg}");
        let mut status = self.status.lock().expect("proxy status lock");
        *status = ProxyStatus {
            running: false,
            started_at: None,
            last_error: msg.clone(),
        };
        let _ = self.failed.send(msg);
    }

    fn name(&self) -> &str {
        "Dockfly proxy"
    }
}

/// Go's `:80` means every interface; `[::]` covers IPv4 too where the host has IPv6.
pub(crate) fn listen_addr(addr: &str) -> String {
    match addr.strip_prefix(':') {
        Some(port) if std::net::TcpListener::bind(("::", 0)).is_ok() => format!("[::]:{port}"),
        Some(port) => format!("0.0.0.0:{port}"),
        None => addr.to_string(),
    }
}

/// Keepalive, so clients that vanish are noticed (Traefik's 3 minute period, giving up after
/// 5 more probes). A `[::]` listener also takes IPv4, as Go's `:80` does (the option fails on IPv4
/// sockets).
fn sock_opts(addr: &str) -> TcpSocketOptions {
    let mut sock = TcpSocketOptions::default();
    sock.tcp_keepalive = Some(TcpKeepalive {
        idle: Duration::from_secs(180),
        interval: Duration::from_secs(15),
        count: 5,
        user_timeout: Duration::ZERO, // the system's default
    });
    if addr.starts_with('[') {
        sock.ipv6_only = Some(false);
    }
    sock
}

/// Binds like the proxy's listeners: `[::]` takes IPv4 too, whatever the system's default is.
pub(crate) async fn bind(addr: &str) -> std::io::Result<tokio::net::TcpListener> {
    if !addr.starts_with('[') {
        return tokio::net::TcpListener::bind(addr).await;
    }
    let socket = tokio::net::TcpSocket::new_v6()?;
    socket.set_reuseaddr(true)?;
    set_only_v6(&socket, false)?;
    socket.bind(addr.parse().map_err(std::io::Error::other)?)?;
    socket.listen(1024)
}

fn set_only_v6(socket: &tokio::net::TcpSocket, only: bool) -> std::io::Result<()> {
    let value = libc::c_int::from(only);
    // SAFETY: the descriptor is open and `value` outlives the call, which only reads it.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IPV6,
            libc::IPV6_V6ONLY,
            (&raw const value).cast(),
            size_of_val(&value) as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn bind_or_report(address: &str, env_var: &str) -> anyhow::Result<std::net::TcpListener> {
    std::net::TcpListener::bind(address).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            anyhow::anyhow!(
                "Cannot start the proxy: not permitted to bind to {address}: {e}. Ports below 1024 \
                 need root or CAP_NET_BIND_SERVICE; or set {env_var} to a port >= 1024 and restart."
            )
        } else {
            anyhow::anyhow!(
                "Cannot start the proxy: failed to bind to {address}: {e}. Another process is \
                 probably listening on it (`ss -ltnp`); stop it or set {env_var}, then restart."
            )
        }
    })
}

/// The HTTPS listener: the certificate is picked per handshake by SNI, HTTP/2 via ALPN.
fn public_tls_settings(shared: &ProxyShared) -> anyhow::Result<TlsSettings> {
    let mut tls = TlsSettings::with_callbacks(Box::new(TagConnection))
        .map_err(|e| anyhow::anyhow!("TLS settings: {e}"))?;
    tls.set_cert_resolver(shared.certs.clone());
    tls.enable_h2();
    Ok(tls)
}

/// Feeds `ProxyHandle::shutdown` to Pingora, after the requests in flight are done.
struct ShutdownBridge {
    stop: watch::Receiver<bool>,
    in_flight: Arc<AtomicUsize>,
    drain: Duration,
}

#[async_trait]
impl ShutdownSignalWatch for ShutdownBridge {
    async fn recv(&self) -> ShutdownSignal {
        // A dropped handle stops the proxy too.
        let _ = self.stop.clone().wait_for(|stop| *stop).await;
        // Pingora drops every task once the runtimes shut down, so drain before that.
        let deadline = Instant::now() + self.drain;
        while self.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        ShutdownSignal::GracefulTerminate
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpSocket, TcpStream};

    #[tokio::test]
    async fn every_interface_includes_ipv4() {
        let addr = listen_addr(":0");
        let l = bind(&addr).await.unwrap();
        let port = l.local_addr().unwrap().port();
        TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        if !addr.starts_with('[') {
            return; // no IPv6 here
        }
        // Where the system defaults to IPv6 only, the option is what lets IPv4 in.
        for (only, ipv4) in [(true, false), (false, true)] {
            let socket = TcpSocket::new_v6().unwrap();
            set_only_v6(&socket, true).unwrap();
            set_only_v6(&socket, only).unwrap();
            socket.bind("[::]:0".parse().unwrap()).unwrap();
            let l = socket.listen(1).unwrap();
            let port = l.local_addr().unwrap().port();
            assert_eq!(TcpStream::connect(("127.0.0.1", port)).await.is_ok(), ipv4, "only={only}");
        }
    }
}
