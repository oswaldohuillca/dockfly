// SPDX-License-Identifier: MIT OR Apache-2.0
//! DNS-01 provider: Duck DNS (`DUCKDNS_TOKEN`).

use std::collections::BTreeMap;

use async_trait::async_trait;

use super::{DnsApi, need, send, url};

pub struct DuckDns {
    token: String,
    pub base_url: String,
    http: reqwest::Client,
}

impl DuckDns {
    pub fn new(env: &BTreeMap<String, String>, http: reqwest::Client) -> anyhow::Result<Self> {
        Ok(Self { token: need(env, "DUCKDNS_TOKEN")?, base_url: "https://www.duckdns.org".into(), http })
    }

    /// `/update` answers 200 with `OK` or `KO`. Duck DNS keeps one TXT value per subdomain, so a wildcard and its base
    /// domain cannot be validated in the same order (lego has the same limit).
    async fn update(&self, fqdn: &str, txt: &str, clear: bool) -> anyhow::Result<()> {
        let host = fqdn.trim_end_matches('.').strip_suffix(".duckdns.org").ok_or_else(|| anyhow::anyhow!("Duck DNS: {fqdn} isn't under duckdns.org"))?;
        // `_acme-challenge.app.sub` -> `sub`: the registered subdomain is the label right before duckdns.org.
        let sub = host.rsplit('.').next().unwrap_or(host);
        let mut params = vec![("domains", sub), ("token", &self.token), ("txt", txt), ("verbose", "true")];
        if clear {
            params.push(("clear", "true"));
        }
        let (status, body) = send(self.http.get(url(&self.base_url, "/update", &params)?)).await?;
        if status != 200 || !body.starts_with("OK") {
            anyhow::bail!("Duck DNS: update of {sub} failed (HTTP {status}: {})", body.lines().next().unwrap_or("KO"));
        }
        Ok(())
    }
}

#[async_trait]
impl DnsApi for DuckDns {
    async fn set_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        self.update(fqdn, value, false).await
    }

    async fn remove_txt(&self, fqdn: &str, _value: &str) -> anyhow::Result<()> {
        self.update(fqdn, "", true).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acme::dns::mock::{client, env, serve};

    fn provider(url: &str) -> DuckDns {
        let mut c = DuckDns::new(&env(&[("DUCKDNS_TOKEN", "tok")]), client()).unwrap();
        c.base_url = url.into();
        c
    }

    #[tokio::test]
    async fn set_then_clear() {
        let m = serve(|_| (200, "OK\nUPDATED".into())).await;
        let c = provider(&m.url);
        c.set_txt("_acme-challenge.mysub.duckdns.org", "v").await.unwrap();
        c.remove_txt("_acme-challenge.mysub.duckdns.org", "v").await.unwrap();
        assert_eq!(
            m.calls(),
            [
                "GET /update?domains=mysub&token=tok&txt=v&verbose=true",
                "GET /update?domains=mysub&token=tok&txt=&verbose=true&clear=true"
            ]
        );
    }

    #[tokio::test]
    async fn ko_is_an_error() {
        let m = serve(|_| (200, "KO".into())).await;
        let err = provider(&m.url).set_txt("_acme-challenge.mysub.duckdns.org", "v").await.unwrap_err().to_string();
        assert!(err.contains("update of mysub failed"), "{err}");
    }

    #[tokio::test]
    async fn connection_errors_do_not_leak_the_token() {
        let mut c = provider(&crate::acme::dns::mock::closed_url());
        c.token = "s3cret-token".into();
        let err = format!("{:#}", c.set_txt("_acme-challenge.mysub.duckdns.org", "v").await.unwrap_err());
        assert!(!err.contains("s3cret-token"), "{err}");
    }
}
