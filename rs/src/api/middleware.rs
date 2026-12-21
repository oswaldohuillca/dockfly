use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use axum::body::{Body, HttpBody};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ipnet::IpNet;

use super::errors::{ApiError, INTERNAL, JSON_REQUIRED};

#[derive(Clone)]
pub struct RequestId(pub String);

/// The client's real IP, when it could be resolved.
#[derive(Clone, Copy)]
pub struct ClientIp(pub IpAddr);

/// Has to accompany multipart uploads: an HTML form on another site can't add headers.
pub const UPLOAD_HEADER: &str = "X-Dockfly-Upload";

pub async fn request_id(mut req: Request, next: Next) -> Response {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = format!("{:x}-{:06}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    req.extensions_mut().insert(RequestId(id));
    next.run(req).await
}

/// Resolves the client IP. X-Forwarded-For is only trusted when the request
/// comes from a declared proxy: otherwise anyone could forge the header and
/// slip past the attempt limit.
pub async fn client_ip(State(trusted): State<Arc<Vec<IpNet>>>, mut req: Request, next: Next) -> Response {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    let xff: Vec<&str> = req
        .headers()
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    if let Some(ip) = resolve_client_ip(peer, &xff, &trusted) {
        req.extensions_mut().insert(ClientIp(ip));
    }
    next.run(req).await
}

/// Same rules as chi's `ClientIPFromXFF` / `ClientIPFromRemoteAddr`.
fn resolve_client_ip(peer: Option<IpAddr>, xff: &[&str], trusted: &[IpNet]) -> Option<IpAddr> {
    let peer = peer.map(|p| p.to_canonical());
    if trusted.is_empty() {
        return peer;
    }
    let peer = peer?;
    if !trusted.iter().any(|n| n.contains(&peer)) {
        return Some(peer);
    }
    // Walk the header right to left, skipping the trusted hops.
    for entry in xff.iter().rev().flat_map(|h| h.rsplit(',')) {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        // Fail closed on an unparsable entry.
        let ip = entry.parse::<IpAddr>().ok()?.to_canonical();
        if !trusted.iter().any(|n| n.contains(&ip)) {
            return Some(ip);
        }
    }
    None
}

/// Paths whose rest is a secret: a deploy hook's and an invitation's (Go logs them).
const SECRET_PATHS: [&str; 2] = ["/api/hooks/deploy/", "/api/invite/"];

/// Logs API requests; the panel's static files are skipped.
pub async fn request_log(req: Request, next: Next) -> Response {
    if !req.uri().path().starts_with("/api/") {
        return next.run(req).await;
    }
    let method = req.method().clone();
    let mut path = req.uri().path().to_string();
    if let Some(prefix) = SECRET_PATHS.iter().find(|p| path.starts_with(**p)) {
        path.replace_range(prefix.len().., "***");
    }
    let ip = req.extensions().get::<ClientIp>().map(|c| c.0.to_string()).unwrap_or_default();
    let id = req.extensions().get::<RequestId>().map(|r| r.0.clone()).unwrap_or_default();
    let start = Instant::now();
    let res = next.run(req).await;
    let status = res.status().as_u16();
    let duration = start.elapsed();
    if status >= 500 {
        tracing::error!(%method, %path, status, ?duration, ip, request_id = id, "http");
    } else if method == Method::GET && status < 400 {
        // The panel's periodic polling adds nothing.
        tracing::debug!(%method, %path, status, ?duration, ip, request_id = id, "http");
    } else {
        tracing::info!(%method, %path, status, ?duration, ip, request_id = id, "http");
    }
    res
}

/// Runs the handler in its own task. As in Go, it goes on when the client disconnects, instead of
/// stopping between saving a change and applying it. The response body still ends with the client.
pub async fn run_to_the_end(req: Request, next: Next) -> Response {
    match tokio::spawn(next.run(req)).await {
        Ok(res) => res,
        // For `CatchPanicLayer`, as if the handler had run here.
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(e) => super::errors::internal(e).into_response(),
    }
}

/// Handler for `CatchPanicLayer`: a panic becomes a JSON 500.
pub fn on_panic(err: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let msg = err
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| err.downcast_ref::<String>().cloned())
        .unwrap_or_default();
    tracing::error!(panic = msg, "panic in handler");
    INTERNAL.into_response()
}

/// Protects the panel: no framing (clickjacking), no content-type sniffing,
/// and a limit on where resources may be loaded from.
pub async fn security_headers(req: Request, next: Next) -> Response {
    const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
        img-src 'self' data:; font-src 'self'; connect-src 'self'; \
        frame-ancestors 'none'; base-uri 'none'; object-src 'none'";
    let https = req.headers().get("x-forwarded-proto").is_some_and(|v| v == "https");
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    h.insert("content-security-policy", HeaderValue::from_static(CSP));
    if https {
        h.insert(
            "strict-transport-security",
            HeaderValue::from_static("max-age=31536000; includeSubDomains"),
        );
    }
    res
}

/// Like chi's `middleware.NoCache`. chi sets these headers before the handler runs, so a
/// handler's own value wins: only the missing ones are inserted.
pub async fn no_cache(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    for (name, value) in [
        (header::EXPIRES, "Thu, 01 Jan 1970 00:00:00 UTC"),
        (header::CACHE_CONTROL, "no-cache, no-store, no-transform, must-revalidate, private, max-age=0"),
        (header::PRAGMA, "no-cache"),
        (HeaderName::from_static("x-accel-expires"), "0"),
    ] {
        if !h.contains_key(&name) {
            h.insert(name, HeaderValue::from_static(value));
        }
    }
    res
}

/// Go's `http.NewCrossOriginProtection`: rejects state-changing browser
/// requests that do not come from the same origin (including another
/// subdomain of the same site, which SameSite=Strict does not stop).
/// Non-browser clients carry neither Sec-Fetch-Site nor Origin, so they pass.
pub async fn cross_origin(req: Request, next: Next) -> Response {
    if let Some(reason) = cross_origin_violation(&req) {
        let mut res = (StatusCode::FORBIDDEN, format!("{reason}\n")).into_response();
        res.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        res.headers_mut().insert("x-content-type-options", HeaderValue::from_static("nosniff"));
        return res;
    }
    next.run(req).await
}

fn cross_origin_violation(req: &Request) -> Option<&'static str> {
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return None;
    }
    let get = |name: &str| req.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("");
    match get("sec-fetch-site") {
        "" => {}
        "same-origin" | "none" => return None,
        _ => return Some("cross-origin request detected from Sec-Fetch-Site header"),
    }
    let origin = get("origin");
    if origin.is_empty() {
        return None;
    }
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()))
        .unwrap_or("");
    (origin_host(origin) != Some(host)).then_some(
        "cross-origin request detected, and/or browser is out of date: \
         Sec-Fetch-Site is missing, and Origin does not match Host",
    )
}

/// The host[:port] of an Origin value, or None when it has none (e.g. "null").
fn origin_host(origin: &str) -> Option<&str> {
    let rest = origin.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    Some(authority.rsplit('@').next()?).filter(|h| !h.is_empty())
}

/// Requires a JSON Content-Type on state-changing requests. Together with
/// SameSite=Strict and `cross_origin`, it blocks CSRF from HTML forms. The
/// only exception is panel uploads, which carry a header of their own.
pub async fn json_only(req: Request, next: Next) -> Response {
    let has_body = req.body().size_hint().exact() != Some(0);
    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS)
        && has_body
        && !content_type(&req).starts_with("application/json")
        && !is_multipart_upload(&req)
    {
        return JSON_REQUIRED.into_response();
    }
    next.run(req).await
}

fn content_type(req: &Request<Body>) -> &str {
    req.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("")
}

/// Whether the request is a genuine panel upload.
pub fn is_multipart_upload(req: &Request<Body>) -> bool {
    let media_type = content_type(req).split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    media_type == "multipart/form-data" && req.headers().get(UPLOAD_HEADER).is_some_and(|v| v == "1")
}

/// Fallbacks under /api.
pub async fn not_found() -> ApiError {
    super::errors::ROUTE_NOT_FOUND
}

pub async fn method_not_allowed() -> ApiError {
    super::errors::METHOD_NOT_ALLOWED
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }
    fn nets(s: &[&str]) -> Vec<IpNet> {
        s.iter().map(|n| n.parse().unwrap()).collect()
    }

    #[test]
    fn xff_is_ignored_without_trusted_proxies() {
        assert_eq!(resolve_client_ip(Some(ip("9.9.9.9")), &["1.1.1.1"], &[]), Some(ip("9.9.9.9")));
    }

    #[test]
    fn xff_is_ignored_from_an_untrusted_peer() {
        let t = nets(&["10.0.0.0/8"]);
        assert_eq!(resolve_client_ip(Some(ip("9.9.9.9")), &["1.1.1.1"], &t), Some(ip("9.9.9.9")));
    }

    #[test]
    fn xff_skips_trusted_hops_from_the_right() {
        let t = nets(&["10.0.0.0/8"]);
        let xff = ["6.6.6.6, 1.1.1.1, 10.1.1.1"];
        assert_eq!(resolve_client_ip(Some(ip("10.0.0.2")), &xff, &t), Some(ip("1.1.1.1")));
        assert_eq!(resolve_client_ip(Some(ip("10.0.0.2")), &["garbage"], &t), None);
        assert_eq!(resolve_client_ip(Some(ip("10.0.0.2")), &[], &t), None);
    }

    #[test]
    fn origin_host_parsing() {
        assert_eq!(origin_host("https://panel.example:8443"), Some("panel.example:8443"));
        assert_eq!(origin_host("null"), None);
    }
}
