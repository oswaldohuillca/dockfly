// SPDX-License-Identifier: MIT OR Apache-2.0
//! DNS-01 provider: Porkbun (`PORKBUN_API_KEY`, `PORKBUN_SECRET_API_KEY`).

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{DnsApi, need, relative, send, url, zone_candidates};

pub struct Porkbun {
    key: String,
    secret: String,
    pub base_url: String,
    http: reqwest::Client,
}

impl Porkbun {
    pub fn new(env: &BTreeMap<String, String>, http: reqwest::Client) -> anyhow::Result<Self> {
        Ok(Self { key: need(env, "PORKBUN_API_KEY")?, secret: need(env, "PORKBUN_SECRET_API_KEY")?, base_url: "https://api.porkbun.com/api/json/v3".into(), http })
    }

    /// Every call is a POST whose body carries the credentials; `Status` is `SUCCESS` or `ERROR` with a `message`.
    async fn call(&self, path: &str, mut body: Value) -> anyhow::Result<Value> {
        body["apikey"] = json!(self.key);
        body["secretapikey"] = json!(self.secret);
        let (status, text) = send(self.http.post(url(&self.base_url, path, &[])?).json(&body)).await?;
        let v: Value = serde_json::from_str(&text).map_err(|_| anyhow::anyhow!("Porkbun: HTTP {status}"))?;
        if v["status"].as_str() != Some("SUCCESS") {
            anyhow::bail!("Porkbun: {} (HTTP {status})", v["message"].as_str().unwrap_or("request failed"));
        }
        Ok(v)
    }

    /// A domain the account can read is a domain the account owns; an auth error stops the walk.
    async fn domain(&self, fqdn: &str) -> anyhow::Result<String> {
        let mut last = None;
        for cand in zone_candidates(fqdn) {
            match self.call(&format!("/dns/retrieve/{cand}"), json!({})).await {
                Ok(_) => return Ok(cand),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("Porkbun: no domain of the account matches {fqdn}")))
    }
}

#[async_trait]
impl DnsApi for Porkbun {
    async fn set_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let domain = self.domain(fqdn).await?;
        let sub = relative(fqdn, &domain);
        let existing = self.call(&format!("/dns/retrieveByNameType/{domain}/TXT/{sub}"), json!({})).await?;
        if existing["records"].as_array().into_iter().flatten().any(|r| r["content"].as_str() == Some(value)) {
            return Ok(());
        }
        let body = json!({"name": sub, "type": "TXT", "content": value, "ttl": "600"});
        self.call(&format!("/dns/create/{domain}"), body).await?;
        Ok(())
    }

    async fn remove_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let domain = self.domain(fqdn).await?;
        let sub = relative(fqdn, &domain);
        let v = self.call(&format!("/dns/retrieveByNameType/{domain}/TXT/{sub}"), json!({})).await?;
        for r in v["records"].as_array().into_iter().flatten() {
            if r["content"].as_str() == Some(value) {
                let id = r["id"].as_str().map(String::from).unwrap_or_else(|| r["id"].to_string());
                self.call(&format!("/dns/delete/{domain}/{id}"), json!({})).await?;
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

    fn provider(url: &str) -> Porkbun {
        let mut c = Porkbun::new(&env(&[("PORKBUN_API_KEY", "pk"), ("PORKBUN_SECRET_API_KEY", "sk")]), client()).unwrap();
        c.base_url = url.into();
        c
    }

    #[tokio::test]
    async fn set_then_remove() {
        let m = serve(|r| match r.uri.as_str() {
            "/dns/retrieve/app.zone.example" => (400, r#"{"status":"ERROR","message":"Domain is not opted in to API access."}"#.into()),
            "/dns/retrieve/zone.example" => (200, r#"{"status":"SUCCESS","records":[]}"#.into()),
            "/dns/create/zone.example" => (200, r#"{"status":"SUCCESS","id":"9"}"#.into()),
            "/dns/retrieveByNameType/zone.example/TXT/_acme-challenge.app" => (200, r#"{"status":"SUCCESS","records":[{"id":"9","content":"v"},{"id":"10","content":"x"}]}"#.into()),
            "/dns/delete/zone.example/9" => (200, r#"{"status":"SUCCESS"}"#.into()),
            _ => (404, "{}".into()),
        })
        .await;
        let c = provider(&m.url);
        c.set_txt(FQDN, "new").await.unwrap();
        c.remove_txt(FQDN, "v").await.unwrap();
        let reqs = m.reqs();
        let create: Value = serde_json::from_str(&reqs.iter().find(|r| r.uri == "/dns/create/zone.example").unwrap().body).unwrap();
        assert_eq!(create, json!({"apikey": "pk", "secretapikey": "sk", "name": "_acme-challenge.app", "type": "TXT", "content": "new", "ttl": "600"}));
        let deletes: Vec<_> = m.calls().into_iter().filter(|c| c.contains("/dns/delete/")).collect();
        assert_eq!(deletes, ["POST /dns/delete/zone.example/9"]);
    }

    #[tokio::test]
    async fn api_error_carries_the_providers_message() {
        let m = serve(|_| (403, r#"{"status":"ERROR","message":"Invalid API key."}"#.into())).await;
        let err = provider(&m.url).set_txt(FQDN, "v").await.unwrap_err().to_string();
        assert!(err.contains("Invalid API key."), "{err}");
    }
}
