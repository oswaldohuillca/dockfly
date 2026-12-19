// SPDX-License-Identifier: MIT OR Apache-2.0
//! DNS-01 provider: GoDaddy (`GODADDY_API_KEY`, `GODADDY_API_SECRET`).

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{DnsApi, RECORD_LOCK, json_message, need, relative, send, url, zone_candidates};

pub struct GoDaddy {
    auth: String,
    pub base_url: String,
    http: reqwest::Client,
}

impl GoDaddy {
    pub fn new(env: &BTreeMap<String, String>, http: reqwest::Client) -> anyhow::Result<Self> {
        let auth = format!("sso-key {}:{}", need(env, "GODADDY_API_KEY")?, need(env, "GODADDY_API_SECRET")?);
        Ok(Self { auth, base_url: "https://api.godaddy.com".into(), http })
    }

    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> anyhow::Result<(u16, Value)> {
        let mut req = self.http.request(method, url(&self.base_url, path, &[])?).header("Authorization", &self.auth);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let (status, text) = send(req).await?;
        if !(200..300).contains(&status) && status != 404 {
            anyhow::bail!("GoDaddy: {}", json_message(status, &text));
        }
        Ok((status, serde_json::from_str(&text).unwrap_or_default()))
    }

    async fn domain(&self, fqdn: &str) -> anyhow::Result<String> {
        for cand in zone_candidates(fqdn) {
            if self.call(reqwest::Method::GET, &format!("/v1/domains/{cand}"), None).await?.0 == 200 {
                return Ok(cand);
            }
        }
        anyhow::bail!("GoDaddy: no domain of the account matches {fqdn}")
    }

    async fn values(&self, path: &str) -> anyhow::Result<Vec<String>> {
        let (_, v) = self.call(reqwest::Method::GET, path, None).await?;
        Ok(v.as_array().into_iter().flatten().filter_map(|x| x["data"].as_str().map(String::from)).collect())
    }
}

#[async_trait]
impl DnsApi for GoDaddy {
    async fn set_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let _guard = RECORD_LOCK.lock().await;
        let domain = self.domain(fqdn).await?;
        let path = format!("/v1/domains/{domain}/records/TXT/{}", relative(fqdn, &domain));
        let mut values = self.values(&path).await?;
        if !values.iter().any(|v| v == value) {
            values.push(value.to_string());
        }
        // PUT replaces the whole record set; GoDaddy's minimum TTL is 600.
        let body: Vec<Value> = values.iter().map(|d| json!({"data": d, "ttl": 600})).collect();
        let (status, v) = self.call(reqwest::Method::PUT, &path, Some(Value::Array(body))).await?;
        if status == 404 {
            anyhow::bail!("GoDaddy: {}", json_message(status, &v.to_string()));
        }
        Ok(())
    }

    async fn remove_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let _guard = RECORD_LOCK.lock().await;
        let domain = self.domain(fqdn).await?;
        let path = format!("/v1/domains/{domain}/records/TXT/{}", relative(fqdn, &domain));
        let mut values = self.values(&path).await?;
        if !values.iter().any(|v| v == value) {
            return Ok(());
        }
        values.retain(|v| v != value);
        if values.is_empty() {
            self.call(reqwest::Method::DELETE, &path, None).await?;
        } else {
            let body: Vec<Value> = values.iter().map(|d| json!({"data": d, "ttl": 600})).collect();
            self.call(reqwest::Method::PUT, &path, Some(Value::Array(body))).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acme::dns::mock::{client, env, serve};

    const FQDN: &str = "_acme-challenge.app.zone.example";
    const REC: &str = "/v1/domains/zone.example/records/TXT/_acme-challenge.app";

    fn provider(url: &str) -> GoDaddy {
        let mut c = GoDaddy::new(&env(&[("GODADDY_API_KEY", "k"), ("GODADDY_API_SECRET", "s")]), client()).unwrap();
        c.base_url = url.into();
        c
    }

    #[tokio::test]
    async fn set_merges_and_remove_keeps_other_values() {
        let state = std::sync::Mutex::new(vec!["old".to_string()]);
        let m = serve(move |r| match (r.method.as_str(), r.uri.as_str()) {
            ("GET", "/v1/domains/app.zone.example") => (404, r#"{"code":"NOT_FOUND","message":"nope"}"#.into()),
            ("GET", "/v1/domains/zone.example") => (200, "{}".into()),
            ("GET", REC) => (200, Value::Array(state.lock().unwrap().iter().map(|d| json!({"data": d, "ttl": 600, "type": "TXT"})).collect()).to_string()),
            ("PUT", REC) => {
                let b: Vec<Value> = serde_json::from_str(&r.body).unwrap();
                *state.lock().unwrap() = b.iter().map(|v| v["data"].as_str().unwrap().to_string()).collect();
                (200, "{}".into())
            }
            _ => (500, "{}".into()),
        })
        .await;
        let c = provider(&m.url);
        c.set_txt(FQDN, "new").await.unwrap();
        c.remove_txt(FQDN, "new").await.unwrap();
        let reqs = m.reqs();
        assert_eq!(reqs[0].headers["authorization"], "sso-key k:s");
        let puts: Vec<Value> = reqs.iter().filter(|r| r.method == "PUT").map(|r| serde_json::from_str(&r.body).unwrap()).collect();
        assert_eq!(puts[0], json!([{"data": "old", "ttl": 600}, {"data": "new", "ttl": 600}]));
        assert_eq!(puts[1], json!([{"data": "old", "ttl": 600}]));
    }

    #[tokio::test]
    async fn api_error_carries_the_providers_message() {
        let m = serve(|_| (403, r#"{"code":"ACCESS_DENIED","message":"Authenticated user is not allowed"}"#.into())).await;
        let err = provider(&m.url).set_txt(FQDN, "v").await.unwrap_err().to_string();
        assert!(err.contains("Authenticated user is not allowed"), "{err}");
    }
}
