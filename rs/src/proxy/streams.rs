//! TCP and UDP stream forwarding on plain tokio. Listeners are added and removed on
//! every apply without a restart (Pingora's listeners are fixed at bootstrap).

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout};

use super::route::StreamSpec;

/// Traefik's default UDP session timeout.
const UDP_IDLE: Duration = Duration::from_secs(3);
const UDP_MAX_SESSIONS: usize = 1024;
/// Datagrams a client may have waiting, e.g. while the target is resolved.
const UDP_QUEUE: usize = 64;
/// Lookups at a time per stream: each holds a thread of the blocking pool, which spoofed clients
/// could otherwise fill.
const UDP_LOOKUPS: usize = 4;
/// Resolving and connecting to the target.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a port that could not be bound is tried again.
pub const BIND_RETRY: Duration = Duration::from_secs(30);
/// Pause after an accept/recv error so a persistent failure doesn't spin.
const ERROR_PAUSE: Duration = Duration::from_millis(50);

struct Running {
    /// The current target; read per connection so a target change needs no rebind.
    target: watch::Sender<String>,
    /// Tells the listener task to stop, carrying the grace period for in-flight work.
    stop: watch::Sender<Option<Duration>>,
    task: JoinHandle<()>,
}

impl Running {
    /// Stops the listener and waits until its socket is closed.
    async fn stop(self, grace: Duration) {
        self.stop.send_replace(Some(grace));
        let _ = self.task.await;
    }
}

#[derive(Default)]
pub struct StreamManager {
    state: tokio::sync::Mutex<State>,
}

#[derive(Default)]
struct State {
    running: HashMap<(u16, String), Running>,
    /// The wanted streams whose port could not be bound.
    failed: Vec<StreamSpec>,
}

impl StreamManager {
    /// Makes the listeners match `specs`. Returns the specs that failed to bind, with the error.
    /// Removed ports are closed (their connections cut) before this returns, so a port can be re-added at once.
    pub async fn apply(&self, specs: &[StreamSpec]) -> Vec<(StreamSpec, String)> {
        let mut state = self.state.lock().await;
        let running = &mut state.running;
        let wanted: HashMap<(u16, String), &StreamSpec> =
            specs.iter().map(|s| ((s.port, s.protocol.clone()), s)).collect();
        let gone: Vec<_> = running.keys().filter(|k| !wanted.contains_key(*k)).cloned().collect();
        for k in gone {
            if let Some(r) = running.remove(&k) {
                r.stop(Duration::ZERO).await;
            }
        }
        let mut failed = Vec::new();
        for (key, spec) in wanted {
            if let Some(r) = running.get(&key) {
                r.target.send_replace(spec.address.clone());
                continue;
            }
            match start(spec) {
                Ok(r) => {
                    running.insert(key, r);
                }
                Err(e) => failed.push((spec.clone(), e.to_string())),
            }
        }
        failed.sort_by(|a, b| a.0.cmp(&b.0));
        state.failed = failed.iter().map(|(s, _)| s.clone()).collect();
        failed
    }

    /// Tries the ports that could not be bound again every `every`, until `stop` turns true: whoever
    /// held one may have let it go.
    pub async fn retry_failed(self: Arc<Self>, every: Duration, mut stop: watch::Receiver<bool>) {
        loop {
            tokio::select! {
                _ = sleep(every) => {}
                _ = stop.wait_for(|s| *s) => return,
            }
            let mut state = self.state.lock().await;
            for spec in std::mem::take(&mut state.failed) {
                match start(&spec) {
                    Ok(r) => {
                        tracing::info!(port = spec.port, protocol = %spec.protocol, "stream {} is listening now", spec.name);
                        state.running.insert((spec.port, spec.protocol.clone()), r);
                    }
                    Err(_) => state.failed.push(spec), // already logged by `apply`
                }
            }
        }
    }

    /// Stops accepting, lets in-flight TCP connections finish for up to `grace`, then cuts them.
    pub async fn shutdown(&self, grace: Duration) {
        let mut state = std::mem::take(&mut *self.state.lock().await);
        let all: Vec<_> = state.running.drain().map(|(_, r)| r).collect();
        futures_join(all.into_iter().map(|r| r.stop(grace))).await;
    }
}

async fn futures_join(it: impl Iterator<Item = impl std::future::Future<Output = ()> + Send + 'static>) {
    let mut set = JoinSet::new();
    for f in it {
        set.spawn(f);
    }
    while set.join_next().await.is_some() {}
}

/// Binds `[::]:port` (dual-stack, like Go's `:port`), falling back to IPv4 only.
fn bind_addr<T>(port: u16, bind: impl Fn(SocketAddr) -> std::io::Result<T>) -> std::io::Result<T> {
    bind(SocketAddr::from(([0u16; 8], port)))
        .or_else(|_| bind(SocketAddr::from(([0, 0, 0, 0], port))))
}

fn start(spec: &StreamSpec) -> std::io::Result<Running> {
    let (tx, rx) = watch::channel(spec.address.clone());
    let (stop_tx, stop_rx) = watch::channel(None);
    // Bind synchronously so a failure is reported to the caller.
    let task = if spec.protocol == "udp" {
        let s = bind_addr(spec.port, std::net::UdpSocket::bind)?;
        s.set_nonblocking(true)?;
        tokio::spawn(udp_loop(UdpSocket::from_std(s)?, rx, stop_rx))
    } else {
        let l = bind_addr(spec.port, std::net::TcpListener::bind)?;
        l.set_nonblocking(true)?;
        tokio::spawn(tcp_loop(TcpListener::from_std(l)?, rx, stop_rx))
    };
    Ok(Running { target: tx, stop: stop_tx, task })
}

async fn tcp_loop(
    listener: TcpListener,
    target: watch::Receiver<String>,
    mut stop: watch::Receiver<Option<Duration>>,
) {
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            r = listener.accept() => match r {
                Ok((client, _)) => {
                    let target = target.borrow().clone();
                    conns.spawn(forward_tcp(client, target));
                }
                Err(e) if e.kind() == ErrorKind::ConnectionAborted => {}
                Err(e) => {
                    tracing::warn!("stream accept failed: {e}");
                    sleep(ERROR_PAUSE).await;
                }
            },
            _ = stop.changed() => break,
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
    drop(listener);
    let grace = stop.borrow().unwrap_or_default();
    let _ = timeout(grace, async { while conns.join_next().await.is_some() {} }).await;
    conns.shutdown().await;
}

async fn forward_tcp(mut client: TcpStream, target: String) {
    // Resolved per connection: container names change address across restarts.
    if let Ok(Ok(mut up)) = timeout(CONNECT_TIMEOUT, TcpStream::connect(target)).await {
        let _ = tokio::io::copy_bidirectional(&mut client, &mut up).await;
    }
}

/// Each client's datagrams on their way to its session task.
type Sessions = Arc<Mutex<HashMap<SocketAddr, mpsc::Sender<Vec<u8>>>>>;

async fn udp_loop(
    listener: UdpSocket,
    target: watch::Receiver<String>,
    mut stop: watch::Receiver<Option<Duration>>,
) {
    let listener = Arc::new(listener);
    let sessions = Sessions::default();
    let lookups = Arc::new(Semaphore::new(UDP_LOOKUPS));
    // Session tasks live here so they die with the loop and release the socket.
    let mut tasks = JoinSet::new();
    let mut warned = false;
    let mut buf = vec![0u8; 65535];
    loop {
        let (n, client) = tokio::select! {
            r = listener.recv_from(&mut buf) => match r {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("stream recv failed: {e}");
                    sleep(ERROR_PAUSE).await;
                    continue;
                }
            },
            _ = stop.changed() => break,
            Some(_) = tasks.join_next(), if !tasks.is_empty() => continue,
        };
        let mut map = sessions.lock().unwrap();
        if let Some(tx) = map.get(&client) {
            // A full queue drops the datagram, as a full socket buffer would.
            let _ = tx.try_send(buf[..n].to_vec());
            continue;
        }
        if map.len() >= UDP_MAX_SESSIONS {
            if !std::mem::replace(&mut warned, true) {
                tracing::warn!("udp stream hit {UDP_MAX_SESSIONS} sessions; dropping new clients");
            }
            continue;
        }
        let (tx, rx) = mpsc::channel(UDP_QUEUE);
        let _ = tx.try_send(buf[..n].to_vec());
        map.insert(client, tx);
        drop(map);
        let (listener, target) = (listener.clone(), target.borrow().clone());
        let (sessions, lookups) = (sessions.clone(), lookups.clone());
        tasks.spawn(async move {
            udp_session(&listener, client, &target, rx, &lookups).await;
            sessions.lock().unwrap().remove(&client);
        });
    }
    tasks.shutdown().await;
}

/// Relays one client's datagrams both ways until the session has been idle for `UDP_IDLE`. The
/// target is resolved here, so a slow DNS server only holds up this client.
async fn udp_session(
    listener: &UdpSocket,
    client: SocketAddr,
    target: &str,
    mut rx: mpsc::Receiver<Vec<u8>>,
    lookups: &Semaphore,
) {
    let connect = async {
        let _slot = lookups.acquire().await.expect("never closed");
        connect_udp(target).await
    };
    let Ok(Ok(upstream)) = timeout(CONNECT_TIMEOUT, connect).await else { return };
    let mut buf = vec![0u8; 65535];
    loop {
        tokio::select! {
            Some(datagram) = rx.recv() => {
                let _ = upstream.send(&datagram).await;
            }
            // An error (the target's port is closed) is not the end: it may come back.
            r = upstream.recv(&mut buf) => if let Ok(n) = r {
                let _ = listener.send_to(&buf[..n], client).await;
            },
            _ = sleep(UDP_IDLE) => return,
        }
    }
}

async fn connect_udp(target: &str) -> std::io::Result<UdpSocket> {
    #[cfg(test)]
    let target = match target.strip_prefix("slow-dns:") {
        Some(rest) => {
            sleep(Duration::from_secs(1)).await;
            rest
        }
        None => target,
    };
    let addr = tokio::net::lookup_host(target)
        .await?
        .next()
        .ok_or_else(|| std::io::Error::other("target did not resolve"))?;
    let bind = if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let s = UdpSocket::bind(bind).await?;
    s.connect(addr).await?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    fn spec(port: u16, proto: &str, address: &str) -> StreamSpec {
        StreamSpec { port, protocol: proto.into(), name: "t".into(), address: address.into() }
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    /// Echo server that prefixes nothing; returns its address.
    async fn tcp_echo() -> String {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                tokio::spawn(async move {
                    let (mut r, mut w) = s.split();
                    let _ = tokio::io::copy(&mut r, &mut w).await;
                });
            }
        });
        addr
    }

    async fn roundtrip(port: u16, msg: &[u8]) -> Vec<u8> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(msg).await.unwrap();
        let mut out = vec![0; msg.len()];
        timeout(Duration::from_secs(2), c.read_exact(&mut out)).await.unwrap().unwrap();
        out
    }

    #[tokio::test]
    async fn tcp_forwards() {
        let echo = tcp_echo().await;
        let (m, port) = (StreamManager::default(), free_port());
        assert!(m.apply(&[spec(port, "tcp", &echo)]).await.is_empty());
        let (a, b) = tokio::join!(roundtrip(port, b"alpha"), roundtrip(port, b"bravo!"));
        assert_eq!((a, b), (b"alpha".to_vec(), b"bravo!".to_vec()));
        m.shutdown(Duration::ZERO).await;
    }

    /// UDP echo that appends nothing and records distinct source ports it saw.
    async fn udp_echo() -> (String, Arc<Mutex<Vec<u16>>>) {
        let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = s.local_addr().unwrap().to_string();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                let (n, from) = s.recv_from(&mut buf).await.unwrap();
                seen2.lock().unwrap().push(from.port());
                s.send_to(&buf[..n], from).await.unwrap();
            }
        });
        (addr, seen)
    }

    async fn udp_ask(c: &UdpSocket, msg: &[u8]) -> Vec<u8> {
        c.send(msg).await.unwrap();
        let mut buf = [0u8; 2048];
        let n = timeout(Duration::from_secs(2), c.recv(&mut buf)).await.unwrap().unwrap();
        buf[..n].to_vec()
    }

    async fn udp_client(port: u16) -> UdpSocket {
        let c = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        c.connect(("127.0.0.1", port)).await.unwrap();
        c
    }

    #[tokio::test]
    async fn udp_forwards() {
        let (echo, seen) = udp_echo().await;
        let (m, port) = (StreamManager::default(), free_port());
        assert!(m.apply(&[spec(port, "udp", &echo)]).await.is_empty());
        let (c1, c2) = (udp_client(port).await, udp_client(port).await);
        assert_eq!(udp_ask(&c1, b"one").await, b"one");
        assert_eq!(udp_ask(&c2, b"two").await, b"two");
        assert_eq!(udp_ask(&c1, b"uno").await, b"uno");
        // Same client keeps its session: 2 clients, 2 upstream source ports.
        let mut ports = seen.lock().unwrap().clone();
        ports.sort();
        ports.dedup();
        assert_eq!(ports.len(), 2);
        // After 3 s idle the session is dropped and a new upstream socket is used.
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert_eq!(udp_ask(&c1, b"new").await, b"new");
        let mut ports = seen.lock().unwrap().clone();
        ports.sort();
        ports.dedup();
        assert_eq!(ports.len(), 3);
        m.shutdown(Duration::ZERO).await;
    }

    #[tokio::test]
    async fn apply_is_live() {
        let (e1, e2) = (tcp_echo().await, tcp_echo().await);
        let (m, p1, p2) = (StreamManager::default(), free_port(), free_port());
        assert!(m.apply(&[spec(p1, "tcp", &e1)]).await.is_empty());
        assert!(m.apply(&[spec(p1, "tcp", &e1), spec(p2, "tcp", &e1)]).await.is_empty());
        assert_eq!(roundtrip(p1, b"a").await, b"a");
        assert_eq!(roundtrip(p2, b"b").await, b"b");
        // Target change: no rebind, new connections go to the new target.
        let dead = free_port();
        m.apply(&[spec(p1, "tcp", &format!("127.0.0.1:{dead}")), spec(p2, "tcp", &e1)]).await;
        {
            use tokio::io::AsyncReadExt;
            let mut c = TcpStream::connect(("127.0.0.1", p1)).await.unwrap();
            let mut b = [0u8; 1];
            // Dead target: the forwarder closes the connection.
            assert_eq!(timeout(Duration::from_secs(5), c.read(&mut b)).await.expect("read hung").unwrap_or(0), 0);
        }
        m.apply(&[spec(p1, "tcp", &e2), spec(p2, "tcp", &e1)]).await;
        assert_eq!(roundtrip(p1, b"c").await, b"c");
        // Removal: p1 stops listening, p2 is untouched.
        m.apply(&[spec(p2, "tcp", &e1)]).await;
        let mut closed = false;
        for _ in 0..50 {
            if TcpStream::connect(("127.0.0.1", p1)).await.is_err() {
                closed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(closed, "removed port still accepts connections");
        assert_eq!(roundtrip(p2, b"d").await, b"d");
        m.shutdown(Duration::ZERO).await;
    }

    #[tokio::test]
    async fn tcp_remove_then_readd_same_port() {
        let echo = tcp_echo().await;
        let (m, port) = (StreamManager::default(), free_port());
        for _ in 0..5 {
            assert!(m.apply(&[spec(port, "tcp", &echo)]).await.is_empty());
            assert_eq!(roundtrip(port, b"x").await, b"x");
            m.apply(&[]).await;
        }
        m.shutdown(Duration::ZERO).await;
    }

    #[tokio::test]
    async fn a_slow_lookup_does_not_stall_other_udp_clients() {
        let (echo, _) = udp_echo().await;
        let (m, port) = (StreamManager::default(), free_port());
        m.apply(&[spec(port, "udp", &format!("slow-dns:{echo}"))]).await;
        let slow = udp_client(port).await;
        slow.send(b"slow").await.unwrap();
        sleep(Duration::from_millis(100)).await;
        // The next client gets another target; the first one is still resolving.
        m.apply(&[spec(port, "udp", &echo)]).await;
        let started = Instant::now();
        assert_eq!(udp_ask(&udp_client(port).await, b"fast").await, b"fast");
        assert!(started.elapsed() < Duration::from_millis(500), "waited {:?}", started.elapsed());
        // What the first client sent meanwhile is kept.
        let mut buf = [0u8; 16];
        let n = timeout(Duration::from_secs(5), slow.recv(&mut buf)).await.unwrap().unwrap();
        assert_eq!(&buf[..n], b"slow");
        m.shutdown(Duration::ZERO).await;
    }

    #[tokio::test]
    async fn a_failed_bind_is_retried_until_stopped() {
        let echo = tcp_echo().await;
        let busy = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = busy.local_addr().unwrap().port();
        let m = Arc::new(StreamManager::default());
        assert_eq!(m.apply(&[spec(port, "tcp", &echo)]).await.len(), 1);
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(m.clone().retry_failed(Duration::from_millis(50), stopped));
        sleep(Duration::from_millis(200)).await;
        drop(busy);
        for _ in 0..100 {
            if m.state.lock().await.failed.is_empty() {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(roundtrip(port, b"late").await, b"late");
        stop.send_replace(true);
        timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        m.shutdown(Duration::ZERO).await;
    }

    #[tokio::test]
    async fn udp_remove_with_live_traffic_then_readd() {
        let (echo, _) = udp_echo().await;
        let (m, port) = (StreamManager::default(), free_port());
        assert!(m.apply(&[spec(port, "udp", &echo)]).await.is_empty());
        let c = udp_client(port).await;
        assert_eq!(udp_ask(&c, b"hi").await, b"hi");
        // Keep the session chatty while the port is removed.
        let chat = tokio::spawn(async move {
            loop {
                let _ = c.send(b"ping").await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        m.apply(&[]).await;
        assert!(m.apply(&[spec(port, "udp", &echo)]).await.is_empty());
        chat.abort();
        m.shutdown(Duration::ZERO).await;
    }

    #[tokio::test]
    async fn shutdown_drains_in_flight_tcp() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let echo = tcp_echo().await;
        let (m, port) = (StreamManager::default(), free_port());
        m.apply(&[spec(port, "tcp", &echo)]).await;
        let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(b"a").await.unwrap();
        let mut b = [0u8; 1];
        c.read_exact(&mut b).await.unwrap();
        let closer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(c);
        });
        let t = Instant::now();
        m.shutdown(Duration::from_secs(5)).await;
        // Returned once the client left, well before the grace period.
        assert!(t.elapsed() >= Duration::from_millis(200) && t.elapsed() < Duration::from_secs(3));
        closer.await.unwrap();
    }

    #[tokio::test]
    async fn bind_failure_is_returned() {
        let echo = tcp_echo().await;
        let busy = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let busy_port = busy.local_addr().unwrap().port();
        let (m, ok) = (StreamManager::default(), free_port());
        let failed = m.apply(&[spec(busy_port, "tcp", &echo), spec(ok, "tcp", &echo)]).await;
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0.port, busy_port);
        assert!(!failed[0].1.is_empty());
        assert_eq!(roundtrip(ok, b"x").await, b"x");
        m.shutdown(Duration::ZERO).await;
    }
}
