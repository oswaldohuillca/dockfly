// SPDX-License-Identifier: MIT OR Apache-2.0
// Adapted from Temps (github.com/gotempsh/temps), MIT OR Apache-2.0.
//! DNS-01 provider: Cloudflare (API token, `CLOUDFLARE_DNS_API_TOKEN`).

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{DnsApi, need, relative, send, url, zone_candidates};

pub struct Cloudflare {
    token: String,
    pub base_url: String,
    http: reqwest::Client,
}

impl Cloudflare {
    pub fn new(env: &BTreeMap<String, String>, http: reqwest::Client) -> anyhow::Result<Self> {
        Ok(Self { token: need(env, "CLOUDFLARE_DNS_API_TOKEN")?, base_url: "https://api.cloudflare.com/client/v4".into(), http })
    }

    /// Calls the API and returns `result`; Cloudflare reports failures as `success: false` plus `errors`.
    async fn call(&self, method: reqwest::Method, path: &str, params: &[(&str, &str)], body: Option<Value>) -> anyhow::Result<Value> {
        let mut req = self.http.request(method, url(&self.base_url, path, params)?).header("Authorization", format!("Bearer {}", self.token));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let (status, text) = send(req).await?;
        let v: Value = serde_json::from_str(&text).map_err(|_| anyhow::anyhow!("Cloudflare: HTTP {status}"))?;
        if v["success"].as_bool() != Some(true) {
            let msgs: Vec<&str> = v["errors"].as_array().map(|a| a.iter().filter_map(|e| e["message"].as_str()).collect()).unwrap_or_default();
            anyhow::bail!("Cloudflare: {} (HTTP {status})", if msgs.is_empty() { "request failed".to_string() } else { msgs.join("; ") });
        }
        Ok(v["result"].clone())
    }

    /// The zone's id and name: the longest suffix of `fqdn` the token can see.
    async fn zone(&self, fqdn: &str) -> anyhow::Result<(String, String)> {
        for cand in zone_candidates(fqdn) {
            let r = self.call(reqwest::Method::GET, "/zones", &[("name", &cand)], None).await?;
            if let Some(id) = r.as_array().and_then(|a| a.first()).and_then(|z| z["id"].as_str()) {
                return Ok((id.to_string(), cand));
            }
        }
        anyhow::bail!("Cloudflare: zone not found for {fqdn}")
    }

    /// `(id, content)` of the TXT records named `fqdn`.
    async fn txt_records(&self, zone_id: &str, fqdn: &str) -> anyhow::Result<Vec<(String, String)>> {
        let r = self.call(reqwest::Method::GET, &format!("/zones/{zone_id}/dns_records"), &[("type", "TXT"), ("name", fqdn)], None).await?;
        Ok(r.as_array().into_iter().flatten().filter_map(|x| Some((x["id"].as_str()?.to_string(), x["content"].as_str()?.to_string()))).collect())
    }
}

#[async_trait]
impl DnsApi for Cloudflare {
    async fn set_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let (zone_id, zone) = self.zone(fqdn).await?;
        // Existing records with other values stay: wildcard and base-domain challenges need several TXT records under one name.
        if self.txt_records(&zone_id, fqdn).await?.iter().any(|(_, c)| c == value) {
            return Ok(());
        }
        let body = json!({"type": "TXT", "name": relative(fqdn, &zone), "content": value, "ttl": 120});
        let created = self.call(reqwest::Method::POST, &format!("/zones/{zone_id}/dns_records"), &[], Some(body)).await;
        match created {
            Ok(_) => Ok(()),
            // Another process may have created it meanwhile.
            Err(e) if self.txt_records(&zone_id, fqdn).await?.iter().any(|(_, c)| c == value) => {
                tracing::debug!("Cloudflare create failed but the record exists: {e}");
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    async fn remove_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let (zone_id, _) = self.zone(fqdn).await?;
        for (id, content) in self.txt_records(&zone_id, fqdn).await? {
            if content == value {
                self.call(reqwest::Method::DELETE, &format!("/zones/{zone_id}/dns_records/{id}"), &[], None).await?;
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

    fn ok(result: Value) -> (u16, String) {
        (200, json!({"success": true, "errors": [], "result": result}).to_string())
    }

    fn handler(r: &crate::acme::dns::mock::Req) -> (u16, String) {
        match (r.method.as_str(), r.uri.split('?').next().unwrap()) {
            ("GET", "/zones") if r.uri.contains("name=app.zone.example") => ok(json!([])),
            ("GET", "/zones") => ok(json!([{"id": "z1"}])),
            ("GET", "/zones/z1/dns_records") => ok(json!([{"id": "r1", "content": "v1"}, {"id": "r2", "content": "other"}])),
            ("POST", "/zones/z1/dns_records") => ok(json!({"id": "r3"})),
            ("DELETE", "/zones/z1/dns_records/r1") => ok(json!({"id": "r1"})),
            _ => (404, json!({"success": false, "errors": [{"message": "no route"}]}).to_string()),
        }
    }

    fn provider(url: &str) -> Cloudflare {
        let mut c = Cloudflare::new(&env(&[("CLOUDFLARE_DNS_API_TOKEN", "tok")]), client()).unwrap();
        c.base_url = url.into();
        c
    }

    #[tokio::test]
    async fn set_then_remove_walks_zones_and_keeps_other_values() {
        let m = serve(handler).await;
        let c = provider(&m.url);
        c.set_txt(FQDN, "v2").await.unwrap();
        c.remove_txt(FQDN, "v1").await.unwrap();
        let calls = m.calls();
        assert_eq!(calls[0], "GET /zones?name=app.zone.example");
        assert_eq!(calls[1], "GET /zones?name=zone.example");
        assert!(calls[2].starts_with("GET /zones/z1/dns_records?type=TXT&name=_acme-challenge.app.zone.example"));
        assert_eq!(calls[3], "POST /zones/z1/dns_records");
        let reqs = m.reqs();
        assert_eq!(reqs[0].headers["authorization"], "Bearer tok");
        let body: Value = serde_json::from_str(&reqs[3].body).unwrap();
        assert_eq!(body, json!({"type": "TXT", "name": "_acme-challenge.app", "content": "v2", "ttl": 120}));
        // only the record with the matching value is deleted
        assert_eq!(calls.iter().filter(|c| c.starts_with("DELETE")).collect::<Vec<_>>(), ["DELETE /zones/z1/dns_records/r1"]);
    }

    #[tokio::test]
    async fn existing_value_is_not_created_twice() {
        let m = serve(handler).await;
        provider(&m.url).set_txt(FQDN, "v1").await.unwrap();
        assert!(!m.calls().iter().any(|c| c.starts_with("POST")));
    }

    #[tokio::test]
    async fn api_error_carries_the_providers_message() {
        let m = serve(|_| (403, json!({"success": false, "errors": [{"code": 9109, "message": "Invalid access token"}]}).to_string())).await;
        let err = provider(&m.url).set_txt(FQDN, "v").await.unwrap_err().to_string();
        assert!(err.contains("Invalid access token"), "{err}");
    }
}
