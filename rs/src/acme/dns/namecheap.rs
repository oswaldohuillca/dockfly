// SPDX-License-Identifier: MIT OR Apache-2.0
//! DNS-01 provider: Namecheap (`NAMECHEAP_API_USER`, `NAMECHEAP_API_KEY`).
//!
//! The API has no single-record call: `setHosts` replaces the whole host list, so every change reads the list with
//! `getHosts` and writes it back with only the TXT record added or removed.

use std::collections::BTreeMap;

use async_trait::async_trait;
use regex::Regex;

use super::{DnsApi, RECORD_LOCK, need, relative, send, zone_candidates};

pub struct Namecheap {
    user: String,
    key: String,
    pub base_url: String,
    /// Namecheap wants the caller's public IP (it must be on the account allowlist); this service tells it.
    pub ip_url: String,
    http: reqwest::Client,
}

#[derive(Debug, Clone, PartialEq)]
struct Host {
    name: String,
    kind: String,
    address: String,
    mx_pref: String,
    ttl: String,
}

struct Hosts {
    list: Vec<Host>,
    email_type: Option<String>,
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">").replace("&apos;", "'").replace("&amp;", "&")
}

fn attrs(tag: &str) -> BTreeMap<String, String> {
    Regex::new(r#"([A-Za-z]+)="([^"]*)""#).unwrap().captures_iter(tag).map(|c| (c[1].to_string(), unescape(&c[2]))).collect()
}

/// `Err` with Namecheap's message when the response is `Status="ERROR"`.
fn check(xml: &str) -> anyhow::Result<()> {
    if xml.contains(r#"Status="OK""#) {
        return Ok(());
    }
    let msg = Regex::new(r"<Error[^>]*>([^<]*)</Error>").unwrap().captures(xml).map(|c| unescape(&c[1]));
    anyhow::bail!("Namecheap: {}", msg.unwrap_or_else(|| "unexpected response".into()))
}

impl Namecheap {
    pub fn new(env: &BTreeMap<String, String>, http: reqwest::Client) -> anyhow::Result<Self> {
        Ok(Self {
            user: need(env, "NAMECHEAP_API_USER")?,
            key: need(env, "NAMECHEAP_API_KEY")?,
            base_url: "https://api.namecheap.com/xml.response".into(),
            ip_url: "https://api.ipify.org".into(),
            http,
        })
    }

    /// Common parameters plus the command's own, as ordered pairs.
    async fn params(&self, command: &str, sld: &str, tld: &str) -> anyhow::Result<Vec<(String, String)>> {
        let (_, ip) = send(self.http.get(&self.ip_url)).await?;
        let p = [("ApiUser", &self.user), ("ApiKey", &self.key), ("UserName", &self.user), ("ClientIp", &ip.trim().to_string()), ("Command", &command.to_string()), ("SLD", &sld.to_string()), ("TLD", &tld.to_string())];
        Ok(p.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    async fn get_hosts(&self, sld: &str, tld: &str) -> anyhow::Result<Hosts> {
        // POST: the API key must not sit in a URL.
        let common = self.params("namecheap.domains.dns.getHosts", sld, tld).await?;
        let body = {
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in common {
                form.append_pair(&k, &v);
            }
            form.finish()
        };
        let req = self.http.post(&self.base_url).header("Content-Type", "application/x-www-form-urlencoded").body(body);
        let (_, xml) = send(req).await?;
        check(&xml)?;
        let email_type = Regex::new(r"<DomainDNSGetHostsResult\b([^>]*)>").unwrap().captures(&xml).and_then(|c| attrs(&c[1]).remove("EmailType"));
        let list = Regex::new(r"<host\b([^>]*?)/?>")
            .unwrap()
            .captures_iter(&xml)
            .map(|c| {
                let a = attrs(&c[1]);
                let get = |k: &str, d: &str| a.get(k).cloned().unwrap_or_else(|| d.to_string());
                Host { name: get("Name", "@"), kind: get("Type", ""), address: get("Address", ""), mx_pref: get("MXPref", "10"), ttl: get("TTL", "1800") }
            })
            .collect();
        Ok(Hosts { list, email_type })
    }

    async fn set_hosts(&self, sld: &str, tld: &str, hosts: &Hosts) -> anyhow::Result<()> {
        let common = self.params("namecheap.domains.dns.setHosts", sld, tld).await?;
        let body = {
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in common {
                form.append_pair(&k, &v);
            }
            for (i, h) in hosts.list.iter().enumerate() {
                let n = i + 1;
                form.append_pair(&format!("HostName{n}"), &h.name);
                form.append_pair(&format!("RecordType{n}"), &h.kind);
                form.append_pair(&format!("Address{n}"), &h.address);
                form.append_pair(&format!("MXPref{n}"), &h.mx_pref);
                form.append_pair(&format!("TTL{n}"), &h.ttl);
            }
            if let Some(e) = &hosts.email_type {
                form.append_pair("EmailType", e);
            }
            form.finish()
        };
        let req = self.http.post(&self.base_url).header("Content-Type", "application/x-www-form-urlencoded").body(body);
        let (_, xml) = send(req).await?;
        check(&xml)?;
        if !xml.contains(r#"IsSuccess="true""#) {
            anyhow::bail!("Namecheap: setHosts was not applied");
        }
        Ok(())
    }

    /// The registered domain (SLD + TLD) the account owns: the longest suffix of `fqdn` for which `getHosts` succeeds.
    async fn domain(&self, fqdn: &str) -> anyhow::Result<(String, String, String, Hosts)> {
        let mut last = anyhow::anyhow!("Namecheap: no domain of the account matches {fqdn}");
        for cand in zone_candidates(fqdn) {
            let Some((sld, tld)) = cand.split_once('.') else { continue };
            match self.get_hosts(sld, tld).await {
                Ok(h) => return Ok((cand.clone(), sld.to_string(), tld.to_string(), h)),
                Err(e) => last = e,
            }
        }
        Err(last)
    }
}

#[async_trait]
impl DnsApi for Namecheap {
    async fn set_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let _guard = RECORD_LOCK.lock().await;
        let (domain, sld, tld, mut hosts) = self.domain(fqdn).await?;
        let name = relative(fqdn, &domain);
        if hosts.list.iter().any(|h| h.kind == "TXT" && h.name == name && h.address == value) {
            return Ok(());
        }
        hosts.list.push(Host { name, kind: "TXT".into(), address: value.into(), mx_pref: "10".into(), ttl: "120".into() });
        self.set_hosts(&sld, &tld, &hosts).await
    }

    async fn remove_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let _guard = RECORD_LOCK.lock().await;
        let (domain, sld, tld, mut hosts) = self.domain(fqdn).await?;
        let name = relative(fqdn, &domain);
        let before = hosts.list.len();
        hosts.list.retain(|h| !(h.kind == "TXT" && h.name == name && h.address == value));
        if hosts.list.len() == before {
            return Ok(());
        }
        self.set_hosts(&sld, &tld, &hosts).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acme::dns::mock::{client, env, serve};

    const FQDN: &str = "_acme-challenge.app.zone.example";
    const HOSTS: &str = r#"<ApiResponse Status="OK"><CommandResponse><DomainDNSGetHostsResult Domain="zone.example" EmailType="MX" IsUsingOurDNS="true"><host HostId="1" Name="@" Type="A" Address="1.2.3.4" MXPref="10" TTL="1800" /><host HostId="2" Name="mail" Type="MX" Address="mx.zone.example." MXPref="20" TTL="3600" /><host HostId="3" Name="_acme-challenge.app" Type="TXT" Address="old" MXPref="10" TTL="60" /></DomainDNSGetHostsResult></CommandResponse></ApiResponse>"#;

    fn provider(url: &str) -> Namecheap {
        let mut c = Namecheap::new(&env(&[("NAMECHEAP_API_USER", "usr"), ("NAMECHEAP_API_KEY", "key")]), client()).unwrap();
        c.base_url = format!("{url}/xml.response");
        c.ip_url = format!("{url}/ip");
        c
    }

    fn handler(r: &crate::acme::dns::mock::Req) -> (u16, String) {
        if r.uri == "/ip" {
            return (200, "203.0.113.9".into());
        }
        if r.body.contains("getHosts") {
            // app.zone.example is not a registered domain
            return if r.body.contains("SLD=app&") {
                (200, r#"<ApiResponse Status="ERROR"><Errors><Error Number="2019166">Domain not found</Error></Errors></ApiResponse>"#.into())
            } else {
                (200, HOSTS.into())
            };
        }
        (200, r#"<ApiResponse Status="OK"><CommandResponse><DomainDNSSetHostsResult Domain="zone.example" IsSuccess="true" /></CommandResponse></ApiResponse>"#.into())
    }

    fn set_hosts_form(m: &crate::acme::dns::mock::Mock) -> Vec<(String, String)> {
        let req = m.reqs().into_iter().rev().find(|r| r.method == "POST").unwrap();
        url::form_urlencoded::parse(req.body.as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect()
    }

    #[tokio::test]
    async fn set_keeps_every_existing_host() {
        let m = serve(handler).await;
        provider(&m.url).set_txt(FQDN, "new").await.unwrap();
        let form: BTreeMap<_, _> = set_hosts_form(&m).into_iter().collect();
        assert_eq!(form["Command"], "namecheap.domains.dns.setHosts");
        assert_eq!((form["SLD"].as_str(), form["TLD"].as_str(), form["ClientIp"].as_str()), ("zone", "example", "203.0.113.9"));
        assert_eq!(form["EmailType"], "MX");
        assert_eq!((form["HostName1"].as_str(), form["RecordType1"].as_str(), form["Address1"].as_str(), form["TTL1"].as_str()), ("@", "A", "1.2.3.4", "1800"));
        assert_eq!((form["HostName2"].as_str(), form["RecordType2"].as_str(), form["MXPref2"].as_str()), ("mail", "MX", "20"));
        assert_eq!(form["Address3"], "old");
        assert_eq!((form["HostName4"].as_str(), form["RecordType4"].as_str(), form["Address4"].as_str()), ("_acme-challenge.app", "TXT", "new"));
        assert!(!form.contains_key("HostName5"));
    }

    #[tokio::test]
    async fn remove_drops_only_the_matching_txt() {
        let m = serve(handler).await;
        provider(&m.url).remove_txt(FQDN, "old").await.unwrap();
        let form: BTreeMap<_, _> = set_hosts_form(&m).into_iter().collect();
        assert_eq!((form["HostName1"].as_str(), form["HostName2"].as_str()), ("@", "mail"));
        assert!(!form.contains_key("HostName3"));
    }

    #[tokio::test]
    async fn removing_an_absent_value_writes_nothing() {
        let m = serve(handler).await;
        provider(&m.url).remove_txt(FQDN, "never-there").await.unwrap();
        assert!(!m.reqs().iter().any(|r| r.body.contains("setHosts")));
    }

    #[tokio::test]
    async fn api_error_carries_the_providers_message() {
        let m = serve(|r| if r.uri == "/ip" { (200, "1.1.1.1".into()) } else { (200, r#"<ApiResponse Status="ERROR"><Errors><Error Number="1011150">Invalid request IP</Error></Errors></ApiResponse>"#.into()) }).await;
        let err = provider(&m.url).set_txt(FQDN, "v").await.unwrap_err().to_string();
        assert!(err.contains("Invalid request IP"), "{err}");
    }

    #[tokio::test]
    async fn connection_errors_do_not_leak_the_api_key() {
        let ip = serve(|_| (200, "203.0.113.9".into())).await;
        let mut c = provider(&crate::acme::dns::mock::closed_url());
        c.ip_url = format!("{}/ip", ip.url);
        c.key = "s3cret-key".into();
        let err = format!("{:#}", c.set_txt(FQDN, "v").await.unwrap_err());
        assert!(!err.contains("s3cret-key"), "{err}");
    }

    #[tokio::test]
    async fn concurrent_challenges_keep_each_others_records() {
        let hosts = std::sync::Mutex::new(Vec::<(String, String, String)>::new());
        let m = serve(move |r| {
            if r.uri == "/ip" {
                return (200, "203.0.113.9".into());
            }
            let form: BTreeMap<String, String> = url::form_urlencoded::parse(r.body.as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
            let mut state = hosts.lock().unwrap();
            if form["Command"].contains("getHosts") {
                if form["SLD"] != "zone" {
                    return (200, r#"<ApiResponse Status="ERROR"><Errors><Error Number="1">nope</Error></Errors></ApiResponse>"#.into());
                }
                let items: String = state.iter().map(|(n, t, a)| format!(r#"<host Name="{n}" Type="{t}" Address="{a}" MXPref="10" TTL="60" />"#)).collect();
                return (200, format!(r#"<ApiResponse Status="OK"><CommandResponse><DomainDNSGetHostsResult Domain="zone.example">{items}</DomainDNSGetHostsResult></CommandResponse></ApiResponse>"#));
            }
            *state = (1..).map_while(|i| Some((form.get(&format!("HostName{i}"))?.clone(), form[&format!("RecordType{i}")].clone(), form[&format!("Address{i}")].clone()))).collect();
            (200, r#"<ApiResponse Status="OK"><CommandResponse><DomainDNSSetHostsResult IsSuccess="true" /></CommandResponse></ApiResponse>"#.into())
        })
        .await;
        let c = std::sync::Arc::new(provider(&m.url));
        let (a, b) = (c.clone(), c.clone());
        let (ra, rb) = tokio::join!(
            tokio::spawn(async move { a.set_txt(FQDN, "one").await }),
            tokio::spawn(async move { b.set_txt(FQDN, "two").await })
        );
        ra.unwrap().unwrap();
        rb.unwrap().unwrap();
        let last = m.reqs().into_iter().rev().find(|r| r.body.contains("setHosts")).unwrap();
        let form: Vec<String> = url::form_urlencoded::parse(last.body.as_bytes()).filter(|(k, _)| k.starts_with("Address")).map(|(_, v)| v.into_owned()).collect();
        assert_eq!(form.len(), 2, "{form:?}");
        assert!(form.contains(&"one".to_string()) && form.contains(&"two".to_string()));
    }
}
