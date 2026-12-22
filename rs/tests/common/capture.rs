//! A local server that plays a notification endpoint (webhook, Discord, Slack, Telegram): it
//! records every request. A path containing `fails` gets a 404 `{"message":"Unknown Webhook"}`
//! and `/broken` a 410.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::sync::mpsc;

/// One request the server saw.
#[derive(Clone, Debug)]
pub struct Captured {
    pub path: String,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

struct Inner {
    all: Mutex<Vec<Captured>>,
    tx: mpsc::UnboundedSender<Captured>,
}

pub struct Capture {
    addr: std::net::SocketAddr,
    inner: Arc<Inner>,
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Captured>>,
    task: tokio::task::JoinHandle<()>,
}

pub async fn start() -> Capture {
    let (tx, rx) = mpsc::unbounded_channel();
    let inner = Arc::new(Inner { all: Mutex::default(), tx });
    let app = Router::new().fallback(handle).with_state(inner.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Capture { addr, inner, rx: tokio::sync::Mutex::new(rx), task }
}

async fn handle(State(inner): State<Arc<Inner>>, req: Request<Body>) -> Response {
    let path = req.uri().path_and_query().map_or_else(|| req.uri().path().to_string(), |p| p.to_string());
    let headers = req.headers().clone();
    let body = to_bytes(req.into_body(), 1 << 20).await.map(|b| b.to_vec()).unwrap_or_default();
    let c = Captured { path: path.clone(), headers, body };
    inner.all.lock().unwrap().push(c.clone());
    let _ = inner.tx.send(c);
    if path.contains("fails") {
        let json = [(header::CONTENT_TYPE, "application/json")];
        return (StatusCode::NOT_FOUND, json, r#"{"message":"Unknown Webhook"}"#).into_response();
    }
    if path == "/broken" {
        return StatusCode::GONE.into_response();
    }
    StatusCode::OK.into_response()
}

impl Capture {
    /// The server's base URL, without a trailing slash.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The next request not yet taken, or `None` after `timeout`.
    pub async fn next(&self, timeout: Duration) -> Option<Captured> {
        tokio::time::timeout(timeout, async { self.rx.lock().await.recv().await }).await.ok().flatten()
    }

    /// Every request seen so far.
    pub fn all(&self) -> Vec<Captured> {
        self.inner.all.lock().unwrap().clone()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
