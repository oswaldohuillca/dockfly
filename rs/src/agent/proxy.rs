//! The agent's proxy: the routes the panel pushes become the route table of the same Pingora
//! proxy the panel runs, with its own ACME manager. The last routes are kept in
//! `agent-routes.json`, so a restart with the panel down keeps serving.
//!
//! Routes come from the network: every push is validated before anything changes, and a push
//! that fails at any step leaves the table and the file as they were. Nothing from a push is
//! logged (it holds access-list hashes).

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use super::wire::Routes;
use crate::acme::{Issuer, Manager};
use crate::proxy::certs::{AcmeJson, CertTracker, write_private};
use crate::proxy::route::{CertRequest, CustomCert, MW_DENY, NO_RESOLVER, Route};
use crate::proxy::server::{self, ProxyHandle};
use crate::proxy::service::ProxyShared;
use crate::proxy::table::RouteTable;

/// The panel never sends more than a few thousand routes; this only stops a runaway push.
const MAX_ROUTES: usize = 10_000;
const MAX_MIDDLEWARES: usize = 10_000;
const MAX_DOMAINS: usize = 100;
const MAX_TEXT: usize = 2048;

/// Why a push was not applied.
#[derive(Debug)]
pub enum ApplyError {
    /// The routes are not acceptable (400).
    Invalid(String),
    /// They could not be saved (500).
    Save(String),
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApplyError::Invalid(s) | ApplyError::Save(s) => f.write_str(s),
        }
    }
}

pub struct Core {
    pub shared: ProxyShared,
    tracker: Arc<CertTracker>,
    wanted: watch::Sender<(Vec<CertRequest>, Vec<CustomCert>)>,
    stop: watch::Sender<bool>,
    /// Serializes pushes: the file and the table always agree.
    apply: tokio::sync::Mutex<()>,
    routes_path: PathBuf,
    acme_json: PathBuf,
    handle: Mutex<Option<ProxyHandle>>,
}

impl Core {
    pub fn new(data_dir: &Path) -> Arc<Core> {
        Arc::new(Core {
            shared: ProxyShared {
                table: Arc::default(),
                certs: Arc::new(crate::proxy::certs::CertStore::new()),
                challenges: Arc::default(),
                trusted: Arc::new(Vec::new()),
                timeouts: Default::default(),
                resolves_to: None,
                // Nobody reads it: the agent has no traffic charts.
                meter: Arc::default(),
            },
            tracker: Arc::default(),
            wanted: watch::Sender::new(Default::default()),
            stop: watch::Sender::new(false),
            apply: Default::default(),
            routes_path: data_dir.join("agent-routes.json"),
            // The path Go's agent used, so its certificates are imported.
            acme_json: data_dir.join("traefik/acme.json"),
            handle: Mutex::new(None),
        })
    }

    /// Loads `agent-routes.json`. A missing file is an empty table; a damaged one is logged
    /// (without its content) and also leaves the table empty.
    pub fn load_saved(&self) {
        let data = match std::fs::read(&self.routes_path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                tracing::warn!("the saved routes can't be read: {e}");
                return;
            }
        };
        let built = serde_json::from_slice::<Routes>(&data).map_err(|e| e.to_string()).and_then(|r| build(r).map(|(t, _)| t));
        match built {
            Ok(table) => self.publish(table),
            Err(e) => tracing::warn!("the saved routes are not valid and are ignored: {e}"),
        }
    }

    /// Validates, saves and serves `routes`. On any error nothing has changed.
    pub async fn apply(&self, routes: Routes) -> Result<(), ApplyError> {
        let _lock = self.apply.lock().await;
        let (table, routes) = build(routes).map_err(ApplyError::Invalid)?;
        let data = serde_json::to_vec(&routes).map_err(|e| ApplyError::Save(e.to_string()))?;
        let path = self.routes_path.clone();
        // The file first: if it can't be written the table stays as it was.
        tokio::task::spawn_blocking(move || write_private(&path, &data))
            .await
            .map_err(|e| ApplyError::Save(e.to_string()))?
            .map_err(|e| ApplyError::Save(format!("{e:#}")))?;
        self.publish(table);
        Ok(())
    }

    /// The swap: the table, the served certificates and the wanted list.
    fn publish(&self, table: RouteTable) {
        let wanted = table.cert_requests.clone();
        self.shared.table.store(Arc::new(table));
        let acme = AcmeJson::load(&self.acme_json).map(|a| a.certificates()).unwrap_or_else(|e| {
            tracing::error!("ACME certificates not served: {e:#}");
            Vec::new()
        });
        self.shared.certs.replace(&[], &acme);
        self.wanted.send_replace((wanted, Vec::new()));
    }

    /// Binds the listeners and starts the ACME manager. A port that can't be bound is logged
    /// and shown by `proxy_running`; the agent keeps running.
    pub fn start(self: &Arc<Self>, http_addr: &str, https_addr: &str, issuer: Arc<dyn Issuer>) -> anyhow::Result<()> {
        let handle = server::start(http_addr, https_addr, self.shared.clone())?;
        *self.handle.lock().expect("proxy lock") = Some(handle);
        let core = self.clone();
        let manager = Manager::new(
            issuer,
            self.acme_json.clone(),
            self.shared.certs.clone(),
            self.tracker.clone(),
            Box::new(move || core.proxy_running()),
        );
        tokio::spawn(Arc::new(manager).run(self.wanted.subscribe(), self.stop.subscribe()));
        Ok(())
    }

    pub fn proxy_running(&self) -> bool {
        self.handle.lock().expect("proxy lock").as_ref().is_some_and(|h| h.status().running)
    }

    /// Stops ACME and the proxy, letting the requests in flight finish.
    pub async fn shutdown(&self) {
        self.stop.send_replace(true);
        let handle = self.handle.lock().expect("proxy lock").take();
        if let Some(h) = handle {
            h.shutdown().await;
        }
    }
}

/// Validates the push and compiles it. Returns the table and the routes as they will be saved.
fn build(mut routes: Routes) -> Result<(RouteTable, Routes), String> {
    validate(&mut routes)?;
    let saved = routes.clone();
    let dynamic = routes.into_dynamic()?;
    Ok((RouteTable::build(&dynamic), saved))
}

/// Checks every field a request or a certificate order is made from, and maps every resolver to
/// HTTP-01: the agent has no DNS providers.
fn validate(r: &mut Routes) -> Result<(), String> {
    if r.routes.len() > MAX_ROUTES || r.middlewares.len() > MAX_MIDDLEWARES {
        return Err("too many routes".into());
    }
    let mut names = BTreeSet::new();
    for rt in &mut r.routes {
        validate_route(rt)?;
        if !names.insert(rt.name.clone()) {
            return Err(format!("route {:?} is repeated", rt.name));
        }
        for m in &rt.middlewares {
            if m != MW_DENY && !r.middlewares.contains_key(m) {
                return Err(format!("route {:?}: unknown middleware {m:?}", rt.name));
            }
        }
    }
    Ok(())
}

fn validate_route(rt: &mut Route) -> Result<(), String> {
    let bad = |what: &str| Err(format!("route {:?}: {what}", rt.name));
    // Names end up in backticked rules and logs.
    if rt.name.is_empty() || rt.name.len() > 256 || rt.name.chars().any(|c| c.is_control() || c == '`') {
        return Err("a route has an invalid name".into());
    }
    if rt.domains.is_empty() || rt.domains.len() > MAX_DOMAINS || !rt.domains.iter().all(|d| valid_domain(d)) {
        return bad("invalid domains");
    }
    if rt.path_prefix.len() > 256 || !(rt.path_prefix.is_empty() || rt.path_prefix.starts_with('/')) || rt.path_prefix.chars().any(|c| c.is_control() || c == '`') {
        return bad("invalid path prefix");
    }
    match &rt.redirect {
        // The target goes into a `Location` header.
        Some(r) if r.target.is_empty() || r.target.len() > MAX_TEXT || r.target.chars().any(char::is_control) => {
            return bad("invalid redirect");
        }
        Some(_) => {}
        None => match url::Url::parse(&rt.url) {
            Ok(u) if matches!(u.scheme(), "http" | "https") && u.host_str().is_some() && rt.url.len() <= MAX_TEXT => {}
            _ => return bad("invalid url"),
        },
    }
    rt.resolver = match rt.resolver.as_str() {
        NO_RESOLVER => NO_RESOLVER.into(),
        "" | "letsencrypt" => String::new(),
        r if r.starts_with("dns-") => String::new(),
        _ => return bad("unknown resolver"),
    };
    Ok(())
}

/// A host name, optionally with a leading `*.`.
fn valid_domain(d: &str) -> bool {
    let name = d.strip_prefix("*.").unwrap_or(d);
    !name.is_empty() && d.len() <= 253 && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::agent::wire::WireMiddleware;
    use crate::proxy::route::Redirect;

    fn route(name: &str) -> Route {
        Route {
            name: name.into(),
            domains: vec!["a.test".into()],
            url: "http://web:3000".into(),
            preserve_host: true,
            skip_tls_verify: false,
            ssl: false,
            force_https: false,
            hsts: false,
            compress: false,
            middlewares: Vec::new(),
            path_prefix: String::new(),
            strip_prefix: false,
            redirect: None,
            resolver: String::new(),
        }
    }

    fn one(rt: Route) -> Routes {
        Routes { routes: vec![rt], middlewares: BTreeMap::new() }
    }

    #[test]
    fn a_normal_route_is_accepted() {
        let (table, _) = build(one(route("web"))).unwrap();
        assert!(table.find(false, "a.test", "/").is_some());
    }

    #[allow(clippy::type_complexity)]
    #[test]
    fn hostile_fields_are_refused() {
        let cases: Vec<Box<dyn Fn(&mut Route)>> = vec![
            Box::new(|r| r.name = String::new()),
            Box::new(|r| r.name = "a`b".into()),
            Box::new(|r| r.domains = vec![]),
            Box::new(|r| r.domains = vec!["a b.test".into()]),
            Box::new(|r| r.domains = vec!["a`) || Host(`b".into()]),
            Box::new(|r| r.url = "file:///etc/passwd".into()),
            Box::new(|r| r.url = "not a url".into()),
            Box::new(|r| r.path_prefix = "api".into()),
            Box::new(|r| r.resolver = "other".into()),
            Box::new(|r| r.redirect = Some(Redirect { target: "https://x\r\nSet-Cookie: a=b".into(), permanent: true, preserve_path: false })),
            Box::new(|r| r.middlewares = vec!["ghost".into()]),
        ];
        for (i, f) in cases.iter().enumerate() {
            let mut rt = route("web");
            f(&mut rt);
            assert!(build(one(rt)).is_err(), "case {i} was accepted");
        }
        let two = Routes { routes: vec![route("x"), route("x")], middlewares: BTreeMap::new() };
        assert!(build(two).is_err(), "a repeated name");
    }

    #[test]
    fn dns_resolvers_fall_back_to_http_01() {
        let mut rt = route("web");
        rt.ssl = true;
        rt.resolver = "dns-cloudflare".into();
        let (table, saved) = build(one(rt)).unwrap();
        assert_eq!(saved.routes[0].resolver, "");
        assert_eq!(table.cert_requests, vec![CertRequest { resolver: "letsencrypt".into(), domains: vec!["a.test".into()] }]);
        let mut none = route("web");
        none.ssl = true;
        none.resolver = "-".into();
        assert!(build(one(none)).unwrap().0.cert_requests.is_empty());
    }

    #[test]
    fn the_deny_middleware_needs_no_entry_but_others_do() {
        let mut rt = route("web");
        rt.middlewares = vec![MW_DENY.into(), "acl-1-ip".into()];
        let mut r = one(rt);
        assert!(build(r.clone()).is_err());
        r.middlewares.insert("acl-1-ip".into(), WireMiddleware::IpAllow { ranges: vec!["10.0.0.0/8".into()] });
        assert!(build(r.clone()).is_ok());
        r.middlewares.insert("acl-1-ip".into(), WireMiddleware::IpAllow { ranges: vec!["10.0.0.0/99".into()] });
        assert!(build(r).is_err());
    }
}
