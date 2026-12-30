//! The proxy's routing input: plain data built by `routing::build` and read by `proxy::table`.

use std::collections::BTreeMap;

use ipnet::IpNet;
use serde::{Deserialize, Serialize};

/// Name of the middleware that answers 403 (an access list that no longer exists).
pub const MW_DENY: &str = "dockfly-deny";
/// `Route::resolver` of a route that needs no certificate.
pub const NO_RESOLVER: &str = "-";
/// The HTTP-01 resolver.
pub const CERT_RESOLVER: &str = "letsencrypt";

/// The DNS-01 resolver for a provider code.
pub fn dns_resolver(provider: &str) -> String {
    format!("dns-{provider}")
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Route {
    pub name: String,
    pub domains: Vec<String>,
    pub url: String,
    pub preserve_host: bool,
    pub skip_tls_verify: bool,
    pub ssl: bool,
    pub force_https: bool,
    pub hsts: bool,
    pub compress: bool,
    pub middlewares: Vec<String>,
    pub path_prefix: String,
    pub strip_prefix: bool,
    pub redirect: Option<Redirect>,
    pub resolver: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Redirect {
    pub target: String,
    pub permanent: bool,
    pub preserve_path: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Middleware {
    IpAllow(Vec<IpNet>),
    /// (user, bcrypt hash) pairs.
    BasicAuth(Vec<(String, String)>),
    Deny,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct StreamSpec {
    // Field order makes the derived `Ord` sort by port, then protocol.
    pub port: u16,
    pub protocol: String,
    pub name: String,
    pub address: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CustomCert {
    pub id: i64,
    pub domains: Vec<String>,
    pub cert_pem: String,
    pub key_pem: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Dynamic {
    pub routes: Vec<Route>,
    pub middlewares: BTreeMap<String, Middleware>,
    pub streams: Vec<StreamSpec>,
    pub custom_certs: Vec<CustomCert>,
}

/// A certificate the proxy has to have: which resolver issues it and for which names.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CertRequest {
    pub resolver: String,
    pub domains: Vec<String>,
}
