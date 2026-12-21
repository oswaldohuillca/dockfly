//! Closes downstream connections nobody is using, so they can't exhaust the file descriptors.
//! Pingora 0.9.1 leaves three gaps: a kept-alive HTTP/1 connection may idle for ever, headers may
//! drip in for ever, and an HTTP/2 connection may never send its preface.

use std::cell::Cell;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use pingora::apps::{HttpServerApp, HttpServerOptions, ReusedHttpStream, ServerApp};
use pingora::listeners::{ALPN, TlsAccept};
use pingora::protocols::Stream;
use pingora::protocols::http::ServerSession;
use pingora::protocols::http::v2::server::H2Options;
use pingora::protocols::tls::TlsRef;
use pingora::proxy::HttpProxy;
use pingora::server::ShutdownWatch;
use std::any::Any;

use super::service::DockflyProxy;

tokio::task_local! {
    /// Whether this HTTP/1 request's headers have arrived.
    static HEADERS_READ: Cell<bool>;
}

/// Called once a request's headers are read (`new_ctx`).
pub fn headers_read() {
    // Not set for HTTP/2, whose streams run in their own tasks.
    let _ = HEADERS_READ.try_with(|r| r.set(true));
}

/// Set on a TLS connection once an HTTP/2 stream has arrived.
struct SawStream(AtomicBool);

/// Tags each TLS connection; its certificate comes from the resolver.
pub struct TagConnection;

#[async_trait]
impl TlsAccept for TagConnection {
    async fn handshake_complete_callback(&self, _: &TlsRef) -> Option<Arc<dyn Any + Send + Sync>> {
        Some(Arc::new(SawStream(AtomicBool::new(false))))
    }
}

/// The proxy, bounding each HTTP/1 request's wait for headers (keep-alive idling included).
struct Requests {
    proxy: Arc<HttpProxy<DockflyProxy>>,
    idle: Duration,
}

#[async_trait]
impl HttpServerApp for Requests {
    async fn process_new_http(self: &Arc<Self>, session: ServerSession, shutdown: &ShutdownWatch) -> Option<ReusedHttpStream> {
        if session.as_http1().is_none() {
            if let Some(saw) = session.digest().and_then(|d| d.ssl_digest.as_ref()?.extension.get::<SawStream>()) {
                saw.0.store(true, Ordering::Relaxed);
            }
            return self.proxy.process_new_http(session, shutdown).await;
        }
        let request = self.proxy.process_new_http(session, shutdown);
        HEADERS_READ.scope(Cell::new(false), unless_idle(request, self.idle, || HEADERS_READ.with(Cell::get))).await
    }

    fn h2_options(&self) -> Option<H2Options> {
        self.proxy.h2_options()
    }

    fn server_options(&self) -> Option<&HttpServerOptions> {
        self.proxy.server_options()
    }

    async fn http_cleanup(&self) {
        self.proxy.http_cleanup().await;
    }
}

/// The listeners' app: `Requests`, bounding also an HTTP/2 connection's wait for its first stream
/// (Pingora's own idle timeout starts after the preface).
pub struct IdleGuard(Arc<Requests>);

impl IdleGuard {
    pub fn new(mut proxy: HttpProxy<DockflyProxy>, idle: Duration) -> IdleGuard {
        let mut options = HttpServerOptions::default();
        options.h2_idle_timeout = Some(idle);
        proxy.server_options = Some(options);
        IdleGuard(Arc::new(Requests { proxy: Arc::new(proxy), idle }))
    }
}

#[async_trait]
impl ServerApp for IdleGuard {
    async fn process_new(self: &Arc<Self>, stream: Stream, shutdown: &ShutdownWatch) -> Option<Stream> {
        let h2 = matches!(stream.selected_alpn_proto(), Some(ALPN::H2));
        let tls = stream.get_ssl_digest();
        let conn = self.0.process_new(stream, shutdown);
        if !h2 {
            return conn.await;
        }
        let saw_stream = || tls.as_ref().and_then(|d| d.extension.get::<SawStream>()).is_none_or(|s| s.0.load(Ordering::Relaxed));
        unless_idle(conn, self.0.idle, saw_stream).await
    }

    async fn cleanup(&self) {
        self.0.cleanup().await;
    }
}

/// Runs `work`, dropping it (which closes the connection) if after `idle` it isn't `busy`.
async fn unless_idle<T>(work: impl Future<Output = Option<T>>, idle: Duration, busy: impl Fn() -> bool) -> Option<T> {
    tokio::pin!(work);
    tokio::select! {
        r = &mut work => return r,
        _ = tokio::time::sleep(idle) => {}
    }
    if busy() { work.await } else { None }
}
