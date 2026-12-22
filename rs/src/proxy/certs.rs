// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
// Adapted from Temps (github.com/gotempsh/temps), MIT OR Apache-2.0.

//! Certificates: the SNI index, Traefik's `acme.json`, the key-pair check and the
//! per-domain status. PEM-to-rustls conversion and SNI normalization come from Temps'
//! `tls_cert_loader.rs`; the rest follows `internal/traefik/certs.go`.

use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use arc_swap::ArcSwap;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, TimeDelta, Utc};
use rustls::crypto::ring::sign::any_supported_type;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use serde::Serialize;
use serde_json::{Map, Value, json};
use x509_parser::extensions::GeneralName;
use x509_parser::prelude::{FromDer, X509Certificate};
use x509_parser::x509::SubjectPublicKeyInfo;

use crate::proxy::route::CustomCert;
use crate::store::go_time::GoTime;

pub const CERT_VALID: &str = "valid";
pub const CERT_EXPIRING: &str = "expiring";
pub const CERT_EXPIRED: &str = "expired";
pub const CERT_ERROR: &str = "error";
pub const CERT_PENDING: &str = "pending";

/// Renewal starts 30 days before expiry: with fewer than 14 left, it is failing.
const EXPIRING_THRESHOLD: TimeDelta = TimeDelta::days(14);

/// A certificate with its key as `acme.json` holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredCert {
    pub resolver: String,
    pub main: String,
    pub sans: Vec<String>,
    pub chain_pem: String,
    pub key_pem: String,
}

impl StoredCert {
    /// Whether both are for the same resolver and set of names, whichever is the main one.
    pub fn same_set(&self, other: &StoredCert) -> bool {
        self.resolver == other.resolver && self.names() == other.names()
    }

    fn names(&self) -> BTreeSet<String> {
        std::iter::once(&self.main).chain(&self.sans).map(|n| n.to_lowercase()).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertInfo {
    pub not_before: DateTime<Utc>,
    pub not_after: DateTime<Utc>,
    pub issuer: String,
}

#[derive(Clone, Debug)]
pub struct ParsedCert {
    pub info: CertInfo,
    pub dns_names: Vec<String>,
    pub subject_cn: String,
    pub issuer_cn: String,
}

/// Parses the first certificate of a PEM text.
pub fn parse_cert_pem(pem: &str) -> Option<ParsedCert> {
    let der = CertificateDer::from_pem_slice(pem.as_bytes()).ok()?;
    parse_der(&der).map(|(p, _)| p)
}

/// The parsed fields and the SubjectPublicKeyInfo bytes.
fn parse_der(der: &[u8]) -> Option<(ParsedCert, Vec<u8>)> {
    let (_, c) = X509Certificate::from_der(der).ok()?;
    let mut dns_names = Vec::new();
    if let Ok(Some(san)) = c.subject_alternative_name() {
        for n in &san.value.general_names {
            if let GeneralName::DNSName(d) = n {
                dns_names.push(d.to_string());
            }
        }
    }
    let cn = |name: &x509_parser::x509::X509Name<'_>| {
        name.iter_common_name().next().and_then(|a| a.as_str().ok()).unwrap_or("").to_string()
    };
    let org = c.issuer().iter_organization().next().and_then(|a| a.as_str().ok()).unwrap_or("").to_string();
    let (subject_cn, issuer_cn) = (cn(c.subject()), cn(c.issuer()));
    // Same naming as Go's issuerName: "<O> <CN>", or whichever exists.
    let issuer = match (org.is_empty(), issuer_cn.is_empty()) {
        (false, false) => format!("{org} {issuer_cn}"),
        (true, false) => issuer_cn.clone(),
        _ => org,
    };
    let t = |t: x509_parser::time::ASN1Time| DateTime::from_timestamp(t.timestamp(), 0);
    let info = CertInfo {
        not_before: t(c.validity().not_before)?,
        not_after: t(c.validity().not_after)?,
        issuer,
    };
    Some((ParsedCert { info, dns_names, subject_cn, issuer_cn }, c.public_key().raw.to_vec()))
}

/// Mirrors Go's `tls.X509KeyPair` errors; returns the leaf's fields.
pub fn check_key_pair(cert_pem: &str, key_pem: &str) -> Result<ParsedCert, String> {
    let chain = chain_from_pem(cert_pem).map_err(|_| match section_kinds(cert_pem).as_slice() {
        [] => "tls: failed to find any PEM data in certificate input".to_string(),
        [K::PrivateKey | K::RsaPrivateKey | K::EcPrivateKey] => {
            "tls: failed to find certificate PEM data in certificate input, but did find a private key; PEM inputs may have been switched".to_string()
        }
        other => format!("tls: failed to find \"CERTIFICATE\" PEM block in certificate input after skipping PEM blocks of the following types: {other:?}"),
    })?;
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).map_err(|e| match (e, section_kinds(key_pem).as_slice()) {
        (rustls::pki_types::pem::Error::NoItemsFound, []) => "tls: failed to find any PEM data in key input".to_string(),
        (rustls::pki_types::pem::Error::NoItemsFound, [K::Certificate]) => {
            "tls: found a certificate rather than a key in the PEM for the private key".to_string()
        }
        (rustls::pki_types::pem::Error::NoItemsFound, other) => format!(
            "tls: failed to find PEM block with type ending in \"PRIVATE KEY\" in key input after skipping PEM blocks of the following types: {other:?}"
        ),
        _ => "tls: failed to parse private key".to_string(),
    })?;
    let (parsed, spki) = parse_der(&chain[0]).ok_or("tls: failed to parse certificate")?;
    let signer = any_supported_type(&key).map_err(|_| "tls: failed to parse private key".to_string())?;
    let Some(public) = signer.public_key() else { return Err("tls: private key does not match public key".into()) };
    if public.as_ref() == spki.as_slice() {
        return Ok(parsed);
    }
    let alg = |der: &[u8]| SubjectPublicKeyInfo::from_der(der).ok().map(|(_, s)| s.algorithm.algorithm.to_id_string());
    if alg(public.as_ref()) != alg(&spki) {
        return Err("tls: private key type does not match public key type".into());
    }
    Err("tls: private key does not match public key".into())
}

use rustls::pki_types::pem::SectionKind as K;

/// The kinds of PEM sections in a text, in order.
fn section_kinds(pem: &str) -> Vec<K> {
    <(K, Vec<u8>)>::pem_slice_iter(pem.as_bytes()).filter_map(|r| r.ok().map(|(k, _)| k)).collect()
}

fn chain_from_pem(pem: &str) -> Result<Vec<CertificateDer<'static>>, rustls::pki_types::pem::Error> {
    let chain = CertificateDer::pem_slice_iter(pem.as_bytes()).collect::<Result<Vec<_>, _>>()?;
    if chain.is_empty() {
        return Err(rustls::pki_types::pem::Error::NoItemsFound);
    }
    Ok(chain)
}

/// Chain and key as the form rustls signs with.
fn certified_key(chain_pem: &str, key_pem: &str) -> Option<CertifiedKey> {
    let chain = chain_from_pem(chain_pem).ok()?;
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).ok()?;
    Some(CertifiedKey::new(chain, any_supported_type(&key).ok()?))
}

/// The self-signed certificate served when no certificate matches the SNI.
pub fn default_certificate() -> CertifiedKey {
    let mut params = rcgen::CertificateParams::new(Vec::new()).expect("empty SAN list");
    params.distinguished_name.push(rcgen::DnType::CommonName, "Dockfly default certificate");
    let key = rcgen::KeyPair::generate().expect("generate key");
    let cert = params.self_signed(&key).expect("self-sign");
    let der = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der()));
    CertifiedKey::new(vec![cert.der().clone()], any_supported_type(&der).expect("ring key"))
}

/// Lowercase, trimmed, no trailing dot.
fn normalize_sni(sni: &str) -> String {
    sni.trim().trim_end_matches('.').to_ascii_lowercase()
}

#[derive(Debug)]
struct Entry {
    key: Arc<CertifiedKey>,
    info: CertInfo,
}

#[derive(Debug, Default)]
struct CertIndex {
    by_name: HashMap<String, Arc<Entry>>,
}

impl CertIndex {
    /// Exact name first, then a wildcard for the parent (one level).
    fn find(&self, name: &str) -> Option<&Arc<Entry>> {
        self.by_name.get(name).or_else(|| {
            let (_, parent) = name.split_once('.')?;
            self.by_name.get(&format!("*.{parent}"))
        })
    }
}

/// Picks the certificate for each handshake; swapped whole on every change.
#[derive(Debug)]
pub struct CertStore {
    index: ArcSwap<CertIndex>,
    default: Arc<CertifiedKey>,
}

impl Default for CertStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CertStore {
    pub fn new() -> CertStore {
        CertStore { index: ArcSwap::from_pointee(CertIndex::default()), default: Arc::new(default_certificate()) }
    }

    /// Rebuilds the index. Custom certificates win over ACME ones for the same name;
    /// entries that do not parse (or have no key) are skipped.
    pub fn replace(&self, custom: &[CustomCert], acme: &[StoredCert]) {
        let mut by_name: HashMap<String, Arc<Entry>> = HashMap::new();
        let mut add = |declared: &[String], chain: &str, key: &str, custom: bool| {
            let (Some(parsed), Some(ck)) = (parse_cert_pem(chain), certified_key(chain, key)) else { return };
            let entry = Arc::new(Entry { key: Arc::new(ck), info: parsed.info });
            for n in declared.iter().chain(&parsed.dns_names) {
                let n = normalize_sni(n);
                // Custom always wins; among ACME entries the one expiring last does.
                let newer = by_name.get(&n).is_none_or(|old| custom || entry.info.not_after > old.info.not_after);
                if n.is_empty() || !newer {
                    continue;
                }
                by_name.insert(n, entry.clone());
            }
        };
        // ACME first, so the custom pass overwrites it.
        for c in acme {
            let declared: Vec<String> = std::iter::once(c.main.clone()).chain(c.sans.iter().cloned()).collect();
            add(&declared, &c.chain_pem, &c.key_pem, false);
        }
        for c in custom {
            add(&c.domains, &c.cert_pem, &c.key_pem, true);
        }
        self.index.store(Arc::new(CertIndex { by_name }));
    }

    pub fn lookup(&self, sni: Option<&str>) -> Arc<CertifiedKey> {
        sni.map(normalize_sni)
            .and_then(|n| self.index.load().find(&n).map(|e| e.key.clone()))
            .unwrap_or_else(|| self.default.clone())
    }

    /// The certificate covering every domain (the one expiring first), if any does.
    pub fn covering(&self, domains: &[String]) -> Option<CertInfo> {
        let index = self.index.load();
        let mut found: Option<CertInfo> = None;
        for d in domains {
            let e = index.find(&normalize_sni(d))?;
            if found.as_ref().is_none_or(|f| e.info.not_after < f.not_after) {
                found = Some(e.info.clone());
            }
        }
        found
    }
}

impl ResolvesServerCert for CertStore {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.lookup(hello.server_name()))
    }
}

/// `acme.json` in Traefik's format. The whole document is kept so fields we don't
/// model (the `Account`) survive a save.
#[derive(Debug, Default)]
pub struct AcmeJson {
    root: Map<String, Value>,
}

impl AcmeJson {
    /// A missing or empty file is an empty document.
    pub fn load(path: &Path) -> Result<AcmeJson> {
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(AcmeJson::default()),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        if data.iter().all(u8::is_ascii_whitespace) {
            return Ok(AcmeJson::default());
        }
        let root = serde_json::from_slice(&data).with_context(|| format!("parse {}", path.display()))?;
        Ok(AcmeJson { root })
    }

    pub fn certificates(&self) -> Vec<StoredCert> {
        let b64 = |v: &Value| STANDARD.decode(v.as_str().unwrap_or("")).ok().and_then(|b| String::from_utf8(b).ok());
        let mut out = Vec::new();
        for (resolver, r) in &self.root {
            for c in r.get("Certificates").and_then(Value::as_array).into_iter().flatten() {
                let (Some(main), Some(chain_pem)) = (c["domain"]["main"].as_str(), b64(&c["certificate"])) else { continue };
                let sans = c["domain"]["sans"].as_array().into_iter().flatten().filter_map(|s| s.as_str().map(String::from)).collect();
                out.push(StoredCert { resolver: resolver.clone(), main: main.into(), sans, chain_pem, key_pem: b64(&c["key"]).unwrap_or_default() });
            }
        }
        out
    }

    /// Replaces the entry with the same resolver and names, or appends one. Entries may share a main
    /// domain, as Traefik's do (it matches the main domain and the SANs together too).
    pub fn upsert(&mut self, c: StoredCert) {
        let mut domain = json!({ "main": c.main });
        if !c.sans.is_empty() {
            domain["sans"] = json!(c.sans);
        }
        let names = c.names();
        let (cert, key) = (STANDARD.encode(&c.chain_pem), STANDARD.encode(&c.key_pem));
        let resolver = self.root.entry(c.resolver).or_insert_with(|| json!({ "Certificates": [] }));
        if !resolver["Certificates"].is_array() {
            resolver["Certificates"] = json!([]);
        }
        let list = resolver["Certificates"].as_array_mut().expect("just ensured");
        let same = |e: &Value| {
            let sans = e["domain"]["sans"].as_array().into_iter().flatten();
            let entry: BTreeSet<_> = sans.chain([&e["domain"]["main"]]).filter_map(Value::as_str).map(str::to_lowercase).collect();
            entry == names
        };
        match list.iter_mut().find(|e| same(e)) {
            Some(e) => {
                e["domain"] = domain;
                e["certificate"] = json!(cert);
                e["key"] = json!(key);
            }
            None => list.push(json!({ "domain": domain, "certificate": cert, "key": key, "Store": "default" })),
        }
    }

    /// Writes with mode 0600 through a temporary file and a rename.
    pub fn save(&self, path: &Path) -> Result<()> {
        write_private(path, &serde_json::to_vec_pretty(&self.root)?)
    }
}

/// Writes `data` to `path` with mode 0600, atomically: a temporary file (removed on error), a rename, and a
/// sync of the directory. Creates the directory when missing.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        std::fs::File::open(dir)?.sync_all()
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        anyhow::Error::new(e).context(format!("write {}", path.display()))
    })
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CertStatus {
    pub domain: String,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_after: Option<GoTime>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub issuer: String,
    pub staging: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_at: Option<GoTime>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hint: String,
}

/// Told of every certificate failure: the domains and the error.
pub type OnCertError = Arc<dyn Fn(Vec<String>, String) + Send + Sync>;

/// Remembers the last Let's Encrypt failure per domain.
#[derive(Default)]
pub struct CertTracker {
    errors: Mutex<HashMap<String, (String, DateTime<Utc>)>>,
    /// Domain sets the user just saved: the ACME manager may skip their backoff.
    retries: Mutex<Vec<Vec<String>>>,
    on_error: Mutex<Option<OnCertError>>,
}

impl CertTracker {
    pub fn record_error(&self, domains: &[String], msg: &str, at: DateTime<Utc>) {
        {
            let mut errors = self.errors.lock().expect("tracker lock");
            for d in domains {
                errors.insert(d.to_lowercase(), (msg.to_string(), at));
            }
        }
        // Outside the lock: the hook may read the status.
        let hook = self.on_error.lock().expect("tracker lock").clone();
        if let Some(f) = hook {
            f(domains.to_vec(), msg.to_string());
        }
    }

    /// Sets the function `record_error` calls (the notifications).
    pub fn set_on_error(&self, f: OnCertError) {
        *self.on_error.lock().expect("tracker lock") = Some(f);
    }

    /// Asks the ACME manager to try the certificate for `domains` again without waiting for its
    /// backoff (the user saved the host, so its problem may be fixed). Call before the apply.
    pub fn request_retry(&self, domains: &[String]) {
        self.retries.lock().expect("tracker lock").push(domains.to_vec());
    }

    /// The retries asked for since the last call.
    pub fn take_retries(&self) -> Vec<Vec<String>> {
        std::mem::take(&mut self.retries.lock().expect("tracker lock"))
    }

    /// Forgets the errors of `domains` (a certificate was just issued for them).
    pub fn clear(&self, domains: &[String]) {
        let mut errors = self.errors.lock().expect("tracker lock");
        for d in domains {
            errors.remove(&d.to_lowercase());
        }
    }

    /// Combines the stored certificates with the recorded errors, one entry per domain.
    /// Custom certificates take precedence; a wildcard covers one level.
    pub fn status(&self, acme: &[StoredCert], domains: &[String], now: DateTime<Utc>, custom: &HashMap<String, CertInfo>) -> Vec<CertStatus> {
        let mut certs: HashMap<String, CertInfo> = HashMap::new();
        for c in acme {
            let Some(p) = parse_cert_pem(&c.chain_pem) else { continue };
            for n in std::iter::once(&c.main).chain(&c.sans).chain(&p.dns_names) {
                let slot = certs.entry(n.to_lowercase()).or_insert_with(|| p.info.clone());
                if p.info.not_after > slot.not_after {
                    *slot = p.info.clone();
                }
            }
        }
        certs.extend(custom.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
        let errors = self.errors.lock().expect("tracker lock");
        domains
            .iter()
            .map(|d| {
                let key = d.to_lowercase();
                let cert = certs.get(&key).or_else(|| key.split_once('.').and_then(|(_, p)| certs.get(&format!("*.{p}"))));
                let mut st = CertStatus {
                    domain: d.clone(),
                    status: CERT_PENDING,
                    not_after: None,
                    issuer: String::new(),
                    staging: false,
                    error: String::new(),
                    error_at: None,
                    hint: String::new(),
                };
                if let Some(c) = cert {
                    st.not_after = Some(c.not_after.into());
                    st.issuer = c.issuer.clone();
                    st.staging = st.issuer.to_uppercase().contains("STAGING");
                    let left = c.not_after - now;
                    st.status = if left <= TimeDelta::zero() {
                        CERT_EXPIRED
                    } else if left < EXPIRING_THRESHOLD {
                        CERT_EXPIRING
                    } else {
                        CERT_VALID
                    };
                }
                // An error older than the current certificate no longer matters.
                if let Some((msg, at)) = errors.get(&key).filter(|(_, at)| cert.is_none_or(|c| *at > c.not_before)) {
                    st.error = msg.clone();
                    st.error_at = Some((*at).into());
                    st.hint = hint(msg).to_string();
                    if cert.is_none() {
                        st.status = CERT_ERROR;
                    }
                }
                st
            })
            .collect()
    }
}

/// Turns the usual Let's Encrypt errors into what needs checking.
pub fn hint(msg: &str) -> &'static str {
    let m = msg.to_lowercase();
    let has = |s: &str| m.contains(s);
    if has("nxdomain") || has("no valid a records") || has("servfail") {
        "The domain has no DNS record (A/AAAA) pointing to this server."
    } else if has("ratelimited") || has("too many") {
        "Let's Encrypt rate-limited the requests for this domain: wait a while before retrying."
    } else if has("caa") {
        "A CAA record on the domain does not allow Let's Encrypt to issue certificates."
    } else if has("wasn't visible on public dns") {
        "The DNS provider did not publish the challenge record in time: check its credentials and that it manages the domain's zone."
    } else if has("timeout") || has("timed out") || has("connection refused") || has("connection reset") {
        "Let's Encrypt could not reach port 80 on this server: check the firewall and that the DNS points here."
    } else if has("unauthorized") || has("invalid response") {
        "The domain seems to point at another server: Let's Encrypt did not find the challenge response here."
    } else if has("rejectedidentifier") || has("policy forbids") {
        "Let's Encrypt does not issue certificates for this domain (e.g. .local or an IP)."
    } else {
        ""
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fx(name: &str) -> String {
        std::fs::read_to_string(format!("{}/tests/fixtures/certs/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    fn custom(domains: &[&str], crt: &str, key: &str) -> CustomCert {
        CustomCert { id: 1, domains: domains.iter().map(|s| s.to_string()).collect(), cert_pem: fx(crt), key_pem: fx(key) }
    }

    fn leaf(ck: &CertifiedKey) -> Vec<u8> {
        ck.cert[0].as_ref().to_vec()
    }

    #[test]
    fn sni_lookup() {
        let store = CertStore::new();
        let default = leaf(&store.lookup(None));
        store.replace(&[custom(&["own.com"], "own.crt", "own.key")], &[]);
        let own = leaf(&store.lookup(Some("own.com")));
        assert_ne!(own, default);
        assert_eq!(leaf(&store.lookup(Some("X.own.com."))), own);
        assert_eq!(leaf(&store.lookup(Some("a.b.own.com"))), default);
        assert_eq!(leaf(&store.lookup(None)), default);
        assert_eq!(store.covering(&["x.own.com".into(), "own.com".into()]).unwrap().issuer, "own.com");
        assert!(store.covering(&["a.b.own.com".into()]).is_none());
        store.replace(&[], &[]);
        assert_eq!(leaf(&store.lookup(Some("own.com"))), default);
        let p = parse_der(&default).unwrap().0;
        assert_eq!(p.subject_cn, "Dockfly default certificate");
    }

    #[test]
    fn imports_traefik_acme_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acme.json");
        std::fs::copy(format!("{}/tests/fixtures/certs/traefik-acme.json", env!("CARGO_MANIFEST_DIR")), &path).unwrap();
        let mut acme = AcmeJson::load(&path).unwrap();
        let certs = acme.certificates();
        let mut resolvers: Vec<_> = certs.iter().map(|c| c.resolver.as_str()).collect();
        resolvers.sort();
        assert_eq!(resolvers, ["dns-cloudflare", "letsencrypt"]);

        let store = CertStore::new();
        store.replace(&[], &certs);
        assert_ne!(leaf(&store.lookup(Some("x.imported.test"))), leaf(&store.lookup(Some("nope.test"))));

        let before: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut first = certs[0].clone();
        first.chain_pem = fx("own.crt");
        acme.upsert(first.clone());
        acme.upsert(StoredCert { resolver: "letsencrypt".into(), main: "new.test".into(), sans: vec![], chain_pem: fx("own.crt"), key_pem: fx("own.key") });
        acme.save(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let after: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(before["letsencrypt"]["Account"], after["letsencrypt"]["Account"]);
        assert_eq!(before["dns-cloudflare"]["Account"], after["dns-cloudflare"]["Account"]);
        let again = AcmeJson::load(&path).unwrap().certificates();
        assert_eq!(again.len(), 3);
        assert!(again.contains(&first));

        assert!(AcmeJson::load(&dir.path().join("missing.json")).unwrap().certificates().is_empty());
        std::fs::write(dir.path().join("empty.json"), "").unwrap();
        assert!(AcmeJson::load(&dir.path().join("empty.json")).unwrap().certificates().is_empty());
    }

    #[test]
    fn cert_status() {
        let now: DateTime<Utc> = "2026-10-20T12:00:00Z".parse().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acme.json");
        std::fs::copy(format!("{}/tests/fixtures/certs/status-acme.json", env!("CARGO_MANIFEST_DIR")), &path).unwrap();
        let certs = AcmeJson::load(&path).unwrap().certificates();
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let hour = TimeDelta::hours(1);
        let tr = CertTracker::default();
        tr.record_error(&s(&["web.example.com"]), "acme: error: 400 :: DNS problem: NXDOMAIN looking up A for web.example.com", now - hour);
        tr.record_error(&s(&["renewing.com"]), "acme: error: 429 :: rateLimited :: too many certificates", now - hour);
        tr.record_error(&s(&["old.com"]), "timeout during connect", now - TimeDelta::days(2));

        let got = tr.status(&certs, &s(&["ok.com", "soon.com", "expired.com", "renewing.com", "old.com", "web.example.com", "new.com"]), now, &HashMap::new());
        let by: HashMap<_, _> = got.iter().map(|c| (c.domain.as_str(), c)).collect();
        for (d, w) in [("ok.com", CERT_VALID), ("soon.com", CERT_EXPIRING), ("expired.com", CERT_EXPIRED), ("renewing.com", CERT_VALID), ("old.com", CERT_VALID), ("web.example.com", CERT_ERROR), ("new.com", CERT_PENDING)] {
            assert_eq!(by[d].status, w, "{d}");
        }
        assert!(by["web.example.com"].hint.contains("DNS record"));
        let r = by["renewing.com"];
        assert!(!r.error.is_empty() && r.staging && r.hint.contains("rate-limited"));
        assert!(by["old.com"].error.is_empty());
        assert!(by["ok.com"].not_after.is_some() && by["ok.com"].issuer == "R11" && !by["ok.com"].staging);
        let json = serde_json::to_value(by["new.com"]).unwrap();
        assert_eq!(json, json!({"domain": "new.com", "status": "pending", "staging": false}));

        let custom = HashMap::from([("new.com".to_string(), parse_cert_pem(&fx("own.crt")).unwrap().info)]);
        assert_eq!(tr.status(&certs, &s(&["new.com"]), now, &custom)[0].status, CERT_VALID);
    }

    #[test]
    fn key_pairs() {
        let p = check_key_pair(&fx("own.crt"), &fx("own.key")).unwrap();
        assert_eq!(p.dns_names, ["own.com", "*.own.com"]);
        assert_eq!(check_key_pair(&fx("own.crt"), &fx("other.key")).unwrap_err(), "tls: private key does not match public key");
        assert_eq!(check_key_pair(&fx("rsa.crt"), &fx("rsa.key")).unwrap().subject_cn, "rsa.test");
        assert_eq!(check_key_pair("garbage", &fx("own.key")).unwrap_err(), "tls: failed to find any PEM data in certificate input");
        assert_eq!(check_key_pair(&fx("own.crt"), "garbage").unwrap_err(), "tls: failed to find any PEM data in key input");
        let bad = "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n";
        assert_eq!(check_key_pair(&fx("own.crt"), bad).unwrap_err(), "tls: failed to parse private key");
        let nd = check_key_pair(&fx("nodomain.crt"), &fx("nodomain.key")).unwrap();
        assert!(nd.dns_names.is_empty() && nd.subject_cn.is_empty());
    }

    fn stored(resolver: &str, crt: &str, key: &str) -> StoredCert {
        StoredCert { resolver: resolver.into(), main: "own.com".into(), sans: vec![], chain_pem: fx(crt), key_pem: fx(key) }
    }

    fn generated(resolver: &str, until_year: i32) -> StoredCert {
        let mut params = rcgen::CertificateParams::new(vec!["app.test".to_string()]).unwrap();
        params.not_before = rcgen::date_time_ymd(2019, 1, 1);
        params.not_after = rcgen::date_time_ymd(until_year, 1, 1);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        StoredCert { resolver: resolver.into(), main: "app.test".into(), sans: vec![], chain_pem: cert.pem(), key_pem: key.serialize_pem() }
    }

    #[test]
    fn latest_acme_cert_wins() {
        let now: DateTime<Utc> = "2026-10-20T12:00:00Z".parse().unwrap();
        // A stale DNS-01 certificate (resolver sorts first) and a current HTTP-01 one.
        let (old, new) = (generated("dns-x", 2020), generated("letsencrypt", 2040));
        for list in [[old.clone(), new.clone()], [new.clone(), old.clone()]] {
            let store = CertStore::new();
            store.replace(&[], &list);
            assert_eq!(leaf(&store.lookup(Some("app.test"))), CertificateDer::from_pem_slice(new.chain_pem.as_bytes()).unwrap().as_ref());
            assert_eq!(store.covering(&["app.test".into()]).unwrap().not_after.format("%Y").to_string(), "2040");
            let st = &CertTracker::default().status(&list, &["app.test".into()], now, &HashMap::new())[0];
            assert_eq!(st.status, CERT_VALID);
        }
    }

    #[test]
    fn exact_beats_wildcard_and_custom_beats_acme() {
        let store = CertStore::new();
        let wild = custom(&["*.own.com"], "rsa.crt", "rsa.key");
        let exact = custom(&["x.own.com"], "own.crt", "own.key");
        store.replace(&[exact, wild], &[]);
        assert_eq!(leaf(&store.lookup(Some("x.own.com"))), CertificateDer::from_pem_slice(fx("own.crt").as_bytes()).unwrap().as_ref());
        assert_eq!(leaf(&store.lookup(Some("y.own.com"))), CertificateDer::from_pem_slice(fx("rsa.crt").as_bytes()).unwrap().as_ref());
        // The same name from ACME and as a custom certificate: custom is served.
        store.replace(&[custom(&["own.com"], "own.crt", "own.key")], &[stored("letsencrypt", "rsa.crt", "rsa.key")]);
        let own = CertificateDer::from_pem_slice(fx("own.crt").as_bytes()).unwrap();
        assert_eq!(leaf(&store.lookup(Some("own.com"))), own.as_ref());
    }

    #[test]
    fn key_pair_swapped_and_type_errors() {
        assert!(check_key_pair(&fx("own.key"), &fx("own.crt")).unwrap_err().ends_with("PEM inputs may have been switched"));
        assert_eq!(check_key_pair(&fx("own.crt"), &fx("own.crt")).unwrap_err(), "tls: found a certificate rather than a key in the PEM for the private key");
        assert_eq!(check_key_pair(&fx("own.crt"), &fx("rsa.key")).unwrap_err(), "tls: private key type does not match public key type");
    }

    #[test]
    fn upsert_matches_the_whole_set_of_names() {
        let sans = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let cert = |main: &str, names: &[&str], pem: &str| StoredCert {
            resolver: "letsencrypt".into(),
            main: main.into(),
            sans: sans(names),
            chain_pem: pem.into(),
            key_pem: String::new(),
        };
        let mut acme = AcmeJson::default();
        acme.upsert(cert("a.test", &["b.test"], "1"));
        acme.upsert(cert("a.test", &["c.test"], "2"));
        acme.upsert(cert("a.test", &[], "3"));
        assert_eq!(acme.certificates().len(), 3, "two sets with one main domain are kept apart");
        // The same names in another order are the same certificate.
        acme.upsert(cert("b.test", &["a.test"], "4"));
        let got = acme.certificates();
        assert_eq!(got.iter().map(|c| c.chain_pem.as_str()).collect::<Vec<_>>(), ["4", "2", "3"]);
        assert_eq!((got[0].main.as_str(), &got[0].sans), ("b.test", &sans(&["a.test"])));
    }

    #[test]
    fn save_creates_dir_and_replaces_stale_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("traefik/acme.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path.with_extension("json.tmp"), "stale").unwrap();
        AcmeJson::default().save(&path).unwrap();
        assert!(!path.with_extension("json.tmp").exists());
        let fresh = dir.path().join("new/traefik/acme.json");
        AcmeJson::default().save(&fresh).unwrap();
        assert!(fresh.exists());
    }

    #[test]
    fn hints() {
        for (msg, want) in [
            ("NXDOMAIN looking up A", "DNS record"),
            ("urn:ietf:params:acme:error:rateLimited", "rate-limited"),
            ("CAA record prevents issuance", "CAA record"),
            ("connection refused", "port 80"),
            ("urn:acme:error:unauthorized", "another server"),
            ("rejectedIdentifier", "does not issue"),
            ("timed out waiting for an order update", "port 80"),
            ("the TXT record _acme-challenge.x wasn't visible on public DNS after 120s", "DNS provider"),
        ] {
            assert!(hint(msg).contains(want), "{msg}");
        }
        assert_eq!(hint("something else"), "");
    }
}
