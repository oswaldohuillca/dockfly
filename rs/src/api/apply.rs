//! Publishing the configuration (Go's `Apply`): the database becomes the route table, the
//! static server's table, the served certificates, the stream listeners and the ACME wanted
//! list, swapped live. Also the start and stop of the proxy and the static server, and
//! `/api/status`.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Json;
use axum::extract::State;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::AppState;
use crate::acme::{Issuer, Manager};
use crate::proxy::certs::AcmeJson;
use crate::proxy::route::{CustomCert, NO_RESOLVER, dns_resolver};
use crate::proxy::server;
use crate::proxy::streams::BIND_RETRY;
use crate::proxy::table::RouteTable;
use crate::routing::{self, PreviewDeployment, Previews, Snapshot};
use crate::serve::{HEADER_TIMEOUT, SHUTDOWN_GRACE, serve};
use crate::store::{App, Certificate, DnsProvider, SETTING_PREVIEW_ACCESS_LIST, SETTING_PREVIEW_DOMAIN};

/// Where each SSL route's certificate comes from: one of ours that covers it, Let's Encrypt
/// over DNS if it sits in a configured zone, or Let's Encrypt over HTTP.
pub struct CertPlan {
    pub custom: Vec<Certificate>,
    pub dns: Vec<DnsProvider>,
}

impl CertPlan {
    pub fn resolver(&self, domains: &[String]) -> String {
        if self.custom.iter().any(|c| domains.iter().all(|d| covers(&c.domains, d))) {
            return NO_RESOLVER.into();
        }
        for p in &self.dns {
            if domains.iter().all(|d| p.zones.iter().any(|z| in_zone(z, d))) {
                return dns_resolver(&p.provider);
            }
        }
        String::new()
    }
}

/// Whether a certificate for `names` covers `domain` (wildcards cover a single level).
pub fn covers(names: &[String], domain: &str) -> bool {
    names.iter().any(|n| {
        n == domain
            || n.strip_prefix("*.").is_some_and(|rest| {
                domain.split_once('.').is_some_and(|(_, parent)| parent == rest) && !domain.starts_with("*.")
            })
    })
}

/// Whether `domain` belongs to `zone` (or is the zone).
pub fn in_zone(zone: &str, domain: &str) -> bool {
    let domain = domain.strip_prefix("*.").unwrap_or(domain);
    domain == zone || domain.strip_suffix(zone).is_some_and(|d| d.ends_with('.'))
}

impl AppState {
    /// Startup: deletes the uploads a previous run left unfinished, then the first apply, which
    /// also loads `acme.json` into the served certificates.
    pub async fn prepare(&self) -> Result<()> {
        let pages = self.pages.clone();
        tokio::task::spawn_blocking(move || pages.clean_staging()).await?.context("cleaning up incomplete uploads")?;
        self.apply().await
    }

    /// Publishes the current state. It runs in its own task: a client that disconnects after
    /// saving a change doesn't leave the proxy behind the database.
    pub async fn apply(&self) -> Result<()> {
        let st = self.clone();
        tokio::spawn(async move { st.apply_now().await }).await.context("apply task")?
    }

    async fn apply_now(&self) -> Result<()> {
        // Snapshot under the lock: the last apply to finish has seen every change before it.
        let _lock = self.apply_lock.lock().await;
        let snap = self.snapshot().await?;
        // The last read that can fail: from the first swap on, everything is published.
        let dns_providers = self.store.list_dns_providers().await?;
        let plan = routing::build(&snap);
        let table = RouteTable::build(&plan.dynamic);
        let wanted = table.cert_requests.clone();
        // The static server first: by the time the proxy routes a new domain, it knows what to serve.
        self.static_sites.set_routes(plan.static_routes);
        self.shared.table.store(Arc::new(table));

        if self.config.proxy {
            for (spec, err) in self.streams.apply(&plan.dynamic.streams).await {
                tracing::error!(port = spec.port, protocol = %spec.protocol, "stream {} can't listen: {err}", spec.name);
            }
        }

        let mut envs = BTreeMap::new();
        for p in dns_providers {
            let env = self.secrets.open(&p.env_enc).ok().and_then(|raw| serde_json::from_slice(&raw).ok());
            if env.is_none() {
                tracing::warn!(provider = %p.provider, "the DNS provider's stored credentials can't be decrypted: save them again");
            }
            envs.insert(p.provider, env.unwrap_or_default());
        }
        *self.dns_envs.lock().expect("dns env lock") = envs;

        let custom = plan.dynamic.custom_certs;
        let acme = AcmeJson::load(&self.acme_json_path()).map(|a| a.certificates()).unwrap_or_else(|e| {
            tracing::error!("ACME certificates not served: {e:#}");
            Vec::new()
        });
        self.shared.certs.replace(&custom, &acme);
        self.acme_wanted.send_replace((wanted, custom));
        // Still under the lock, so the pushes are numbered in the order of the applies; the sending
        // itself is a task of its own.
        self.push_servers(&plan.remote, &plan.dynamic.middlewares).await;
        Ok(())
    }

    /// Everything that affects routing.
    pub async fn snapshot(&self) -> Result<Snapshot> {
        let s = &self.store;
        let plan = self.load_cert_plan().await?;
        let custom_certs = plan
            .custom
            .iter()
            .filter_map(|c| {
                let key = self.secrets.open(&c.key_enc).ok().and_then(|k| String::from_utf8(k).ok());
                if key.is_none() {
                    tracing::error!(id = c.id, "certificate {:?}: its key can't be decrypted, skipped", c.name);
                }
                Some(CustomCert { id: c.id, domains: c.domains.clone(), cert_pem: c.cert_pem.clone(), key_pem: key? })
            })
            .collect();
        let sites = s.list_sites().await?;
        let mut previews = Previews {
            domain: s.get_setting(SETTING_PREVIEW_DOMAIN).await?,
            // The list counts as in use even when previews are disabled.
            access_list_id: s.get_setting(SETTING_PREVIEW_ACCESS_LIST).await?.trim().parse().ok(),
            by_site: BTreeMap::new(),
        };
        if !previews.domain.is_empty() {
            for site in sites.iter().filter(|site| site.previews) {
                let current = s.list_previews(site.id).await?;
                let current = current.into_iter().map(|d| PreviewDeployment { id: d.id, preview: d.preview }).collect();
                previews.by_site.insert(site.id, current);
            }
        }
        let sites = sites
            .into_iter()
            .map(|s| routing::Site {
                id: s.id,
                name: s.name,
                domains: s.domains,
                ssl: s.ssl,
                force_https: s.force_https,
                hsts: s.hsts,
                spa: s.spa,
                previews: s.previews,
                access_list_id: s.access_list_id,
                locations: s.locations,
                active_deployment_id: s.active_deployment_id,
            })
            .collect();
        let apps = s.list_apps().await?.into_iter().map(routing_app).collect();
        Ok(Snapshot {
            hosts: s.list_proxy_hosts().await?,
            sites,
            apps,
            redirects: s.list_redirects().await?,
            streams: s.list_streams().await?,
            access_lists: s.list_access_lists().await?,
            previews,
            custom_certs,
            static_url: self.static_url(),
            sites_dir: self.config.data_dir.join("sites"),
            resolver: Box::new(move |d: &[String]| plan.resolver(d)),
        })
    }

    pub async fn load_cert_plan(&self) -> Result<CertPlan> {
        Ok(CertPlan { custom: self.store.list_certificates().await?, dns: self.store.list_dns_providers().await? })
    }

    /// A DNS provider's environment variables, as of the last apply (empty if unknown).
    pub fn dns_env(&self, code: &str) -> BTreeMap<String, String> {
        self.dns_envs.lock().expect("dns env lock").get(code).cloned().unwrap_or_default()
    }

    /// The static server's internal URL, for the proxy.
    pub fn static_url(&self) -> String {
        let addr = &self.config.static_addr;
        match addr.strip_prefix(':') {
            Some(_) => format!("http://127.0.0.1{addr}"),
            None => format!("http://{addr}"),
        }
    }

    /// Binds the static server's address. It is needed even without the proxy, so a failure
    /// must stop the startup.
    pub async fn bind_static(&self) -> Result<TcpListener> {
        let addr = &self.config.static_addr;
        server::bind(&server::listen_addr(addr))
            .await
            .with_context(|| format!("listening on {addr} (DOCKFLY_STATIC_ADDR)"))
    }

    /// Serves the sites until `shutdown` completes, then lets the open requests finish.
    pub async fn serve_static(&self, listener: TcpListener, shutdown: impl Future<Output = ()>) {
        serve(listener, self.static_sites.clone().router(), shutdown, HEADER_TIMEOUT, SHUTDOWN_GRACE).await;
    }

    /// Ports a stream can't use: Dockfly itself listens on them.
    pub fn reserved_ports(&self) -> BTreeMap<u16, String> {
        let c = &self.config;
        let static_url = self.static_url();
        [c.http_addr.as_str(), &c.https_addr, &c.listen_addr, static_url.trim_start_matches("http://")]
            .into_iter()
            .filter_map(|a| Some((a.rsplit_once(':')?.1.parse().ok()?, a.to_string())))
            .collect()
    }

    pub fn acme_json_path(&self) -> PathBuf {
        self.config.data_dir.join("traefik/acme.json")
    }

    /// Binds the proxy's listeners and starts the ACME manager. A port that can't be bound
    /// is logged and shown in `/api/status`; the panel keeps serving.
    pub fn start_proxy(&self, issuer: Arc<dyn Issuer>) -> Result<()> {
        let handle = server::start(&self.config.http_addr, &self.config.https_addr, self.shared.clone())?;
        *self.proxy.lock().expect("proxy lock") = Some(handle);
        let proxy = self.proxy.clone();
        let http_ready = Box::new(move || proxy.lock().expect("proxy lock").as_ref().is_some_and(|h| h.status().running));
        let manager = Manager::new(issuer, self.acme_json_path(), self.shared.certs.clone(), self.tracker.clone(), http_ready);
        // `prepare` already sent the real wanted list, so the first pass doesn't prune the backoff.
        tokio::spawn(Arc::new(manager).run(self.acme_wanted.subscribe(), self.acme_stop.subscribe()));
        tokio::spawn(self.streams.clone().retry_failed(BIND_RETRY, self.acme_stop.subscribe()));
        Ok(())
    }

    /// Stops the proxy and the streams (letting their traffic finish for up to `Timeouts::drain`) and ACME.
    pub async fn stop_proxy(&self) {
        self.acme_stop.send_replace(true);
        let handle = self.proxy.lock().expect("proxy lock").take();
        let proxy = async {
            if let Some(h) = handle {
                h.shutdown().await;
            }
        };
        tokio::join!(proxy, self.streams.shutdown(self.shared.timeouts.drain));
    }
}

/// An app as far as routing cares.
fn routing_app(a: App) -> routing::App {
    routing::App {
        id: a.id,
        port: a.port,
        domains: a.domains,
        ssl: a.ssl,
        force_https: a.force_https,
        hsts: a.hsts,
        access_list_id: a.access_list_id,
        stopped: a.stopped,
        server_id: a.server_id,
        current: a.current.map(|c| routing::AppCurrent { container: c.container }),
    }
}

/// `GET /api/status`. The `traefik` key stays for the panel; it now describes the proxy.
pub async fn status(State(st): State<AppState>) -> Json<Value> {
    let docker_available = match &st.docker {
        Some(d) => d.available().await,
        None => false,
    };
    let proxy = if st.config.proxy {
        let status = st.proxy.lock().expect("proxy lock").as_ref().map(|h| h.status()).unwrap_or_default();
        serde_json::to_value(status).expect("status serializes")
    } else {
        json!({"running": false, "last_error": "Proxy disabled (development mode)"})
    };
    Json(json!({
        "version": crate::VERSION,
        "docker_available": docker_available,
        "traefik": proxy,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::AppDeployment;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn cert_plan() {
        let plan = CertPlan {
            custom: vec![Certificate { domains: s(&["own.com", "*.own.com"]), ..Default::default() }],
            dns: vec![DnsProvider { provider: "cloudflare".into(), zones: s(&["zone.com"]), ..Default::default() }],
        };
        assert_eq!(plan.resolver(&s(&["api.own.com"])), "-");
        assert_eq!(plan.resolver(&s(&["own.com", "x.own.com"])), "-");
        assert_eq!(plan.resolver(&s(&["a.b.own.com"])), "");
        // As Go: the exact name matches, but a wildcard never covers another wildcard.
        assert_eq!(plan.resolver(&s(&["*.own.com"])), "-");
        assert!(!covers(&s(&["*.com"]), "*.own.com"));
        assert_eq!(plan.resolver(&s(&["*.zone.com", "zone.com"])), "dns-cloudflare");
        assert_eq!(plan.resolver(&s(&["other.com"])), "");
        assert_eq!(plan.resolver(&s(&["zone.com", "other.com"])), "");
        assert!(!in_zone("zone.com", "badzone.com"));
    }

    #[test]
    fn routing_app_takes_the_current_container() {
        let current = AppDeployment { container: "dockfly-app-web-3".into(), ..Default::default() };
        let app = App { id: 7, port: 80, stopped: true, server_id: Some(2), current: Some(current), ..Default::default() };
        let r = routing_app(app);
        assert_eq!((r.id, r.port, r.stopped, r.server_id), (7, 80, true, Some(2)));
        assert_eq!(r.current.unwrap().container, "dockfly-app-web-3");
        assert!(routing_app(App::default()).current.is_none());
    }
}
