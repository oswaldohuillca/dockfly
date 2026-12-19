//! Certificates, DNS providers and custom certificates over the API (Go's `certificates_test.go`).
#![allow(deprecated)] // the plan pins rustls' ring provider, as `install_crypto_provider` does

mod common;

use std::sync::Arc;

use dockfly::store::ProxyHost;
use reqwest::{Client, Method};
use serde_json::{Value, json};

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;
const CERTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/certs");
const MASK: &str = "••••••••";

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{CERTS}/{name}")).unwrap()
}

/// An app with the administrator logged in.
async fn started(proxy: bool) -> (common::TestApp, Client) {
    let app = common::start_configured(|c| c.proxy = proxy).await;
    let c = Client::builder().cookie_store(true).build().unwrap();
    assert_eq!(send(&c, &app, Method::POST, "/api/setup", ADMIN).await.0, 201);
    (app, c)
}

async fn send(c: &Client, app: &common::TestApp, m: Method, path: &str, body: &str) -> (u16, Value) {
    let mut r = c.request(m, format!("{}{path}", app.base));
    if !body.is_empty() {
        r = r.header("content-type", "application/json").body(body.to_string());
    }
    let r = r.send().await.unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

fn host(domain: &str, ssl: bool) -> ProxyHost {
    ProxyHost {
        domains: vec![domain.into()],
        target_type: "external".into(),
        forward_scheme: "http".into(),
        forward_host: "1.1.1.1".into(),
        forward_port: 80,
        ssl,
        enabled: true,
        ..Default::default()
    }
}

// shortcut: hosts are created through the store until Task 11's `POST /api/proxy-hosts` is merged.
#[tokio::test]
async fn certificates_and_wildcards() {
    let (app, c) = started(true).await;
    app.state.store.create_proxy_host(&mut host("*.zone.com", true)).await.unwrap();

    // A DNS provider from the catalog: its required fields are enforced.
    let (code, res) =
        send(&c, &app, Method::PUT, "/api/dns-providers", r#"{"provider":"cloudflare","zones":["zone.com"],"env":{}}"#).await;
    assert_eq!((code, res["code"].as_str()), (400, Some("dns_field_missing")), "{res}");
    assert_eq!(res["params"], json!({"field": "API token", "env": "CLOUDFLARE_DNS_API_TOKEN"}));
    let body = r#"{"provider":"cloudflare","zones":["zone.com"],"env":{"CLOUDFLARE_DNS_API_TOKEN":"cf-secret"}}"#;
    let (code, res) = send(&c, &app, Method::PUT, "/api/dns-providers", body).await;
    assert_eq!(code, 200, "{res}");
    let (_, list) = send(&c, &app, Method::GET, "/api/dns-providers", "").await;
    assert!(!list.to_string().contains("cf-secret"), "the DNS credentials must never leave the server: {list}");
    assert_eq!(app.state.dns_env("cloudflare")["CLOUDFLARE_DNS_API_TOKEN"], "cf-secret");

    // Sending the masked value back keeps the credential.
    let body = json!({"provider": "cloudflare", "zones": ["zone.com", "otra.com"], "env": {"CLOUDFLARE_DNS_API_TOKEN": MASK}});
    assert_eq!(send(&c, &app, Method::PUT, "/api/dns-providers", &body.to_string()).await.0, 200);
    let env = app.state.dns_env("cloudflare");
    assert_eq!(env.into_iter().collect::<Vec<_>>(), vec![("CLOUDFLARE_DNS_API_TOKEN".into(), "cf-secret".into())]);

    // Saving the provider applied: the wildcard host now asks for a DNS-01 certificate.
    let table = app.state.shared.table.load();
    let req = table.cert_requests.iter().find(|r| r.domains == ["*.zone.com"]).expect("wildcard request");
    assert_eq!(req.resolver, "dns-cloudflare");

    // Our own certificate: the key must match, and the proxy serves it at once.
    let other = json!({"cert": fixture("own.crt"), "key": fixture("other.key")});
    let (code, res) = send(&c, &app, Method::POST, "/api/custom-certificates", &other.to_string()).await;
    assert_eq!((code, res["code"].as_str()), (400, Some("cert_key_pair_invalid")), "{res}");
    let own = json!({"cert": fixture("own.crt"), "key": fixture("own.key")});
    let (code, res) = send(&c, &app, Method::POST, "/api/custom-certificates", &own.to_string()).await;
    assert_eq!(code, 201, "{res}");
    app.state.store.create_proxy_host(&mut host("api.own.com", true)).await.unwrap();
    app.state.apply().await.unwrap();
    assert_eq!(peer_cn(app.https_port, "api.own.com").await, "own.com");
    // No key file is written to disk.
    assert!(!app.dir.path().join("certs").exists());

    let (_, certs) = send(&c, &app, Method::GET, "/api/certificates", "").await;
    let api = certs.as_array().unwrap().iter().find(|x| x["domain"] == "api.own.com").expect("api.own.com");
    assert_eq!(api["status"], "valid", "our own wildcard must cover api.own.com: {certs}");
}

#[tokio::test]
async fn catalog() {
    let (app, c) = started(false).await;
    let (code, cat) = send(&c, &app, Method::GET, "/api/dns-providers/catalog", "").await;
    assert_eq!(code, 200);
    let codes: Vec<_> = cat.as_array().unwrap().iter().map(|p| p["code"].as_str().unwrap()).collect();
    assert_eq!(
        codes,
        ["cloudflare", "route53", "digitalocean", "ovh", "gandiv5", "godaddy", "namecheap", "porkbun", "duckdns"]
    );
    assert_eq!(
        cat[0],
        json!({"code": "cloudflare", "name": "Cloudflare",
            "help": "Create an API token with the Zone → DNS → Edit permission for the zone.",
            "fields": [{"env": "CLOUDFLARE_DNS_API_TOKEN", "label": "API token", "secret": true, "optional": false}]})
    );
    assert_eq!(cat[4]["help"], "", "Go's catalog has no note for Gandi");
    assert_eq!(cat[1]["fields"][2], json!({"env": "AWS_REGION", "label": "Region", "secret": false, "optional": true}));
}

#[tokio::test]
async fn dns_provider_rules() {
    let (app, c) = started(false).await;
    let put = |body: Value| {
        let (c, app) = (&c, &app);
        async move { send(c, app, Method::PUT, "/api/dns-providers", &body.to_string()).await }
    };
    let env = json!({"HETZNER_API_TOKEN": "x"});
    for (body, status, code) in [
        (json!({"provider": "Bad Code!", "zones": ["a.com"], "env": env}), 400, "dns_provider_code_invalid"),
        (json!({"provider": "hetznerv2", "zones": ["*.a.com"], "env": env}), 400, "dns_zone_wildcard"),
        (json!({"provider": "hetznerv2", "zones": ["a_b.com"], "env": env}), 400, "dns_zone_invalid"),
        (json!({"provider": "hetznerv2", "zones": [], "env": env}), 400, "dns_no_zones"),
        (json!({"provider": "hetznerv2", "zones": ["a.com"], "env": {"LD_PRELOAD": "x"}}), 400, "dns_env_name_invalid"),
        (json!({"provider": "hetznerv2", "zones": ["a.com"], "env": {}}), 400, "dns_env_required"),
        (json!({"provider": "hetznerv2", "zones": ["a.com"], "extra": 1}), 400, "invalid_json"),
    ] {
        let (got, res) = put(body.clone()).await;
        assert_eq!((got, res["code"].as_str()), (status, Some(code)), "{body}: {res}");
    }
    let (_, res) = put(json!({"provider": "x1", "zones": ["a.com"], "env": {"LD_PRELOAD": "x"}})).await;
    assert_eq!(res["params"], json!({"name": "LD_PRELOAD"}));

    let (code, res) = put(json!({"provider": "hetznerv2", "zones": ["zone.com"], "env": {"HETZNER_API_TOKEN": "t1"}})).await;
    assert_eq!((code, &res), (200, &json!({"id": 1, "traefik_restarted": false})));
    let (code, res) = put(json!({"provider": "cloudflare", "zones": ["zone.com"], "env": {"CLOUDFLARE_DNS_API_TOKEN": "t"}})).await;
    assert_eq!((code, res["code"].as_str()), (409, Some("dns_zone_taken")), "{res}");
    assert_eq!(res["params"], json!({"zone": "zone.com", "provider": "hetznerv2"}));

    // An update refreshes the credentials the ACME manager reads.
    put(json!({"provider": "hetznerv2", "zones": ["zone.com"], "env": {"HETZNER_API_TOKEN": "t2", "EXTRA_VAR": MASK}})).await;
    assert_eq!(app.state.dns_env("hetznerv2").into_iter().collect::<Vec<_>>(), [("HETZNER_API_TOKEN".into(), "t2".into())]);

    let (code, list) = send(&c, &app, Method::GET, "/api/dns-providers", "").await;
    assert_eq!(code, 200);
    assert_eq!(list[0]["env"], json!({"HETZNER_API_TOKEN": MASK}));
    assert_eq!(list[0]["zones"], json!(["zone.com"]));
    assert!(list[0].get("env_enc").is_none());

    let (code, res) = send(&c, &app, Method::DELETE, "/api/dns-providers/999", "").await;
    assert_eq!((code, res["code"].as_str()), (404, Some("dns_provider_not_found")));
    assert_eq!(send(&c, &app, Method::DELETE, "/api/dns-providers/1", "").await.0, 204);
    assert!(app.state.dns_env("hetznerv2").is_empty(), "a deleted provider's credentials are dropped");
}

#[tokio::test]
async fn custom_certificate_rules() {
    let (app, c) = started(true).await;
    let post = |cert: String, key: String| {
        let (c, app) = (&c, &app);
        async move {
            send(c, app, Method::POST, "/api/custom-certificates", &json!({"cert": cert, "key": key}).to_string()).await
        }
    };
    let (code, res) = post(fixture("rsa.crt"), fixture("rsa.key")).await;
    assert_eq!(code, 201, "{res}");
    assert_eq!((&res["domains"], &res["name"], &res["issuer"]), (&json!(["rsa.test"]), &json!("rsa.test"), &json!("rsa.test")));
    assert!(res.get("cert_pem").is_none() && res.get("key_enc").is_none(), "{res}");

    let (code, res) = post(fixture("nodomain.crt"), fixture("nodomain.key")).await;
    assert_eq!((code, res["code"].as_str()), (400, Some("cert_no_domains")), "{res}");
    let (code, res) = post("garbage".into(), fixture("own.key")).await;
    assert_eq!((code, res["code"].as_str()), (400, Some("cert_key_pair_invalid")));
    assert_eq!(res["params"]["detail"], "tls: failed to find any PEM data in certificate input");

    let (code, own) = post(fixture("own.crt"), fixture("own.key")).await;
    assert_eq!(code, 201);
    assert_eq!(peer_cn(app.https_port, "own.com").await, "own.com");
    let (code, list) = send(&c, &app, Method::GET, "/api/custom-certificates", "").await;
    assert_eq!((code, list.as_array().unwrap().len()), (200, 2));
    assert!(!list.to_string().contains("BEGIN"), "{list}");

    let (code, res) = send(&c, &app, Method::DELETE, "/api/custom-certificates/999", "").await;
    assert_eq!((code, res["code"].as_str()), (404, Some("cert_not_found")));
    assert_eq!(send(&c, &app, Method::DELETE, &format!("/api/custom-certificates/{}", own["id"]), "").await.0, 204);
    assert_eq!(peer_cn(app.https_port, "own.com").await, "Dockfly default certificate");
}

#[tokio::test]
async fn certificate_status() {
    let (app, c) = started(false).await;
    std::fs::create_dir_all(app.dir.path().join("traefik")).unwrap();
    std::fs::copy(format!("{CERTS}/traefik-acme.json"), app.dir.path().join("traefik/acme.json")).unwrap();
    for (d, ssl, enabled) in [("imported.test", true, true), ("none.test", true, true), ("plain.test", false, true), ("off.test", true, false)] {
        app.state.store.create_proxy_host(&mut ProxyHost { enabled, ..host(d, ssl) }).await.unwrap();
    }
    let (code, certs) = send(&c, &app, Method::GET, "/api/certificates", "").await;
    assert_eq!(code, 200);
    let by: Vec<_> = certs.as_array().unwrap().iter().map(|x| (x["domain"].as_str().unwrap(), x["status"].as_str().unwrap())).collect();
    assert_eq!(by, [("imported.test", "valid"), ("none.test", "pending")], "{certs}");
}

/// The CN of the certificate the proxy presents for `sni`.
async fn peer_cn(port: u16, sni: &'static str) -> String {
    tokio::task::spawn_blocking(move || {
        let config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny))
            .with_no_client_auth();
        let mut conn = rustls::ClientConnection::new(Arc::new(config), sni.try_into().unwrap()).unwrap();
        let mut tcp = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        while conn.is_handshaking() {
            conn.complete_io(&mut tcp).unwrap();
        }
        let der = conn.peer_certificates().unwrap()[0].clone();
        let (_, cert) = x509_parser::parse_x509_certificate(&der).unwrap();
        cert.subject().iter_common_name().next().unwrap().as_str().unwrap().to_string()
    })
    .await
    .unwrap()
}

#[derive(Debug)]
struct AcceptAny;

impl rustls::client::danger::ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider().signature_verification_algorithms.supported_schemes()
    }
}
