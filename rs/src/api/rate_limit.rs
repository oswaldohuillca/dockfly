//! In-memory limits on login attempts: a per-IP request limit and per-account failure counters.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use super::errors::TOO_MANY_ATTEMPTS;
use super::middleware::ClientIp;

/// Fixed window of `max` requests per client IP. Each limiter has its own
/// counters, so the second login step does not burn the password's attempts.
#[derive(Clone)]
pub struct RateLimit {
    max: u32,
    window: Duration,
    hits: Arc<Mutex<HashMap<IpAddr, (Instant, u32)>>>,
}

impl RateLimit {
    pub fn per_ip(max: u32, window: Duration) -> Self {
        RateLimit { max, window, hits: Arc::default() }
    }

    fn allow(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut hits = self.hits.lock().unwrap();
        if hits.len() > 4096 {
            hits.retain(|_, (start, _)| now.duration_since(*start) < self.window);
        }
        let (start, n) = hits.entry(ip).or_insert((now, 0));
        if now.duration_since(*start) >= self.window {
            (*start, *n) = (now, 0);
        }
        *n += 1;
        *n <= self.max
    }
}

/// Groups IPv6 addresses by /64 so an attacker cannot rotate addresses within their own range.
fn key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) & (!0u128 << 64)).into()),
        v4 => v4,
    }
}

/// Middleware answering 429 `too_many_attempts` once the client's IP is over the limit.
pub async fn limit(State(rl): State<RateLimit>, req: Request, next: Next) -> Response {
    // With no resolvable IP (an untrusted XFF chain) every request shares one bucket.
    let ip = req.extensions().get::<ClientIp>().map_or(IpAddr::from([0, 0, 0, 0]), |c| key(c.0));
    if !rl.allow(ip) {
        return TOO_MANY_ATTEMPTS.into_response();
    }
    next.run(req).await
}

/// Per-account limits on top of the per-IP one: this way a botnet (or an
/// attacker with plenty of IPv6 addresses) cannot try passwords or codes
/// unchecked against a single account.
pub const LOGIN_MAX_FAILURES: u32 = 15;
pub const MFA_MAX_FAILURES: u32 = 10;
const LOCKOUT: Duration = Duration::from_secs(15 * 60);
/// Bounds memory use: the keys (emails) are client-chosen.
const MAX_TRACKED: usize = 10_000;

/// Counts failures per key (email or user id) within a lockout window.
pub struct Failures<K> {
    by_key: Mutex<HashMap<K, (u32, Instant)>>,
}

impl<K> Default for Failures<K> {
    fn default() -> Self {
        Failures { by_key: Mutex::default() }
    }
}

impl<K: Hash + Eq + Clone> Failures<K> {
    pub fn blocked(&self, key: &K, max: u32) -> bool {
        let mut m = self.by_key.lock().unwrap();
        match m.get(key) {
            Some((_, since)) if since.elapsed() > LOCKOUT => {
                m.remove(key);
                false
            }
            Some((n, _)) => *n >= max,
            None => false,
        }
    }

    pub fn fail(&self, key: &K) {
        let mut m = self.by_key.lock().unwrap();
        if !m.contains_key(key) && m.len() >= MAX_TRACKED {
            // Full: the oldest entry is forgotten. Stopping the count instead
            // would let anyone disable the lockout by filling the map with
            // made-up keys.
            if let Some(oldest) = m.iter().min_by_key(|(_, (_, since))| *since).map(|(k, _)| k.clone()) {
                m.remove(&oldest);
            }
        }
        let e = m.entry(key.clone()).or_insert((0, Instant::now()));
        e.0 += 1;
    }

    pub fn reset(&self, key: &K) {
        self.by_key.lock().unwrap().remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_allows_max_then_blocks_per_ip() {
        let rl = RateLimit::per_ip(2, Duration::from_millis(50));
        let (a, b): (IpAddr, IpAddr) = ("1.1.1.1".parse().unwrap(), "2.2.2.2".parse().unwrap());
        assert!(rl.allow(a) && rl.allow(a) && !rl.allow(a));
        assert!(rl.allow(b));
        std::thread::sleep(Duration::from_millis(60));
        assert!(rl.allow(a));
    }

    #[test]
    fn ipv6_is_grouped_by_64() {
        let k = |s: &str| key(s.parse().unwrap());
        assert_eq!(k("2001:db8::1:2:3:4"), k("2001:db8::ffff:0:0:1"));
        assert_ne!(k("2001:db8:0:1::1"), k("2001:db8::1"));
    }

    #[test]
    fn failures_block_at_max_and_reset() {
        let f = Failures::<String>::default();
        let k = "a@b.c".to_string();
        for _ in 0..3 {
            assert!(!f.blocked(&k, 3));
            f.fail(&k);
        }
        assert!(f.blocked(&k, 3));
        f.reset(&k);
        assert!(!f.blocked(&k, 3));
    }
}
