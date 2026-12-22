//! The HTTP client shared by the providers: SSRF limits, redirect rules, escaping and bounded reads
//! (Go's `client` in `internal/gitprovider` and `egress.SafeTransport`).

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, LOCATION};
use reqwest::{Method, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::Value;
use url::{Host, Url};

use super::{Error, GITLAB, Options};

/// Limit of a whole API call: every redirect and the body. Downloads have none: the build's limit applies.
const API_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY: usize = 10 << 20;
const MAX_ERROR_BODY: usize = 1 << 20;
/// Go's client gives up when it would send an eleventh request.
const MAX_REQUESTS: usize = 10;

const PRIVATE_TOKEN: HeaderName = HeaderName::from_static("private-token");

/// What Go's `url.PathEscape` escapes.
const PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-').remove(b'_').remove(b'.').remove(b'~')
    .remove(b'$').remove(b'&').remove(b'+').remove(b':').remove(b'=').remove(b'@');
const QUERY: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

/// Redirects are followed by hand in `send`: reqwest would keep `PRIVATE-TOKEN` across hosts.
static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    crate::install_crypto_provider();
    reqwest::Client::builder()
        .user_agent("Dockfly")
        .connect_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(SafeResolver))
        .build()
        .expect("the HTTP client's settings are fixed")
});

/// Go's `url.PathEscape`, for links that a browser opens.
pub(super) fn path_escape(s: &str) -> String {
    utf8_percent_encode(s, PATH).to_string()
}

/// One path segment of a request, escaped. `.` and `..` are refused: the `url` crate would
/// resolve them and the request would reach another endpoint.
pub(super) fn segment(s: &str) -> Result<String, Error> {
    if s == "." || s == ".." {
        return Err(Error::Other(format!("invalid name: {s:?}")));
    }
    Ok(path_escape(s))
}

/// Go's `url.QueryEscape`.
pub(super) fn query_escape(s: &str) -> String {
    utf8_percent_encode(s, QUERY).to_string().replace("%20", "+")
}

/// Go's `url.Values.Encode`; the caller passes the pairs sorted by key.
pub(super) fn query(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{k}={}", query_escape(v))).collect::<Vec<_>>().join("&")
}

/// An absolute http(s) URL that a user typed. The `url` crate also takes `https:host`; Go does not.
pub(super) fn parse_http_url(raw: &str) -> Option<Url> {
    let (scheme, _) = raw.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    Url::parse(raw).ok()
}

/// The addresses that must not be reached even when an admin configures the destination: the cloud
/// metadata endpoint (169.254.169.254, fe80::/10) and the unspecified address. Loopback and private
/// ones are allowed, for a self-hosted GitLab.
pub(crate) fn link_local_or_unspecified(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_link_local() || v4.is_unspecified() || v4.octets()[..3] == [224, 0, 0],
        IpAddr::V6(v6) => v6.is_unicast_link_local() || v6.is_unspecified() || v6.segments()[0] & 0xff0f == 0xff02,
    }
}

fn not_allowed(ip: IpAddr) -> String {
    format!("destination not allowed (metadata/link-local): {}", ip.to_canonical())
}

/// Drops the refused addresses of a DNS answer; an error if none is left.
fn filter_answer(addrs: impl Iterator<Item = SocketAddr>) -> Result<Vec<SocketAddr>, String> {
    let (refused, allowed): (Vec<_>, Vec<_>) = addrs.partition(|a| link_local_or_unspecified(a.ip()));
    match refused.first() {
        Some(a) if allowed.is_empty() => Err(not_allowed(a.ip())),
        _ => Ok(allowed),
    }
}

/// Filters what the connection will really use, so a DNS answer that changes gains nothing.
pub(crate) struct SafeResolver;

impl reqwest::dns::Resolve for SafeResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addrs = filter_answer(tokio::net::lookup_host((name.as_str(), 0)).await?)?;
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The resolver never sees hosts that are IP literals, so they are checked before sending.
fn check_destination(url: &Url) -> Result<(), Error> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::Other(format!("unsupported protocol scheme {:?}", url.scheme())));
    }
    let ip: IpAddr = match url.host() {
        Some(Host::Ipv4(ip)) => ip.into(),
        Some(Host::Ipv6(ip)) => ip.into(),
        _ => return Ok(()),
    };
    if link_local_or_unspecified(ip) { Err(Error::Other(not_allowed(ip))) } else { Ok(()) }
}

/// The causes of a network error, without the URL: a redirect's may carry a temporary token.
pub(crate) fn network_error(e: reqwest::Error) -> Error {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        text += &format!(": {s}");
        source = s.source();
    }
    Error::Other(text)
}

/// Whether a redirect may carry the credentials along: only to the same origin, since another scheme
/// or port may be another server, or from http to https on the same host with the default ports,
/// which is how an instance saved as `http://` sends its users to TLS.
fn keeps_credentials(from: &Url, to: &Url) -> bool {
    let at = |u: &Url, scheme, port| u.scheme() == scheme && u.port_or_known_default() == Some(port);
    from.origin() == to.origin() || (at(from, "http", 80) && at(to, "https", 443) && from.host() == to.host())
}

/// Hides the secrets we sent, in case the server echoes them in its message.
pub(super) fn mask(text: &str, secrets: &[&str]) -> String {
    secrets.iter().filter(|s| !s.is_empty()).fold(text.to_string(), |t, s| t.replace(s, "***"))
}

/// A request that can be sent again after a redirect. Never `Debug`: it holds credentials.
struct Outgoing {
    method: Method,
    url: Url,
    headers: HeaderMap,
    body: Option<Vec<u8>>,
}

impl Outgoing {
    fn new(method: Method, url: &str) -> Result<Outgoing, Error> {
        let url = Url::parse(url).map_err(|e| Error::Other(format!("invalid URL: {e}")))?;
        Ok(Outgoing { method, url, headers: HeaderMap::new(), body: None })
    }

    /// Follows redirects as Go does, except that credentials stop where `keeps_credentials` says.
    async fn send(mut self) -> Result<Response, Error> {
        for _ in 0..MAX_REQUESTS {
            check_destination(&self.url)?;
            let mut req = HTTP.request(self.method.clone(), self.url.clone()).headers(self.headers.clone());
            if let Some(body) = &self.body {
                req = req.body(body.clone());
            }
            let resp = req.send().await.map_err(network_error)?;
            match resp.headers().get(LOCATION) {
                Some(to) if matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) => self.redirect(resp.status(), to)?,
                _ => return Ok(resp),
            }
        }
        Err(Error::Other(format!("stopped after {MAX_REQUESTS} redirects")))
    }

    fn redirect(&mut self, status: StatusCode, location: &HeaderValue) -> Result<(), Error> {
        let to = std::str::from_utf8(location.as_bytes()).ok().and_then(|l| self.url.join(l).ok());
        let to = to.ok_or_else(|| Error::Other("failed to parse Location header".into()))?;
        if matches!(status.as_u16(), 301..=303) {
            self.body = None;
            self.headers.remove(CONTENT_TYPE);
            if self.method != Method::HEAD {
                self.method = Method::GET;
            }
        }
        if !keeps_credentials(&self.url, &to) {
            self.headers.remove(AUTHORIZATION);
            self.headers.remove(PRIVATE_TOKEN);
            // Bodies hold webhook secrets, OAuth client secrets and refresh tokens.
            if self.body.is_some() {
                return Err(Error::Other("the server redirected the request to another address; use that address as the URL".into()));
            }
        }
        self.url = to;
        Ok(())
    }
}

/// Reads at most `limit` bytes of the body.
async fn read_body(mut resp: Response, limit: usize) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    while body.len() < limit {
        let Some(chunk) = resp.chunk().await.map_err(network_error)? else { break };
        body.extend_from_slice(&chunk[..chunk.len().min(limit - body.len())]);
    }
    Ok(body)
}

/// Decodes like Go's `encoding/json`: a null leaves the zero value and invalid UTF-8 is replaced.
/// The error has no detail because serde's text quotes the values, which may be tokens.
pub(super) fn go_json<T: DeserializeOwned + Default>(body: &[u8]) -> Result<T, Error> {
    fn drop_nulls(v: &mut Value) {
        match v {
            Value::Object(m) => {
                m.retain(|_, v| !v.is_null());
                m.values_mut().for_each(drop_nulls);
            }
            Value::Array(a) => a.iter_mut().for_each(drop_nulls),
            _ => {}
        }
    }
    let invalid = |_| Error::Other("invalid JSON".into());
    let mut v: Value = serde_json::from_str(&String::from_utf8_lossy(body)).map_err(invalid)?;
    if v.is_null() {
        return Ok(T::default());
    }
    drop_nulls(&mut v);
    serde_json::from_value(v).map_err(invalid)
}

async fn within<T>(limit: Duration, call: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    let late = |_| Error::Other("context deadline exceeded (Client.Timeout exceeded)".into());
    tokio::time::timeout(limit, call).await.map_err(late)?
}

/// Posts a form with no credentials in the headers, and returns the status and the body.
pub(super) async fn post_form(url: &str, form: String) -> Result<(StatusCode, Vec<u8>), Error> {
    let mut req = Outgoing::new(Method::POST, url)?;
    req.headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/x-www-form-urlencoded"));
    req.headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    req.body = Some(form.into_bytes());
    within(API_TIMEOUT, async {
        let resp = req.send().await?;
        Ok((resp.status(), read_body(resp, MAX_BODY).await?))
    })
    .await
}

/// One provider's API with one token. Never `Debug`.
pub(super) struct Client {
    base: String,
    /// Empty: no authentication is sent.
    token: String,
    provider: &'static str,
    pub(super) opts: Options,
}

impl Client {
    pub(super) fn new(provider: &'static str, base: &str, token: &str, opts: Options) -> Client {
        Client { base: base.trim_end_matches('/').into(), token: token.into(), provider, opts }
    }

    fn outgoing(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Outgoing, Error> {
        let mut req = Outgoing::new(method, &format!("{}{path}", self.base))?;
        if let Some(body) = body {
            req.headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            req.body = Some(body.to_string().into_bytes());
        }
        if self.provider != GITLAB {
            req.headers.insert(ACCEPT, HeaderValue::from_static("application/vnd.github+json"));
            req.headers.insert("x-github-api-version", HeaderValue::from_static("2022-11-28"));
        }
        if !self.token.is_empty() {
            let (name, value) = if self.provider == GITLAB && !self.opts.oauth {
                (PRIVATE_TOKEN, self.token.clone())
            } else {
                (AUTHORIZATION, format!("Bearer {}", self.token))
            };
            let mut value = HeaderValue::from_bytes(value.as_bytes())
                .map_err(|_| Error::Other(format!("net/http: invalid header field value for \"{name}\"")))?;
            value.set_sensitive(true);
            req.headers.insert(name, value);
        }
        Ok(req)
    }

    async fn send(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Response, Error> {
        let resp = self.outgoing(method, path, body)?.send().await?;
        let status = resp.status().as_u16();
        if status < 300 {
            return Ok(resp);
        }
        let body = read_body(resp, MAX_ERROR_BODY).await.unwrap_or_default();
        let v: Value = serde_json::from_slice(&body).unwrap_or_default();
        let text = |k: &str| v[k].as_str().filter(|s| !s.is_empty());
        let message = mask(text("message").or(text("error")).unwrap_or_default(), &[&self.token]);
        Err(Error::Api { status, message })
    }

    /// Calls the API and decodes its JSON answer.
    pub(super) async fn json<T: DeserializeOwned + Default>(&self, method: Method, path: &str, body: Option<&Value>) -> Result<T, Error> {
        within(API_TIMEOUT, async { go_json(&read_body(self.send(method, path, body).await?, MAX_BODY).await?) }).await
    }

    /// Calls the API and ignores its answer.
    pub(super) async fn run(&self, method: Method, path: &str, body: Option<&Value>) -> Result<(), Error> {
        within(API_TIMEOUT, async { self.send(method, path, body).await.map(drop) }).await
    }

    /// Asks for a file. GitHub and GitLab may redirect to a storage host with a temporary link.
    pub(super) async fn download(&self, path: &str) -> Result<Response, Error> {
        self.send(Method::GET, path, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFUSED: [&str; 5] = ["169.254.169.254", "fe80::1", "0.0.0.0", "::", "::ffff:169.254.169.254"];
    const ALLOWED: [&str; 6] = ["127.0.0.1", "::1", "10.0.0.5", "192.168.1.1", "8.8.8.8", "fd00::1"];

    fn addr(ip: &str) -> SocketAddr {
        SocketAddr::new(ip.parse().unwrap(), 443)
    }

    #[test]
    fn refuses_link_local_dns_answers() {
        for ip in REFUSED {
            let err = filter_answer([addr(ip)].into_iter()).unwrap_err();
            let shown = ip.trim_start_matches("::ffff:");
            assert_eq!(err, format!("destination not allowed (metadata/link-local): {shown}"));
            // A mixed answer keeps only what is allowed.
            assert_eq!(filter_answer([addr(ip), addr("10.0.0.5")].into_iter()).unwrap(), [addr("10.0.0.5")]);
        }
        for ip in ALLOWED {
            assert_eq!(filter_answer([addr(ip)].into_iter()).unwrap(), [addr(ip)]);
        }
        assert!(link_local_or_unspecified("224.0.0.1".parse().unwrap()) && link_local_or_unspecified("ff02::1".parse().unwrap()));
    }

    #[test]
    fn refuses_link_local_literals_however_they_are_written() {
        for url in ["http://2852039166/", "http://0xa9.0xfe.0xa9.0xfe/", "http://169.254.43518/", "http://[::ffff:a9fe:a9fe]/", "http://0/"] {
            assert!(check_destination(&Url::parse(url).unwrap()).is_err(), "{url}");
        }
        assert!(check_destination(&Url::parse("ftp://example.com/").unwrap()).is_err());
        assert!(check_destination(&Url::parse("http://127.0.0.1:8080/").unwrap()).is_ok());
    }

    /// Names go through the filter too: a literal resolves to itself, without DNS or a hosts file.
    #[tokio::test]
    async fn the_resolver_filters_its_answers() {
        use reqwest::dns::Resolve;
        let err = SafeResolver.resolve("169.254.169.254".parse().unwrap()).await.err().unwrap();
        assert_eq!(err.to_string(), "destination not allowed (metadata/link-local): 169.254.169.254");
        assert_eq!(SafeResolver.resolve("127.0.0.1".parse().unwrap()).await.ok().unwrap().count(), 1);
    }

    #[test]
    fn credentials_follow_an_upgrade_to_https_on_the_same_host() {
        for (from, to, keeps) in [
            ("http://git.example/a", "https://git.example/a", true),
            ("http://git.example:80/a", "https://GIT.example:443/b", true),
            ("http://10.0.0.5/a", "https://10.0.0.5/a", true),
            ("http://git.example:8080/a", "https://git.example/a", false),
            ("http://git.example/a", "https://git.example:8443/a", false),
            ("http://git.example:443/a", "https://git.example/a", false),
            ("http://git.example/a", "http://git.example:8080/a", false),
            ("https://git.example/a", "http://git.example/a", false),
            ("https://git.example:80/a", "http://git.example:443/a", false),
            ("http://git.example/a", "https://sub.git.example/a", false),
            ("http://sub.git.example/a", "https://git.example/a", false),
            ("http://git.example/a", "https://evil.test/a", false),
            ("http://git.example/a", "https://git.example@evil.test/a", false),
        ] {
            assert_eq!(keeps_credentials(&Url::parse(from).unwrap(), &Url::parse(to).unwrap()), keeps, "{from} to {to}");
        }
    }

    fn outgoing(url: &str, body: Option<&str>) -> Outgoing {
        let mut o = Outgoing::new(if body.is_some() { Method::POST } else { Method::GET }, url).unwrap();
        o.headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer tok"));
        o.headers.insert(PRIVATE_TOKEN, HeaderValue::from_static("tok"));
        o.body = body.map(|b| b.as_bytes().to_vec());
        o
    }

    #[test]
    fn credentials_stop_at_the_origin() {
        let from = "https://git.example/api/x";
        for (to, keeps) in [
            ("/other", true),
            ("https://git.example/other", true),
            ("https://git.example:443/other", true),
            ("https://GIT.example/other", true),
            ("https://git.example:8443/other", false), // another port
            ("http://git.example/other", false),       // a downgrade
            ("http://git.example:443/other", false),
            ("https://sub.git.example/other", false),
            ("https://git.example.evil.test/other", false),
            ("//evil.test/other", false),
            ("https://git.example@evil.test/", false),
        ] {
            let mut o = outgoing(from, None);
            o.redirect(StatusCode::FOUND, &HeaderValue::from_static(to)).unwrap();
            assert_eq!(o.headers.contains_key(AUTHORIZATION), keeps, "Authorization to {to}");
            assert_eq!(o.headers.contains_key(PRIVATE_TOKEN), keeps, "PRIVATE-TOKEN to {to}");
        }
        // They do not come back when a later redirect returns to the first host.
        let mut o = outgoing(from, None);
        for to in ["https://evil.test/", from] {
            o.redirect(StatusCode::FOUND, &HeaderValue::from_static(to)).unwrap();
        }
        assert!(o.headers.is_empty());

        let mut o = outgoing("http://git.example/api/x", None);
        o.redirect(StatusCode::MOVED_PERMANENTLY, &HeaderValue::from_static(from)).unwrap();
        assert!(o.headers.contains_key(AUTHORIZATION) && o.headers.contains_key(PRIVATE_TOKEN));
    }

    #[test]
    fn bodies_follow_gos_rules_and_stop_at_the_origin() {
        let mut o = outgoing("https://git.example/a", Some("secret"));
        o.redirect(StatusCode::TEMPORARY_REDIRECT, &HeaderValue::from_static("/b")).unwrap();
        assert_eq!((o.method.as_str(), o.body.as_deref()), ("POST", Some(&b"secret"[..])));
        let away = HeaderValue::from_static("https://evil.test/");
        assert!(o.redirect(StatusCode::PERMANENT_REDIRECT, &away).is_err());
        o.redirect(StatusCode::FOUND, &away).unwrap();
        assert_eq!((o.method.as_str(), o.body.as_deref()), ("GET", None));

        let mut o = outgoing("http://git.example/a", Some("secret"));
        o.redirect(StatusCode::PERMANENT_REDIRECT, &HeaderValue::from_static("https://git.example/a")).unwrap();
        assert_eq!((o.method.as_str(), o.body.as_deref()), ("POST", Some(&b"secret"[..])));
    }

    #[test]
    fn escapes_like_go() {
        assert_eq!(segment("group/sub/web").unwrap(), "group%2Fsub%2Fweb");
        assert_eq!(segment("a b?c#d%2e;,\\é$&+:=@~").unwrap(), "a%20b%3Fc%23d%252e%3B%2C%5C%C3%A9$&+:=@~");
        assert!(segment("..").is_err() && segment(".").is_err() && segment("...").is_ok());
        assert_eq!(query(&[("a", "s t"), ("b", "x/*~&")]), "a=s+t&b=x%2F%2A~%26");
    }

    #[test]
    fn json_nulls_are_zero_values_and_errors_do_not_quote() {
        #[derive(Default, serde::Deserialize)]
        #[serde(default)]
        struct T {
            name: String,
            id: i64,
        }
        let t: T = go_json(br#"{"name":null,"id":3,"extra":[null]}"#).unwrap();
        assert_eq!((t.name.as_str(), t.id), ("", 3));
        assert_eq!(go_json::<Vec<String>>(b"null").unwrap(), Vec::<String>::new());
        let err = go_json::<T>(br#"{"id":"ghs_secret"}"#).err().unwrap();
        assert_eq!(err.to_string(), "invalid JSON");
    }

    #[tokio::test]
    async fn slow_calls_time_out() {
        let err = within(Duration::from_millis(20), std::future::pending::<Result<(), Error>>()).await.unwrap_err();
        assert!(err.to_string().contains("deadline exceeded"));
    }
}
