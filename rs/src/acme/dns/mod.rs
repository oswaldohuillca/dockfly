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

/// Builds the client for provider `code` from its environment variables.
pub fn provider(code: &str, _env: &BTreeMap<String, String>, _http: reqwest::Client) -> anyhow::Result<Box<dyn DnsApi>> {
    anyhow::bail!("DNS provider \"{code}\" isn't supported by Dockfly's built-in ACME client")
}
