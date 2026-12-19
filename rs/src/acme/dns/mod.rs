//! DNS-01 providers: one small client per entry of Go's DNS catalog.

pub mod cloudflare;
pub mod digitalocean;
pub mod duckdns;
pub mod gandiv5;
pub mod godaddy;
pub mod namecheap;
pub mod ovh;
pub mod porkbun;
pub mod route53;

use std::collections::BTreeMap;

use async_trait::async_trait;

/// Publishes and removes the DNS-01 TXT record. `fqdn` is `_acme-challenge.<domain>`, no trailing dot.
#[async_trait]
pub trait DnsApi: Send + Sync {
    async fn set_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()>;
    async fn remove_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()>;
}

/// Serializes the read-modify-write of record sets (Gandi, GoDaddy, Route 53, Namecheap): two challenges under one
/// domain would otherwise overwrite each other's TXT values.
pub(crate) static RECORD_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Builds the client for provider `code` from its environment variables.
pub fn provider(code: &str, env: &BTreeMap<String, String>, http: reqwest::Client) -> anyhow::Result<Box<dyn DnsApi>> {
    Ok(match code {
        "cloudflare" => Box::new(cloudflare::Cloudflare::new(env, http)?),
        "digitalocean" => Box::new(digitalocean::DigitalOcean::new(env, http)?),
        "gandiv5" => Box::new(gandiv5::Gandi::new(env, http)?),
        "godaddy" => Box::new(godaddy::GoDaddy::new(env, http)?),
        "porkbun" => Box::new(porkbun::Porkbun::new(env, http)?),
        "duckdns" => Box::new(duckdns::DuckDns::new(env, http)?),
        "route53" => Box::new(route53::Route53::new(env, http)?),
        "ovh" => Box::new(ovh::Ovh::new(env, http)?),
        "namecheap" => Box::new(namecheap::Namecheap::new(env, http)?),
        _ => anyhow::bail!("DNS provider \"{code}\" isn't supported by Dockfly's built-in ACME client"),
    })
}

/// A required environment variable (an empty value counts as missing, like Go's `{field} is missing`).
pub(crate) fn need(env: &BTreeMap<String, String>, key: &str) -> anyhow::Result<String> {
    match env.get(key).map(|v| v.trim()) {
        Some(v) if !v.is_empty() => Ok(v.to_string()),
        _ => anyhow::bail!("{key} is missing"),
    }
}

/// Candidate zones for `fqdn`, longest first: `_acme-challenge.a.b.example` gives `a.b.example`, `b.example`.
pub(crate) fn zone_candidates(fqdn: &str) -> Vec<String> {
    let labels: Vec<&str> = fqdn.trim_end_matches('.').split('.').collect();
    (1..labels.len().saturating_sub(1)).map(|i| labels[i..].join(".")).collect()
}

/// `fqdn` relative to `zone` (`_acme-challenge.app` for `_acme-challenge.app.zone.example` in `zone.example`).
pub(crate) fn relative(fqdn: &str, zone: &str) -> String {
    let fqdn = fqdn.trim_end_matches('.');
    fqdn.strip_suffix(&format!(".{zone}")).unwrap_or(fqdn).to_string()
}

/// Joins `base` and `path` and appends the query parameters, percent-encoded.
pub(crate) fn url(base: &str, path: &str, params: &[(&str, &str)]) -> anyhow::Result<String> {
    let mut u = url::Url::parse(&format!("{}{path}", base.trim_end_matches('/')))?;
    if !params.is_empty() {
        u.query_pairs_mut().extend_pairs(params);
    }
    Ok(u.into())
}

/// Per-request timeout: `RECORD_LOCK` is held across these calls, so one hung request must not block every challenge.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Sends the request and returns the status and the body text.
pub(crate) async fn send(req: reqwest::RequestBuilder) -> anyhow::Result<(u16, String)> {
    send_within(req, REQUEST_TIMEOUT).await
}

async fn send_within(req: reqwest::RequestBuilder, timeout: std::time::Duration) -> anyhow::Result<(u16, String)> {
    let req = req.timeout(timeout);
    // `without_url`: some providers carry credentials in the query string, and reqwest prints the URL in its errors.
    let resp = req.send().await.map_err(|e| e.without_url())?;
    let status = resp.status().as_u16();
    Ok((status, resp.text().await.map_err(|e| e.without_url())?))
}

/// The provider's own message from a JSON error body (`message` or `error`), else the raw status.
pub(crate) fn json_message(status: u16, body: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let msg = ["message", "error", "detail"].iter().find_map(|k| v.get(k).and_then(|m| m.as_str()));
    match msg {
        Some(m) => format!("{m} (HTTP {status})"),
        None => format!("HTTP {status}: {}", body.chars().take(200).collect::<String>()),
    }
}

#[cfg(test)]
pub(crate) mod mock {
    //! A local HTTP server that records every request and answers with a closure.
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::Body;
    use axum::http::{HeaderMap, Request, Response};

    #[derive(Clone, Debug)]
    pub struct Req {
        pub method: String,
        /// Path and query.
        pub uri: String,
        pub headers: HeaderMap,
        pub body: String,
    }

    pub struct Mock {
        pub url: String,
        log: Arc<Mutex<Vec<Req>>>,
    }

    impl Mock {
        /// "METHOD uri" of every request so far.
        pub fn calls(&self) -> Vec<String> {
            self.log.lock().unwrap().iter().map(|r| format!("{} {}", r.method, r.uri)).collect()
        }
        pub fn reqs(&self) -> Vec<Req> {
            self.log.lock().unwrap().clone()
        }
    }

    /// `handler` returns (status, body) for each request.
    pub async fn serve(handler: impl Fn(&Req) -> (u16, String) + Send + Sync + 'static) -> Mock {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (l, h) = (log.clone(), Arc::new(handler));
        let app = Router::new().fallback(move |req: Request<Body>| {
            let (l, h) = (l.clone(), h.clone());
            async move {
                let (parts, body) = req.into_parts();
                let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
                let r = Req {
                    method: parts.method.to_string(),
                    uri: parts.uri.path_and_query().map(|p| p.to_string()).unwrap_or_default(),
                    headers: parts.headers,
                    body: String::from_utf8_lossy(&body).into_owned(),
                };
                let (status, text) = h(&r);
                l.lock().unwrap().push(r);
                Response::builder().status(status).body(Body::from(text)).unwrap()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Mock { url, log }
    }

    /// A local URL nothing listens on (a privileged port: a freed ephemeral one could be handed to another test's mock).
    pub fn closed_url() -> String {
        "http://127.0.0.1:1".into()
    }

    pub fn client() -> reqwest::Client {
        crate::install_crypto_provider();
        reqwest::Client::new()
    }

    pub fn env(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_provider_is_refused_with_the_documented_message() {
        let err = provider("hetznerv2", &BTreeMap::new(), mock::client()).err().unwrap();
        assert_eq!(err.to_string(), "DNS provider \"hetznerv2\" isn't supported by Dockfly's built-in ACME client");
    }

    #[test]
    fn missing_variable_is_named() {
        let err = provider("cloudflare", &BTreeMap::new(), mock::client()).err().unwrap();
        assert_eq!(err.to_string(), "CLOUDFLARE_DNS_API_TOKEN is missing");
    }

    #[tokio::test]
    async fn a_request_that_never_answers_times_out() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/?token=hunter2", l.local_addr().unwrap());
        let _hold = tokio::spawn(async move {
            let _conn = l.accept().await; // accepted, never answered
            std::future::pending::<()>().await
        });
        let err = send_within(mock::client().get(&url), std::time::Duration::from_millis(200)).await.unwrap_err();
        assert!(!format!("{err:#}").contains("hunter2"), "{err:#}");
    }

    #[tokio::test]
    async fn errors_never_print_the_url() {
        let url = format!("{}/?token=hunter2", mock::closed_url());
        let err = send(mock::client().get(&url)).await.unwrap_err();
        assert!(!format!("{err:#}").contains("hunter2"), "{err:#}");
    }

    #[test]
    fn zone_candidates_walk_up_without_the_tld() {
        assert_eq!(zone_candidates("_acme-challenge.app.zone.example"), ["app.zone.example", "zone.example"]);
        assert_eq!(relative("_acme-challenge.app.zone.example", "zone.example"), "_acme-challenge.app");
    }
}
