// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
// Adapted from Temps (github.com/gotempsh/temps), MIT OR Apache-2.0.

//! ACME certificate issuance (phase 2), in place of Traefik's Let's Encrypt resolvers.
//! `AcmeIssuer` follows Temps' `LetsEncryptProvider` (`tls/providers.rs`) and the DNS-01
//! sequence of `domain_service/dns01.rs`; `Manager` applies Traefik's renewal rule.

pub mod dns;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use axum::body::Bytes;
use chrono::{DateTime, TimeDelta, Utc};
use instant_acme::{
    Account, AccountCredentials, AuthorizationState, AuthorizationStatus, BodyWrapper, BytesResponse, ChallengeType, HttpClient,
    Identifier, LetsEncrypt, NewAccount, NewOrder, Order, OrderStatus, RetryPolicy,
};
use tokio::sync::watch;

use crate::proxy::certs::{AcmeJson, CertStore, CertTracker, StoredCert, parse_cert_pem, write_private};
use crate::proxy::route::{CERT_RESOLVER, CertRequest, CustomCert};
use dns::DnsApi;

/// HTTP-01 challenges being answered: token -> key authorization.
#[derive(Default)]
pub struct Challenges(RwLock<HashMap<String, String>>);

impl Challenges {
    pub fn insert(&self, token: &str, key_auth: &str) {
        self.0.write().expect("challenges lock").insert(token.into(), key_auth.into());
    }

    pub fn remove(&self, token: &str) {
        self.0.write().expect("challenges lock").remove(token);
    }

    pub fn get(&self, token: &str) -> Option<String> {
        self.0.read().expect("challenges lock").get(token).cloned()
    }
}

/// Issues one certificate: returns (chain PEM, key PEM).
#[async_trait]
pub trait Issuer: Send + Sync {
    async fn issue(&self, req: &CertRequest) -> Result<(String, String)>;
}

/// Let's Encrypt production, or staging when `DOCKFLY_ACME_STAGING=true`.
pub fn directory_url() -> &'static str {
    match std::env::var("DOCKFLY_ACME_STAGING").as_deref() {
        Ok("true") => LetsEncrypt::Staging.url(),
        _ => LetsEncrypt::Production.url(),
    }
}

/// Builds the DNS client for a provider code (`cloudflare` for resolver `dns-cloudflare`).
pub type DnsFactory = Arc<dyn Fn(&str) -> Result<Box<dyn DnsApi>> + Send + Sync>;

/// Public resolvers that must both see a DNS-01 record before validation is asked for.
const DOH_RESOLVERS: [&str; 2] = ["https://cloudflare-dns.com/dns-query", "https://dns.google/resolve"];
const PROPAGATION_TIMEOUT: Duration = Duration::from_secs(120);
const PROPAGATION_POLL: Duration = Duration::from_secs(5);
/// How long the CA gets to validate the challenges and to issue the certificate.
const VALIDATION_TIMEOUT: Duration = Duration::from_secs(120);

/// The longest a single request to the CA may take, answer included.
const CA_TIMEOUT: Duration = Duration::from_secs(30);

/// instant-acme's HTTP client. Its own has no timeout, so a CA that stops answering would block
/// every later order.
struct CaClient {
    http: reqwest::Client,
    timeout: Duration,
}

impl HttpClient for CaClient {
    fn request(&self, req: axum::http::Request<BodyWrapper<Bytes>>) -> Pin<Box<dyn Future<Output = Result<BytesResponse, instant_acme::Error>> + Send>> {
        use instant_acme::Error;
        let (http, timeout) = (self.http.clone(), self.timeout);
        Box::pin(async move {
            let (parts, body) = req.into_parts();
            let body = axum::body::to_bytes(axum::body::Body::new(body), usize::MAX).await.map_err(|e| Error::Other(e.into()))?;
            let mut req = reqwest::Request::try_from(axum::http::Request::from_parts(parts, body)).map_err(|e| Error::Other(e.into()))?;
            *req.timeout_mut() = Some(timeout);
            let failed = |e: reqwest::Error| match e.is_timeout() {
                true => Error::Other(format!("the certificate authority did not answer within {timeout:?}").into()),
                false => Error::Other(e.into()),
            };
            let resp = http.execute(req).await.map_err(failed)?;
            let mut head = axum::http::Response::new(());
            (*head.status_mut(), *head.headers_mut()) = (resp.status(), resp.headers().clone());
            let body = resp.bytes().await.map_err(failed)?;
            Ok(BytesResponse { parts: head.into_parts().0, body: Box::new(body) })
        })
    }
}

pub struct AcmeIssuer {
    directory_url: String,
    email: String,
    account_path: PathBuf,
    challenges: Arc<Challenges>,
    dns: DnsFactory,
    http: reqwest::Client,
    account: tokio::sync::Mutex<Option<Account>>,
    /// Test seam only: DoH endpoints asked for DNS-01 propagation (an empty list skips the wait, for Pebble).
    #[doc(hidden)]
    pub doh: Vec<String>,
    /// Test seam only: a PEM root to trust for the directory instead of the platform's (Pebble's test CA).
    #[doc(hidden)]
    pub ca_root: Option<PathBuf>,
    /// Test seam only: the limit of each request to the CA.
    #[doc(hidden)]
    pub ca_timeout: Duration,
}

impl AcmeIssuer {
    pub fn new(directory_url: &str, email: &str, account_path: PathBuf, challenges: Arc<Challenges>, dns: DnsFactory, http: reqwest::Client) -> AcmeIssuer {
        AcmeIssuer {
            directory_url: directory_url.into(),
            email: email.trim().into(),
            account_path,
            challenges,
            dns,
            http,
            account: tokio::sync::Mutex::new(None),
            doh: DOH_RESOLVERS.iter().map(|s| s.to_string()).collect(),
            ca_root: None,
            ca_timeout: CA_TIMEOUT,
        }
    }

    fn builder(&self) -> Result<instant_acme::AccountBuilder> {
        let mut http = reqwest::Client::builder()
            // Only a test's directory is plain HTTP.
            .https_only(!self.directory_url.starts_with("http:"))
            .redirect(reqwest::redirect::Policy::none());
        if let Some(root) = &self.ca_root {
            http = http.tls_certs_only([reqwest::Certificate::from_pem(&std::fs::read(root)?)?]);
        }
        Ok(Account::builder_with_http(Box::new(CaClient { http: http.build()?, timeout: self.ca_timeout })))
    }

    /// Loads the account for this directory from `acme-account.json`, or creates and saves one.
    async fn account(&self) -> Result<Account> {
        let mut cached = self.account.lock().await;
        if let Some(a) = cached.as_ref() {
            return Ok(a.clone());
        }
        let mut file: serde_json::Map<String, serde_json::Value> = match std::fs::read(&self.account_path) {
            Ok(d) if !d.iter().all(u8::is_ascii_whitespace) => serde_json::from_slice(&d).with_context(|| format!("parse {}", self.account_path.display()))?,
            Ok(_) => Default::default(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => return Err(e).with_context(|| format!("read {}", self.account_path.display())),
        };
        let account = match file.get(&self.directory_url) {
            Some(v) => {
                let creds: AccountCredentials = serde_json::from_value(v.clone()).context("parse the ACME account")?;
                self.builder()?.from_credentials(creds).await.context("load the ACME account")?
            }
            None => {
                let contact = format!("mailto:{}", self.email);
                let contact: &[&str] = if self.email.is_empty() { &[] } else { &[&contact] };
                let new = NewAccount { contact, terms_of_service_agreed: true, only_return_existing: false };
                let (account, creds) = self.builder()?.create(&new, self.directory_url.clone(), None).await.context("create the ACME account")?;
                // Cached first: a failed write must not create a second account on the next order.
                *cached = Some(account.clone());
                file.insert(self.directory_url.clone(), serde_json::to_value(&creds)?);
                if let Err(e) = write_private(&self.account_path, &serde_json::to_vec_pretty(&file)?) {
                    tracing::warn!("could not save the ACME account: {e:#}");
                }
                return Ok(account);
            }
        };
        *cached = Some(account.clone());
        Ok(account)
    }

    async fn http01(&self, order: &mut Order) -> Result<()> {
        let mut tokens = Vec::new();
        let answered = async {
            let mut authzs = order.authorizations();
            while let Some(a) = authzs.next().await {
                let mut a = a?;
                if !pending(&a)? {
                    continue;
                }
                let id = a.identifier().to_string();
                let mut ch = a.challenge(ChallengeType::Http01).ok_or_else(|| anyhow!("no HTTP-01 challenge for {id}"))?;
                self.challenges.insert(&ch.token, ch.key_authorization().as_str());
                tokens.push(ch.token.clone());
                ch.set_ready().await?;
            }
            wait_order_ready(order).await
        }
        .await;
        for t in &tokens {
            self.challenges.remove(t);
        }
        answered
    }

    async fn dns01(&self, code: &str, order: &mut Order) -> Result<()> {
        let dns = (self.dns)(code)?;
        // TXT name -> (identifier, value) of every pending authorization; a wildcard shares its base's name.
        let mut records: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        let mut authzs = order.authorizations();
        while let Some(a) = authzs.next().await {
            let mut a = a?;
            if !pending(&a)? {
                continue;
            }
            let id = a.identifier().to_string();
            let ch = a.challenge(ChallengeType::Dns01).ok_or_else(|| anyhow!("no DNS-01 challenge for {id}"))?;
            let fqdn = format!("_acme-challenge.{}", id.trim_start_matches("*."));
            records.entry(fqdn).or_default().push((id, ch.key_authorization().dns_value()));
        }
        // One name at a time, set -> validate -> remove: Duck DNS holds one value per name.
        for (fqdn, entries) in &records {
            let values: Vec<&str> = entries.iter().map(|(_, v)| v.as_str()).collect();
            let ids: Vec<&str> = entries.iter().map(|(id, _)| id.as_str()).collect();
            let validated = async {
                for v in &values {
                    dns.set_txt(fqdn, v).await?;
                }
                self.wait_visible(fqdn, &values).await?;
                set_ready(order, &ids, ChallengeType::Dns01).await?;
                wait_valid(order, &ids).await
            }
            .await;
            for v in &values {
                if let Err(e) = dns.remove_txt(fqdn, v).await {
                    tracing::warn!("could not remove the DNS-01 record {fqdn}: {e:#}");
                }
            }
            validated?;
        }
        wait_order_ready(order).await
    }

    /// Waits until every DoH resolver returns all `values` at `fqdn`.
    async fn wait_visible(&self, fqdn: &str, values: &[&str]) -> Result<()> {
        let deadline = tokio::time::Instant::now() + PROPAGATION_TIMEOUT;
        loop {
            let mut seen = true;
            for r in &self.doh {
                let got = doh_txt(&self.http, r, fqdn).await;
                seen &= values.iter().all(|v| got.iter().any(|g| g == v));
            }
            if seen {
                return Ok(());
            }
            if tokio::time::Instant::now() + PROPAGATION_POLL > deadline {
                bail!("the TXT record {fqdn} wasn't visible on public DNS after {}s", PROPAGATION_TIMEOUT.as_secs());
            }
            tokio::time::sleep(PROPAGATION_POLL).await;
        }
    }
}

#[async_trait]
impl Issuer for AcmeIssuer {
    async fn issue(&self, req: &CertRequest) -> Result<(String, String)> {
        let dns_code = match req.resolver.as_str() {
            CERT_RESOLVER => None,
            r => Some(r.strip_prefix("dns-").ok_or_else(|| anyhow!("unknown certificate resolver \"{r}\""))?),
        };
        if dns_code == Some("duckdns") {
            duckdns_check(&req.domains)?;
        }
        let account = self.account().await?;
        let ids: Vec<Identifier> = req.domains.iter().map(|d| Identifier::Dns(d.clone())).collect();
        let mut order = account.new_order(&NewOrder::new(&ids)).await?;
        if order.state().status != OrderStatus::Ready {
            match dns_code {
                None => self.http01(&mut order).await?,
                Some(code) => self.dns01(code, &mut order).await?,
            }
        }
        // A fresh P-256 key per certificate (instant-acme's `finalize` would pick P-384).
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let mut params = rcgen::CertificateParams::new(req.domains.clone())?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        let csr = params.serialize_request(&key)?;
        order.finalize_csr(csr.der()).await?;
        let chain = order.poll_certificate(&retry()).await?;
        Ok((chain, key.serialize_pem()))
    }
}

/// Duck DNS keeps a single TXT value per name, and `*.x` and `x` are validated at the same name.
fn duckdns_check(domains: &[String]) -> Result<()> {
    for d in domains {
        if let Some(base) = d.strip_prefix("*.")
            && domains.iter().any(|o| o == base)
        {
            bail!("Duck DNS holds one TXT record per name, so {d} and {base} can't be validated in the same certificate: request them separately");
        }
    }
    Ok(())
}

fn retry() -> RetryPolicy {
    RetryPolicy::new().initial_delay(Duration::from_secs(1)).backoff(1.5).timeout(VALIDATION_TIMEOUT)
}

/// Whether the authorization still needs its challenge; an already valid one (cached by the CA) doesn't.
fn pending(a: &AuthorizationState) -> Result<bool> {
    match a.status {
        AuthorizationStatus::Pending => Ok(true),
        AuthorizationStatus::Valid => Ok(false),
        s => bail!("authorization for {} is {s:?}: {}", a.identifier(), challenge_errors(a)),
    }
}

async fn set_ready(order: &mut Order, ids: &[&str], kind: ChallengeType) -> Result<()> {
    let mut authzs = order.authorizations();
    while let Some(a) = authzs.next().await {
        let mut a = a?;
        if a.status != AuthorizationStatus::Pending || !ids.contains(&a.identifier().to_string().as_str()) {
            continue;
        }
        let id = a.identifier().to_string();
        let mut ch = a.challenge(kind.clone()).ok_or_else(|| anyhow!("no {kind:?} challenge for {id}"))?;
        ch.set_ready().await?;
    }
    Ok(())
}

/// Polls the authorizations of `ids` until they are valid; an invalid one fails with the CA's reason.
async fn wait_valid(order: &mut Order, ids: &[&str]) -> Result<()> {
    let deadline = tokio::time::Instant::now() + VALIDATION_TIMEOUT;
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut done = true;
        let mut authzs = order.authorizations();
        while let Some(a) = authzs.next().await {
            let mut a = a?;
            if !ids.contains(&a.identifier().to_string().as_str()) {
                continue;
            }
            let state = a.refresh().await?;
            match state.status {
                AuthorizationStatus::Valid => {}
                AuthorizationStatus::Pending => done = false,
                s => bail!("authorization for {} is {s:?}: {}", state.identifier(), challenge_errors(state)),
            }
        }
        if done {
            return Ok(());
        }
        if tokio::time::Instant::now() > deadline {
            bail!("timed out waiting for the validation of {}", ids.join(", "));
        }
    }
}

async fn wait_order_ready(order: &mut Order) -> Result<()> {
    match order.poll_ready(&retry()).await? {
        OrderStatus::Ready => Ok(()),
        s => bail!("order is {s:?}: {}", authorization_errors(order).await),
    }
}

/// The CA's per-challenge errors of one authorization (type and detail).
fn challenge_errors(a: &AuthorizationState) -> String {
    let id = a.identifier();
    a.challenges
        .iter()
        .filter_map(|c| c.error.as_ref().map(|e| format!("[{id} {:?}] {}: {}", c.r#type, e.r#type.as_deref().unwrap_or("(no type)"), e.detail.as_deref().unwrap_or("(no detail)"))))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Every authorization's challenge errors, so a failed order says why.
async fn authorization_errors(order: &mut Order) -> String {
    let mut parts = Vec::new();
    let mut authzs = order.authorizations();
    while let Some(a) = authzs.next().await {
        match a {
            Ok(a) => parts.push(challenge_errors(&a)),
            Err(e) => parts.push(format!("failed to fetch authorization: {e}")),
        }
    }
    parts.retain(|p| !p.is_empty());
    parts.join("; ")
}

/// The TXT values a DoH resolver returns for `name` (JSON API); empty on any failure.
async fn doh_txt(http: &reqwest::Client, resolver: &str, name: &str) -> Vec<String> {
    let Ok(url) = dns::url(resolver, "", &[("name", name), ("type", "TXT")]) else { return Vec::new() };
    let req = http.get(url).header("accept", "application/dns-json").timeout(Duration::from_secs(10));
    let Ok(resp) = req.send().await else { return Vec::new() };
    let Ok(body) = resp.json::<serde_json::Value>().await else { return Vec::new() };
    body["Answer"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["type"] == 16)
        .filter_map(|a| a["data"].as_str())
        .map(|d| d.split('"').filter(|s| !s.trim().is_empty()).collect::<String>())
        .collect()
}

/// Renew when fewer than 30 days remain (Traefik's rule).
const RENEW_BEFORE: TimeDelta = TimeDelta::days(30);
const FIRST_BACKOFF: TimeDelta = TimeDelta::hours(1);
const MAX_BACKOFF: TimeDelta = TimeDelta::hours(24);
/// The least time between two retries the user triggers for one set. With the first failure, that is
/// at most the 5 failed validations per hostname and hour Let's Encrypt allows.
const USER_RETRY_EVERY: TimeDelta = TimeDelta::minutes(15);
const CHECK_EVERY: Duration = Duration::from_secs(12 * 3600);
/// The shortest sleep between passes, so nothing can retry in a tight loop.
const MIN_WAKE: Duration = Duration::from_secs(60);

/// When the ACME certificates stop covering every domain: per domain the latest expiry among the certificates
/// naming it (exactly or by a one-level wildcard), then the earliest of those. `None` when one is uncovered.
fn acme_expiry(certs: &[StoredCert], domains: &[String]) -> Option<DateTime<Utc>> {
    let parsed: Vec<_> = certs.iter().filter_map(|c| parse_cert_pem(&c.chain_pem).map(|p| (c, p))).collect();
    let covers = |name: &str, d: &str| name.eq_ignore_ascii_case(d) || d.split_once('.').is_some_and(|(_, parent)| name.eq_ignore_ascii_case(&format!("*.{parent}")));
    domains
        .iter()
        .map(|d| {
            parsed
                .iter()
                .filter(|(c, p)| std::iter::once(&c.main).chain(&c.sans).chain(&p.dns_names).any(|n| covers(n, d)))
                .map(|(_, p)| p.info.not_after)
                .max()
        })
        .try_fold(None::<DateTime<Utc>>, |min, t| t.map(|t| Some(min.map_or(t, |m| m.min(t)))))
        .flatten()
}

/// Keeps the wanted certificates issued and renewed.
pub struct Manager {
    issuer: Arc<dyn Issuer>,
    acme_json: PathBuf,
    /// `acme-backoff.json`, next to `acme-account.json` in the data dir.
    backoff_path: PathBuf,
    certs: Arc<CertStore>,
    tracker: Arc<CertTracker>,
    in_flight: Mutex<HashSet<CertRequest>>,
    /// Persisted, so a restart keeps it.
    backoff: Mutex<HashMap<CertRequest, Backoff>>,
    /// Issued certificates `acme.json` could not take: still served, and saved again with the next write.
    unsaved: Mutex<Vec<StoredCert>>,
    /// Serializes the load-upsert-save of `acme.json`.
    file: tokio::sync::Mutex<()>,
    /// Whether the proxy is up to answer HTTP-01 challenges.
    http_ready: Box<dyn Fn() -> bool + Send + Sync>,
}

/// A failed set's wait.
#[derive(Clone, Copy)]
struct Backoff {
    /// When to try again.
    at: DateTime<Utc>,
    /// The wait that led there; the next one doubles it.
    wait: TimeDelta,
    /// The last retry the user triggered; in the future while it is still to come.
    user_at: Option<DateTime<Utc>>,
}

/// Holds a request's in-flight slot; freed on drop, also when the pass is cancelled.
struct Slot<'a>(&'a Mutex<HashSet<CertRequest>>, CertRequest);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.lock().expect("in-flight lock").remove(&self.1);
    }
}

/// The backoff's key: the set, whatever the order of its domains.
fn backoff_key(req: &CertRequest) -> CertRequest {
    let mut key = req.clone();
    key.domains.sort();
    key
}

/// One `acme-backoff.json` entry.
#[derive(serde::Serialize, serde::Deserialize)]
struct BackoffEntry {
    resolver: String,
    domains: Vec<String>,
    /// RFC 3339.
    retry_at: String,
    wait_secs: i64,
    /// RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user_retry_at: Option<String>,
}

impl Manager {
    pub fn new(issuer: Arc<dyn Issuer>, acme_json: PathBuf, certs: Arc<CertStore>, tracker: Arc<CertTracker>, http_ready: Box<dyn Fn() -> bool + Send + Sync>) -> Manager {
        // acme.json is `<data>/traefik/acme.json`.
        let data = acme_json.parent().and_then(|p| p.parent()).unwrap_or(std::path::Path::new("."));
        let backoff_path = data.join("acme-backoff.json");
        let time = |t: &str| DateTime::parse_from_rfc3339(t).ok().map(|t| t.with_timezone(&Utc));
        let mut backoff: Vec<_> = std::fs::read(&backoff_path)
            .ok()
            .and_then(|d| serde_json::from_slice::<Vec<BackoffEntry>>(&d).ok())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|e| {
                let b = Backoff { at: time(&e.retry_at)?, wait: TimeDelta::seconds(e.wait_secs), user_at: e.user_retry_at.as_deref().and_then(time) };
                Some((backoff_key(&CertRequest { resolver: e.resolver, domains: e.domains }), b))
            })
            .collect();
        // Older files may hold one set in two orders: the longest wait wins.
        backoff.sort_by_key(|(_, b)| b.at);
        Manager {
            issuer,
            acme_json,
            backoff_path,
            certs,
            tracker,
            in_flight: Mutex::default(),
            backoff: Mutex::new(backoff.into_iter().collect()),
            unsaved: Mutex::default(),
            file: tokio::sync::Mutex::new(()),
            http_ready,
        }
    }

    /// The ACME certificates: `acme.json` plus the issued ones it could not take.
    fn acme_certs(&self) -> Vec<StoredCert> {
        let mut certs = AcmeJson::load(&self.acme_json).map(|a| a.certificates()).unwrap_or_else(|e| {
            tracing::warn!("{e:#}");
            Vec::new()
        });
        certs.extend(self.unsaved.lock().expect("unsaved lock").iter().cloned());
        certs
    }

    fn save_backoff(&self, backoff: &HashMap<CertRequest, Backoff>) {
        let entries: Vec<BackoffEntry> = backoff
            .iter()
            .map(|(r, b)| BackoffEntry {
                resolver: r.resolver.clone(),
                domains: r.domains.clone(),
                retry_at: b.at.to_rfc3339(),
                wait_secs: b.wait.num_seconds(),
                user_retry_at: b.user_at.map(|t| t.to_rfc3339()),
            })
            .collect();
        let saved = serde_json::to_vec_pretty(&entries).map_err(anyhow::Error::from).and_then(|d| write_private(&self.backoff_path, &d));
        if let Err(e) = saved {
            tracing::warn!("could not save the ACME backoff: {e:#}");
        }
    }

    /// One pass: issues every wanted certificate that is missing or has fewer than 30 days left.
    pub async fn ensure(&self, wanted: &[CertRequest], custom: &[CustomCert], now: DateTime<Utc>) {
        self.certs.replace(custom, &self.acme_certs());
        // An existing acme.json that can't be read would make every set look missing: ordering them
        // all would burn Let's Encrypt's rate limits, so wait until it loads again.
        let absent = std::fs::metadata(&self.acme_json)
            .is_err_and(|e| matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory));
        if let Err(e) = AcmeJson::load(&self.acme_json)
            && !absent
        {
            let msg = format!("{e:#}");
            tracing::error!("not ordering certificates until acme.json loads: {msg}");
            for req in wanted {
                self.tracker.record_error(&req.domains, &msg, now);
            }
            return;
        }
        {
            let mut backoff = self.backoff.lock().expect("backoff lock");
            let before = backoff.len();
            let wanted: HashSet<_> = wanted.iter().map(backoff_key).collect();
            // A set that is no longer wanted keeps its waits: switching SSL off and on is no way around them.
            backoff.retain(|r, b| wanted.contains(r) || b.at > now || b.user_at.is_some_and(|t| t + USER_RETRY_EVERY > now));
            let mut changed = backoff.len() != before;
            let mut retries = self.tracker.take_retries();
            retries.iter_mut().for_each(|d| d.sort());
            for (_, b) in backoff.iter_mut().filter(|(r, _)| wanted.contains(r) && retries.contains(&r.domains)) {
                // Now, or as soon as the last one is far enough. One already to come covers this save.
                let next = b.user_at.map_or(now, |t| now.max(t + USER_RETRY_EVERY));
                if next < b.at {
                    (b.at, b.user_at) = (next, Some(next));
                    changed = true;
                }
            }
            if changed {
                self.save_backoff(&backoff);
            }
        }
        // A custom certificate is the user's to renew: ACME stays out of whatever it covers whole.
        let own = CertStore::new();
        own.replace(custom, &[]);
        let http_ready = (self.http_ready)();
        // Whether acme.json can be written, checked before the pass' first order.
        let mut writable = None;
        for req in wanted {
            if req.domains.is_empty() || own.covering(&req.domains).is_some() || self.backoff.lock().expect("backoff lock").get(&backoff_key(req)).is_some_and(|b| b.at > now) {
                continue;
            }
            // Nothing would answer the challenge. Not a failure of the set, so nothing is recorded.
            if req.resolver == CERT_RESOLVER && !http_ready {
                tracing::warn!("the proxy isn't running: not ordering the certificate for {}", req.domains.join(", "));
                continue;
            }
            if !self.in_flight.lock().expect("in-flight lock").insert(req.clone()) {
                continue; // another pass is ordering this set
            }
            let _slot = Slot(&self.in_flight, req.clone());
            // From ACME certificates only (a custom one partly covering the set must not trigger a new order
            // every pass), and inside the slot: a pass that just finished has already stored its certificate.
            if acme_expiry(&self.acme_certs(), &req.domains).is_some_and(|t| t - now >= RENEW_BEFORE) {
                continue;
            }
            // An order whose certificate can't be kept is wasted: the next start would repeat it.
            if writable.is_none() {
                writable = Some(self.save(None).await.map_err(|e| format!("{e:#}")));
            }
            if let Some(Err(msg)) = &writable {
                tracing::error!("not ordering the certificate for {}: {msg}", req.domains.join(", "));
                self.tracker.record_error(&req.domains, msg, now);
                continue;
            }
            match self.issuer.issue(req).await {
                Ok((chain_pem, key_pem)) => {
                    tracing::info!("certificate issued for {}", req.domains.join(", "));
                    self.tracker.clear(&req.domains);
                    {
                        let mut backoff = self.backoff.lock().expect("backoff lock");
                        if backoff.remove(&backoff_key(req)).is_some() {
                            self.save_backoff(&backoff);
                        }
                    }
                    let cert = StoredCert { resolver: req.resolver.clone(), main: req.domains[0].clone(), sans: req.domains[1..].to_vec(), chain_pem, key_pem };
                    let saved = self.save(Some(cert)).await;
                    self.certs.replace(custom, &self.acme_certs());
                    if let Err(e) = saved {
                        // Served from memory; not a reason to back off the set.
                        let msg = format!("{e:#}");
                        tracing::warn!("certificate for {} could not be saved: {msg}", req.domains.join(", "));
                        self.tracker.record_error(&req.domains, &msg, now);
                    }
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    tracing::warn!("certificate for {} failed: {msg}", req.domains.join(", "));
                    self.tracker.record_error(&req.domains, &msg, now);
                    let mut backoff = self.backoff.lock().expect("backoff lock");
                    let last = backoff.get(&backoff_key(req)).copied();
                    let wait = last.map_or(FIRST_BACKOFF, |b| (b.wait * 2).min(MAX_BACKOFF));
                    backoff.insert(backoff_key(req), Backoff { at: now + wait, wait, user_at: last.and_then(|b| b.user_at) });
                    self.save_backoff(&backoff);
                }
            }
        }
    }

    /// Writes `acme.json` with `cert` and the certificates an earlier write could not take. On an error
    /// they stay in memory.
    async fn save(&self, cert: Option<StoredCert>) -> Result<()> {
        let _file = self.file.lock().await;
        let mut unsaved = self.unsaved.lock().expect("unsaved lock");
        if let Some(cert) = cert {
            unsaved.retain(|c| !c.same_set(&cert));
            unsaved.push(cert);
        }
        let mut acme = AcmeJson::load(&self.acme_json)?;
        for c in unsaved.iter() {
            acme.upsert(c.clone());
        }
        acme.save(&self.acme_json)?;
        unsaved.clear();
        Ok(())
    }

    /// Time until the next pass: 12 h, or sooner when a backoff ends, never under a minute.
    fn next_wake(&self, now: DateTime<Utc>) -> Duration {
        let backoff = self.backoff.lock().expect("backoff lock");
        let soonest = backoff.values().map(|b| (b.at - now).to_std().unwrap_or_default()).min();
        soonest.map_or(CHECK_EVERY, |s| s.min(CHECK_EVERY)).max(MIN_WAKE)
    }

    /// Runs a pass at start, on every change of `wanted` and every 12 h, until `stop` turns true.
    pub async fn run(self: Arc<Self>, mut wanted: watch::Receiver<(Vec<CertRequest>, Vec<CustomCert>)>, mut stop: watch::Receiver<bool>) {
        loop {
            let (w, c) = wanted.borrow_and_update().clone();
            tokio::select! {
                _ = self.ensure(&w, &c, Utc::now()) => {}
                _ = stop.wait_for(|s| *s) => return,
            }
            tokio::select! {
                r = wanted.changed() => if r.is_err() { return },
                _ = tokio::time::sleep(self.next_wake(Utc::now())) => {}
                _ = stop.wait_for(|s| *s) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::certs::{CERT_ERROR, hint};
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;

    #[test]
    fn challenges() {
        let c = Challenges::default();
        c.insert("t", "k");
        assert_eq!(c.get("t").as_deref(), Some("k"));
        c.remove("t");
        assert_eq!(c.get("t"), None);
    }

    fn now() -> DateTime<Utc> {
        "2030-01-01T00:00:00Z".parse().unwrap()
    }

    /// A self-signed certificate for `domains` valid until `until`.
    fn cert(domains: &[String], until: DateTime<Utc>) -> (String, String) {
        let mut params = rcgen::CertificateParams::new(domains.to_vec()).unwrap();
        params.not_before = rcgen::date_time_ymd(2029, 1, 1);
        params.not_after = rcgen::date_time_ymd(until.format("%Y").to_string().parse().unwrap(), until.format("%m").to_string().parse().unwrap(), until.format("%d").to_string().parse().unwrap());
        let key = rcgen::KeyPair::generate().unwrap();
        (params.self_signed(&key).unwrap().pem(), key.serialize_pem())
    }

    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<CertRequest>>,
        fail: bool,
        delay: Duration,
        /// Replaced by a file while issuing, so `acme.json` can't be saved.
        breaks: Option<PathBuf>,
    }

    #[async_trait]
    impl Issuer for Fake {
        async fn issue(&self, req: &CertRequest) -> Result<(String, String)> {
            self.calls.lock().unwrap().push(req.clone());
            tokio::time::sleep(self.delay).await;
            if let Some(dir) = &self.breaks {
                let _ = std::fs::remove_dir_all(dir);
                std::fs::write(dir, "").unwrap();
            }
            if self.fail {
                bail!("urn:ietf:params:acme:error:rateLimited: too many certificates");
            }
            Ok(cert(&req.domains, "2030-04-01T00:00:00Z".parse().unwrap()))
        }
    }

    impl Fake {
        fn calls(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    fn req(resolver: &str, domains: &[&str]) -> CertRequest {
        CertRequest { resolver: resolver.into(), domains: domains.iter().map(|s| s.to_string()).collect() }
    }

    fn manager(fake: Arc<Fake>, dir: &tempfile::TempDir) -> (Manager, Arc<CertStore>, Arc<CertTracker>) {
        manager_with(fake, dir, || true)
    }

    fn manager_with(issuer: Arc<dyn Issuer>, dir: &tempfile::TempDir, http_ready: impl Fn() -> bool + Send + Sync + 'static) -> (Manager, Arc<CertStore>, Arc<CertTracker>) {
        let (certs, tracker) = (Arc::new(CertStore::new()), Arc::new(CertTracker::default()));
        (Manager::new(issuer, dir.path().join("traefik/acme.json"), certs.clone(), tracker.clone(), Box::new(http_ready)), certs, tracker)
    }

    #[tokio::test]
    async fn issues_missing() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let (m, certs, _) = manager(fake.clone(), &dir);
        let r = req("dns-cloudflare", &["app.test", "www.app.test"]);
        m.ensure(std::slice::from_ref(&r), &[], now()).await;
        assert_eq!(fake.calls(), 1);
        let stored = AcmeJson::load(&dir.path().join("traefik/acme.json")).unwrap().certificates();
        assert_eq!(stored.len(), 1);
        let s = &stored[0];
        assert_eq!((s.resolver.as_str(), s.main.as_str(), s.sans.as_slice()), ("dns-cloudflare", "app.test", &["www.app.test".to_string()][..]));
        let leaf = CertificateDer::from_pem_slice(s.chain_pem.as_bytes()).unwrap();
        assert_eq!(certs.lookup(Some("www.app.test")).cert[0], leaf);
        m.ensure(&[r], &[], now()).await;
        assert_eq!(fake.calls(), 1);
    }

    #[tokio::test]
    async fn skips_covered() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let (m, _, _) = manager(fake.clone(), &dir);
        let mut acme = AcmeJson::default();
        let days = |n: i64| now() + TimeDelta::days(n);
        for (main, left) in [("long.test", 31), ("short.test", 29)] {
            let (chain_pem, key_pem) = cert(&[main.to_string()], days(left));
            acme.upsert(StoredCert { resolver: CERT_RESOLVER.into(), main: main.into(), sans: vec![], chain_pem, key_pem });
        }
        acme.save(&dir.path().join("traefik/acme.json")).unwrap();
        let (cert_pem, key_pem) = cert(&["own.test".to_string()], days(10));
        let custom = CustomCert { id: 1, domains: vec!["own.test".into()], cert_pem, key_pem };

        let wanted = [req(CERT_RESOLVER, &["long.test"]), req(CERT_RESOLVER, &["own.test"]), req(CERT_RESOLVER, &["short.test"])];
        m.ensure(&wanted, &[custom], now()).await;
        assert_eq!(*fake.calls.lock().unwrap(), [req(CERT_RESOLVER, &["short.test"])]);
    }

    #[tokio::test]
    async fn failures_back_off() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake { fail: true, ..Default::default() });
        let (m, _, tracker) = manager(fake.clone(), &dir);
        let wanted = [req(CERT_RESOLVER, &["fail.test"])];
        let at = |mins: i64| now() + TimeDelta::minutes(mins);
        for (t, calls) in [(0, 1), (1, 1), (59, 1), (60, 2), (61, 2), (60 + 119, 2), (60 + 120, 3)] {
            m.ensure(&wanted, &[], at(t)).await;
            assert_eq!(fake.calls(), calls, "at +{t} min");
        }
        // The pass loop sleeps until the backoff ends, never less than a minute.
        assert_eq!(m.next_wake(at(180)), Duration::from_secs(4 * 3600));
        assert_eq!(m.next_wake(at(180 + 4 * 60)), MIN_WAKE);

        let st = &tracker.status(&[], &["fail.test".into()], at(181), &HashMap::new())[0];
        assert_eq!(st.status, CERT_ERROR);
        assert!(st.error.contains("rateLimited"));
        assert_eq!(st.hint, hint("rateLimited"));
        assert!(!st.hint.is_empty());
    }

    #[tokio::test]
    async fn unreadable_acme_json_orders_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let (m, _, tracker) = manager(fake.clone(), &dir);
        let path = dir.path().join("traefik/acme.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{not json").unwrap();
        let wanted = [req(CERT_RESOLVER, &["a.test"])];
        m.ensure(&wanted, &[], now()).await;
        assert_eq!(fake.calls(), 0);
        let st = &tracker.status(&[], &["a.test".into()], now(), &HashMap::new())[0];
        assert_eq!(st.status, CERT_ERROR);
        assert!(st.error.contains("acme.json"), "{}", st.error);

        std::fs::remove_file(&path).unwrap();
        m.ensure(&wanted, &[], now()).await;
        assert_eq!(fake.calls(), 1);
    }

    #[tokio::test]
    async fn partly_covering_custom_does_not_reorder() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let (m, _, _) = manager(fake.clone(), &dir);
        let (cert_pem, key_pem) = cert(&["a.test".to_string()], now() + TimeDelta::days(10));
        let custom = [CustomCert { id: 1, domains: vec!["a.test".into()], cert_pem, key_pem }];
        let wanted = [req(CERT_RESOLVER, &["a.test", "b.test"])];
        m.ensure(&wanted, &custom, now()).await;
        assert_eq!(fake.calls(), 1);
        m.ensure(&wanted, &custom, now() + TimeDelta::hours(1)).await;
        assert_eq!(fake.calls(), 1);
    }

    #[tokio::test]
    async fn backoff_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake { fail: true, ..Default::default() });
        let wanted = [req(CERT_RESOLVER, &["fail.test"])];
        manager(fake.clone(), &dir).0.ensure(&wanted, &[], now()).await;
        assert_eq!(fake.calls(), 1);
        let path = dir.path().join("acme-backoff.json");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        let (m, _, _) = manager(fake.clone(), &dir);
        m.ensure(&wanted, &[], now() + TimeDelta::minutes(59)).await;
        assert_eq!(fake.calls(), 1);
        m.ensure(&wanted, &[], now() + TimeDelta::minutes(60)).await;
        assert_eq!(fake.calls(), 2);
        // The doubled wait was saved too.
        let (m, _, _) = manager(fake.clone(), &dir);
        m.ensure(&wanted, &[], now() + TimeDelta::minutes(179)).await;
        assert_eq!(fake.calls(), 2);
    }

    #[tokio::test]
    async fn unsaved_certificate_is_still_served_without_backoff() {
        let dir = tempfile::tempdir().unwrap();
        // acme.json's directory turns into a file during the order: the save fails.
        let fake = Arc::new(Fake { breaks: Some(dir.path().join("traefik")), ..Default::default() });
        let (m, certs, tracker) = manager(fake.clone(), &dir);
        let wanted = [req(CERT_RESOLVER, &["mem.test"])];
        m.ensure(&wanted, &[], now()).await;
        assert_eq!(fake.calls(), 1);
        let issued = &m.unsaved.lock().unwrap()[0].chain_pem.clone();
        assert_eq!(certs.lookup(Some("mem.test")).cert[0], CertificateDer::from_pem_slice(issued.as_bytes()).unwrap());
        assert!(m.backoff.lock().unwrap().is_empty());
        assert!(!tracker.status(&[], &["mem.test".into()], now(), &HashMap::new())[0].error.is_empty());
        m.ensure(&wanted, &[], now()).await;
        assert_eq!(fake.calls(), 1);
        // Once acme.json can be written again, the next pass that orders saves it too.
        std::fs::remove_file(dir.path().join("traefik")).unwrap();
        m.save(None).await.unwrap();
        assert_eq!(AcmeJson::load(&dir.path().join("traefik/acme.json")).unwrap().certificates()[0].main, "mem.test");
    }

    #[tokio::test]
    async fn unwritable_acme_json_orders_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("traefik"), "").unwrap();
        let fake = Arc::new(Fake::default());
        let (m, _, tracker) = manager(fake.clone(), &dir);
        let wanted = [req(CERT_RESOLVER, &["a.test"]), req("dns-x", &["b.test"])];
        m.ensure(&wanted, &[], now()).await;
        assert_eq!(fake.calls(), 0);
        for d in ["a.test", "b.test"] {
            let st = &tracker.status(&[], &[d.into()], now(), &HashMap::new())[0];
            assert!(st.error.contains("acme.json"), "{d}: {}", st.error);
        }
        assert!(m.backoff.lock().unwrap().is_empty());
        std::fs::remove_file(dir.path().join("traefik")).unwrap();
        m.ensure(&wanted, &[], now()).await;
        assert_eq!(fake.calls(), 2);
    }

    #[tokio::test]
    async fn sets_sharing_a_main_domain_are_ordered_once_each() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let wanted = [req(CERT_RESOLVER, &["a.test", "b.test"]), req(CERT_RESOLVER, &["a.test", "c.test"])];
        for _ in 0..3 {
            // A new manager each time, so only acme.json remembers.
            manager(fake.clone(), &dir).0.ensure(&wanted, &[], now()).await;
        }
        assert_eq!(fake.calls(), 2);
    }

    #[tokio::test]
    async fn without_the_proxy_only_dns01_runs() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let up = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ready = up.clone();
        let (m, _, tracker) = manager_with(fake.clone(), &dir, move || ready.load(std::sync::atomic::Ordering::SeqCst));
        let wanted = [req(CERT_RESOLVER, &["http.test"]), req("dns-cloudflare", &["dns.test"])];
        m.ensure(&wanted, &[], now()).await;
        assert_eq!(*fake.calls.lock().unwrap(), [wanted[1].clone()]);
        assert!(m.backoff.lock().unwrap().is_empty());
        assert!(tracker.status(&[], &["http.test".into()], now(), &HashMap::new())[0].error.is_empty());
        up.store(true, std::sync::atomic::Ordering::SeqCst);
        m.ensure(&wanted, &[], now()).await;
        assert_eq!(fake.calls(), 2);
    }

    #[tokio::test]
    async fn a_save_retries_its_set_at_most_every_15_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake { fail: true, ..Default::default() });
        let (m, _, tracker) = manager(fake.clone(), &dir);
        let (a, b) = (req(CERT_RESOLVER, &["a.test", "www.a.test"]), req(CERT_RESOLVER, &["b.test"]));
        let wanted = [a.clone(), b.clone()];
        let at = |mins: i64| now() + TimeDelta::minutes(mins);
        let tries = |r: &CertRequest| fake.calls.lock().unwrap().iter().filter(|c| *c == r).count();
        m.ensure(&wanted, &[], at(0)).await;
        // An apply that isn't a save of this set changes nothing.
        m.ensure(&wanted, &[], at(1)).await;
        assert_eq!((tries(&a), tries(&b)), (1, 1));
        // The first save tries at once, and only its own set.
        tracker.request_retry(&a.domains);
        m.ensure(&wanted, &[], at(3)).await;
        assert_eq!((tries(&a), tries(&b)), (2, 1));
        // Saving over and over adds one try, 15 minutes after the last one.
        for min in 4..18 {
            tracker.request_retry(&a.domains);
            m.ensure(&wanted, &[], at(min)).await;
            assert_eq!(tries(&a), 2, "at +{min} min");
        }
        assert_eq!(m.next_wake(at(16)), Duration::from_secs(120));
        // A restart keeps the count, and so does switching SSL off and on.
        let (m, _, tracker) = manager(fake.clone(), &dir);
        tracker.request_retry(&a.domains);
        m.ensure(std::slice::from_ref(&b), &[], at(17)).await;
        tracker.request_retry(&a.domains);
        m.ensure(&wanted, &[], at(17)).await;
        assert_eq!(tries(&a), 2);
        m.ensure(&wanted, &[], at(18)).await;
        assert_eq!(tries(&a), 3);
        // Worst case: a save every minute stays within 5 failures in any hour.
        for min in 19..180 {
            tracker.request_retry(&a.domains);
            let before = tries(&a);
            m.ensure(&wanted, &[], at(min)).await;
            assert_eq!(tries(&a) - before, usize::from((min - 3) % 15 == 0), "at +{min} min");
        }
    }

    #[tokio::test]
    async fn switching_ssl_off_and_on_does_not_bypass_the_retry_limit() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake { fail: true, ..Default::default() });
        let (m, _, tracker) = manager(fake.clone(), &dir);
        let wanted = [req(CERT_RESOLVER, &["a.test", "www.a.test"])];
        m.ensure(&wanted, &[], now()).await;
        let mut ordered_at = Vec::new();
        for min in 1..=30 {
            // Two passes with SSL off: one must not leave the entry for the next to drop.
            for state in [&[][..], &[][..], &wanted[..]] {
                let before = fake.calls();
                tracker.request_retry(&wanted[0].domains);
                m.ensure(state, &[], now() + TimeDelta::minutes(min)).await;
                ordered_at.extend(vec![min; fake.calls() - before]);
            }
        }
        assert_eq!(ordered_at, [1, 16]);
    }

    #[tokio::test]
    async fn the_backoff_ignores_the_order_of_the_domains() {
        let dir = tempfile::tempdir().unwrap();
        // Saved by an earlier version, in the user's order.
        let entry = |domains: [&str; 2], mins: i64| {
            let at = (now() + TimeDelta::minutes(mins)).to_rfc3339();
            serde_json::json!({"resolver": CERT_RESOLVER, "domains": domains, "retry_at": at, "wait_secs": 3600})
        };
        let saved = serde_json::json!([entry(["b.test", "a.test"], 60), entry(["a.test", "b.test"], 5)]);
        std::fs::write(dir.path().join("acme-backoff.json"), saved.to_string()).unwrap();
        let fake = Arc::new(Fake { fail: true, ..Default::default() });
        let (m, _, tracker) = manager(fake.clone(), &dir);
        let orders = [req(CERT_RESOLVER, &["a.test", "b.test"]), req(CERT_RESOLVER, &["b.test", "a.test"])];
        for wanted in &orders {
            m.ensure(std::slice::from_ref(wanted), &[], now() + TimeDelta::minutes(10)).await;
        }
        assert_eq!(fake.calls(), 0, "the longer wait counts for both");
        for wanted in &orders {
            tracker.request_retry(&wanted.domains);
            m.ensure(std::slice::from_ref(wanted), &[], now() + TimeDelta::minutes(11)).await;
        }
        assert_eq!(fake.calls(), 1, "one user retry for both");
    }

    /// A CA at `http://…` that signs nothing and checks nothing; it stops answering at `silent`.
    async fn mock_ca(silent: &'static str) -> String {
        use axum::http::{HeaderMap, StatusCode, Uri};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let url = base.clone();
        let app = axum::Router::new().fallback(move |uri: Uri| async move {
            let path = uri.path().to_string();
            if path == silent {
                std::future::pending::<()>().await;
            }
            let body = match path.as_str() {
                "/dir" => serde_json::json!({"newNonce": format!("{base}/nonce"), "newAccount": format!("{base}/account"), "newOrder": format!("{base}/order"), "revokeCert": base, "keyChange": base}),
                "/order" => serde_json::json!({"status": "pending", "authorizations": [format!("{base}/authz")], "finalize": format!("{base}/finalize")}),
                "/authz" => serde_json::json!({"identifier": {"type": "dns", "value": "a.test"}, "status": "pending", "challenges": [{"type": "dns-01", "url": format!("{base}/challenge"), "token": "tok", "status": "pending"}]}),
                _ => serde_json::json!({"status": "valid"}),
            };
            let mut headers = HeaderMap::new();
            headers.insert("replay-nonce", "nonce".parse().unwrap());
            headers.insert("location", format!("{base}{path}/1").parse().unwrap());
            (StatusCode::OK, headers, body.to_string())
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    #[derive(Clone, Default)]
    struct FakeDns(Arc<Mutex<Vec<String>>>);

    #[async_trait]
    impl DnsApi for FakeDns {
        async fn set_txt(&self, fqdn: &str, _: &str) -> Result<()> {
            self.0.lock().unwrap().push(format!("set {fqdn}"));
            Ok(())
        }
        async fn remove_txt(&self, fqdn: &str, _: &str) -> Result<()> {
            self.0.lock().unwrap().push(format!("remove {fqdn}"));
            Ok(())
        }
    }

    fn issuer(url: &str, dir: &tempfile::TempDir, dns: FakeDns) -> AcmeIssuer {
        crate::install_crypto_provider();
        let dns: DnsFactory = Arc::new(move |_| Ok(Box::new(dns.clone()) as Box<dyn DnsApi>));
        let mut i = AcmeIssuer::new(url, "", dir.path().join("acme-account.json"), Arc::default(), dns, reqwest::Client::new());
        i.doh = Vec::new();
        assert_eq!(i.ca_timeout, Duration::from_secs(30));
        i.ca_timeout = Duration::from_millis(300);
        i
    }

    #[tokio::test]
    async fn a_silent_ca_fails_each_set_and_backs_off() {
        let dir = tempfile::tempdir().unwrap();
        let ca = format!("{}/dir", mock_ca("/dir").await);
        let (m, _, tracker) = manager_with(Arc::new(issuer(&ca, &dir, FakeDns::default())), &dir, || true);
        let wanted = [req(CERT_RESOLVER, &["a.test"]), req(CERT_RESOLVER, &["b.test"])];
        tokio::time::timeout(Duration::from_secs(10), m.ensure(&wanted, &[], now())).await.expect("the pass must end");
        assert_eq!(m.backoff.lock().unwrap().len(), 2);
        let st = &tracker.status(&[], &["b.test".into()], now(), &HashMap::new())[0];
        assert!(st.error.contains("did not answer within"), "{}", st.error);
        assert_eq!(st.hint, "", "port 80 has nothing to do with it");
    }

    #[tokio::test]
    async fn a_ca_that_goes_silent_leaves_no_txt_record() {
        let dir = tempfile::tempdir().unwrap();
        let dns = FakeDns::default();
        let ca = format!("{}/dir", mock_ca("/challenge").await);
        let order = req("dns-x", &["a.test"]);
        let err = tokio::time::timeout(Duration::from_secs(10), issuer(&ca, &dir, dns.clone()).issue(&order)).await.expect("the order must end").unwrap_err();
        assert!(format!("{err:#}").contains("did not answer within"), "{err:#}");
        assert_eq!(*dns.0.lock().unwrap(), ["set _acme-challenge.a.test", "remove _acme-challenge.a.test"]);
    }

    #[tokio::test]
    async fn success_clears_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let (m, _, tracker) = manager(fake.clone(), &dir);
        tracker.record_error(&["ok.test".into()], "boom", now());
        m.ensure(&[req(CERT_RESOLVER, &["ok.test"])], &[], now()).await;
        assert!(tracker.status(&[], &["ok.test".into()], now(), &HashMap::new())[0].error.is_empty());
    }

    #[tokio::test]
    async fn one_order_per_set() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake { delay: Duration::from_millis(200), ..Default::default() });
        let (m, _, _) = manager(fake.clone(), &dir);
        let wanted = [req(CERT_RESOLVER, &["one.test"])];
        tokio::join!(m.ensure(&wanted, &[], now()), m.ensure(&wanted, &[], now()));
        assert_eq!(fake.calls(), 1);
        m.ensure(&wanted, &[], now()).await;
        assert_eq!(fake.calls(), 1);
    }

    #[tokio::test]
    async fn run_passes_on_change_and_stops() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(Fake::default());
        let (m, _, _) = manager(fake.clone(), &dir);
        let (wtx, wrx) = watch::channel((vec![req(CERT_RESOLVER, &["a.test"])], vec![]));
        let (stx, srx) = watch::channel(false);
        let task = tokio::spawn(Arc::new(m).run(wrx, srx));
        wtx.send((vec![req(CERT_RESOLVER, &["a.test"]), req(CERT_RESOLVER, &["b.test"])], vec![])).unwrap();
        for _ in 0..100 {
            if fake.calls() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(fake.calls(), 2);
        stx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
    }

    #[test]
    fn duckdns_refuses_a_wildcard_with_its_base() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let err = duckdns_check(&s(&["*.me.duckdns.org", "me.duckdns.org"])).unwrap_err().to_string();
        assert!(err.contains("*.me.duckdns.org and me.duckdns.org can't be validated in the same certificate"), "{err}");
        duckdns_check(&s(&["*.me.duckdns.org", "a.me.duckdns.org"])).unwrap();
    }

    #[tokio::test]
    async fn doh_answers_are_unquoted() {
        let mock = dns::mock::serve(|r| {
            assert!(r.uri.contains("name=_acme-challenge.app.test") && r.uri.contains("type=TXT"), "{}", r.uri);
            (200, r#"{"Status":0,"Answer":[{"name":"x","type":16,"data":"\"abc\""},{"type":16,"data":"\"de\" \"f\""},{"type":5,"data":"cname."}]}"#.into())
        })
        .await;
        let got = doh_txt(&dns::mock::client(), &mock.url, "_acme-challenge.app.test").await;
        assert_eq!(got, ["abc", "def"]);
        assert!(doh_txt(&dns::mock::client(), &dns::mock::closed_url(), "x").await.is_empty());
    }
}
