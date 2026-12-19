// SPDX-License-Identifier: MIT OR Apache-2.0
//! DNS-01 provider: OVH (`OVH_ENDPOINT`, `OVH_APPLICATION_KEY`, `OVH_APPLICATION_SECRET`, `OVH_CONSUMER_KEY`).

use std::collections::BTreeMap;

use async_trait::async_trait;
use data_encoding::HEXLOWER;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use super::{DnsApi, json_message, need, relative, send, url, zone_candidates};

pub struct Ovh {
    app_key: String,
    app_secret: String,
    consumer_key: String,
    pub base_url: String,
    http: reqwest::Client,
}

/// API root of an OVH endpoint name (`ovh-eu`, `ovh-ca`…); a full `https://…` URL is taken as is.
fn endpoint_url(name: &str) -> anyhow::Result<String> {
    Ok(match name {
        "ovh-eu" => "https://eu.api.ovh.com/1.0",
        "ovh-ca" => "https://ca.api.ovh.com/1.0",
        "ovh-us" => "https://api.us.ovhcloud.com/1.0",
        "kimsufi-eu" => "https://eu.api.kimsufi.com/1.0",
        "kimsufi-ca" => "https://ca.api.kimsufi.com/1.0",
        "soyoustart-eu" => "https://eu.api.soyoustart.com/1.0",
        "soyoustart-ca" => "https://ca.api.soyoustart.com/1.0",
        u if u.starts_with("https://") => return Ok(u.trim_end_matches('/').to_string()),
        other => anyhow::bail!("OVH_ENDPOINT: unknown endpoint \"{other}\""),
    }
    .to_string())
}

/// `$1$` + hex SHA-1 of `secret+consumer+method+url+body+timestamp`.
fn sign(secret: &str, consumer: &str, method: &str, url: &str, body: &str, timestamp: &str) -> String {
    let sum = Sha1::digest(format!("{secret}+{consumer}+{method}+{url}+{body}+{timestamp}").as_bytes());
    format!("$1${}", HEXLOWER.encode(&sum))
}

impl Ovh {
    pub fn new(env: &BTreeMap<String, String>, http: reqwest::Client) -> anyhow::Result<Self> {
        Ok(Self {
            base_url: endpoint_url(&need(env, "OVH_ENDPOINT")?)?,
            app_key: need(env, "OVH_APPLICATION_KEY")?,
            app_secret: need(env, "OVH_APPLICATION_SECRET")?,
            consumer_key: need(env, "OVH_CONSUMER_KEY")?,
            http,
        })
    }

    /// Signed call; the signature covers the exact URL and body that are sent.
    async fn call(&self, method: reqwest::Method, path: &str, params: &[(&str, &str)], body: Option<Value>) -> anyhow::Result<(u16, Value)> {
        let full = url(&self.base_url, path, params)?;
        let (_, now) = send(self.http.get(url(&self.base_url, "/auth/time", &[])?)).await?;
        let ts = now.trim().to_string();
        let body_text = body.as_ref().map(|b| b.to_string()).unwrap_or_default();
        let sig = sign(&self.app_secret, &self.consumer_key, method.as_str(), &full, &body_text, &ts);
        let mut req = self
            .http
            .request(method, full)
            .header("X-Ovh-Application", &self.app_key)
            .header("X-Ovh-Consumer", &self.consumer_key)
            .header("X-Ovh-Timestamp", &ts)
            .header("X-Ovh-Signature", sig);
        if body.is_some() {
            req = req.header("Content-Type", "application/json").body(body_text);
        }
        let (status, text) = send(req).await?;
        if !(200..300).contains(&status) && status != 404 {
            anyhow::bail!("OVH: {}", json_message(status, &text));
        }
        Ok((status, serde_json::from_str(&text).unwrap_or_default()))
    }

    async fn zone(&self, fqdn: &str) -> anyhow::Result<String> {
        for cand in zone_candidates(fqdn) {
            if self.call(reqwest::Method::GET, &format!("/domain/zone/{cand}"), &[], None).await?.0 == 200 {
                return Ok(cand);
            }
        }
        anyhow::bail!("OVH: no DNS zone of the account matches {fqdn}")
    }

    async fn refresh(&self, zone: &str) -> anyhow::Result<()> {
        self.call(reqwest::Method::POST, &format!("/domain/zone/{zone}/refresh"), &[], None).await?;
        Ok(())
    }
}

#[async_trait]
impl DnsApi for Ovh {
    async fn set_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let zone = self.zone(fqdn).await?;
        let body = json!({"fieldType": "TXT", "subDomain": relative(fqdn, &zone), "target": value, "ttl": 60});
        self.call(reqwest::Method::POST, &format!("/domain/zone/{zone}/record"), &[], Some(body)).await?;
        self.refresh(&zone).await
    }

    async fn remove_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let zone = self.zone(fqdn).await?;
        let sub = relative(fqdn, &zone);
        let (_, ids) = self.call(reqwest::Method::GET, &format!("/domain/zone/{zone}/record"), &[("fieldType", "TXT"), ("subDomain", &sub)], None).await?;
        let mut removed = false;
        for id in ids.as_array().into_iter().flatten() {
            let (_, rec) = self.call(reqwest::Method::GET, &format!("/domain/zone/{zone}/record/{id}"), &[], None).await?;
            if rec["target"].as_str().map(|t| t.trim_matches('"')) == Some(value) {
                self.call(reqwest::Method::DELETE, &format!("/domain/zone/{zone}/record/{id}"), &[], None).await?;
                removed = true;
            }
        }
        if removed { self.refresh(&zone).await } else { Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acme::dns::mock::{client, env, serve};

    const FQDN: &str = "_acme-challenge.app.zone.example";

    fn provider(url: &str) -> Ovh {
        let e = env(&[("OVH_ENDPOINT", "ovh-eu"), ("OVH_APPLICATION_KEY", "ak"), ("OVH_APPLICATION_SECRET", "as"), ("OVH_CONSUMER_KEY", "ck")]);
        let mut c = Ovh::new(&e, client()).unwrap();
        c.base_url = url.into();
        c
    }

    #[test]
    fn endpoints_and_signature() {
        assert_eq!(endpoint_url("ovh-ca").unwrap(), "https://ca.api.ovh.com/1.0");
        assert!(endpoint_url("nope").is_err());
        // sha1("as+ck+GET+https://x/1.0/a++1700000000"), computed independently
        assert_eq!(sign("as", "ck", "GET", "https://x/1.0/a", "", "1700000000"), "$1$71c42987b03d70fa0efc547d10f09ecdc559dfbe");
    }

    #[tokio::test]
    async fn set_then_remove_signs_every_call() {
        let m = serve(|r| {
            let path = r.uri.split('?').next().unwrap();
            match (r.method.as_str(), path) {
                ("GET", "/auth/time") => (200, "1700000000".into()),
                ("GET", "/domain/zone/app.zone.example") => (404, r#"{"message":"not found"}"#.into()),
                ("GET", "/domain/zone/zone.example") => (200, "{}".into()),
                ("POST", "/domain/zone/zone.example/record") => (200, r#"{"id":5}"#.into()),
                ("POST", "/domain/zone/zone.example/refresh") => (200, String::new()),
                ("GET", "/domain/zone/zone.example/record") => (200, "[5,6]".into()),
                ("GET", "/domain/zone/zone.example/record/5") => (200, r#"{"id":5,"target":"v"}"#.into()),
                ("GET", "/domain/zone/zone.example/record/6") => (200, r#"{"id":6,"target":"other"}"#.into()),
                ("DELETE", "/domain/zone/zone.example/record/5") => (200, String::new()),
                _ => (500, "{}".into()),
            }
        })
        .await;
        let c = provider(&m.url);
        c.set_txt(FQDN, "v").await.unwrap();
        c.remove_txt(FQDN, "v").await.unwrap();
        let reqs = m.reqs();
        let post = reqs.iter().find(|r| r.uri == "/domain/zone/zone.example/record" && r.method == "POST").unwrap();
        assert_eq!(serde_json::from_str::<Value>(&post.body).unwrap(), json!({"fieldType": "TXT", "subDomain": "_acme-challenge.app", "target": "v", "ttl": 60}));
        assert_eq!(post.headers["x-ovh-application"], "ak");
        assert_eq!(post.headers["x-ovh-consumer"], "ck");
        assert_eq!(post.headers["x-ovh-timestamp"], "1700000000");
        let expected = sign("as", "ck", "POST", &format!("{}/domain/zone/zone.example/record", m.url), &post.body, "1700000000");
        assert_eq!(post.headers["x-ovh-signature"].to_str().unwrap(), expected);
        let deletes: Vec<_> = m.calls().into_iter().filter(|c| c.starts_with("DELETE")).collect();
        assert_eq!(deletes, ["DELETE /domain/zone/zone.example/record/5"]);
    }

    #[tokio::test]
    async fn api_error_carries_the_providers_message() {
        let m = serve(|r| if r.uri == "/auth/time" { (200, "1".into()) } else { (403, r#"{"message":"This credential is not valid"}"#.into()) }).await;
        let err = provider(&m.url).set_txt(FQDN, "v").await.unwrap_err().to_string();
        assert!(err.contains("This credential is not valid"), "{err}");
    }
}
