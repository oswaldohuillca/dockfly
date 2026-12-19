//! TCP and UDP stream forwarding on plain tokio. Listeners are added and removed on
//! every apply without a restart (Pingora's listeners are fixed at bootstrap).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};

use super::route::StreamSpec;

/// Traefik's default UDP session timeout.
const UDP_IDLE: Duration = Duration::from_secs(3);

struct Running {
    /// The current target; read per connection so a target change needs no rebind.
    target: watch::Sender<String>,
    task: JoinHandle<()>,
}

#[derive(Default)]
pub struct StreamManager {
    running: Mutex<HashMap<(u16, String), Running>>,
}

impl StreamManager {
    /// Makes the listeners match `specs`. Returns the specs that failed to bind, with the error.
    pub fn apply(&self, specs: &[StreamSpec]) -> Vec<(StreamSpec, String)> {
        let mut running = self.running.lock().unwrap();
        let wanted: HashMap<(u16, String), &StreamSpec> =
            specs.iter().map(|s| ((s.port, s.protocol.clone()), s)).collect();
        running.retain(|k, r| {
            let keep = wanted.contains_key(k);
            if !keep {
                r.task.abort();
            }
            keep
        });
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
        failed
    }

    pub fn shutdown(&self) {
        for (_, r) in self.running.lock().unwrap().drain() {
            r.task.abort();
        }
    }
}

fn start(spec: &StreamSpec) -> std::io::Result<Running> {
    let addr = SocketAddr::from(([0, 0, 0, 0], spec.port));
    let (tx, rx) = watch::channel(spec.address.clone());
    // Bind synchronously so a failure is reported to the caller.
    let task = if spec.protocol == "udp" {
        let s = std::net::UdpSocket::bind(addr)?;
        s.set_nonblocking(true)?;
        tokio::spawn(udp_loop(UdpSocket::from_std(s)?, rx))
    } else {
        let l = std::net::TcpListener::bind(addr)?;
        l.set_nonblocking(true)?;
        tokio::spawn(tcp_loop(TcpListener::from_std(l)?, rx))
    };
    Ok(Running { target: tx, task })
}

async fn tcp_loop(listener: TcpListener, target: watch::Receiver<String>) {
    loop {
        let Ok((mut client, _)) = listener.accept().await else { continue };
        let target = target.borrow().clone();
        tokio::spawn(async move {
            // Resolved per connection: container names change address across restarts.
            if let Ok(mut up) = TcpStream::connect(target).await {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut up).await;
            }
        });
    }
}

struct Session {
    upstream: Arc<UdpSocket>,
    last: Arc<Mutex<Instant>>,
}

async fn udp_loop(listener: UdpSocket, target: watch::Receiver<String>) {
    let listener = Arc::new(listener);
    let sessions: Arc<Mutex<HashMap<SocketAddr, Session>>> = Default::default();
    let mut buf = vec![0u8; 65536];
    loop {
        let Ok((n, client)) = listener.recv_from(&mut buf).await else { continue };
        let existing = sessions.lock().unwrap().get(&client).map(|s| {
            *s.last.lock().unwrap() = Instant::now();
            s.upstream.clone()
        });
        let upstream = match existing {
            Some(u) => u,
            None => {
                let target = target.borrow().clone();
                let Ok(u) = connect_udp(&target).await else { continue };
                let u = Arc::new(u);
                let last = Arc::new(Mutex::new(Instant::now()));
                sessions.lock().unwrap().insert(
                    client,
                    Session { upstream: u.clone(), last: last.clone() },
                );
                tokio::spawn(udp_replies(
                    listener.clone(), u.clone(), client, last, sessions.clone(),
                ));
                u
            }
        };
        let _ = upstream.send(&buf[..n]).await;
    }
}

async fn connect_udp(target: &str) -> std::io::Result<UdpSocket> {
    let addr = tokio::net::lookup_host(target)
        .await?
        .next()
        .ok_or_else(|| std::io::Error::other("target did not resolve"))?;
    let bind = if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let s = UdpSocket::bind(bind).await?;
    s.connect(addr).await?;
    Ok(s)
}

/// Relays upstream replies to the client until the session has been idle for `UDP_IDLE`.
async fn udp_replies(
    listener: Arc<UdpSocket>,
    upstream: Arc<UdpSocket>,
    client: SocketAddr,
    last: Arc<Mutex<Instant>>,
    sessions: Arc<Mutex<HashMap<SocketAddr, Session>>>,
) {
    let mut buf = vec![0u8; 65536];
    loop {
        let left = UDP_IDLE.saturating_sub(last.lock().unwrap().elapsed());
        if left.is_zero() {
            break;
        }
        if let Ok(Ok(n)) = timeout(left, upstream.recv(&mut buf)).await {
            *last.lock().unwrap() = Instant::now();
            let _ = listener.send_to(&buf[..n], client).await;
        }
    }
    sessions.lock().unwrap().remove(&client);
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(m.apply(&[spec(port, "tcp", &echo)]).is_empty());
        let (a, b) = tokio::join!(roundtrip(port, b"alpha"), roundtrip(port, b"bravo!"));
        assert_eq!((a, b), (b"alpha".to_vec(), b"bravo!".to_vec()));
        m.shutdown();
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
        assert!(m.apply(&[spec(port, "udp", &echo)]).is_empty());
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
        m.shutdown();
    }

    #[tokio::test]
    async fn apply_is_live() {
        let (e1, e2) = (tcp_echo().await, tcp_echo().await);
        let (m, p1, p2) = (StreamManager::default(), free_port(), free_port());
        assert!(m.apply(&[spec(p1, "tcp", &e1)]).is_empty());
        assert!(m.apply(&[spec(p1, "tcp", &e1), spec(p2, "tcp", &e1)]).is_empty());
        assert_eq!(roundtrip(p1, b"a").await, b"a");
        assert_eq!(roundtrip(p2, b"b").await, b"b");
        // Target change: no rebind, new connections go to the new target.
        let dead = free_port();
        m.apply(&[spec(p1, "tcp", &format!("127.0.0.1:{dead}")), spec(p2, "tcp", &e1)]);
        {
            use tokio::io::AsyncReadExt;
            let mut c = TcpStream::connect(("127.0.0.1", p1)).await.unwrap();
            let mut b = [0u8; 1];
            // Dead target: the forwarder closes the connection.
            assert_eq!(c.read(&mut b).await.unwrap_or(0), 0);
        }
        m.apply(&[spec(p1, "tcp", &e2), spec(p2, "tcp", &e1)]);
        assert_eq!(roundtrip(p1, b"c").await, b"c");
        // Removal: p1 stops listening, p2 is untouched.
        m.apply(&[spec(p2, "tcp", &e1)]);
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
        m.shutdown();
    }

    #[tokio::test]
    async fn bind_failure_is_returned() {
        let echo = tcp_echo().await;
        let busy = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let busy_port = busy.local_addr().unwrap().port();
        let (m, ok) = (StreamManager::default(), free_port());
        let failed = m.apply(&[spec(busy_port, "tcp", &echo), spec(ok, "tcp", &echo)]);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0.port, busy_port);
        assert!(!failed[0].1.is_empty());
        assert_eq!(roundtrip(ok, b"x").await, b"x");
        m.shutdown();
    }
}
