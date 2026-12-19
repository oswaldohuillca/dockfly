// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
// Adapted from Temps (github.com/gotempsh/temps), MIT OR Apache-2.0.

//! The Pingora service: the router of every request and its middlewares, replaying what
//! Traefik did with Go's configuration. The ACME challenge answer comes from Temps'
//! `proxy/acme.rs`, the forwarded-address parsing from its `client_ip.rs`.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ipnet::IpNet;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::modules::http::HttpModules;
use pingora::modules::http::compression::{ResponseCompression, ResponseCompressionBuilder};
use pingora::proxy::{ProxyHttp, Session};
use pingora::upstreams::peer::HttpPeer;
use pingora::{Error, ErrorType, Result};

use super::certs::CertStore;
use super::table::{RouteTable, Router, Step};
use crate::acme::Challenges;

/// Where Let's Encrypt looks for the HTTP-01 answer.
pub const ACME_HTTP01_PREFIX: &str = "/.well-known/acme-challenge/";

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
    secure: bool,
    /// The TCP peer.
    peer: Option<IpAddr>,
    _in_flight: InFlight,
}

#[async_trait]
impl ProxyHttp for DockflyProxy {
    type CTX = RequestCtx;

    fn new_ctx(&self) -> RequestCtx {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        RequestCtx {
            router: None,
            secure: false,
            peer: None,
            _in_flight: InFlight(self.in_flight.clone()),
        }
    }

    fn init_downstream_modules(&self, modules: &mut HttpModules) {
        // On for every request so Accept-Encoding is read; `response_filter` turns it off
        // unless the router compresses.
        modules.add_module(ResponseCompressionBuilder::enable(6));
    }

    async fn request_filter(&self, session: &mut Session, ctx: &mut RequestCtx) -> Result<bool> {
        ctx.secure = session.digest().is_some_and(|d| d.ssl_digest.is_some());
        ctx.peer = session
            .client_addr()
            .and_then(|a| a.as_inet())
            .map(|a| a.ip().to_canonical());
        let req = session.req_header();
        let host = request_host(req);
        let path = req.uri.path().to_string();
        let uri = request_uri(req);
        let is_get = req.method == "GET";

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
            return respond(session, 404, &[], "404 page not found\n".into()).await;
        };

        for step in &router.steps {
            match step {
                Step::IpAllow(nets) => {
                    let ip = ctx.peer.map(|peer| {
                        client_ip(
                            peer,
                            header_list(req_headers(session), "x-forwarded-for").as_deref(),
                            &self.shared.trusted,
                        )
                    });
                    if !ip.is_some_and(|ip| nets.iter().any(|n| n.contains(&ip))) {
                        return forbidden(session).await;
                    }
                }
                Step::BasicAuth(users) => {
                    let header = req_headers(session)
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    if !basic_auth_ok(header.as_deref(), users).await {
                        let realm = [("WWW-Authenticate", "Basic realm=\"Dockfly\"")];
                        return respond(session, 401, &realm, "401 Unauthorized\n".into()).await;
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
        let addr = tokio::net::lookup_host((host.as_str(), up.port))
            .await
            .ok()
            .and_then(|mut a| a.next())
            .ok_or_else(|| {
                Error::explain(ErrorType::HTTPStatus(502), format!("cannot resolve {host}"))
            })?;
        let mut peer = HttpPeer::new(addr, up.scheme == "https", host);
        peer.options.verify_cert = up.verify;
        peer.options.verify_hostname = up.verify;
        Ok(Box::new(peer))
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
            set(upstream, "Host", format!("{}:{}", up.host, up.port))?;
        }
        for step in &router.steps {
            match step {
                Step::BasicAuth(_) => {
                    // The app behind it does not need (and must not see) the password.
                    upstream.remove_header("authorization");
                }
                Step::StripPrefix(prefix) => {
                    let uri = strip_prefix(&request_uri(upstream), prefix);
                    let uri = uri.parse().map_err(|_| {
                        Error::explain(ErrorType::InternalError, format!("bad stripped URI {uri}"))
                    })?;
                    upstream.set_uri(uri);
                    set(upstream, "X-Forwarded-Prefix", prefix.clone())?;
                }
                _ => {}
            }
        }
        Ok(())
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
        let small = resp
            .headers
            .get("content-length")
            .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
            .is_some_and(|n| n < COMPRESS_MIN_BYTES);
        if !steps.contains(&Step::Compress) || small {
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

/// Path and query, as Go's `RequestURI()`.
fn request_uri(req: &RequestHeader) -> String {
    req.uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".into())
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

/// Traefik's `stripPrefix`: the rest of the path, always with a leading slash.
fn strip_prefix(uri: &str, prefix: &str) -> String {
    let rest = uri.strip_prefix(prefix).unwrap_or(uri);
    if rest.starts_with('/') {
        rest.to_string()
    } else {
        format!("/{rest}")
    }
}

/// The address an IP allow list checks: the peer, or, when the peer is a trusted proxy,
/// the last `X-Forwarded-For` hop that is not trusted. An IPv4-mapped IPv6 address
/// counts as its IPv4 form (a dual-stack listener hands IPv4 peers over that way).
fn client_ip(peer: IpAddr, xff: Option<&str>, trusted: &[IpNet]) -> IpAddr {
    let is_trusted = |ip: &IpAddr| trusted.iter().any(|n| n.contains(ip));
    let mut client = peer.to_canonical();
    if !is_trusted(&client) {
        return client;
    }
    for hop in xff.unwrap_or_default().rsplit(',') {
        // A malformed hop ends the walk at the nearest proxy, never further out.
        let Ok(ip) = hop.trim().parse::<IpAddr>() else {
            break;
        };
        client = ip.to_canonical();
        if !is_trusted(&client) {
            break;
        }
    }
    client
}

/// Traefik's `basicAuth` with bcrypt hashes; the hash check runs off the async threads.
async fn basic_auth_ok(header: Option<&str>, users: &[(String, String)]) -> bool {
    let Some(creds) = header
        .and_then(|h| h.strip_prefix("Basic "))
        .and_then(|b| STANDARD.decode(b.trim()).ok())
        .and_then(|b| String::from_utf8(b).ok())
    else {
        return false;
    };
    let Some((user, pass)) = creds.split_once(':') else {
        return false;
    };
    let Some((_, hash)) = users.iter().find(|(u, _)| u == user) else {
        return false;
    };
    let (pass, hash) = (pass.to_string(), hash.clone());
    tokio::task::spawn_blocking(move || bcrypt::verify(pass, &hash).unwrap_or(false))
        .await
        .unwrap_or(false)
}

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

/// Answers the request from the proxy itself, as Go's `http.Error` writes it.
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
    if !body.is_empty() {
        resp.insert_header("Content-Type", "text/plain; charset=utf-8")?;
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

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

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
    fn client_ip_trusts_only_trusted_peers() {
        let trusted: Vec<IpNet> = vec!["10.0.0.0/8".parse().unwrap()];
        // An untrusted peer cannot pick its address.
        assert_eq!(
            client_ip(ip("1.1.1.1"), Some("2.2.2.2"), &trusted),
            ip("1.1.1.1")
        );
        // A trusted proxy: the last hop that is not another trusted proxy.
        assert_eq!(
            client_ip(ip("10.0.0.1"), Some("9.9.9.9, 2.2.2.2, 10.0.0.7"), &trusted),
            ip("2.2.2.2")
        );
        assert_eq!(client_ip(ip("10.0.0.1"), None, &trusted), ip("10.0.0.1"));
        assert_eq!(
            client_ip(ip("10.0.0.1"), Some("junk"), &trusted),
            ip("10.0.0.1")
        );
        // IPv4-mapped peers are their IPv4 address.
        assert_eq!(
            client_ip(ip("::ffff:127.0.0.1"), None, &[]),
            ip("127.0.0.1")
        );
        assert_eq!(
            client_ip(ip("::ffff:10.0.0.1"), Some("2001:db8::23"), &trusted),
            ip("2001:db8::23")
        );
    }

    #[tokio::test]
    async fn basic_auth() {
        let hash = bcrypt::hash("secret", 4).unwrap();
        let users = vec![("ana".to_string(), hash)];
        let header = |u: &str, p: &str| format!("Basic {}", STANDARD.encode(format!("{u}:{p}")));
        assert!(basic_auth_ok(Some(&header("ana", "secret")), &users).await);
        assert!(!basic_auth_ok(Some(&header("ana", "nope")), &users).await);
        assert!(!basic_auth_ok(Some(&header("bob", "secret")), &users).await);
        assert!(!basic_auth_ok(Some("Bearer x"), &users).await);
        assert!(!basic_auth_ok(None, &users).await);
    }
}
