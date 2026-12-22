// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
// Adapted from Temps (github.com/gotempsh/temps), MIT OR Apache-2.0.

//! The Pingora service: the router of every request and its middlewares, replaying what
//! Traefik did with Go's configuration. The ACME challenge answer comes from Temps'
//! `proxy/acme.rs`, the IPv4-mapped peer handling from its `client_ip.rs`.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ipnet::IpNet;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::modules::http::HttpModules;
use pingora::modules::http::compression::{ResponseCompression, ResponseCompressionBuilder};
use pingora::proxy::{ProxyHttp, Session};
use pingora::upstreams::peer::{H1UpgradePolicy, HttpPeer, HttpUpstreamRequestPolicy};
use pingora::{Error, ErrorType, Result};
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout};

use super::certs::CertStore;
use super::table::{RouteTable, Router, Step, Upstream};
use crate::acme::Challenges;
use crate::serve::SHUTDOWN_GRACE;

/// Where Let's Encrypt looks for the HTTP-01 answer.
pub const ACME_HTTP01_PREFIX: &str = "/.well-known/acme-challenge/";

const TEXT_UTF8: &str = "text/plain; charset=utf-8";
const HSTS: &str = "max-age=31536000; includeSubDomains";
/// Traefik's `compress` leaves smaller bodies alone (`minResponseBodyBytes`).
const COMPRESS_MIN_BYTES: usize = 1024;
/// The headers Traefik manages on every request (its `forwardedheaders.xHeaders`).
const X_HEADERS: [&str; 11] = [
    "x-forwarded-proto",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-port",
    "x-forwarded-server",
    "x-forwarded-uri",
    "x-forwarded-method",
    "x-forwarded-tls-client-cert",
    "x-forwarded-tls-client-cert-info",
    "x-forwarded-prefix",
    "x-real-ip",
];

/// What the proxy reads on every request; each piece is swapped in place by the panel.
#[derive(Clone)]
pub struct ProxyShared {
    pub table: Arc<ArcSwap<RouteTable>>,
    pub certs: Arc<CertStore>,
    pub challenges: Arc<Challenges>,
    /// Proxies whose `X-Forwarded-*` headers are honoured (Traefik's `trustedIPs`).
    pub trusted: Arc<Vec<IpNet>>,
    pub timeouts: Timeouts,
    /// Test seam only: the addresses every upstream host resolves to.
    #[doc(hidden)]
    pub resolves_to: Option<Vec<SocketAddr>>,
    /// Counts each routed request, for the traffic charts.
    pub meter: Arc<crate::traffic::Meter>,
}

/// The proxy's time limits; only tests change them.
#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    /// Reaching an upstream: DNS, TCP and TLS over all its addresses (Traefik's `dialTimeout`).
    pub connect: Duration,
    /// How long a client connection may have no request on it (Traefik's `idleTimeout`),
    /// headers still arriving included.
    pub idle: Duration,
    /// Between two reads of a request body (Pingora's default).
    pub read: Duration,
    /// How long a shutdown waits for the requests in flight.
    pub drain: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            connect: Duration::from_secs(30),
            idle: Duration::from_secs(180),
            read: Duration::from_secs(60),
            drain: SHUTDOWN_GRACE,
        }
    }
}

pub struct DockflyProxy {
    shared: ProxyShared,
    in_flight: Arc<AtomicUsize>,
}

impl DockflyProxy {
    /// `in_flight` counts the requests being served, so a shutdown can wait for them.
    pub fn new(shared: ProxyShared, in_flight: Arc<AtomicUsize>) -> Self {
        DockflyProxy { shared, in_flight }
    }
}

/// Counts a request while it lives.
pub struct InFlight(Arc<AtomicUsize>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct RequestCtx {
    router: Option<Arc<Router>>,
    /// The router that matched, even when it answered itself (a redirect, a refusal): what the
    /// traffic counters need, while `router` stays for the requests that reach an upstream.
    matched: Option<Arc<Router>>,
    started: std::time::Instant,
    secure: bool,
    /// The TCP peer.
    peer: Option<IpAddr>,
    /// The sanitized path, still escaped, without the query: what is forwarded.
    path: String,
    /// The query as sent (raw bytes, without `?`).
    query: Option<Vec<u8>>,
    /// The connection attempts to the upstream, once started.
    dial: Option<Dial>,
    _in_flight: InFlight,
}

/// An upstream's addresses, tried in turn until one connects.
struct Dial {
    addrs: Vec<SocketAddr>,
    next: usize,
    deadline: Instant,
}

#[async_trait]
impl ProxyHttp for DockflyProxy {
    type CTX = RequestCtx;

    fn new_ctx(&self) -> RequestCtx {
        super::idle::headers_read();
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        RequestCtx {
            router: None,
            matched: None,
            started: std::time::Instant::now(),
            secure: false,
            peer: None,
            path: String::new(),
            query: None,
            dial: None,
            _in_flight: InFlight(self.in_flight.clone()),
        }
    }

    fn init_downstream_modules(&self, modules: &mut HttpModules) {
        // On for every request so Accept-Encoding is read; `response_filter` turns it off
        // unless the router compresses.
        modules.add_module(ResponseCompressionBuilder::enable(6));
    }

    async fn request_filter(&self, session: &mut Session, ctx: &mut RequestCtx) -> Result<bool> {
        session
            .downstream_session
            .set_read_timeout(Some(self.shared.timeouts.read));
        ctx.secure = session.digest().is_some_and(|d| d.ssl_digest.is_some());
        ctx.peer = session
            .client_addr()
            .and_then(|a| a.as_inet())
            .map(|a| a.ip().to_canonical());
        // Traefik's `denyFragment`: a `#` in the path is a 400. Pingora drops the fragment
        // from the URI, so look at the request line itself.
        if session
            .as_http1()
            .is_some_and(|h1| path_has_fragment(&h1.get_headers_raw_bytes()))
        {
            return respond(session, 400, &[], String::new()).await;
        }
        let req = session.req_header();
        let host = request_host(req);
        let (raw_path, query) = target(req);
        let is_get = req.method == "GET";
        // Traefik routes on Go's decoded and cleaned path, so `/%61dmin` or `/x/../admin`
        // cannot slip past an `/admin` location.
        let Some(escaped) = sanitize_path(&raw_path) else {
            let ct = [("Content-Type", TEXT_UTF8)];
            return respond(session, 400, &ct, "400 Bad Request".into()).await;
        };
        let path = percent_decode(&escaped);
        let uri = match &query {
            Some(q) => format!("{escaped}?{}", String::from_utf8_lossy(q)),
            None => escaped.clone(),
        };
        ctx.path = escaped;
        ctx.query = query;

        // Traefik's ACME router has the highest priority on the plain entrypoint and owns
        // the whole prefix: an unknown token is a 404, never a fall-through.
        if !ctx.secure && path.starts_with(ACME_HTTP01_PREFIX) {
            let answer = acme_token(&path).and_then(|t| self.shared.challenges.get(t));
            return match answer {
                Some(key_auth) => respond(session, 200, &[], key_auth).await,
                None => respond(session, 404, &[], String::new()).await,
            };
        }

        let Some(router) = self.shared.table.load().find(ctx.secure, &host, &path) else {
            // Go's `http.NotFound`.
            let headers = [
                ("Content-Type", TEXT_UTF8),
                ("X-Content-Type-Options", "nosniff"),
            ];
            return respond(session, 404, &headers, "404 page not found\n".into()).await;
        };

        ctx.matched = Some(router.clone());
        for step in &router.steps {
            match step {
                Step::IpAllow(nets) => {
                    // Go sets no `ipStrategy`: Traefik checks the TCP peer, even behind
                    // trusted proxies, so a forwarded address cannot be spoofed in.
                    if !ctx
                        .peer
                        .is_some_and(|ip| nets.iter().any(|n| n.contains(&ip)))
                    {
                        return forbidden(session).await;
                    }
                }
                Step::BasicAuth(users) => {
                    let header = req_headers(session)
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    if !basic_auth_ok(header.as_deref(), users).await {
                        // go-http-auth's `RequireAuth`.
                        let headers = [
                            ("WWW-Authenticate", "Basic realm=\"Dockfly\""),
                            ("Content-Type", "text/plain"),
                        ];
                        return respond(session, 401, &headers, "401 Unauthorized\n".into()).await;
                    }
                }
                Step::Deny => return forbidden(session).await,
                Step::Redirect(r) => {
                    let mut location = r.target.clone();
                    if r.preserve_path {
                        location.push_str(&uri);
                    }
                    return redirect(session, r.permanent, is_get, &location).await;
                }
                Step::RedirectHttps => {
                    let location = format!("https://{}{uri}", strip_port(&host));
                    return redirect(session, true, is_get, &location).await;
                }
                Step::StripPrefix(_) | Step::Compress | Step::Hsts => {}
            }
        }
        if router.upstream.is_none() {
            // Not a redirect, so the route URL did not parse.
            return respond(session, 502, &[], "Bad Gateway".into()).await;
        }
        ctx.router = Some(router);
        Ok(false)
    }

    async fn upstream_peer(
        &self,
        _session: &mut Session,
        ctx: &mut RequestCtx,
    ) -> Result<Box<HttpPeer>> {
        let up = ctx
            .router
            .as_ref()
            .and_then(|r| r.upstream.clone())
            .ok_or_else(|| Error::explain(ErrorType::HTTPStatus(502), "no upstream"))?;
        let host = up
            .host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let dial = match &mut ctx.dial {
            Some(dial) => dial,
            None => {
                let limit = self.shared.timeouts.connect;
                let deadline = Instant::now() + limit;
                let failed = |status| {
                    let context = format!("cannot resolve {host}");
                    Error::explain(ErrorType::HTTPStatus(status), context)
                };
                let addrs: Vec<_> = match &self.shared.resolves_to {
                    Some(addrs) => addrs.clone(),
                    None => timeout(limit, tokio::net::lookup_host((host.as_str(), up.port)))
                        .await
                        .map_err(|_| failed(504))?
                        .map_err(|_| failed(502))?
                        .collect(),
                };
                if addrs.is_empty() {
                    return Err(failed(502));
                }
                ctx.dial.insert(Dial {
                    addrs,
                    next: 0,
                    deadline,
                })
            }
        };
        // Like Go's dialer, each address gets its share of the time left.
        // shortcut: the addresses are not raced (Go's Happy Eyeballs), so a black-holed first one
        // delays every new connection by its share; race them if dual-stack upstreams suffer.
        let left = dial.deadline.saturating_duration_since(Instant::now());
        let share = left / (dial.addrs.len() - dial.next) as u32;
        let mut peer = HttpPeer::new(dial.addrs[dial.next], up.scheme == "https", host);
        peer.options.total_connection_timeout = Some(share);
        peer.options.verify_cert = up.verify;
        peer.options.verify_hostname = up.verify;
        // Pingora only forwards `Upgrade: websocket`; the agent tunnel's own upgrade must pass too.
        if session
            .req_header()
            .headers
            .get("upgrade")
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"dockfly-tunnel"))
        {
            peer.options.http_upstream_request_policy = HttpUpstreamRequestPolicy {
                h1_upgrade: H1UpgradePolicy::Preserve,
                ..Default::default()
            };
        }
        Ok(Box::new(peer))
    }

    /// Nothing was sent yet, so the next address can be tried.
    fn fail_to_connect(
        &self,
        _session: &mut Session,
        _peer: &HttpPeer,
        ctx: &mut RequestCtx,
        mut e: Box<Error>,
    ) -> Box<Error> {
        let more = ctx.dial.as_mut().is_some_and(|d| {
            d.next += 1;
            d.next < d.addrs.len()
        });
        // Only what Go's dialer retries: a TLS failure is the answer of that upstream.
        let unreachable = matches!(
            e.etype(),
            ErrorType::ConnectTimedout
                | ErrorType::ConnectRefused
                | ErrorType::ConnectNoRoute
                | ErrorType::ConnectError
        );
        if more && unreachable {
            e.set_retry(true);
            return e;
        }
        if e.etype() == &ErrorType::ConnectTimedout {
            // Traefik answers a timeout with 504 and any other failure with 502.
            e = Error::because(ErrorType::HTTPStatus(504), "upstream connection", e);
        }
        e.set_retry(false);
        e
    }

    /// The request may have reached the upstream. Go's transport resends it only when a reused
    /// connection turns out closed and the request is safe to repeat.
    fn error_while_proxy(
        &self,
        peer: &HttpPeer,
        session: &mut Session,
        e: Box<Error>,
        ctx: &mut RequestCtx,
        client_reused: bool,
    ) -> Box<Error> {
        let mut e = e.more_context(format!("Peer: {peer}"));
        let method = session.req_header().method.as_str();
        if matches!(method, "GET" | "HEAD" | "OPTIONS" | "TRACE") && session.as_mut().is_body_empty() {
            e.retry.decide_reuse(client_reused);
        } else {
            e.set_retry(false);
        }
        ctx.dial = None; // a retry gets the whole connect timeout again
        e
    }

    async fn upstream_request_filter(
        &self,
        session: &mut Session,
        upstream: &mut RequestHeader,
        ctx: &mut RequestCtx,
    ) -> Result<()> {
        let Some(router) = ctx.router.clone() else {
            return Ok(());
        };
        let host = request_host(session.req_header());
        let websocket = session.is_upgrade_req();
        let trusted = ctx
            .peer
            .is_some_and(|p| self.shared.trusted.iter().any(|n| n.contains(&p)));
        let peer = ctx.peer.map(|p| p.to_string()).unwrap_or_default();

        // `aliasHeadersStrategy: delete`: X_Forwarded_For must not reach a CGI backend as
        // HTTP_X_FORWARDED_FOR.
        let aliases: Vec<String> = upstream
            .headers
            .keys()
            .map(|k| k.as_str().to_string())
            .filter(|k| k.contains('_') && X_HEADERS.contains(&k.replace('_', "-").as_str()))
            .collect();
        for k in aliases {
            upstream.remove_header(&k);
        }
        if !trusted {
            for k in X_HEADERS {
                upstream.remove_header(k);
            }
        }

        let proto = match (ctx.secure, websocket) {
            (true, true) => "wss",
            (true, false) => "https",
            (false, true) => "ws",
            (false, false) => "http",
        };
        let port = host_port(&host)
            .unwrap_or(if ctx.secure { "443" } else { "80" })
            .to_string();
        let xff = match header_list(&upstream.headers, "x-forwarded-for") {
            Some(prior) => format!("{prior}, {peer}"),
            None => peer.clone(),
        };
        set(upstream, "X-Forwarded-For", xff)?;
        for (name, value) in [
            ("X-Forwarded-Proto", proto.to_string()),
            ("X-Forwarded-Host", host.clone()),
            ("X-Forwarded-Port", port),
            ("X-Real-Ip", peer),
        ] {
            if upstream.headers.get(name).is_none() {
                set(upstream, name, value)?;
            }
        }

        let up = router
            .upstream
            .as_ref()
            .expect("request_filter checked the upstream");
        if !up.pass_host {
            set(upstream, "Host", upstream_host(up))?;
        }
        let mut path = ctx.path.clone();
        for step in &router.steps {
            match step {
                Step::BasicAuth(_) => {
                    // The app behind it does not need (and must not see) the password.
                    upstream.remove_header("authorization");
                }
                Step::StripPrefix(prefix) => {
                    path = strip_prefix(&path, prefix);
                    set(upstream, "X-Forwarded-Prefix", prefix.clone())?;
                }
                _ => {}
            }
        }
        // The sanitized path goes upstream, as Traefik forwards it; the query keeps its
        // bytes except `;`, which Traefik's `rewriteRequestBuilder` turns into `&`.
        let mut target = path.into_bytes();
        if let Some(q) = &ctx.query {
            target.push(b'?');
            target.extend(q.iter().map(|&b| if b == b';' { b'&' } else { b }));
        }
        upstream.set_raw_path(&target)?;
        Ok(())
    }

    /// Runs once per request, whatever answered it (also after a `request_filter` that wrote the
    /// response). No I/O: the meter's lock is held for the update only.
    async fn logging(&self, session: &mut Session, _e: Option<&Error>, ctx: &mut RequestCtx) {
        let Some(owner) = ctx.matched.as_ref().and_then(|r| crate::traffic::owner(&r.name)) else { return };
        let status = session.response_written().map(|h| h.status.as_u16());
        self.shared.meter.record(owner, status, ctx.started.elapsed().as_secs_f64());
    }

    async fn response_filter(
        &self,
        session: &mut Session,
        resp: &mut ResponseHeader,
        ctx: &mut RequestCtx,
    ) -> Result<()> {
        let steps = ctx
            .router
            .as_ref()
            .map(|r| r.steps.as_slice())
            .unwrap_or(&[]);
        if steps.contains(&Step::Hsts) {
            resp.insert_header("Strict-Transport-Security", HSTS)?;
        }
        if resp.status == 101 {
            // An upgraded connection may stay quiet for as long as both sides want.
            session.downstream_session.set_read_timeout(None);
        }
        // Compressing an event stream would hold its events back.
        let events = resp
            .headers
            .get("content-type")
            .is_some_and(|v| v.as_bytes().to_ascii_lowercase().starts_with(b"text/event-stream"));
        let small = resp
            .headers
            .get("content-length")
            .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
            .is_some_and(|n| n < COMPRESS_MIN_BYTES);
        // Gzip holds back the lines of a streamed response (the agent control channel).
        let streaming = resp
            .headers
            .get("x-accel-buffering")
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"no"))
            || resp
                .headers
                .get("content-type")
                .is_some_and(|v| v.as_bytes().to_ascii_lowercase().starts_with(b"application/x-ndjson"));
        if !steps.contains(&Step::Compress) || small || events || streaming {
            no_compression(session);
        }
        Ok(())
    }
}

fn req_headers(session: &Session) -> &pingora::http::HMap {
    &session.req_header().headers
}

/// The request's Host (with its port, if any), as Traefik's `req.Host`.
fn request_host(req: &RequestHeader) -> String {
    req.headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri.authority().map(|a| a.to_string()))
        .unwrap_or_default()
}

/// The path and the query (without `?`) of the request-target as sent: raw bytes, since
/// the URI is only a lossy view of a non-UTF-8 target.
fn target(req: &RequestHeader) -> (Vec<u8>, Option<Vec<u8>>) {
    let raw = req.raw_path();
    let raw = if raw.starts_with(b"/") {
        raw
    } else {
        // Absolute-form: the URI holds its path and query.
        req.uri
            .path_and_query()
            .map_or(b"/".as_slice(), |p| p.as_str().as_bytes())
    };
    match raw.iter().position(|&b| b == b'?') {
        Some(i) => (raw[..i].to_vec(), Some(raw[i + 1..].to_vec())),
        None => (raw.to_vec(), None),
    }
}

/// The Host sent when `passHostHeader` is off: Traefik uses the target's host as written,
/// and Go's `BackendURL` always writes the port (`backend:80` included).
fn upstream_host(up: &Upstream) -> String {
    format!("{}:{}", up.host, up.port)
}

/// Whether the path in an HTTP/1 request line has a `#` (a `#` in the query is not one).
fn path_has_fragment(head: &[u8]) -> bool {
    let line = head.split(|&b| b == b'\n').next().unwrap_or_default();
    let target = line.split(|&b| b == b' ').nth(1).unwrap_or_default();
    target
        .split(|&b| b == b'?')
        .next()
        .unwrap_or_default()
        .contains(&b'#')
}

/// Bytes Go's `EscapedPath` leaves as they are in a path (`shouldEscape` and `validEncoded`).
fn path_safe(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-_.~$&+,/:;=@!'()*[]".contains(&b)
}

/// Traefik's entrypoint path handling on the escaped path: `normalizePath` (unreserved
/// `%XX` decoded, the others upper-cased), then `sanitizePath` (path parameters of dot and
/// empty segments dropped, then `.`, `..` and `//` cleaned like Go's `URL.JoinPath`).
/// `None` for a malformed escape, which Go's server rejects with a 400. Traefik's
/// `encodedCharacters` would reject more, but Go's configuration leaves it unset (allow all).
fn sanitize_path(b: &[u8]) -> Option<String> {
    if !b.starts_with(b"/") {
        // `*` and the like: Go leaves relative paths alone.
        return Some(String::from_utf8_lossy(b).into_owned());
    }
    let mut norm = String::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'%' {
            // Raw bytes Go would escape (non-ASCII, controls, space, `\`, `"`...) are
            // escaped, as `EscapedPath` re-escapes them.
            if path_safe(b[i]) {
                norm.push(b[i] as char);
            } else {
                norm.push_str(&format!("%{:02X}", b[i]));
            }
            i += 1;
            continue;
        }
        let hex = b
            .get(i + 1..i + 3)
            .filter(|h| h.iter().all(|c| c.is_ascii_hexdigit()))?;
        let c = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
        if c.is_ascii_alphanumeric() || b"-._~".contains(&c) {
            norm.push(c as char);
        } else {
            norm.push_str(&format!("%{c:02X}"));
        }
        i += 3;
    }
    let joined = norm
        .split('/')
        .map(|seg| match seg {
            s if s.starts_with("..;") => "..",
            s if s.starts_with(".;") => ".",
            s if s.starts_with(';') => "",
            s => s,
        })
        .collect::<Vec<_>>()
        .join("/");
    let mut out: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    let mut clean = format!("/{}", out.join("/"));
    if joined.ends_with('/') && !clean.ends_with('/') {
        clean.push('/');
    }
    Some(clean)
}

/// Every `%XX` decoded (Go's `URL.Path`); the input is already validated.
fn percent_decode(escaped: &str) -> String {
    let b = escaped.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match escaped
            .get(i + 1..i + 3)
            .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            Some(c) if b[i] == b'%' => {
                out.push(c);
                i += 3;
            }
            _ => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Every value of a header, joined like Go's `strings.Join(values, ", ")`.
fn header_list(headers: &pingora::http::HMap, name: &str) -> Option<String> {
    let values: Vec<&str> = headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}

fn set(req: &mut RequestHeader, name: &'static str, value: String) -> Result<()> {
    req.insert_header(name, value).map(|_| ())
}

/// The explicit `:port` of a Host.
fn host_port(host: &str) -> Option<&str> {
    let (name, port) = host.rsplit_once(':')?;
    (!port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && !name.ends_with(':'))
        .then_some(port)
}

fn strip_port(host: &str) -> &str {
    match host_port(host) {
        Some(port) => &host[..host.len() - port.len() - 1],
        None => host,
    }
}

/// The token of `/.well-known/acme-challenge/<token>[/]` (Traefik's `getPathParam`).
fn acme_token(path: &str) -> Option<&str> {
    let token = path.strip_prefix(ACME_HTTP01_PREFIX)?;
    let token = token.strip_suffix('/').unwrap_or(token);
    (!token.is_empty() && !token.contains('/')).then_some(token)
}

/// Traefik's `stripPrefix` on the escaped path: drops what decodes to `prefix` (the router
/// matched it), keeping a leading slash.
fn strip_prefix(escaped: &str, prefix: &str) -> String {
    let (b, mut i) = (escaped.as_bytes(), 0);
    for _ in 0..prefix.len() {
        if i >= b.len() {
            break;
        }
        i += if b[i] == b'%' { 3 } else { 1 };
    }
    let rest = escaped.get(i.min(b.len())..).unwrap_or_default();
    if rest.starts_with('/') {
        rest.to_string()
    } else {
        format!("/{rest}")
    }
}

/// Traefik's `basicAuth` with bcrypt hashes; the hash check runs off the async threads.
async fn basic_auth_ok(header: Option<&str>, users: &[(String, String)]) -> bool {
    let Some(creds) = header
        // Go's `BasicAuth()`: the scheme is case-insensitive.
        .and_then(|h| {
            h.get(..6)
                .filter(|p| p.eq_ignore_ascii_case("Basic "))
                .map(|_| &h[6..])
        })
        .and_then(|b| STANDARD.decode(b).ok())
        .and_then(|b| String::from_utf8(b).ok())
    else {
        return false;
    };
    let Some((user, pass)) = creds.split_once(':') else {
        return false;
    };
    // An unknown user costs a check too, so the answer's timing doesn't tell which users exist.
    let known = users.iter().find(|(u, _)| u == user);
    let Some((_, hash)) = known.or(users.first()) else {
        return false;
    };
    let (pass, hash) = (pass.to_string(), hash.clone());
    let permit = BCRYPT_SLOTS.acquire().await.expect("never closed");
    let matches = tokio::task::spawn_blocking(move || {
        // Held by the check itself: a client that leaves doesn't free the CPU.
        let _permit = permit;
        bcrypt::verify(pass, &hash).unwrap_or(false)
    })
    .await
    .unwrap_or(false);
    known.is_some() && matches
}

/// One password check per CPU at a time, so a flood of them can't starve the panel.
static BCRYPT_SLOTS: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(std::thread::available_parallelism().map_or(1, |n| n.get())));

/// Traefik's redirect status: a non-GET request keeps its method (307/308).
fn redirect_status(permanent: bool, is_get: bool) -> u16 {
    match (permanent, is_get) {
        (true, true) => 301,
        (true, false) => 308,
        (false, true) => 302,
        (false, false) => 307,
    }
}

async fn redirect(
    session: &mut Session,
    permanent: bool,
    is_get: bool,
    location: &str,
) -> Result<bool> {
    let status = redirect_status(permanent, is_get);
    let text = pingora::http::StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or_default();
    respond(session, status, &[("Location", location)], text.into()).await
}

async fn forbidden(session: &mut Session) -> Result<bool> {
    respond(session, 403, &[], "Forbidden".into()).await
}

fn no_compression(session: &mut Session) {
    if let Some(c) = session
        .downstream_modules_ctx
        .get_mut::<ResponseCompression>()
        && c.is_header_phase()
    {
        c.adjust_level(0);
    }
}

/// Answers the request from the proxy itself. Traefik disables Content-Type sniffing, so
/// a body only has the type its writer sets (`headers`).
async fn respond(
    session: &mut Session,
    status: u16,
    headers: &[(&'static str, &str)],
    body: String,
) -> Result<bool> {
    no_compression(session);
    let mut resp = ResponseHeader::build(status, Some(headers.len() + 3))?;
    for (name, value) in headers {
        resp.insert_header(*name, value.to_string())?;
    }
    resp.insert_header("Content-Length", body.len().to_string())?;
    session
        .write_response_header(Box::new(resp), body.is_empty())
        .await?;
    if !body.is_empty() {
        session.write_response_body(Some(body.into()), true).await?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acme_tokens_like_traefik() {
        assert_eq!(acme_token("/.well-known/acme-challenge/t1"), Some("t1"));
        assert_eq!(acme_token("/.well-known/acme-challenge/t1/"), Some("t1"));
        assert_eq!(acme_token("/.well-known/acme-challenge/"), None);
        assert_eq!(acme_token("/.well-known/acme-challenge/a/b"), None);
        assert_eq!(acme_token("/other"), None);
    }

    #[test]
    fn strip_prefix_keeps_a_leading_slash_and_the_query() {
        assert_eq!(strip_prefix("/api/v2/x?q=1", "/api/v2"), "/x?q=1");
        assert_eq!(strip_prefix("/api/v2", "/api/v2"), "/");
        assert_eq!(strip_prefix("/api/v2x", "/api/v2"), "/x");
        assert_eq!(strip_prefix("/api/v2?a=b", "/api/v2"), "/?a=b");
    }

    #[test]
    fn upstream_host_keeps_the_default_port() {
        let up = |scheme: &str, port| Upstream {
            scheme: scheme.into(),
            host: "backend".into(),
            port,
            pass_host: false,
            verify: true,
        };
        assert_eq!(upstream_host(&up("http", 80)), "backend:80");
        assert_eq!(upstream_host(&up("https", 443)), "backend:443");
        assert_eq!(upstream_host(&up("http", 8080)), "backend:8080");
    }

    #[test]
    fn redirect_statuses() {
        assert_eq!(redirect_status(true, true), 301);
        assert_eq!(redirect_status(true, false), 308);
        assert_eq!(redirect_status(false, true), 302);
        assert_eq!(redirect_status(false, false), 307);
    }

    #[test]
    fn host_ports() {
        assert_eq!(host_port("a.test:8080"), Some("8080"));
        assert_eq!(host_port("a.test"), None);
        assert_eq!(host_port("[::1]:80"), Some("80"));
        assert_eq!(host_port("[::1]"), None);
        assert_eq!(strip_port("a.test:8080"), "a.test");
        assert_eq!(strip_port("[::1]:80"), "[::1]");
    }

    #[test]
    fn paths_are_sanitized_like_traefik() {
        for (raw, want) in [
            ("/admin", Some("/admin")),
            ("/%61dmin", Some("/admin")),
            ("//admin", Some("/admin")),
            ("/x/../admin", Some("/admin")),
            ("/./admin/./x/", Some("/admin/x/")),
            ("/../../admin", Some("/admin")),
            ("/a/..", Some("/")),
            ("/x/..;/admin", Some("/admin")),
            ("/;x/admin", Some("/admin")),
            ("/a%2fb", Some("/a%2Fb")),
            ("/a%20b", Some("/a%20b")),
            ("/admin%", None),
            ("/admin%zz", None),
            ("/admin%+1", None),
            ("/\u{e9}", Some("/%C3%A9")),
            ("/\\admin", Some("/%5Cadmin")),
            ("/a b\"{}|^`<>", Some("/a%20b%22%7B%7D%7C%5E%60%3C%3E")),
            ("/!$&'()*+,;=:@[]", Some("/!$&'()*+,;=:@[]")),
        ] {
            assert_eq!(sanitize_path(raw.as_bytes()).as_deref(), want, "{raw}");
        }
        assert_eq!(percent_decode("/a%2Fb%20c"), "/a/b c");
        assert_eq!(sanitize_path(b"/\xff").as_deref(), Some("/%FF"));
        assert!(path_has_fragment(b"GET /a#b HTTP/1.1\r\nHost: x\r\n"));
        assert!(!path_has_fragment(b"GET /a?b#c HTTP/1.1\r\nHost: x\r\n"));
        assert_eq!(strip_prefix("/api/v2%2Fx", "/api/v2"), "/%2Fx");
    }

    #[tokio::test]
    async fn basic_auth() {
        let hash = bcrypt::hash("secret", 4).unwrap();
        let users = vec![("ana".to_string(), hash)];
        let header = |u: &str, p: &str| format!("Basic {}", STANDARD.encode(format!("{u}:{p}")));
        assert!(basic_auth_ok(Some(&header("ana", "secret")), &users).await);
        assert!(!basic_auth_ok(Some(&header("ana", "nope")), &users).await);
        assert!(
            basic_auth_ok(
                Some(&header("ana", "secret").replace("Basic", "bAsIc")),
                &users
            )
            .await
        );
        assert!(!basic_auth_ok(Some("Bearer x"), &users).await);
        assert!(!basic_auth_ok(None, &users).await);
        // Checked against ana's hash, but still not a user.
        assert!(!basic_auth_ok(Some(&header("bob", "secret")), &users).await);
    }

    #[tokio::test]
    async fn an_unknown_user_costs_a_check_and_checks_are_bounded() {
        let hash = bcrypt::hash("secret", 10).unwrap();
        let users = vec![("ana".to_string(), hash)];
        let header = format!("Basic {}", STANDARD.encode("bob:secret"));
        let slots = std::thread::available_parallelism().unwrap().get() as u32;
        let all = BCRYPT_SLOTS.acquire_many(slots).await.unwrap();
        let check = basic_auth_ok(Some(&header), &users);
        tokio::pin!(check);
        assert!(
            timeout(Duration::from_millis(300), &mut check).await.is_err(),
            "the check must wait for a free slot"
        );
        drop(all);
        assert!(!timeout(Duration::from_secs(20), check).await.unwrap());
    }
}
