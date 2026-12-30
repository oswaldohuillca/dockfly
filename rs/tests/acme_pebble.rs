//! Issuance against Pebble (ignored by default). Start `pebble -dnsserver 127.0.0.1:8053` and
//! `pebble-challtestsrv -defaultIPv4 127.0.0.1`, then run with
//! `PEBBLE_DIRECTORY=https://localhost:14000/dir PEBBLE_CA=<pebble.minica.pem> cargo test --test acme_pebble -- --ignored`.
//! Optional: `PEBBLE_HTTP_PORT` (Pebble's `httpPort`, 5002) and `PEBBLE_CHALLTESTSRV` (http://localhost:8055).

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Path, State};
use axum::routing::get;
use dockfly::acme::dns::DnsApi;
use dockfly::acme::{AcmeIssuer, Challenges, Issuer};
use dockfly::proxy::certs::check_key_pair;
use dockfly::proxy::route::CertRequest;

/// Publishes TXT records in pebble-challtestsrv, the DNS server Pebble validates against.
struct ChallTestSrv {
    url: String,
    http: reqwest::Client,
}

#[async_trait]
impl DnsApi for ChallTestSrv {
    async fn set_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let body = serde_json::json!({ "host": format!("{fqdn}."), "value": value });
        self.http.post(format!("{}/set-txt", self.url)).json(&body).send().await?.error_for_status()?;
        Ok(())
    }

    async fn remove_txt(&self, fqdn: &str, _value: &str) -> anyhow::Result<()> {
        let body = serde_json::json!({ "host": format!("{fqdn}.") });
        self.http.post(format!("{}/clear-txt", self.url)).json(&body).send().await?.error_for_status()?;
        Ok(())
    }
}

#[tokio::test]
#[ignore]
async fn http01_and_dns01() {
    let Ok(directory) = std::env::var("PEBBLE_DIRECTORY") else {
        eprintln!("PEBBLE_DIRECTORY is not set: skipped");
        return;
    };
    dockfly::install_crypto_provider();
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let http = reqwest::Client::new();
    let challenges = Arc::new(Challenges::default());

    // Stands in for the proxy's :80 HTTP-01 route on Pebble's httpPort.
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{}", env("PEBBLE_HTTP_PORT", "5002"))).await.unwrap();
    let app = Router::new()
        .route(
            "/.well-known/acme-challenge/{token}",
            get(|State(c): State<Arc<Challenges>>, Path(t): Path<String>| async move { c.get(&t).ok_or(axum::http::StatusCode::NOT_FOUND) }),
        )
        .with_state(challenges.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let srv = env("PEBBLE_CHALLTESTSRV", "http://localhost:8055");
    let dns_http = http.clone();
    let dns: dockfly::acme::DnsFactory = Arc::new(move |code: &str| {
        assert_eq!(code, "pebble");
        Ok(Box::new(ChallTestSrv { url: srv.clone(), http: dns_http.clone() }) as Box<dyn DnsApi>)
    });
    let dir = tempfile::tempdir().unwrap();
    let mut issuer = AcmeIssuer::new(&directory, "admin@dockfly.test", dir.path().join("acme-account.json"), challenges.clone(), dns, http);
    issuer.doh = Vec::new(); // challtestsrv isn't on public DNS
    issuer.ca_root = std::env::var("PEBBLE_CA").ok().map(Into::into);

    for (resolver, domains) in [("letsencrypt", vec!["http01.dockfly.test"]), ("dns-pebble", vec!["*.dns01.dockfly.test", "dns01.dockfly.test"])] {
        let req = CertRequest { resolver: resolver.into(), domains: domains.iter().map(|s| s.to_string()).collect() };
        let (chain, key) = issuer.issue(&req).await.unwrap_or_else(|e| panic!("{resolver}: {e:#}"));
        let mut names = check_key_pair(&chain, &key).unwrap().dns_names;
        names.sort();
        let mut want = req.domains.clone();
        want.sort();
        assert_eq!(names, want, "{resolver}");
    }
    assert!(challenges.get("anything").is_none());
    assert!(dir.path().join("acme-account.json").exists());
}
