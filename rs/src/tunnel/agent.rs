//! The remote server side: connects to the panel and serves the connections the panel asks for.
//! Nothing here logs or prints the token.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use futures_util::future::BoxFuture;
use futures_util::{Stream, StreamExt};
use reqwest::header::{CONNECTION, UPGRADE};
use reqwest::{Client, StatusCode};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

use super::hub::Conn;
use super::{KEEPALIVE, Message, PROTOCOL};

/// Opens the local side of one target (the Docker socket, the agent API...).
pub type Opener = Arc<dyn Fn() -> BoxFuture<'static, io::Result<Conn>> + Send + Sync>;
pub type Targets = HashMap<String, Opener>;

/// If the panel says nothing (not even a ping) for this long, the connection is dead.
const SILENCE: Duration = Duration::from_secs(3 * KEEPALIVE.as_secs());
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A control connection that lasted longer than this resets the backoff.
const STABLE: Duration = Duration::from_secs(60);
const DATA_DIAL_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest line the control channel may carry; the panel's are tens of bytes.
const MAX_LINE: usize = 1 << 20;

/// No `Debug`: it holds the token.
pub struct Agent {
    /// `https://dockfly.mydomain.com`
    pub panel_url: String,
    pub token: String,
    pub version: String,
    /// The Dockfly network on this server (where the apps go).
    pub network: String,
    pub targets: Targets,
}

impl Agent {
    /// Keeps the connection with the panel, reconnecting if it drops.
    pub async fn run(&self, stop: CancellationToken) {
        let stop = &stop;
        reconnect(stop, move || self.control(stop)).await;
    }

    fn base(&self) -> String {
        self.panel_url.trim_end_matches('/').to_string()
    }

    /// One control connection, until it drops, the panel falls silent or `stop` is cancelled.
    pub async fn control(&self, stop: &CancellationToken) -> anyhow::Result<()> {
        crate::install_crypto_provider();
        // http1_only: the data connections upgrade, which h2 cannot do.
        let client = Client::builder().connect_timeout(Duration::from_secs(15)).http1_only().build()?;
        let url = format!("{}/api/agent/control", self.base());
        let req = client
            .get(url)
            .bearer_auth(&self.token)
            .header("X-Dockfly-Agent-Version", &self.version)
            .header("X-Dockfly-Agent-Network", &self.network);
        let resp = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            r = req.send() => r?,
        };
        let status = resp.status();
        if status != StatusCode::OK {
            let mut body = Vec::new();
            let mut s = Box::pin(resp.bytes_stream());
            while body.len() < 4096 {
                match s.next().await {
                    Some(Ok(c)) => body.extend_from_slice(&c),
                    _ => break,
                }
            }
            body.truncate(4096);
            return Err(anyhow!(panel_error(status, &body)));
        }
        tracing::info!(panel = %self.panel_url, "connected to the panel");

        let base = self.base();
        let pump_stop = stop.clone();
        pump(Box::pin(resp.bytes_stream()), stop, |id, target| {
            let Some(open) = self.targets.get(&target).cloned() else {
                tracing::warn!(%target, "the panel asked for an unknown target");
                return;
            };
            let (client, base, token, stop) = (client.clone(), base.clone(), self.token.clone(), pump_stop.clone());
            tokio::spawn(async move {
                tokio::select! {
                    _ = stop.cancelled() => {}
                    _ = serve(client, base, token, open, id, &target) => {}
                }
            });
        })
        .await
    }
}

/// What a non-200 control answer says, as Go's text.
fn panel_error(status: StatusCode, body: &[u8]) -> String {
    #[derive(serde::Deserialize)]
    struct E {
        #[serde(default)]
        error: String,
    }
    match serde_json::from_slice::<E>(body) {
        Ok(e) if !e.error.is_empty() => format!("the panel responded {}: {}", status.as_u16(), e.error),
        _ => format!("the panel responded {status}"),
    }
}

/// Runs `control` again after every failure: 1 s, doubling up to 30 s, back to 1 s after a connection that lasted over a minute.
async fn reconnect<F, Fut>(stop: &CancellationToken, mut control: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let mut backoff = Duration::from_secs(1);
    while !stop.is_cancelled() {
        let start = Instant::now();
        let res = control().await;
        if stop.is_cancelled() {
            return;
        }
        if start.elapsed() > STABLE {
            backoff = Duration::from_secs(1);
        }
        match res {
            Err(e) => tracing::warn!(error = %e, in_secs = backoff.as_secs(), "connection with the panel lost; retrying"),
            Ok(()) => tracing::warn!(in_secs = backoff.as_secs(), "connection with the panel closed; retrying"),
        }
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Reads the control channel's lines and calls `on_open(id, target)` for each `open`.
async fn pump<S, E>(
    mut stream: S,
    stop: &CancellationToken,
    mut on_open: impl FnMut(String, String),
) -> anyhow::Result<()>
where
    S: Stream<Item = Result<hyper::body::Bytes, E>> + Unpin,
    E: std::error::Error + Send + Sync + 'static,
{
    let mut buf: Vec<u8> = Vec::new();
    let mut deadline = Instant::now() + SILENCE;
    loop {
        let chunk = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            c = timeout_at(deadline, stream.next()) => c.map_err(|_| anyhow!("the panel stopped responding"))?,
        };
        match chunk {
            None => return Err(anyhow!("the panel closed the connection")),
            Some(Err(e)) => return Err(anyhow::Error::new(e)),
            Some(Ok(c)) => buf.extend_from_slice(&c),
        }
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let m: Message = serde_json::from_slice(&line).context("the panel sent an unreadable message")?;
            deadline = Instant::now() + SILENCE;
            if !m.open.is_empty() {
                on_open(m.open, m.target);
            }
        }
        if buf.len() > MAX_LINE {
            return Err(anyhow!("the panel sent a line that is too long"));
        }
    }
}

/// Opens the local target, then the data connection towards the panel, and joins them.
async fn serve(client: Client, base: String, token: String, open: Opener, id: String, target: &str) {
    let mut local = match open().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(%target, error = %e, "could not open the local target");
            return;
        }
    };
    let mut remote = match dial_data(&client, &base, &token, &id).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "could not open the data connection");
            return;
        }
    };
    // Each side's EOF half-closes the other, as Go's pipe does.
    let _ = tokio::io::copy_bidirectional(&mut local, &mut remote).await;
}

async fn dial_data(client: &Client, base: &str, token: &str, id: &str) -> anyhow::Result<reqwest::Upgraded> {
    let req = client
        .post(format!("{base}/api/agent/data/{id}"))
        .bearer_auth(token)
        .header(CONNECTION, "Upgrade")
        .header(UPGRADE, PROTOCOL);
    let resp = timeout(DATA_DIAL_TIMEOUT, req.send()).await.map_err(|_| anyhow!("the panel did not answer the data connection"))??;
    if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
        return Err(anyhow!("the panel responded {} to the data connection", resp.status()));
    }
    Ok(resp.upgrade().await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use hyper::body::Bytes;
    use std::sync::Mutex;

    type Chunk = Result<Bytes, io::Error>;

    #[tokio::test(start_paused = true)]
    async fn agent_reconnects_with_backoff() {
        let stop = CancellationToken::new();
        let times = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let t = times.clone();
        let s = stop.clone();
        reconnect(&stop, move || {
            let (t, s) = (t.clone(), s.clone());
            async move {
                let mut v = t.lock().unwrap();
                v.push(Instant::now());
                if v.len() == 9 {
                    s.cancel();
                }
                Err(anyhow!("down"))
            }
        })
        .await;
        let v = times.lock().unwrap();
        let gaps: Vec<u64> = v.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
        assert_eq!(gaps, [1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_connection_resets_the_backoff() {
        let stop = CancellationToken::new();
        let times = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let (t, s) = (times.clone(), stop.clone());
        reconnect(&stop, move || {
            let (t, s) = (t.clone(), s.clone());
            async move {
                let n = {
                    let mut v = t.lock().unwrap();
                    v.push(Instant::now());
                    v.len()
                };
                match n {
                    3 => sleep(Duration::from_secs(61)).await, // stayed connected
                    5 => s.cancel(),
                    _ => {}
                }
                Err(anyhow!("down"))
            }
        })
        .await;
        let v = times.lock().unwrap();
        let gaps: Vec<u64> = v.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
        // 1, 2, then 61 s of connection + 1 s (reset), then 2.
        assert_eq!(gaps, [1, 2, 62, 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn silent_panel_is_dropped_after_60s() {
        let start = Instant::now();
        let err = pump(stream::pending::<Chunk>(), &CancellationToken::new(), |_, _| {}).await.unwrap_err();
        assert_eq!(err.to_string(), "the panel stopped responding");
        assert_eq!(start.elapsed(), Duration::from_secs(60));
    }

    #[tokio::test(start_paused = true)]
    async fn lines_split_across_chunks_are_read() {
        let chunks: Vec<Chunk> = vec![
            Ok(Bytes::from_static(b"{\"ping\":true}\n{\"open\":\"ab")),
            Ok(Bytes::from_static(b"cd\",\"target\":\"docker\"}\n\n")),
        ];
        let mut opened = Vec::new();
        let err = pump(stream::iter(chunks), &CancellationToken::new(), |id, t| opened.push((id, t))).await.unwrap_err();
        assert_eq!(opened, [("abcd".to_string(), "docker".to_string())]);
        assert_eq!(err.to_string(), "the panel closed the connection");
    }

    #[test]
    fn panel_error_text() {
        assert_eq!(panel_error(StatusCode::FORBIDDEN, br#"{"error":"x"}"#), "the panel responded 403: x");
        assert_eq!(panel_error(StatusCode::BAD_GATEWAY, b""), "the panel responded 502 Bad Gateway");
    }
}
