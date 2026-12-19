// SPDX-License-Identifier: MIT OR Apache-2.0
//! DNS-01 provider: Amazon Route 53, SigV4-signed REST calls
//! (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, optional `AWS_REGION`, `AWS_HOSTED_ZONE_ID`).

use std::collections::BTreeMap;

use async_trait::async_trait;
use data_encoding::HEXLOWER;
use hmac::{Hmac, KeyInit, Mac};
use regex::Regex;
use sha2::{Digest, Sha256};

use super::{DnsApi, RECORD_LOCK, need, send, url, zone_candidates};

// Route 53 is global and only accepts the us-east-1 signing scope (AWS SDKs ignore the configured region for it),
// so `AWS_REGION` is accepted for catalog compatibility but not used.
const REGION: &str = "us-east-1";
const NS: &str = "https://route53.amazonaws.com/doc/2013-04-01/";

pub struct Route53 {
    access_key: String,
    secret_key: String,
    zone_id: Option<String>,
    pub base_url: String,
    http: reqwest::Client,
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC takes any key length");
    m.update(data.as_bytes());
    m.finalize().into_bytes().to_vec()
}

/// SigV4 signature (hex) of a canonical request.
fn signature(secret: &str, amz_date: &str, region: &str, service: &str, canonical_request: &str) -> String {
    let day = &amz_date[..8];
    let scope = format!("{day}/{region}/{service}/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", HEXLOWER.encode(&Sha256::digest(canonical_request.as_bytes())));
    let k = hmac(format!("AWS4{secret}").as_bytes(), day);
    let k = hmac(&k, region);
    let k = hmac(&k, service);
    let k = hmac(&k, "aws4_request");
    HEXLOWER.encode(&hmac(&k, &to_sign))
}

/// SigV4 percent-encoding: everything but unreserved characters.
fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn xml_unescape(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">").replace("&apos;", "'").replace("&amp;", "&")
}

/// An existing TXT record set: its TTL and values (with their surrounding quotes).
struct RecordSet {
    ttl: String,
    values: Vec<String>,
}

impl Route53 {
    pub fn new(env: &BTreeMap<String, String>, http: reqwest::Client) -> anyhow::Result<Self> {
        let opt = |k: &str| env.get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        Ok(Self {
            access_key: need(env, "AWS_ACCESS_KEY_ID")?,
            secret_key: need(env, "AWS_SECRET_ACCESS_KEY")?,
            zone_id: opt("AWS_HOSTED_ZONE_ID"),
            base_url: "https://route53.amazonaws.com".into(),
            http,
        })
    }

    /// Signed request; 2xx returns the body, anything else the error XML's code and message.
    async fn call(&self, method: reqwest::Method, path: &str, params: &[(&str, &str)], body: &str) -> anyhow::Result<String> {
        let full = url(&self.base_url, path, params)?;
        let parsed = url::Url::parse(&full)?;
        let host = match parsed.port() {
            Some(p) => format!("{}:{p}", parsed.host_str().unwrap_or_default()),
            None => parsed.host_str().unwrap_or_default().to_string(),
        };
        let amz_date = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let payload_hash = HEXLOWER.encode(&Sha256::digest(body.as_bytes()));
        // SigV4 wants the encoded query sorted by name, then by value.
        let mut query: Vec<(String, String)> = parsed.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
        query.sort();
        let query: Vec<String> = query.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect();
        let canonical = format!(
            "{method}\n{}\n{}\nhost:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n\nhost;x-amz-content-sha256;x-amz-date\n{payload_hash}",
            parsed.path(),
            query.join("&")
        );
        let sig = signature(&self.secret_key, &amz_date, REGION, "route53", &canonical);
        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={}/{}/{}/route53/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature={sig}",
            self.access_key,
            &amz_date[..8],
            REGION
        );
        let mut req = self.http.request(method, full).header("x-amz-date", &amz_date).header("x-amz-content-sha256", &payload_hash).header("Authorization", auth);
        if !body.is_empty() {
            req = req.header("Content-Type", "application/xml").body(body.to_string());
        }
        let (status, text) = send(req).await?;
        if !(200..300).contains(&status) {
            let field = |tag: &str| Regex::new(&format!("<{tag}>(.*?)</{tag}>")).unwrap().captures(&text).map(|c| xml_unescape(&c[1]));
            anyhow::bail!("Route 53: {}: {} (HTTP {status})", field("Code").unwrap_or_else(|| "Error".into()), field("Message").unwrap_or_default());
        }
        Ok(text)
    }

    async fn hosted_zone(&self, fqdn: &str) -> anyhow::Result<String> {
        if let Some(id) = &self.zone_id {
            return Ok(id.clone());
        }
        let re = Regex::new(r"<HostedZone><Id>/hostedzone/([^<]+)</Id><Name>([^<]+)</Name>.*?<PrivateZone>(\w+)</PrivateZone>").unwrap();
        for cand in zone_candidates(fqdn) {
            let xml = self.call(reqwest::Method::GET, "/2013-04-01/hostedzonesbyname", &[("dnsname", &cand), ("maxitems", "100")], "").await?;
            // The listing starts at the first zone at or after `dnsname`: it must be that exact, public zone.
            // The listing may start with other zones, and a private zone of the same name is not ours to use.
            if let Some(c) = re.captures_iter(&xml).find(|c| c[2].trim_end_matches('.') == cand && &c[3] == "false") {
                return Ok(c[1].to_string());
            }
        }
        anyhow::bail!("Route 53: no public hosted zone matches {fqdn}")
    }

    async fn record_set(&self, zone: &str, fqdn: &str) -> anyhow::Result<Option<RecordSet>> {
        let name = format!("{fqdn}.");
        let xml = self.call(reqwest::Method::GET, &format!("/2013-04-01/hostedzone/{zone}/rrset"), &[("name", &name), ("type", "TXT"), ("maxitems", "1")], "").await?;
        // The listing returns the next record when there is no exact match.
        let re = Regex::new(r"<ResourceRecordSet><Name>([^<]+)</Name><Type>TXT</Type><TTL>(\d+)</TTL><ResourceRecords>(.*?)</ResourceRecords>").unwrap();
        let Some(c) = re.captures(&xml).filter(|c| xml_unescape(&c[1]) == name) else { return Ok(None) };
        let values = Regex::new(r"<Value>(.*?)</Value>").unwrap().captures_iter(&c[3]).map(|v| xml_unescape(&v[1])).collect();
        Ok(Some(RecordSet { ttl: c[2].to_string(), values }))
    }

    async fn change(&self, zone: &str, action: &str, fqdn: &str, ttl: &str, values: &[String]) -> anyhow::Result<()> {
        let records: String = values.iter().map(|v| format!("<ResourceRecord><Value>{}</Value></ResourceRecord>", xml_escape(v))).collect();
        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><ChangeResourceRecordSetsRequest xmlns="{NS}"><ChangeBatch><Changes><Change><Action>{action}</Action><ResourceRecordSet><Name>{fqdn}.</Name><Type>TXT</Type><TTL>{ttl}</TTL><ResourceRecords>{records}</ResourceRecords></ResourceRecordSet></Change></Changes></ChangeBatch></ChangeResourceRecordSetsRequest>"#
        );
        self.call(reqwest::Method::POST, &format!("/2013-04-01/hostedzone/{zone}/rrset/"), &[], &body).await?;
        Ok(())
    }
}

#[async_trait]
impl DnsApi for Route53 {
    async fn set_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let _guard = RECORD_LOCK.lock().await;
        let zone = self.hosted_zone(fqdn).await?;
        let quoted = format!("\"{value}\"");
        // A TXT name holds one record set: keep its other values (wildcard + base domain challenges).
        let (ttl, mut values) = self.record_set(&zone, fqdn).await?.map(|r| (r.ttl, r.values)).unwrap_or(("10".into(), vec![]));
        if !values.contains(&quoted) {
            values.push(quoted);
        }
        self.change(&zone, "UPSERT", fqdn, &ttl, &values).await
    }

    async fn remove_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let _guard = RECORD_LOCK.lock().await;
        let zone = self.hosted_zone(fqdn).await?;
        let quoted = format!("\"{value}\"");
        let Some(set) = self.record_set(&zone, fqdn).await? else { return Ok(()) };
        if !set.values.contains(&quoted) {
            return Ok(());
        }
        let rest: Vec<String> = set.values.iter().filter(|v| **v != quoted).cloned().collect();
        if rest.is_empty() {
            // DELETE must match the existing record set exactly.
            self.change(&zone, "DELETE", fqdn, &set.ttl, &set.values).await
        } else {
            self.change(&zone, "UPSERT", fqdn, &set.ttl, &rest).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acme::dns::mock::{client, env, serve};

    const FQDN: &str = "_acme-challenge.app.zone.example";

    #[test]
    fn signature_matches_the_aws_get_vanilla_vector() {
        let canonical = "GET\n/\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\n\nhost;x-amz-date\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let sig = signature("wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", "20150830T123600Z", "us-east-1", "service", canonical);
        assert_eq!(sig, "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31");
    }

    fn provider(url: &str, pairs: &[(&str, &str)]) -> Route53 {
        let mut all = vec![("AWS_ACCESS_KEY_ID", "AKID"), ("AWS_SECRET_ACCESS_KEY", "secret")];
        all.extend_from_slice(pairs);
        let mut c = Route53::new(&env(&all), client()).unwrap();
        c.base_url = url.into();
        c
    }

    const ZONES: &str = "<ListHostedZonesByNameResponse><HostedZones><HostedZone><Id>/hostedzone/Z1</Id><Name>zone.example.</Name><CallerReference>x</CallerReference><Config><PrivateZone>false</PrivateZone></Config></HostedZone></HostedZones></ListHostedZonesByNameResponse>";
    const ZONES_APP: &str = "<ListHostedZonesByNameResponse><HostedZones><HostedZone><Id>/hostedzone/Z9</Id><Name>zzz.example.</Name><Config><PrivateZone>false</PrivateZone></Config></HostedZone></HostedZones></ListHostedZonesByNameResponse>";

    #[tokio::test]
    async fn set_merges_with_the_existing_set_and_remove_keeps_the_rest() {
        let m = serve(|r| {
            let path = r.uri.split('?').next().unwrap();
            match (r.method.as_str(), path) {
                ("GET", "/2013-04-01/hostedzonesbyname") if r.uri.contains("dnsname=app.zone.example") => (200, ZONES_APP.into()),
                ("GET", "/2013-04-01/hostedzonesbyname") => (200, ZONES.into()),
                ("GET", "/2013-04-01/hostedzone/Z1/rrset") => (
                    200,
                    "<ListResourceRecordSetsResponse><ResourceRecordSets><ResourceRecordSet><Name>_acme-challenge.app.zone.example.</Name><Type>TXT</Type><TTL>60</TTL><ResourceRecords><ResourceRecord><Value>&quot;old&quot;</Value></ResourceRecord></ResourceRecords></ResourceRecordSet></ResourceRecordSets></ListResourceRecordSetsResponse>".into(),
                ),
                ("POST", "/2013-04-01/hostedzone/Z1/rrset/") => (200, "<ChangeResourceRecordSetsResponse><ChangeInfo><Id>/change/C1</Id></ChangeInfo></ChangeResourceRecordSetsResponse>".into()),
                _ => (404, "<ErrorResponse><Error><Code>NoSuchHostedZone</Code><Message>no</Message></Error></ErrorResponse>".into()),
            }
        })
        .await;
        let c = provider(&m.url, &[]);
        c.set_txt(FQDN, "new").await.unwrap();
        c.remove_txt(FQDN, "old").await.unwrap();
        let reqs = m.reqs();
        let auth = reqs[0].headers["authorization"].to_str().unwrap();
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKID/"), "{auth}");
        assert!(auth.contains("/us-east-1/route53/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="), "{auth}");
        assert!(reqs[0].headers.contains_key("x-amz-date"));
        let posts: Vec<&str> = reqs.iter().filter(|r| r.method == "POST").map(|r| r.body.as_str()).collect();
        assert!(posts[0].contains("<Action>UPSERT</Action>") && posts[0].contains("<Value>\"old\"</Value>") && posts[0].contains("<Value>\"new\"</Value>"));
        // "old" was the only value: the record set is deleted with its exact TTL
        assert!(posts[1].contains("<Action>DELETE</Action>") && posts[1].contains("<TTL>60</TTL>") && posts[1].contains("<Value>\"old\"</Value>"));
    }

    #[tokio::test]
    async fn private_zone_of_the_same_name_is_skipped() {
        let two = "<R><HostedZones><HostedZone><Id>/hostedzone/ZPRIV</Id><Name>zone.example.</Name><Config><PrivateZone>true</PrivateZone></Config></HostedZone><HostedZone><Id>/hostedzone/ZPUB</Id><Name>zone.example.</Name><Config><PrivateZone>false</PrivateZone></Config></HostedZone></HostedZones></R>";
        let m = serve(move |r| if r.uri.contains("dnsname=app.zone.example") { (200, "<R/>".into()) } else if r.uri.contains("hostedzonesbyname") { (200, two.into()) } else { (200, "<R/>".into()) }).await;
        provider(&m.url, &[]).set_txt(FQDN, "v").await.unwrap();
        assert!(m.calls().iter().any(|c| c.starts_with("GET /2013-04-01/hostedzone/ZPUB/rrset?")), "{:?}", m.calls());
        assert!(m.calls()[0].contains("maxitems=100"));
    }

    #[tokio::test]
    async fn configured_zone_is_used_and_region_is_ignored() {
        let m = serve(|r| if r.method == "GET" { (200, "<ListResourceRecordSetsResponse><ResourceRecordSets/></ListResourceRecordSetsResponse>".into()) } else { (200, "<R/>".into()) }).await;
        provider(&m.url, &[("AWS_HOSTED_ZONE_ID", "ZCFG"), ("AWS_REGION", "eu-west-1")]).set_txt(FQDN, "v").await.unwrap();
        let calls = m.calls();
        assert!(calls[0].starts_with("GET /2013-04-01/hostedzone/ZCFG/rrset?"), "{calls:?}");
        assert!(m.reqs()[0].headers["authorization"].to_str().unwrap().contains("/us-east-1/route53/"));
        assert_eq!(calls[1], "POST /2013-04-01/hostedzone/ZCFG/rrset/");
    }

    #[tokio::test]
    async fn api_error_carries_the_providers_message() {
        let m = serve(|_| (403, "<ErrorResponse><Error><Type>Sender</Type><Code>InvalidClientTokenId</Code><Message>The security token included in the request is invalid.</Message></Error></ErrorResponse>".into())).await;
        let err = provider(&m.url, &[]).set_txt(FQDN, "v").await.unwrap_err().to_string();
        assert!(err.contains("InvalidClientTokenId") && err.contains("security token"), "{err}");
    }
}
