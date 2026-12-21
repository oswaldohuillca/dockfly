//! Routing plan builder, ported whole from Go's `internal/routing`: from the configuration
//! (proxy hosts, sites, apps, redirects, streams, access lists and previews) it computes the
//! proxy routes and the static server's table. It is pure: the caller gathers a `Snapshot` and applies the `Plan`.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::path::PathBuf;

use ipnet::IpNet;
use serde::Deserialize;

use crate::pages::server::Route as StaticRoute;
use crate::proxy::route::{
    CustomCert, Dynamic, MW_DENY, Middleware, NO_RESOLVER, Redirect, Route, StreamSpec,
};
use crate::store::{
    AccessList, LOCATION_ACCESS_LIST, LOCATION_ACCESS_PUBLIC, ProxyHost, ProxyLocation,
    RedirectHost, Stream,
};

/// The route of the preview wildcard.
pub const PREVIEW_ROUTE_NAME: &str = "previews";

/// A static site, as far as routing cares.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Site {
    pub id: i64,
    pub name: String,
    pub domains: Vec<String>,
    pub ssl: bool,
    pub force_https: bool,
    pub hsts: bool,
    pub spa: bool,
    pub previews: bool,
    pub access_list_id: Option<i64>,
    pub locations: Vec<ProxyLocation>,
    pub active_deployment_id: Option<i64>,
}

/// An app, as far as routing cares.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct App {
    pub id: i64,
    pub port: i64,
    pub domains: Vec<String>,
    pub ssl: bool,
    pub force_https: bool,
    pub hsts: bool,
    pub access_list_id: Option<i64>,
    pub stopped: bool,
    pub server_id: Option<i64>,
    pub current: Option<AppCurrent>,
}

/// An app's current deployment.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AppCurrent {
    pub container: String,
}

/// The current deployment of a site's preview.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct PreviewDeployment {
    pub id: i64,
    pub preview: String,
}

/// The published branches of the sites that have previews on.
#[derive(Clone, Debug, Default)]
pub struct Previews {
    /// The preview domain ("" = previews disabled).
    pub domain: String,
    /// Protects every preview (on top of its site's own list).
    pub access_list_id: Option<i64>,
    /// The current deployment of each preview, keyed by site.
    pub by_site: BTreeMap<i64, Vec<PreviewDeployment>>,
}

/// Everything that affects routing.
pub struct Snapshot {
    pub hosts: Vec<ProxyHost>,
    pub sites: Vec<Site>,
    pub apps: Vec<App>,
    pub redirects: Vec<RedirectHost>,
    pub streams: Vec<Stream>,
    pub access_lists: Vec<AccessList>,
    pub previews: Previews,
    /// The user's own certificates.
    pub custom_certs: Vec<CustomCert>,
    /// The address of the internal static server.
    pub static_url: String,
    /// Where the deployments live: `<sites_dir>/<site>/<deployment>`.
    pub sites_dir: PathBuf,
    /// Picks the certificate for a set of domains (see `Route::resolver`).
    #[allow(clippy::type_complexity)]
    pub resolver: Box<dyn Fn(&[String]) -> String + Send + Sync>,
}

/// What to apply in the proxy and in the static server.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    /// This server's routes.
    pub dynamic: Dynamic,
    /// The app routes of each remote server (they use the same middlewares as `dynamic`).
    pub remote: BTreeMap<i64, Vec<Route>>,
    /// The static server's table, by domain.
    pub static_routes: HashMap<String, StaticRoute>,
}

/// The preview domain of a site, kept within the 63 characters a DNS label allows.
pub fn preview_host(domain: &str, site: &str, preview: &str) -> String {
    let room = 63 - site.len() as isize - 2;
    let mut preview = preview;
    if preview.len() as isize > room {
        preview = trim_dash(cut(preview, room.max(1) as usize));
    }
    let mut label = format!("{preview}--{site}");
    if label.len() > 63 {
        label = trim_dash(cut(&label, 63)).to_string();
    }
    format!("{label}.{domain}")
}

/// The first `n` bytes of `s`, backing off to a char boundary.
fn cut(s: &str, n: usize) -> &str {
    let mut n = n.min(s.len());
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

fn trim_dash(s: &str) -> &str {
    s.trim_end_matches('-')
}

/// The route of a redirect.
pub fn redirect_route_name(id: i64) -> String {
    format!("rd-{id}")
}

/// `host:port`, with brackets around an IPv6 host (Go's `net.JoinHostPort`).
fn join_host_port(host: &str, port: i64) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// The URL of a backend.
pub fn backend_url(scheme: &str, host: &str, port: i64) -> String {
    format!("{scheme}://{}", join_host_port(host, port))
}

/// Translates a proxy host. `None` if it is disabled.
pub fn proxy_host_route(h: &ProxyHost) -> Option<Route> {
    if !h.enabled || h.domains.is_empty() {
        return None;
    }
    Some(Route {
        name: format!("ph-{}", h.id),
        domains: h.domains.clone(),
        url: backend_url(&h.forward_scheme, &h.forward_host, h.forward_port),
        preserve_host: h.preserve_host,
        skip_tls_verify: h.forward_scheme == "https" && h.skip_tls_verify,
        ssl: h.ssl,
        force_https: h.force_https,
        hsts: h.hsts,
        ..Default::default()
    })
}

/// Translates a static site: they all point at the static server, which picks the site
/// by the Host header (hence it is preserved).
pub fn site_route(site: &Site, static_url: &str) -> Option<Route> {
    if site.domains.is_empty() {
        return None;
    }
    Some(Route {
        name: format!("site-{}", site.id),
        domains: site.domains.clone(),
        url: static_url.to_string(),
        preserve_host: true,
        ssl: site.ssl,
        force_https: site.force_https,
        hsts: site.hsts,
        compress: true,
        ..Default::default()
    })
}

/// Generates an access list's middlewares (allowed IPs and/or users) into `into`.
/// Returns their names, in order.
pub fn access_list_middlewares(
    id: i64,
    allow_ips: &[String],
    users: &BTreeMap<String, String>,
    into: &mut BTreeMap<String, Middleware>,
) -> Vec<String> {
    let mut names = Vec::new();
    let prefix = format!("acl-{id}");
    if !allow_ips.is_empty() {
        // An entry that parses as neither a CIDR nor an IP is skipped; an allow list left
        // empty denies everything, never opens.
        let nets = allow_ips
            .iter()
            .filter_map(|s| {
                s.parse::<IpNet>()
                    .ok()
                    .or_else(|| s.parse::<IpAddr>().ok().map(IpNet::from))
            })
            .collect();
        into.insert(format!("{prefix}-ip"), Middleware::IpAllow(nets));
        names.push(format!("{prefix}-ip"));
    }
    if !users.is_empty() {
        let list = users.iter().map(|(u, h)| (u.clone(), h.clone())).collect();
        into.insert(format!("{prefix}-auth"), Middleware::BasicAuth(list));
        names.push(format!("{prefix}-auth"));
    }
    names
}

/// Computes the plan.
pub fn build(s: &Snapshot) -> Plan {
    let mut b = Builder {
        snap: s,
        middlewares: BTreeMap::new(),
        acl: HashMap::new(),
    };
    for l in &s.access_lists {
        let users = l
            .users
            .iter()
            .map(|u| (u.username.clone(), u.password_hash.clone()))
            .collect();
        let names = access_list_middlewares(l.id, &l.allow_ips, &users, &mut b.middlewares);
        b.acl.insert(l.id, names);
    }
    let mut plan = Plan::default();
    let mut routes = Vec::new();

    for h in &s.hosts {
        let Some(rt) = proxy_host_route(h) else {
            continue;
        };
        routes.push(b.with_acl(rt.clone(), h.access_list_id));
        routes.extend(b.locations(&rt, &h.locations, h.access_list_id, h.skip_tls_verify));
    }

    // Apps that are deployed, running and have a port and domains go to their current
    // container (it changes on every deployment). Apps on remote servers go to their
    // server's proxy.
    for a in &s.apps {
        let Some(container) = a
            .current
            .as_ref()
            .map(|c| &c.container)
            .filter(|c| !c.is_empty())
        else {
            continue;
        };
        if a.stopped || a.port == 0 || a.domains.is_empty() {
            continue;
        }
        let rt = b.with_acl(
            Route {
                name: format!("app-{}", a.id),
                domains: a.domains.clone(),
                url: format!("http://{container}:{}", a.port),
                preserve_host: true,
                ssl: a.ssl,
                force_https: a.force_https,
                hsts: a.hsts,
                ..Default::default()
            },
            a.access_list_id,
        );
        match a.server_id {
            Some(server) => plan.remote.entry(server).or_default().push(rt),
            None => routes.push(rt),
        }
    }

    for rd in s.redirects.iter().filter(|rd| rd.enabled) {
        routes.push(Route {
            name: redirect_route_name(rd.id),
            domains: rd.domains.clone(),
            ssl: rd.ssl,
            redirect: Some(Redirect {
                target: rd.target.clone(),
                permanent: rd.permanent,
                preserve_path: rd.preserve_path,
            }),
            ..Default::default()
        });
    }

    for site in &s.sites {
        if let Some(mut rt) = site_route(site, &s.static_url) {
            routes.push(b.with_acl(rt.clone(), site.access_list_id));
            // A location's target is a backend, not the static server: let it compress if
            // it wants to (and leave text/event-stream alone).
            rt.compress = false;
            routes.extend(b.locations(&rt, &site.locations, site.access_list_id, false));
        }
        let served = site
            .active_deployment_id
            .map(|id| b.static_route(site, id))
            .unwrap_or_default();
        for d in &site.domains {
            plan.static_routes.insert(d.clone(), served.clone());
        }
    }
    routes.extend(b.previews(&mut plan.static_routes));

    // Every SSL route uses the certificate that fits it (user-provided, DNS or HTTP),
    // unless it already comes with one chosen.
    for rt in &mut routes {
        if rt.ssl && rt.resolver.is_empty() {
            rt.resolver = (s.resolver)(&rt.domains);
        }
    }

    let streams = s
        .streams
        .iter()
        .filter(|st| st.enabled)
        .filter_map(|st| {
            Some(StreamSpec {
                port: u16::try_from(st.listen_port).ok()?,
                protocol: st.protocol.clone(),
                name: format!("st-{}", st.id),
                address: join_host_port(&st.forward_host, st.forward_port),
            })
        })
        .collect();
    plan.dynamic = Dynamic {
        routes,
        middlewares: b.middlewares,
        streams,
        custom_certs: s.custom_certs.clone(),
    };
    plan
}

struct Builder<'a> {
    snap: &'a Snapshot,
    middlewares: BTreeMap<String, Middleware>,
    acl: HashMap<i64, Vec<String>>,
}

impl Builder<'_> {
    /// Applies the access list to a route. If the list no longer exists (it was deleted),
    /// deny everything instead of leaving the route public.
    fn with_acl(&self, mut rt: Route, id: Option<i64>) -> Route {
        if let Some(id) = id {
            rt.middlewares = self
                .acl
                .get(&id)
                .cloned()
                .unwrap_or_else(|| vec![MW_DENY.to_string()]);
        }
        rt
    }

    /// Chains several access lists on one route: the request must pass all of them. A
    /// deleted list denies everything; `None` is ignored; duplicates are skipped.
    fn chain_acl(&self, ids: &[Option<i64>]) -> Vec<String> {
        let mut mw: Vec<String> = Vec::new();
        for id in ids.iter().flatten() {
            let Some(names) = self.acl.get(id) else {
                return vec![MW_DENY.to_string()];
            };
            for name in names {
                if !mw.contains(name) {
                    mw.push(name.clone());
                }
            }
        }
        mw
    }

    /// Translates the locations of a proxy host or a site (`parent` already carries its
    /// name and domains). Each one is one more route on the same domain, limited to its
    /// prefix, with its own target and access; it beats the domain's route on priority.
    fn locations(
        &self,
        parent: &Route,
        locations: &[ProxyLocation],
        parent_acl: Option<i64>,
        skip_tls_verify: bool,
    ) -> Vec<Route> {
        locations
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let loc = Route {
                    name: format!("{}-loc{i}", parent.name),
                    path_prefix: l.path.clone(),
                    strip_prefix: l.strip_prefix,
                    url: backend_url(&l.forward_scheme, &l.forward_host, l.forward_port),
                    skip_tls_verify: l.forward_scheme == "https" && skip_tls_verify,
                    middlewares: Vec::new(),
                    ..parent.clone()
                };
                match l.access.as_str() {
                    LOCATION_ACCESS_PUBLIC => loc,
                    LOCATION_ACCESS_LIST => self.with_acl(loc, l.access_list_id),
                    _ => self.with_acl(loc, parent_acl),
                }
            })
            .collect()
    }

    /// What the static server needs to serve a site's deployment.
    fn static_route(&self, site: &Site, deployment: i64) -> StaticRoute {
        let site_dir = self.snap.sites_dir.join(site.id.to_string());
        StaticRoute {
            dir: Some(site_dir.join(deployment.to_string())),
            deployment_id: deployment,
            spa: site.spa,
        }
    }

    /// Adds each site's previews to the static table and returns their routes: the wildcard
    /// and, for sites with an access list, a per-host router carrying that list (it beats
    /// the wildcard on priority).
    fn previews(&self, table: &mut HashMap<String, StaticRoute>) -> Vec<Route> {
        let p = &self.snap.previews;
        if p.domain.is_empty() {
            return Vec::new();
        }
        let mut wildcard = self.with_acl(
            Route {
                name: PREVIEW_ROUTE_NAME.into(),
                domains: vec![format!("*.{}", p.domain)],
                url: self.snap.static_url.clone(),
                preserve_host: true,
                compress: true,
                ..Default::default()
            },
            p.access_list_id,
        );
        // With a wildcard certificate (DNS zone or user-provided), previews go over HTTPS.
        if !(self.snap.resolver)(&wildcard.domains).is_empty() {
            wildcard.ssl = true;
            wildcard.force_https = true;
        }
        let ssl = wildcard.ssl;
        let mut routes = vec![wildcard];
        for site in self.snap.sites.iter().filter(|s| s.previews) {
            for d in p.by_site.get(&site.id).into_iter().flatten() {
                let host = preview_host(&p.domain, &site.name, &d.preview);
                table
                    .entry(host.clone())
                    .or_insert_with(|| self.static_route(site, d.id));
                if site.access_list_id.is_none() {
                    continue;
                }
                // The per-host router beats the wildcard on priority, so it repeats the
                // global preview gate on top of the site's one; otherwise the site's
                // credentials would bypass the global list.
                routes.push(Route {
                    name: format!("preview-{}-{host}", site.id),
                    domains: vec![host],
                    url: self.snap.static_url.clone(),
                    preserve_host: true,
                    compress: true,
                    ssl,
                    force_https: ssl,
                    middlewares: self.chain_acl(&[p.access_list_id, site.access_list_id]),
                    // The wildcard already has the certificate.
                    resolver: if ssl {
                        NO_RESOLVER.into()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                });
            }
        }
        routes
    }
}

/// Counts how many things use each access list: proxy hosts, sites, apps and their
/// locations, plus the preview list. It also counts what is not published right now
/// (a stopped app still uses its list).
pub fn access_list_usage(s: &Snapshot) -> HashMap<i64, usize> {
    let mut used = HashMap::new();
    let mut add = |id: Option<i64>| {
        if let Some(id) = id {
            *used.entry(id).or_default() += 1;
        }
    };
    let locations = |ls: &[ProxyLocation], add: &mut dyn FnMut(Option<i64>)| {
        for l in ls.iter().filter(|l| l.access == LOCATION_ACCESS_LIST) {
            add(l.access_list_id);
        }
    };
    for h in &s.hosts {
        add(h.access_list_id);
        locations(&h.locations, &mut add);
    }
    for site in &s.sites {
        add(site.access_list_id);
        locations(&site.locations, &mut add);
    }
    for a in &s.apps {
        add(a.access_list_id);
    }
    add(s.previews.access_list_id);
    used
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::route::{MW_DENY, NO_RESOLVER, dns_resolver};
    use crate::store::{
        AccessList, LOCATION_ACCESS_LIST, LOCATION_ACCESS_PUBLIC, ProxyHost, ProxyLocation,
    };

    fn list(n: i64) -> AccessList {
        AccessList {
            id: n,
            allow_ips: vec!["10.0.0.0/8".into()],
            ..Default::default()
        }
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// A snapshot with nothing published and no special certificates.
    fn base() -> Snapshot {
        Snapshot {
            hosts: vec![],
            sites: vec![],
            apps: vec![],
            redirects: vec![],
            streams: vec![],
            access_lists: vec![],
            previews: Previews::default(),
            custom_certs: vec![],
            static_url: "http://127.0.0.1:8099".into(),
            sites_dir: "/sites".into(),
            resolver: Box::new(|_| String::new()),
        }
    }

    fn route<'a>(p: &'a Plan, name: &str) -> &'a Route {
        p.dynamic
            .routes
            .iter()
            .find(|r| r.name == name)
            .unwrap_or_else(|| panic!("no route {name} in {:?}", names(p)))
    }

    fn names(p: &Plan) -> Vec<&str> {
        p.dynamic.routes.iter().map(|r| r.name.as_str()).collect()
    }

    fn app(id: i64, domain: &str, container: Option<&str>) -> App {
        App {
            id,
            port: 80,
            domains: strs(&[domain]),
            current: container.map(|c| AppCurrent {
                container: c.into(),
            }),
            ..Default::default()
        }
    }

    // Everything a list protects in the plan counts as a use of that list; otherwise a
    // list in use could be deleted and its route would start denying everything.
    #[test]
    fn every_protected_route_counts_as_usage() {
        let mut s = base();
        s.access_lists = (1..=7).map(list).collect();
        s.hosts = vec![ProxyHost {
            id: 1,
            enabled: true,
            domains: strs(&["h.test"]),
            forward_scheme: "http".into(),
            forward_host: "x".into(),
            forward_port: 80,
            access_list_id: Some(1),
            locations: vec![ProxyLocation {
                path: "/api".into(),
                forward_scheme: "http".into(),
                forward_host: "api".into(),
                forward_port: 80,
                access: LOCATION_ACCESS_LIST.into(),
                access_list_id: Some(2),
                ..Default::default()
            }],
            ..Default::default()
        }];
        s.sites = vec![Site {
            id: 1,
            name: "web".into(),
            domains: strs(&["web.test"]),
            access_list_id: Some(3),
            previews: true,
            locations: vec![ProxyLocation {
                path: "/api".into(),
                forward_scheme: "http".into(),
                forward_host: "api".into(),
                forward_port: 80,
                access: LOCATION_ACCESS_LIST.into(),
                access_list_id: Some(4),
                ..Default::default()
            }],
            ..Default::default()
        }];
        s.apps = vec![App {
            access_list_id: Some(5),
            ..app(1, "app.test", Some("c"))
        }];
        s.previews = Previews {
            domain: "pv.test".into(),
            access_list_id: Some(6),
            by_site: BTreeMap::from([(
                1,
                vec![PreviewDeployment {
                    id: 9,
                    preview: "rama".into(),
                }],
            )]),
        };

        let plan = build(&s);
        let used = access_list_usage(&s);
        let mut protected = std::collections::BTreeSet::new();
        for r in &plan.dynamic.routes {
            for mw in &r.middlewares {
                if let Some(n) = mw.strip_prefix("acl-") {
                    protected.insert(n.split('-').next().unwrap().parse::<i64>().unwrap());
                }
            }
        }
        assert_eq!(protected.len(), 6, "lists on the routes: {protected:?}");
        for v in &protected {
            assert!(
                used.get(v).copied().unwrap_or(0) > 0,
                "list {v} protects a route but does not count as used: {used:?}"
            );
        }
        assert_eq!(used.get(&7), None, "nobody uses list 7: {used:?}");
    }

    // A deleted list does not leave the route public: it denies it.
    #[test]
    fn missing_access_list_denies() {
        let mut s = base();
        s.sites = vec![Site {
            id: 1,
            domains: strs(&["web.test"]),
            access_list_id: Some(42),
            ..Default::default()
        }];
        assert_eq!(route(&build(&s), "site-1").middlewares, strs(&[MW_DENY]));
    }

    // The previews of a protected site use the wildcard certificate, not a per-host one.
    #[test]
    fn protected_preview_uses_wildcard_certificate() {
        let mut s = base();
        s.resolver = Box::new(|_| dns_resolver("cloudflare"));
        s.access_lists = vec![list(1)];
        s.sites = vec![Site {
            id: 1,
            name: "web".into(),
            domains: strs(&["web.test"]),
            access_list_id: Some(1),
            previews: true,
            ..Default::default()
        }];
        s.previews = Previews {
            domain: "pv.test".into(),
            by_site: BTreeMap::from([(
                1,
                vec![PreviewDeployment {
                    id: 9,
                    preview: "rama".into(),
                }],
            )]),
            ..Default::default()
        };
        let plan = build(&s);

        let w = route(&plan, PREVIEW_ROUTE_NAME);
        assert!(
            w.ssl && w.resolver == dns_resolver("cloudflare"),
            "wildcard: {w:?}"
        );
        let p = route(&plan, "preview-1-rama--web.pv.test");
        assert!(
            p.ssl && p.resolver == NO_RESOLVER && p.middlewares == strs(&["acl-1-ip"]),
            "protected preview: {p:?}"
        );
        assert_eq!(plan.static_routes["rama--web.pv.test"], served("/sites/1/9", 9));
    }

    // With a global preview access list, the per-host router of a site with its own list
    // requires both (otherwise the site's credentials would bypass the global gate).
    #[test]
    fn preview_chains_global_and_site_acl() {
        let mut s = base();
        s.access_lists = vec![list(1), list(6)];
        s.sites = vec![Site {
            id: 1,
            name: "web".into(),
            domains: strs(&["web.test"]),
            access_list_id: Some(1),
            previews: true,
            ..Default::default()
        }];
        s.previews = Previews {
            domain: "pv.test".into(),
            access_list_id: Some(6),
            by_site: BTreeMap::from([(
                1,
                vec![PreviewDeployment {
                    id: 9,
                    preview: "rama".into(),
                }],
            )]),
        };
        let plan = build(&s);
        assert_eq!(
            route(&plan, PREVIEW_ROUTE_NAME).middlewares,
            strs(&["acl-6-ip"]),
            "the wildcard uses the global list"
        );
        assert_eq!(
            route(&plan, "preview-1-rama--web.pv.test").middlewares,
            strs(&["acl-6-ip", "acl-1-ip"]),
            "the per-host router requires global + site"
        );
    }

    // Apps on a remote server go to its proxy, not to this server's; stopped or
    // undeployed ones are not published.
    #[test]
    fn apps_remote_and_stopped() {
        let mut s = base();
        s.apps = vec![
            app(1, "a.test", Some("a")),
            App {
                server_id: Some(7),
                ..app(2, "b.test", Some("b"))
            },
            App {
                stopped: true,
                ..app(3, "c.test", Some("c"))
            },
            app(4, "d.test", None),
        ];
        let plan = build(&s);
        assert_eq!(names(&plan), ["app-1"]);
        let r = &plan.remote[&7];
        assert!(
            r.len() == 1 && r[0].name == "app-2" && r[0].url == "http://b:80",
            "remote routes: {:?}",
            plan.remote
        );
    }

    // A site's locations go to its backend, without the site's compression.
    #[test]
    fn site_locations() {
        let mut s = base();
        s.sites = vec![Site {
            id: 1,
            domains: strs(&["web.test"]),
            locations: vec![ProxyLocation {
                path: "/api".into(),
                strip_prefix: true,
                forward_scheme: "http".into(),
                forward_host: "api".into(),
                forward_port: 3000,
                access: LOCATION_ACCESS_PUBLIC.into(),
                ..Default::default()
            }],
            ..Default::default()
        }];
        let plan = build(&s);
        let loc = route(&plan, "site-1-loc0");
        assert!(
            loc.path_prefix == "/api"
                && loc.strip_prefix
                && loc.url == "http://api:3000"
                && !loc.compress
                && loc.middlewares.is_empty(),
            "location: {loc:?}"
        );
    }

    fn served(dir: &str, deployment_id: i64) -> StaticRoute {
        StaticRoute {
            dir: Some(dir.into()),
            deployment_id,
            spa: false,
        }
    }

    // Every domain of a site (wildcards included) serves its active deployment; a site
    // without one is known to the static server, with nothing to serve.
    #[test]
    fn static_routes_of_sites() {
        let mut s = base();
        s.sites = vec![
            Site {
                id: 1,
                domains: strs(&["web.test", "*.web.test"]),
                spa: true,
                active_deployment_id: Some(7),
                ..Default::default()
            },
            Site {
                id: 2,
                domains: strs(&["empty.test"]),
                spa: true,
                ..Default::default()
            },
        ];
        let web = StaticRoute {
            spa: true,
            ..served("/sites/1/7", 7)
        };
        assert_eq!(
            build(&s).static_routes,
            HashMap::from([
                ("web.test".into(), web.clone()),
                ("*.web.test".into(), web),
                ("empty.test".into(), StaticRoute::default()),
            ])
        );
    }

    // The storage writes the deployments where the static server looks for them.
    #[test]
    fn static_routes_use_the_storage_layout() {
        let mut s = base();
        s.sites = vec![Site {
            id: 12,
            domains: strs(&["web.test"]),
            active_deployment_id: Some(34),
            ..Default::default()
        }];
        let storage = crate::pages::Storage::new(s.sites_dir.clone(), crate::pages::DEFAULT_LIMITS);
        assert_eq!(
            build(&s).static_routes["web.test"].dir,
            Some(storage.deployment_dir(12, 34))
        );
    }

    // Previews are served from their own deployment with their site's SPA setting, only for
    // sites that have them on, and never instead of a site's own domain.
    #[test]
    fn static_routes_of_previews() {
        let preview = |id, name: &str| PreviewDeployment {
            id,
            preview: name.into(),
        };
        let mut s = base();
        s.sites = vec![
            Site {
                id: 1,
                name: "web".into(),
                domains: strs(&["web.test"]),
                spa: true,
                previews: true,
                active_deployment_id: Some(7),
                ..Default::default()
            },
            Site {
                id: 2,
                name: "other".into(),
                domains: strs(&["taken--web.pv.test"]),
                active_deployment_id: Some(8),
                ..Default::default()
            },
        ];
        s.previews = Previews {
            domain: "pv.test".into(),
            by_site: BTreeMap::from([
                (1, vec![preview(9, "rama"), preview(10, "taken")]),
                (2, vec![preview(11, "off")]),
            ]),
            ..Default::default()
        };
        let spa = |r| StaticRoute { spa: true, ..r };
        let web = ("web.test".to_string(), spa(served("/sites/1/7", 7)));
        let taken = ("taken--web.pv.test".to_string(), served("/sites/2/8", 8));
        assert_eq!(
            build(&s).static_routes,
            HashMap::from([
                web.clone(),
                taken.clone(),
                ("rama--web.pv.test".into(), spa(served("/sites/1/9", 9))),
            ])
        );
        s.previews.domain.clear();
        assert_eq!(build(&s).static_routes, HashMap::from([web, taken]));
    }

    #[test]
    fn preview_host_fits_a_dns_label() {
        assert_eq!(
            preview_host("previews.test", "web", "feature-x"),
            "feature-x--web.previews.test"
        );
        // The label never goes over 63 characters, even if the site has a long name.
        let h = preview_host("p.test", &"s".repeat(60), &"b".repeat(40));
        let label = h.strip_suffix(".p.test").unwrap();
        assert!(
            label.len() <= 63 && !label.ends_with('-'),
            "label of {} characters: {label}",
            label.len()
        );
    }
}
