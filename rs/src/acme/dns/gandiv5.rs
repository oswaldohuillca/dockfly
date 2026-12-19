// SPDX-License-Identifier: MIT OR Apache-2.0
//! DNS-01 provider: Gandi LiveDNS (`GANDIV5_PERSONAL_ACCESS_TOKEN`).

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{DnsApi, RECORD_LOCK, json_message, need, relative, send, url, zone_candidates};

pub struct Gandi {
    token: String,
    pub base_url: String,
    http: reqwest::Client,
}

impl Gandi {
    pub fn new(env: &BTreeMap<String, String>, http: reqwest::Client) -> anyhow::Result<Self> {
        Ok(Self { token: need(env, "GANDIV5_PERSONAL_ACCESS_TOKEN")?, base_url: "https://api.gandi.net/v5/livedns".into(), http })
    }

    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> anyhow::Result<(u16, Value)> {
        let mut req = self.http.request(method, url(&self.base_url, path, &[])?).header("Authorization", format!("Bearer {}", self.token));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let (status, text) = send(req).await?;
        if !(200..300).contains(&status) && status != 404 {
            anyhow::bail!("Gandi: {}", json_message(status, &text));
        }
        Ok((status, serde_json::from_str(&text).unwrap_or_default()))
    }

    async fn domain(&self, fqdn: &str) -> anyhow::Result<String> {
        for cand in zone_candidates(fqdn) {
            if self.call(reqwest::Method::GET, &format!("/domains/{cand}"), None).await?.0 == 200 {
                return Ok(cand);
            }
        }
        anyhow::bail!("Gandi: no domain of the account matches {fqdn}")
    }

    /// Current values of the TXT record set (empty when there is none).
    async fn values(&self, path: &str) -> anyhow::Result<Vec<String>> {
        let (status, v) = self.call(reqwest::Method::GET, path, None).await?;
        if status == 404 {
            return Ok(vec![]);
        }
        Ok(v["rrset_values"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect())
    }
}

#[async_trait]
impl DnsApi for Gandi {
    async fn set_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let _guard = RECORD_LOCK.lock().await;
        let domain = self.domain(fqdn).await?;
        let path = format!("/domains/{domain}/records/{}/TXT", relative(fqdn, &domain));
        let quoted = format!("\"{value}\"");
        let mut values = self.values(&path).await?;
        if !values.contains(&quoted) {
            values.push(quoted);
        }
        // PUT replaces the whole record set, hence the merge above.
        let (status, v) = self.call(reqwest::Method::PUT, &path, Some(json!({"rrset_values": values, "rrset_ttl": 300}))).await?;
        if status == 404 {
            anyhow::bail!("Gandi: {}", json_message(status, &v.to_string()));
        }
        Ok(())
    }

    async fn remove_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let _guard = RECORD_LOCK.lock().await;
        let domain = self.domain(fqdn).await?;
        let path = format!("/domains/{domain}/records/{}/TXT", relative(fqdn, &domain));
        let quoted = format!("\"{value}\"");
        let mut values = self.values(&path).await?;
        if !values.contains(&quoted) {
            return Ok(());
        }
        values.retain(|v| *v != quoted);
        if values.is_empty() {
            self.call(reqwest::Method::DELETE, &path, None).await?;
        } else {
            self.call(reqwest::Method::PUT, &path, Some(json!({"rrset_values": values, "rrset_ttl": 300}))).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acme::dns::mock::{client, env, serve};

    const FQDN: &str = "_acme-challenge.app.zone.example";
    const REC: &str = "/domains/zone.example/records/_acme-challenge.app/TXT";

    fn provider(url: &str) -> Gandi {
        let mut c = Gandi::new(&env(&[("GANDIV5_PERSONAL_ACCESS_TOKEN", "pat")]), client()).unwrap();
        c.base_url = url.into();
        c
    }

    #[tokio::test]
    async fn set_merges_with_existing_values_and_remove_deletes_the_last() {
        let state = std::sync::Mutex::new(vec![r#""old""#.to_string()]);
        let m = serve(move |r| match (r.method.as_str(), r.uri.as_str()) {
            ("GET", "/domains/app.zone.example") => (404, r#"{"message":"nope"}"#.into()),
            ("GET", "/domains/zone.example") => (200, "{}".into()),
            ("GET", REC) => (200, json!({"rrset_values": *state.lock().unwrap()}).to_string()),
            ("PUT", REC) => {
                let b: Value = serde_json::from_str(&r.body).unwrap();
                *state.lock().unwrap() = b["rrset_values"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
                (201, r#"{"message":"DNS Record Created"}"#.into())
            }
            ("DELETE", REC) => (204, String::new()),
            _ => (500, "{}".into()),
        })
        .await;
        let c = provider(&m.url);
        c.set_txt(FQDN, "new").await.unwrap();
        let reqs = m.reqs();
        assert_eq!(reqs[0].headers["authorization"], "Bearer pat");
        let put = reqs.iter().find(|r| r.method == "PUT").unwrap();
        assert_eq!(serde_json::from_str::<Value>(&put.body).unwrap(), json!({"rrset_values": ["\"old\"", "\"new\""], "rrset_ttl": 300}));
        c.remove_txt(FQDN, "new").await.unwrap();
        c.remove_txt(FQDN, "old").await.unwrap();
        assert_eq!(m.calls().last().unwrap(), &format!("DELETE {REC}"));
    }

    #[tokio::test]
    async fn api_error_carries_the_providers_message() {
        let m = serve(|_| (401, r#"{"message":"Bad authentication"}"#.into())).await;
        let err = provider(&m.url).set_txt(FQDN, "v").await.unwrap_err().to_string();
        assert!(err.contains("Bad authentication"), "{err}");
    }
}
