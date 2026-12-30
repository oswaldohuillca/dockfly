//! The panel side of the tunnel.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use futures_util::stream;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{MissedTickBehavior, interval_at, timeout, Instant};
use tokio_util::sync::CancellationToken;

use super::{KEEPALIVE, Message, PROTOCOL, TARGET_AGENT};
use crate::docker::AsyncReadWrite;

/// A connection to a target on the remote server.
pub type Conn = Box<dyn AsyncReadWrite>;

const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const AGENT_CALL_TIMEOUT: Duration = Duration::from_secs(30);
const AGENT_BODY_MAX: usize = 1 << 20;
/// Pending `open` messages per session; a full queue fails the dial instead of blocking it.
const SEND_QUEUE: usize = 64;

#[derive(Debug, PartialEq, Eq)]
pub enum DialError {
    Offline,
    Timeout,
    Other(String),
}

impl fmt::Display for DialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DialError::Offline => f.write_str("the server is not connected"),
            DialError::Timeout => f.write_str("the agent did not respond in time"),
            DialError::Other(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for DialError {}

/// What the agent reports about itself when it connects.
#[derive(Debug, Clone)]
pub struct Info {
    pub version: String,
    pub hostname: String,
    /// IP it connected from.
    pub addr: String,
    /// Dockfly network on the server.
    pub network: String,
    pub since: DateTime<Utc>,
}

struct Session {
    send: mpsc::Sender<Message>,
    /// Cancelled when a newer session replaces this one or on `disconnect`.
    done: CancellationToken,
    info: Info,
}

#[derive(Default)]
struct State {
    sessions: HashMap<i64, Arc<Session>>,
    /// Connection id -> (server that must open it, who asked for it).
    waiting: HashMap<String, (i64, oneshot::Sender<Conn>)>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    #[allow(clippy::type_complexity)]
    on_connect: Mutex<Option<Arc<dyn Fn(i64) + Send + Sync>>>,
}

impl Shared {
    // A poisoned lock only means another thread panicked; the maps are still consistent.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The panel side: sessions of the connected agents and the data connections being waited for.
#[derive(Default)]
pub struct Hub {
    shared: Arc<Shared>,
}

/// Removes a pending dial's entry when the dial ends or is cancelled.
struct WaitGuard<'a> {
    shared: &'a Shared,
    conn_id: String,
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        self.shared.state().waiting.remove(&self.conn_id);
    }
}

fn text(status: StatusCode, msg: &str) -> Response {
    // Go's http.Error: plain text plus a newline.
    (status, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], format!("{msg}\n")).into_response()
}

/// Gives a data connection to whoever dialed it; closes it if they gave up meanwhile.
fn hand_over(tx: oneshot::Sender<Conn>, conn: Conn) {
    // On Err the connection comes back and is dropped here, which closes it.
    let _ = tx.send(conn);
}

impl Hub {
    /// Called every time an agent connects (to send it its configuration, for example).
    pub fn set_on_connect(&self, f: Arc<dyn Fn(i64) + Send + Sync>) {
        *self.shared.on_connect.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    pub fn online(&self, id: i64) -> Option<Info> {
        self.shared.state().sessions.get(&id).map(|s| s.info.clone())
    }

    /// Closes the session of that server's agent, if connected (deleting a server and rotating its token).
    pub fn disconnect(&self, id: i64) {
        if let Some(s) = self.shared.state().sessions.remove(&id) {
            s.done.cancel();
        }
    }

    /// The control channel of an already authenticated agent; it lasts as long as the client does.
    /// A server that already had an agent connected gets the new one instead.
    pub fn serve_control(&self, id: i64, info: Info) -> Response {
        let (send, mut recv) = mpsc::channel::<Message>(SEND_QUEUE);
        let session = Arc::new(Session { send, done: CancellationToken::new(), info });
        if let Some(old) = self.shared.state().sessions.insert(id, session.clone()) {
            old.done.cancel();
        }
        let callback = self.shared.on_connect.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(f) = callback {
            tokio::task::spawn_blocking(move || f(id));
        }

        let (out_tx, out_rx) = mpsc::channel::<Bytes>(4);
        let shared = self.shared.clone();
        tokio::spawn(async move {
            let mut tick = interval_at(Instant::now() + KEEPALIVE, KEEPALIVE);
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                let msg = tokio::select! {
                    _ = out_tx.closed() => break,
                    _ = session.done.cancelled() => break,
                    _ = tick.tick() => Message { ping: true, ..Default::default() },
                    m = recv.recv() => match m {
                        Some(m) => m,
                        None => break,
                    },
                };
                let Ok(mut line) = serde_json::to_vec(&msg) else { break };
                line.push(b'\n');
                tokio::select! {
                    r = out_tx.send(Bytes::from(line)) => if r.is_err() { break },
                    _ = session.done.cancelled() => break,
                }
            }
            // Only our own entry: a newer session may already be there.
            let mut st = shared.state();
            if st.sessions.get(&id).is_some_and(|s| Arc::ptr_eq(s, &session)) {
                st.sessions.remove(&id);
            }
        });

        let body = Body::from_stream(stream::unfold(out_rx, |mut rx| async move {
            rx.recv().await.map(|b| (Ok::<_, std::convert::Infallible>(b), rx))
        }));
        axum::http::Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/x-ndjson")
            .header(header::CACHE_CONTROL, "no-store")
            .header("X-Accel-Buffering", "no")
            .body(body)
            .expect("the headers are fixed")
    }

    /// Takes a data connection opened by the agent of server `id` and hands it to whoever asked for it.
    pub fn serve_data(&self, id: i64, conn_id: &str, req: Request) -> Response {
        let waiter = {
            let mut st = self.shared.state();
            // Another server's connection is left alone: its own agent must still get it.
            match st.waiting.get(conn_id) {
                Some((owner, _)) if *owner == id => st.waiting.remove(conn_id).map(|(_, tx)| tx),
                _ => None,
            }
        };
        let Some(tx) = waiter else {
            return text(StatusCode::NOT_FOUND, "unknown or expired connection");
        };
        let upgrade_ok = req.headers().get(header::UPGRADE).is_some_and(|v| v.as_bytes() == PROTOCOL.as_bytes());
        if !upgrade_ok {
            return text(StatusCode::BAD_REQUEST, &format!("expected Upgrade: {PROTOCOL}"));
        }
        let on_upgrade = hyper::upgrade::on(req);
        tokio::spawn(async move {
            match on_upgrade.await {
                Ok(up) => hand_over(tx, Box::new(TokioIo::new(up))),
                Err(e) => tracing::debug!("tunnel data connection did not upgrade: {e}"),
            }
        });
        axum::http::Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header(header::UPGRADE, PROTOCOL)
            .header(header::CONNECTION, "Upgrade")
            .body(Body::empty())
            .expect("the headers are fixed")
    }

    /// Opens a connection to a target on the remote server.
    pub async fn dial(&self, id: i64, target: &str) -> Result<Conn, DialError> {
        let mut raw = [0u8; 16];
        rand::fill(&mut raw[..]);
        let conn_id = data_encoding::HEXLOWER.encode(&raw);
        let (tx, rx) = oneshot::channel();
        let session = {
            let mut st = self.shared.state();
            let s = st.sessions.get(&id).cloned().ok_or(DialError::Offline)?;
            st.waiting.insert(conn_id.clone(), (id, tx));
            s
        };
        // Removes the entry however this ends, a cancelled dial included.
        let _guard = WaitGuard { shared: &self.shared, conn_id: conn_id.clone() };

        let open = Message { open: conn_id, target: target.to_string(), ping: false };
        match session.send.try_send(open) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                return Err(DialError::Other("the agent has too many pending connections".into()));
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(DialError::Offline),
        }
        tokio::select! {
            r = timeout(DIAL_TIMEOUT, rx) => match r {
                Ok(Ok(conn)) => Ok(conn),
                Ok(Err(_)) => Err(DialError::Offline),
                Err(_) => Err(DialError::Timeout),
            },
            _ = session.done.cancelled() => Err(DialError::Offline),
        }
    }

    /// One HTTP request to the agent's API (target `agent`, host `agent`), over its own connection.
    pub async fn agent_call(
        &self,
        id: i64,
        method: Method,
        path_and_query: &str,
        body: Option<Vec<u8>>,
    ) -> Result<(StatusCode, Vec<u8>), DialError> {
        timeout(AGENT_CALL_TIMEOUT, self.agent_call_inner(id, method, path_and_query, body))
            .await
            .unwrap_or(Err(DialError::Timeout))
    }

    async fn agent_call_inner(
        &self,
        id: i64,
        method: Method,
        path_and_query: &str,
        body: Option<Vec<u8>>,
    ) -> Result<(StatusCode, Vec<u8>), DialError> {
        let other = |e: &dyn fmt::Display| DialError::Other(e.to_string());
        let conn = self.dial(id, TARGET_AGENT).await?;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake::<_, Full<Bytes>>(TokioIo::new(conn)).await.map_err(|e| other(&e))?;
        // Ends when the sender is dropped (or the timeout cancels us) and the connection is idle.
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let mut req = axum::http::Request::builder().method(method).uri(path_and_query).header(header::HOST, "agent").header(header::CONNECTION, "close");
        if body.is_some() {
            req = req.header(header::CONTENT_TYPE, "application/json");
        }
        let req = req.body(Full::new(Bytes::from(body.unwrap_or_default()))).map_err(|e| other(&e))?;
        let resp = sender.send_request(req).await.map_err(|e| other(&e))?;
        let status = resp.status();
        let mut body = resp.into_body();
        let mut out = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| other(&e))?;
            if let Some(data) = frame.data_ref() {
                if out.len() + data.len() > AGENT_BODY_MAX {
                    return Err(DialError::Other("the agent's response is too large".into()));
                }
                out.extend_from_slice(data);
            }
        }
        Ok((status, out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn requester_gave_up_closes_the_conn() {
        let (a, mut b) = tokio::io::duplex(64);
        let (tx, rx) = oneshot::channel::<Conn>();
        drop(rx);
        hand_over(tx, Box::new(a));
        let mut buf = Vec::new();
        assert_eq!(b.read_to_end(&mut buf).await.unwrap(), 0, "the far end sees EOF");
    }
}
