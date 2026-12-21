//! The HTTP server loop. `axum::serve` has no header-read timeout, so port 81 would be open to
//! slowloris; this is the Go `http.Server` with `ReadHeaderTimeout`.

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use axum::extract::connect_info::ConnectInfo;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;

pub const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the panel, the proxy and the streams (all at once) let their traffic finish. The
/// database still has to be closed before Docker's default stop timeout (10 s) kills us.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(8);

/// Raises the open files limit to the most the system allows, as Go's runtime does: the usual soft
/// limit (1024) is too low for a proxy.
pub fn raise_nofile_limit() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let limit = getrlimit(Resource::Nofile);
    if let Err(e) = setrlimit(Resource::Nofile, Rlimit { current: limit.maximum, maximum: limit.maximum }) {
        tracing::warn!("could not raise the open files limit: {e}");
    }
}

/// Serves `app` until `shutdown` completes, then waits up to `grace` for open connections.
/// A connection that doesn't deliver a request's headers within `header_timeout` (including an
/// idle keep-alive one, a stricter bound than Go's 2m idle timeout) is closed.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()>,
    header_timeout: Duration,
    grace: Duration,
) {
    let mut builder = Builder::new(TokioExecutor::new());
    builder.http1().timer(TokioTimer::new()).header_read_timeout(header_timeout);
    let graceful = GracefulShutdown::new();
    tokio::pin!(shutdown);
    loop {
        let (stream, peer) = tokio::select! {
            r = listener.accept() => match r {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
            _ = &mut shutdown => break,
        };
        // What `into_make_service_with_connect_info` does for each connection.
        let svc = TowerToHyperService::new(app.clone().layer(axum::Extension(ConnectInfo::<SocketAddr>(peer))));
        let conn = builder.serve_connection_with_upgrades(TokioIo::new(stream), svc).into_owned();
        let conn = graceful.watch(conn);
        tokio::spawn(async move {
            let _ = conn.await;
        });
    }
    if tokio::time::timeout(grace, graceful.shutdown()).await.is_err() {
        tracing::warn!("some connections were still open after {grace:?}; closing");
    }
}
