//! The loopback HTTP server that serves the sites; the site is picked from the Host header
//! (Go's `internal/pages/server.go`, with `http.ServeContent`'s behavior ported by hand).

use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{self, Read, SeekFrom};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use arc_swap::ArcSwap;
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, HOST, LAST_MODIFIED, LOCATION,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use percent_encoding::percent_decode_str;
use rustix::fs::{Mode, OFlags};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use super::rules::{HEADERS_FILE, REDIRECTS_FILE, Rules, parse_headers, parse_redirects};

/// What one host serves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Route {
    /// `None` if the site has no deployments yet.
    pub dir: Option<PathBuf>,
    pub deployment_id: i64,
    pub spa: bool,
}

#[derive(Default)]
pub struct Server {
    routes: ArcSwap<HashMap<String, Route>>,
    /// Each deployment's rules, read once: a deployment folder never changes.
    rules: Mutex<HashMap<PathBuf, Arc<Rules>>>,
}

fn nosniff(h: &mut HeaderMap) {
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
}

impl Server {
    /// Replaces every route at once: requests in flight finish with the previous table.
    pub fn set_routes(&self, routes: HashMap<String, Route>) {
        self.rules.lock().unwrap().retain(|dir, _| routes.values().any(|r| r.dir.as_ref() == Some(dir)));
        self.routes.store(Arc::new(routes));
    }

    pub fn router(self: Arc<Self>) -> Router {
        Router::new().fallback(move |req: Request| {
            let server = self.clone();
            async move { server.handle(req).await }
        })
    }

    fn lookup(&self, host: &str) -> Option<Route> {
        let host = split_host_port(host).to_ascii_lowercase();
        let table = self.routes.load();
        if let Some(r) = table.get(&host) {
            return Some(r.clone());
        }
        // A wildcard domain (*.example.com) covers a single level, as in the proxy and in the
        // certificates; another site's exact domain comes first.
        let (_, parent) = host.split_once('.')?;
        parent.contains('.').then(|| table.get(&format!("*.{parent}")).cloned()).flatten()
    }

    fn load_rules(&self, dir: &Path, root: &OwnedFd) -> Arc<Rules> {
        if let Some(r) = self.rules.lock().unwrap().get(dir) {
            return r.clone();
        }
        let read = |name: &str| {
            let mut buf = Vec::new();
            let (file, _) = open_regular(root, name)?;
            file.take(1 << 20).read_to_end(&mut buf).ok()?;
            Some(buf)
        };
        let rules = Arc::new(Rules {
            redirects: read(REDIRECTS_FILE).map(|d| parse_redirects(&d)).unwrap_or_default(),
            headers: read(HEADERS_FILE).map(|d| parse_headers(&d)).unwrap_or_default(),
        });
        self.rules.lock().unwrap().insert(dir.to_path_buf(), rules.clone());
        rules
    }

    async fn handle(self: Arc<Self>, req: Request) -> Response {
        let (parts, _) = req.into_parts();
        let head = parts.method == Method::HEAD;
        if parts.method != Method::GET && !head {
            let mut h = HeaderMap::new();
            h.insert("allow", HeaderValue::from_static("GET, HEAD"));
            return go_error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed", h, head);
        }
        let host = parts.headers.get(HOST).and_then(|v| v.to_str().ok()).or_else(|| parts.uri.authority().map(|a| a.as_str())).unwrap_or("");
        let Some(route) = self.lookup(host) else {
            return go_error(StatusCode::NOT_FOUND, "404 page not found", HeaderMap::new(), head);
        };
        let Some(dir) = route.dir.clone() else { return placeholder(head) };

        let raw = parts.uri.path();
        if percent_bad(raw) {
            return go_error(StatusCode::BAD_REQUEST, "400 Bad Request", HeaderMap::new(), head);
        }
        // shortcut: file names that are not UTF-8 cannot be requested; upgrade if sites need them.
        let decoded = percent_decode_str(raw).decode_utf8_lossy().into_owned();
        let url_path = clean(&format!("/{decoded}"));
        let query = parts.uri.query().unwrap_or("").to_string();

        let this = self.clone();
        let up = url_path.clone();
        let located = tokio::task::spawn_blocking(move || this.locate(&dir, route.spa, &up)).await;
        let Ok(Some((rules, found))) = located else {
            // The deployment may have been deleted right after reading the table.
            return go_error(StatusCode::SERVICE_UNAVAILABLE, "deployment unavailable", HeaderMap::new(), head);
        };

        let mut h = HeaderMap::new();
        nosniff(&mut h);
        match found {
            Found::Redirect(mut to, code) => {
                // Redirects are applied before files.
                if !to.contains('?') && !query.is_empty() {
                    to = format!("{to}?{query}");
                }
                rules.apply_headers(&mut h, &url_path);
                redirect(h, &decoded, &to, code, head)
            }
            Found::Missing => {
                rules.apply_headers(&mut h, &url_path);
                go_error(StatusCode::NOT_FOUND, "404 page not found", h, head)
            }
            Found::File { file, meta, name, status } => {
                // As in Pages: the browser may store the files, but it must revalidate them. The
                // ETag includes the deployment, so after publishing or rolling back the browser
                // downloads the right version.
                h.insert(CACHE_CONTROL, HeaderValue::from_static("public, max-age=0, must-revalidate"));
                let ns = meta.mtime().wrapping_mul(1_000_000_000).wrapping_add(meta.mtime_nsec());
                let ns = if ns < 0 { format!("-{:x}", ns.unsigned_abs()) } else { format!("{ns:x}") };
                let etag = format!("\"{}-{:x}-{ns}\"", route.deployment_id, meta.len());
                h.insert(ETAG, HeaderValue::from_str(&etag).unwrap());
                // After Dockfly's own headers so the site can override them (e.g. Cache-Control).
                rules.apply_headers(&mut h, &url_path);
                let size = meta.len();
                let file = tokio::fs::File::from_std(file);
                if status != StatusCode::OK {
                    // ServeContent always answers 200; for 404.html it is written by hand.
                    h.insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
                    return match head {
                        // An empty stream, not `Body::empty()`: hyper would add a Content-Length: 0.
                        true => finish(status, h, Body::from_stream(futures_util::stream::empty::<io::Result<axum::body::Bytes>>())),
                        false => {
                            h.insert(CONTENT_LENGTH, size.into());
                            finish(status, h, stream(file, 0, size).await.unwrap_or_else(|_| Body::empty()))
                        }
                    };
                }
                serve_content(h, &name, &meta, file, &parts.headers, head).await
            }
        }
    }

    /// Resolves the path and opens the file in one step, so the file served is the file checked.
    fn locate(&self, dir: &Path, spa: bool, url_path: &str) -> Option<(Arc<Rules>, Found)> {
        let root = rustix::fs::open(dir, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).ok()?;
        let rules = self.load_rules(dir, &root);

        // First, whether the path is a real file (without the SPA mode fallback).
        let mut file = resolve(&root, url_path, false);
        let mut target = url_path.to_string();
        if let Some((to, code)) = rules.find(url_path) {
            if code != 200 {
                return Some((rules, Found::Redirect(to, code)));
            }
            // A rewrite only kicks in if the path is not already a file.
            target = to;
        }
        if file.as_ref().is_none_or(|f| f.status != StatusCode::OK) {
            file = resolve(&root, &target, spa);
        }
        let found = match file {
            Some(f) => Found::File { file: f.file, meta: f.meta, name: f.name, status: f.status },
            None => Found::Missing,
        };
        Some((rules, found))
    }
}

enum Found {
    Redirect(String, u16),
    Missing,
    File { file: File, meta: Metadata, name: String, status: StatusCode },
}

struct Resolved {
    file: File,
    meta: Metadata,
    name: String,
    status: StatusCode,
}

/// Maps a URL path to the file to serve, with the same convention as Cloudflare Pages:
///
/// ```text
/// /            -> index.html
/// /about       -> about, about.html or about/index.html
/// nonexistent  -> index.html (SPA mode), 404.html or an empty 404
/// ```
fn resolve(root: &OwnedFd, url_path: &str, spa: bool) -> Option<Resolved> {
    let p = clean(&format!("/{url_path}"));
    let p = p.trim_start_matches('/');
    if !hidden(p) {
        let candidates = if p.is_empty() { vec!["index.html".to_string()] } else { vec![p.to_string(), format!("{p}.html"), format!("{p}/index.html")] };
        for name in candidates {
            if let Some((file, meta)) = open_regular(root, &name) {
                return Some(Resolved { file, meta, name, status: StatusCode::OK });
            }
        }
    }
    if spa && let Some((file, meta)) = open_regular(root, "index.html") {
        return Some(Resolved { file, meta, name: "index.html".into(), status: StatusCode::OK });
    }
    open_regular(root, "404.html").map(|(file, meta)| Resolved { file, meta, name: "404.html".into(), status: StatusCode::NOT_FOUND })
}

/// Hides the files starting with a dot (.env, .htaccess...), except `.well-known` (domain
/// verifications), and the site's configuration files.
fn hidden(p: &str) -> bool {
    p == REDIRECTS_FILE || p == HEADERS_FILE || p.split('/').any(|seg| seg.starts_with('.') && seg != ".well-known")
}

/// Opens a regular file under `root` walking one component at a time without following
/// symlinks, so nothing in a deployment can point outside it.
fn open_regular(root: &OwnedFd, rel: &str) -> Option<(File, Metadata)> {
    let mut cur: Option<OwnedFd> = None;
    let mut parts = rel.split('/').peekable();
    while let Some(seg) = parts.next() {
        let dir = cur.as_ref().map_or(root.as_fd(), |f| f.as_fd());
        let last = parts.peek().is_none();
        // O_NONBLOCK keeps a FIFO from blocking the open; regular files ignore it.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | if last { OFlags::NONBLOCK } else { OFlags::DIRECTORY };
        let fd = rustix::fs::openat(dir, seg, flags, Mode::empty()).ok()?;
        if last {
            let file = File::from(fd);
            let meta = file.metadata().ok()?;
            return meta.is_file().then_some((file, meta));
        }
        cur = Some(fd);
    }
    None
}

/// Serves an open file like Go's `http.ServeContent`: conditional requests, ranges and the
/// content type. Several ranges at once are answered with the whole file (documented difference).
async fn serve_content(mut h: HeaderMap, name: &str, meta: &Metadata, mut file: tokio::fs::File, req: &HeaderMap, head: bool) -> Response {
    let size = meta.len();
    let modtime = meta.mtime();
    let has_time = modtime != 0 || meta.mtime_nsec() != 0;
    if has_time {
        h.insert(LAST_MODIFIED, HeaderValue::from_str(&httpdate::fmt_http_date(UNIX_EPOCH + std::time::Duration::from_secs(modtime.max(0) as u64))).unwrap());
    }
    let hdr = |n: &str| req.get(n).and_then(|v| v.to_str().ok()).unwrap_or("");
    let etag = h.get(ETAG).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let date = |n: &str| httpdate::parse_http_date(hdr(n)).ok().map(|t| t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64));

    // Preconditions, in RFC 7232 section 6 order.
    let im = hdr("if-match");
    let failed = if im.is_empty() { has_time && date("if-unmodified-since").is_some_and(|t| modtime > t) } else { !etag_list(im, &etag, false) };
    if failed {
        return finish(StatusCode::PRECONDITION_FAILED, h, Body::empty());
    }
    let inm = hdr("if-none-match");
    let not_modified = if inm.is_empty() {
        has_time && date("if-modified-since").is_some_and(|t| modtime <= t)
    } else {
        etag_list(inm, &etag, true)
    };
    if not_modified {
        h.remove(CONTENT_TYPE);
        h.remove(CONTENT_LENGTH);
        h.remove(CONTENT_ENCODING);
        if !etag.is_empty() {
            h.remove(LAST_MODIFIED);
        }
        return finish(StatusCode::NOT_MODIFIED, h, Body::empty());
    }
    let mut range = hdr("range");
    let ir = hdr("if-range");
    if !range.is_empty() && !ir.is_empty() {
        let (tag, _) = scan_etag(ir);
        let keep = if !tag.is_empty() { !etag.is_empty() && tag == etag && tag.starts_with('"') } else { has_time && date("if-range") == Some(modtime) };
        if !keep {
            range = "";
        }
    }

    if !h.contains_key(CONTENT_TYPE) {
        let ext = name.rsplit('/').next().and_then(|n| n.rfind('.').map(|i| n[i..].to_ascii_lowercase()));
        let ctype = match ext.as_deref().and_then(type_by_extension) {
            Some(t) => t,
            None => {
                let mut buf = Vec::new();
                if (&mut file).take(512).read_to_end(&mut buf).await.is_err() || file.seek(SeekFrom::Start(0)).await.is_err() {
                    return go_error(StatusCode::INTERNAL_SERVER_ERROR, "seeker can't seek", h, head);
                }
                detect_content_type(&buf)
            }
        };
        h.insert(CONTENT_TYPE, HeaderValue::from_static(ctype));
    }

    let (mut status, mut start, mut len) = (StatusCode::OK, 0, size);
    match parse_range(range, size) {
        Ok(ranges) if ranges.iter().map(|r| r.1).sum::<u64>() <= size => {
            // shortcut: Go answers a suffix range on an empty file with the invalid "bytes 0--1/0";
            // the empty file is sent whole instead.
            if let [(s, l)] = ranges[..]
                && s + l > 0
            {
                (status, start, len) = (StatusCode::PARTIAL_CONTENT, s, l);
                h.insert(CONTENT_RANGE, HeaderValue::from_str(&format!("bytes {s}-{}/{size}", s + l - 1)).unwrap());
            }
        }
        Ok(_) => {}
        Err(RangeError::NoOverlap) if size == 0 => {}
        Err(e) => {
            // Some clients add a Range header to every request; an empty file ignores it above.
            if matches!(e, RangeError::NoOverlap) {
                h.insert(CONTENT_RANGE, HeaderValue::from_str(&format!("bytes */{size}")).unwrap());
            }
            for k in [CACHE_CONTROL, CONTENT_ENCODING, ETAG, LAST_MODIFIED] {
                h.remove(k);
            }
            return go_error(StatusCode::RANGE_NOT_SATISFIABLE, e.message(), h, head);
        }
    }
    h.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(CONTENT_LENGTH, len.into());
    if head {
        return finish(status, h, Body::empty());
    }
    match stream(file, start, len).await {
        Ok(body) => finish(status, h, body),
        Err(_) => go_error(StatusCode::INTERNAL_SERVER_ERROR, "error reading the file", HeaderMap::new(), head),
    }
}

/// The body of `len` bytes of the file from `start`, read as the client takes them.
async fn stream(mut file: tokio::fs::File, start: u64, len: u64) -> io::Result<Body> {
    file.seek(SeekFrom::Start(start)).await?;
    Ok(Body::from_stream(ReaderStream::with_capacity(file.take(len), 64 * 1024)))
}

fn finish(status: StatusCode, headers: HeaderMap, body: Body) -> Response {
    let mut r = Response::new(body);
    *r.status_mut() = status;
    *r.headers_mut() = headers;
    r
}

/// Go's `http.Error`: a plain text answer.
fn go_error(status: StatusCode, msg: &str, mut h: HeaderMap, head: bool) -> Response {
    h.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    nosniff(&mut h);
    text(status, h, format!("{msg}\n"), head)
}

fn text(status: StatusCode, mut h: HeaderMap, body: String, head: bool) -> Response {
    h.insert(CONTENT_LENGTH, body.len().into());
    finish(status, h, if head { Body::empty() } else { Body::from(body) })
}

fn placeholder(head: bool) -> Response {
    let mut h = HeaderMap::new();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let body = r#"<!doctype html><meta charset="utf-8"><title>Site not deployed</title>
<style>body{font-family:system-ui,sans-serif;display:grid;place-items:center;min-height:100vh;margin:0;color:#555}</style>
<div><h1>This site has no deployments yet</h1><p>Upload the files from the Dockfly panel.</p></div>"#;
    text(StatusCode::NOT_FOUND, h, body.to_string(), head)
}

/// Go's `http.Redirect`. `old_path` is the request's path, for relative targets.
fn redirect(mut h: HeaderMap, old_path: &str, to: &str, code: u16, head: bool) -> Response {
    let mut url = to.to_string();
    let scheme = to.split_once(':').is_some_and(|(s, _)| s.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) && s.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)));
    if !scheme {
        if !url.starts_with('/') {
            let old = if old_path.is_empty() { "/" } else { old_path };
            url = format!("{}{url}", &old[..old.rfind('/').map_or(0, |i| i + 1)]);
        }
        let (path, query) = url.split_at(url.find('?').unwrap_or(url.len()));
        let mut cleaned = clean(path);
        if path.ends_with('/') && !cleaned.ends_with('/') {
            cleaned.push('/');
        }
        url = format!("{cleaned}{query}");
    }
    let had_type = h.contains_key(CONTENT_TYPE);
    let escaped: String = url.bytes().map(|b| if b >= 0x80 { format!("%{b:02X}") } else { (b as char).to_string() }).collect();
    h.insert(LOCATION, HeaderValue::from_str(&escaped).unwrap_or_else(|_| HeaderValue::from_static("/")));
    h.remove(CONTENT_LENGTH);
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::FOUND);
    if had_type {
        return text(status, h, String::new(), true);
    }
    h.insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    let html = url.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&#34;").replace('\'', "&#39;");
    let body = format!("<a href=\"{html}\">{}</a>.\n\n", status.canonical_reason().unwrap_or(""));
    text(status, h, body, head)
}

/// Go's `path.Clean`.
fn clean(p: &str) -> String {
    let rooted = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !rooted {
                    out.push("..");
                }
            }
            s => out.push(s),
        }
    }
    match (rooted, out.is_empty()) {
        (true, _) => format!("/{}", out.join("/")),
        (false, true) => ".".into(),
        _ => out.join("/"),
    }
}

/// A `%` not followed by two hex digits: Go answers 400 before the handler runs.
fn percent_bad(p: &str) -> bool {
    let b = p.as_bytes();
    b.iter().enumerate().any(|(i, c)| *c == b'%' && !(b.len() > i + 2 && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit()))
}

/// Go's `net.SplitHostPort` when it succeeds, otherwise the host unchanged.
fn split_host_port(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return match rest.split_once("]:") {
            Some((h, _)) => h,
            None => host,
        };
    }
    match host.split_once(':') {
        Some((h, port)) if !port.contains(':') => h,
        _ => host,
    }
}

// ---- conditional requests and ranges ----

/// An entity tag at the start of `s` and the text after it, or empty strings.
fn scan_etag(s: &str) -> (&str, &str) {
    let s = s.trim_matches([' ', '\t', '\r', '\n']);
    let b = s.as_bytes();
    let start = if s.starts_with("W/") { 2 } else { 0 };
    if b.len() < start + 2 || b[start] != b'"' {
        return ("", "");
    }
    for (i, c) in b.iter().enumerate().skip(start + 1) {
        match c {
            0x21 | 0x23..=0x7E | 0x80.. => {}
            b'"' => return (&s[..=i], &s[i + 1..]),
            _ => return ("", ""),
        }
    }
    ("", "")
}

/// Whether `etag` is in a comma separated list of entity tags (or the list is `*`).
fn etag_list(mut list: &str, etag: &str, weak: bool) -> bool {
    loop {
        list = list.trim_matches([' ', '\t', '\r', '\n']);
        if list.is_empty() {
            return false;
        }
        if let Some(rest) = list.strip_prefix(',') {
            list = rest;
            continue;
        }
        if list.starts_with('*') {
            return true;
        }
        let (tag, rest) = scan_etag(list);
        if tag.is_empty() {
            return false;
        }
        let eq = if weak { tag.trim_start_matches("W/") == etag.trim_start_matches("W/") } else { tag == etag && tag.starts_with('"') };
        if eq {
            return true;
        }
        list = rest;
    }
}

enum RangeError {
    Invalid,
    NoOverlap,
}

impl RangeError {
    fn message(&self) -> &'static str {
        match self {
            Self::Invalid => "invalid range",
            Self::NoOverlap => "invalid range: failed to overlap",
        }
    }
}

/// `(start, length)` of each requested range, as in Go's `parseRange`.
fn parse_range(s: &str, size: u64) -> Result<Vec<(u64, u64)>, RangeError> {
    let Some(spec) = (!s.is_empty()).then(|| s.strip_prefix("bytes=")) else { return Ok(vec![]) };
    let spec = spec.ok_or(RangeError::Invalid)?;
    let (mut out, mut no_overlap) = (Vec::new(), false);
    for ra in spec.split(',').map(str::trim).filter(|r| !r.is_empty()) {
        let (start, end) = ra.split_once('-').ok_or(RangeError::Invalid)?;
        let (start, end) = (start.trim(), end.trim());
        if start.is_empty() {
            // A suffix: the last `end` bytes.
            if end.is_empty() || end.starts_with('-') {
                return Err(RangeError::Invalid);
            }
            let n = end.parse::<i64>().ok().filter(|n| *n >= 0).ok_or(RangeError::Invalid)? as u64;
            let n = n.min(size);
            out.push((size - n, n));
        } else {
            let s = start.parse::<i64>().ok().filter(|n| *n >= 0).ok_or(RangeError::Invalid)? as u64;
            if s >= size {
                no_overlap = true;
                continue;
            }
            let len = if end.is_empty() {
                size - s
            } else {
                let e = end.parse::<i64>().map_err(|_| RangeError::Invalid)?;
                if e < 0 || (e as u64) < s {
                    return Err(RangeError::Invalid);
                }
                (e as u64).min(size - 1) - s + 1
            };
            out.push((s, len));
        }
    }
    if no_overlap && out.is_empty() { Err(RangeError::NoOverlap) } else { Ok(out) }
}

// ---- content types ----

/// Go 1.26's built-in table (`builtinTypesLower`), which is all a `scratch` image has, plus a few
/// font and manifest types that Go would sniff as plain text or binary.
fn type_by_extension(ext: &str) -> Option<&'static str> {
    Some(match ext {
        ".ai" | ".eps" | ".ps" => "application/postscript",
        ".apk" => "application/vnd.android.package-archive",
        ".apng" => "image/apng",
        ".avif" => "image/avif",
        ".bin" | ".com" | ".exe" => "application/octet-stream",
        ".bmp" => "image/bmp",
        ".css" => "text/css; charset=utf-8",
        ".csv" => "text/csv; charset=utf-8",
        ".doc" => "application/msword",
        ".docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ".ehtml" | ".htm" | ".html" | ".shtml" => "text/html; charset=utf-8",
        ".eml" => "message/rfc822",
        ".flac" => "audio/flac",
        ".gif" => "image/gif",
        ".gz" => "application/gzip",
        ".ico" => "image/vnd.microsoft.icon",
        ".ics" => "text/calendar; charset=utf-8",
        ".jfif" | ".jpeg" | ".jpg" | ".pjp" | ".pjpeg" => "image/jpeg",
        ".js" | ".mjs" => "text/javascript; charset=utf-8",
        ".json" => "application/json",
        ".m4a" => "audio/mp4",
        ".mp3" => "audio/mpeg",
        ".mp4" => "video/mp4",
        ".oga" | ".ogg" | ".opus" => "audio/ogg",
        ".ogv" => "video/ogg",
        ".pdf" => "application/pdf",
        ".png" => "image/png",
        ".ppt" => "application/vnd.ms-powerpoint",
        ".pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        ".rdf" => "application/rdf+xml",
        ".rtf" => "application/rtf",
        ".svg" => "image/svg+xml",
        ".text" | ".txt" => "text/plain; charset=utf-8",
        ".tif" | ".tiff" => "image/tiff",
        ".vtt" => "text/vtt; charset=utf-8",
        ".wasm" => "application/wasm",
        ".wav" => "audio/wav",
        ".webm" => "audio/webm",
        ".webp" => "image/webp",
        ".xbl" | ".xml" | ".xsl" => "text/xml; charset=utf-8",
        ".xbm" => "image/x-xbitmap",
        ".xht" | ".xhtml" => "application/xhtml+xml",
        ".xls" => "application/vnd.ms-excel",
        ".xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ".zip" => "application/zip",
        // Outside Go's table: a specific type serves browsers better than the sniff.
        ".woff" => "font/woff",
        ".woff2" => "font/woff2",
        ".ttf" => "font/ttf",
        ".otf" => "font/otf",
        ".webmanifest" => "application/manifest+json",
        _ => return None,
    })
}

/// Go's `http.DetectContentType`: the first 512 bytes decide.
fn detect_content_type(data: &[u8]) -> &'static str {
    let data = &data[..data.len().min(512)];
    let ws = data.iter().take_while(|b| matches!(b, b'\t' | b'\n' | 0x0c | b'\r' | b' ')).count();
    let (trimmed, html) = (&data[ws..], "text/html; charset=utf-8");
    for tag in [
        "<!DOCTYPE HTML", "<HTML", "<HEAD", "<SCRIPT", "<IFRAME", "<H1", "<DIV", "<FONT", "<TABLE", "<A", "<STYLE", "<TITLE", "<B", "<BODY", "<BR", "<P", "<!--",
    ] {
        let t = tag.as_bytes();
        if trimmed.len() > t.len() && trimmed[..t.len()].eq_ignore_ascii_case(t) && matches!(trimmed[t.len()], b' ' | b'>') {
            return html;
        }
    }
    if trimmed.starts_with(b"<?xml") {
        return "text/xml; charset=utf-8";
    }
    // (prefix, mask or None, type); a mask byte of 0 skips the data byte.
    let riff = |kind: &[u8; 4]| data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == kind;
    let starts = |p: &[u8]| data.starts_with(p);
    if starts(b"%PDF-") {
        return "application/pdf";
    }
    if starts(b"%!PS-Adobe-") {
        return "application/postscript";
    }
    // Byte order marks: the signatures are four bytes long.
    if data.len() >= 4 {
        if starts(b"\xFE\xFF") {
            return "text/plain; charset=utf-16be";
        }
        if starts(b"\xFF\xFE") {
            return "text/plain; charset=utf-16le";
        }
        if starts(b"\xEF\xBB\xBF") {
            return "text/plain; charset=utf-8";
        }
    }
    if starts(b"\x00\x00\x01\x00") || starts(b"\x00\x00\x02\x00") {
        return "image/x-icon";
    }
    if starts(b"BM") {
        return "image/bmp";
    }
    if starts(b"GIF87a") || starts(b"GIF89a") {
        return "image/gif";
    }
    if riff(b"WEBP") && data.len() >= 14 && &data[12..14] == b"VP" {
        return "image/webp";
    }
    if starts(b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if starts(b"\xFF\xD8\xFF") {
        return "image/jpeg";
    }
    if data.len() >= 12 && starts(b"FORM") && &data[8..12] == b"AIFF" {
        return "audio/aiff";
    }
    if starts(b"ID3") {
        return "audio/mpeg";
    }
    if starts(b"OggS\x00") {
        return "application/ogg";
    }
    if starts(b"MThd\x00\x00\x00\x06") {
        return "audio/midi";
    }
    if riff(b"AVI ") {
        return "video/avi";
    }
    if riff(b"WAVE") {
        return "audio/wave";
    }
    if data.len() >= 12 {
        let box_size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        if data.len() >= box_size && box_size.is_multiple_of(4) && &data[4..8] == b"ftyp" && (8..box_size).step_by(4).any(|st| st != 12 && &data[st..st + 3] == b"mp4") {
            return "video/mp4";
        }
    }
    if starts(b"\x1A\x45\xDF\xA3") {
        return "video/webm";
    }
    if data.len() >= 36 && &data[34..36] == b"LP" {
        return "application/vnd.ms-fontobject";
    }
    for (sig, ct) in [
        (&b"\x00\x01\x00\x00"[..], "font/ttf"),
        (b"OTTO", "font/otf"),
        (b"ttcf", "font/collection"),
        (b"wOFF", "font/woff"),
        (b"wOF2", "font/woff2"),
        (b"\x1F\x8B\x08", "application/x-gzip"),
        (b"PK\x03\x04", "application/zip"),
        (b"Rar!\x1A\x07\x00", "application/x-rar-compressed"),
        (b"Rar!\x1A\x07\x01\x00", "application/x-rar-compressed"),
        (b"\x00\x61\x73\x6D", "application/wasm"),
    ] {
        if starts(sig) {
            return ct;
        }
    }
    let binary = trimmed.iter().any(|b| matches!(b, 0..=0x08 | 0x0B | 0x0E..=0x1A | 0x1C..=0x1F));
    if binary { "application/octet-stream" } else { "text/plain; charset=utf-8" }
}

#[cfg(test)]
mod tests {
    use super::detect_content_type;

    #[test]
    fn fontobject_checks_only_the_signature_bytes() {
        // Go's mask ignores bytes 0-33 and checks "LP" at 34-35.
        let mut data = vec![0x41u8; 34];
        data.extend_from_slice(b"LP");
        assert_eq!(detect_content_type(&data), "application/vnd.ms-fontobject");
    }
}
