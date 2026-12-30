// SPDX-License-Identifier: MIT OR Apache-2.0
//! DNS-01 provider: DigitalOcean (`DO_AUTH_TOKEN`).

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{DnsApi, json_message, need, relative, send, url, zone_candidates};

pub struct DigitalOcean {
    token: String,
    pub base_url: String,
    http: reqwest::Client,
}

impl DigitalOcean {
    pub fn new(env: &BTreeMap<String, String>, http: reqwest::Client) -> anyhow::Result<Self> {
        Ok(Self { token: need(env, "DO_AUTH_TOKEN")?, base_url: "https://api.digitalocean.com".into(), http })
    }

    /// Returns (status, JSON body); non-2xx statuses other than `tolerate` become errors.
    async fn call(&self, method: reqwest::Method, path: &str, params: &[(&str, &str)], body: Option<Value>, tolerate: u16) -> anyhow::Result<(u16, Value)> {
        let mut req = self.http.request(method, url(&self.base_url, path, params)?).header("Authorization", format!("Bearer {}", self.token));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let (status, text) = send(req).await?;
        if !(200..300).contains(&status) && status != tolerate {
            anyhow::bail!("DigitalOcean: {}", json_message(status, &text));
        }
        Ok((status, serde_json::from_str(&text).unwrap_or_default()))
    }

    /// The registered domain: the longest suffix of `fqdn` the account owns.
    async fn domain(&self, fqdn: &str) -> anyhow::Result<String> {
        for cand in zone_candidates(fqdn) {
            if self.call(reqwest::Method::GET, &format!("/v2/domains/{cand}"), &[], None, 404).await?.0 == 200 {
                return Ok(cand);
            }
        }
        anyhow::bail!("DigitalOcean: no domain of the account matches {fqdn}")
    }
}

#[async_trait]
impl DnsApi for DigitalOcean {
    async fn set_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let domain = self.domain(fqdn).await?;
        let (_, list) = self.call(reqwest::Method::GET, &format!("/v2/domains/{domain}/records"), &[("type", "TXT"), ("name", fqdn)], None, 0).await?;
        if list["domain_records"].as_array().into_iter().flatten().any(|r| r["data"].as_str() == Some(value)) {
            return Ok(());
        }
        let body = json!({"type": "TXT", "name": relative(fqdn, &domain), "data": value, "ttl": 30});
        self.call(reqwest::Method::POST, &format!("/v2/domains/{domain}/records"), &[], Some(body), 0).await?;
        Ok(())
    }

    async fn remove_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let domain = self.domain(fqdn).await?;
        let (_, list) = self.call(reqwest::Method::GET, &format!("/v2/domains/{domain}/records"), &[("type", "TXT"), ("name", fqdn)], None, 0).await?;
        for r in list["domain_records"].as_array().into_iter().flatten() {
            if r["data"].as_str() == Some(value) {
                self.call(reqwest::Method::DELETE, &format!("/v2/domains/{domain}/records/{}", r["id"]), &[], None, 0).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acme::dns::mock::{client, env, serve};

    const FQDN: &str = "_acme-challenge.app.zone.example";

    fn provider(url: &str) -> DigitalOcean {
        let mut c = DigitalOcean::new(&env(&[("DO_AUTH_TOKEN", "tok")]), client()).unwrap();
        c.base_url = url.into();
        c
    }

    #[tokio::test]
    async fn set_then_remove() {
        let m = serve(|r| match (r.method.as_str(), r.uri.split('?').next().unwrap()) {
            ("GET", "/v2/domains/app.zone.example") => (404, r#"{"id":"not_found","message":"nope"}"#.into()),
            ("GET", "/v2/domains/zone.example") => (200, r#"{"domain":{"name":"zone.example"}}"#.into()),
            ("POST", "/v2/domains/zone.example/records") => (201, r#"{"domain_record":{"id":7}}"#.into()),
            ("GET", "/v2/domains/zone.example/records") => (200, r#"{"domain_records":[{"id":7,"data":"v"},{"id":8,"data":"x"}]}"#.into()),
            ("DELETE", "/v2/domains/zone.example/records/7") => (204, String::new()),
            _ => (500, "{}".into()),
        })
        .await;
        let c = provider(&m.url);
        c.set_txt(FQDN, "new").await.unwrap();
        c.remove_txt(FQDN, "v").await.unwrap();
        let reqs = m.reqs();
        assert_eq!(reqs[0].headers["authorization"], "Bearer tok");
        let post = reqs.iter().find(|r| r.method == "POST").unwrap();
        assert_eq!(serde_json::from_str::<Value>(&post.body).unwrap(), json!({"type": "TXT", "name": "_acme-challenge.app", "data": "new", "ttl": 30}));
        let deletes: Vec<_> = m.calls().into_iter().filter(|c| c.starts_with("DELETE")).collect();
        assert_eq!(deletes, ["DELETE /v2/domains/zone.example/records/7"]);
    }

    #[tokio::test]
    async fn api_error_carries_the_providers_message() {
        let m = serve(|_| (401, r#"{"id":"unauthorized","message":"Unable to authenticate you"}"#.into())).await;
        let err = provider(&m.url).set_txt(FQDN, "v").await.unwrap_err().to_string();
        assert!(err.contains("Unable to authenticate you"), "{err}");
    }
}
