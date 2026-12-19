//! The route table the proxy matches requests against: `Dynamic` compiled into one router
//! list per entrypoint, with the rules, priorities and middleware order Go's
//! `traefik.BuildDynamic` gave Traefik.

use std::sync::Arc;

use ipnet::IpNet;

pub use super::route::CertRequest;
use super::route::{CERT_RESOLVER, Dynamic, Middleware, NO_RESOLVER, Redirect};

/// One middleware of a router, applied in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    IpAllow(Vec<IpNet>),
    /// (user, bcrypt hash) pairs.
    BasicAuth(Vec<(String, String)>),
    /// 403 for everyone: the access list no longer exists.
    Deny,
    StripPrefix(String),
    Redirect(Redirect),
    RedirectHttps,
    Compress,
    Hsts,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Upstream {
    pub scheme: String,
    /// IPv6 hosts keep their brackets.
    pub host: String,
    pub port: u16,
    /// Send the client's Host (Traefik's `passHostHeader`).
    pub pass_host: bool,
    /// Verify the upstream's TLS certificate.
    pub verify: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Router {
    pub name: String,
    /// Traefik's rule text, kept for logs and parity checks.
    pub rule: String,
    pub priority: usize,
    /// Lowercase domains; `*.x` covers one label.
    pub hosts: Vec<String>,
    pub path_prefix: String,
    pub steps: Vec<Step>,
    /// `None` for redirects.
    pub upstream: Option<Upstream>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RouteTable {
    /// The plain HTTP entrypoint's routers, highest priority first.
    pub web: Vec<Arc<Router>>,
    /// The HTTPS entrypoint's routers, highest priority first.
    pub secure: Vec<Arc<Router>>,
    pub cert_requests: Vec<CertRequest>,
}

impl RouteTable {
    /// Compiles the routes, router by router as Go's `BuildDynamic` does.
    pub fn build(d: &Dynamic) -> RouteTable {
        let mut t = RouteTable::default();
        for rt in &d.routes {
            let wildcard = rt.domains.iter().any(|d| d.starts_with("*."));
            let mut rule = host_rule(&rt.domains);
            if !rt.path_prefix.is_empty() {
                rule = format!("({rule}) && PathPrefix(`{}`)", rt.path_prefix);
            }
            // As Traefik does by default, the longer the rule the higher the priority (a
            // location beats its host, /api/v2 beats /api). Wildcards always stay below
            // (≤ 202: paths are 200 characters at most) the concrete hosts (≥ 1000).
            let priority = match (wildcard, rt.path_prefix.is_empty()) {
                (false, _) => 1000 + rule.len(),
                (true, true) => 1,
                (true, false) => 2 + rt.path_prefix.len(),
            };

            // Access control comes first: there is no point in compressing a response
            // that is going to be denied.
            let mut common: Vec<Step> = rt
                .middlewares
                .iter()
                .map(|name| match d.middlewares.get(name) {
                    Some(Middleware::IpAllow(nets)) => Step::IpAllow(nets.clone()),
                    Some(Middleware::BasicAuth(users)) => Step::BasicAuth(users.clone()),
                    // `MW_DENY` is never in the map, and neither is a list that is gone.
                    Some(Middleware::Deny) | None => Step::Deny,
                })
                .collect();
            if !rt.path_prefix.is_empty() && rt.strip_prefix {
                common.push(Step::StripPrefix(rt.path_prefix.clone()));
            }
            let mut force_https = rt.force_https;
            let upstream = match &rt.redirect {
                Some(r) => {
                    common.push(Step::Redirect(r.clone()));
                    force_https = false; // the redirect already decides the target
                    None
                }
                None => upstream(&rt.url, rt.preserve_host, !rt.skip_tls_verify),
            };
            if rt.compress {
                common.push(Step::Compress);
            }

            let hosts: Vec<String> = rt.domains.iter().map(|d| d.to_ascii_lowercase()).collect();
            let router = |name: String, steps: Vec<Step>| {
                Arc::new(Router {
                    name,
                    rule: rule.clone(),
                    priority,
                    hosts: hosts.clone(),
                    path_prefix: rt.path_prefix.clone(),
                    steps,
                    upstream: upstream.clone(),
                })
            };

            let mut web_steps = common.clone();
            if rt.ssl {
                let mut secure_steps = common;
                if rt.hsts {
                    secure_steps.push(Step::Hsts);
                }
                t.secure
                    .push(router(format!("{}-secure", rt.name), secure_steps));
                if force_https {
                    // When redirecting, compressing makes no sense.
                    web_steps = vec![Step::RedirectHttps];
                }
                let resolver = match rt.resolver.as_str() {
                    NO_RESOLVER => None,
                    "" => Some(CERT_RESOLVER),
                    r => Some(r),
                };
                if let Some(resolver) = resolver {
                    let req = CertRequest {
                        resolver: resolver.to_string(),
                        domains: rt.domains.clone(),
                    };
                    if !t.cert_requests.contains(&req) {
                        t.cert_requests.push(req);
                    }
                }
            }
            t.web.push(router(rt.name.clone(), web_steps));
        }
        for list in [&mut t.web, &mut t.secure] {
            list.sort_by(|a, b| {
                b.priority
                    .cmp(&a.priority)
                    .then_with(|| a.name.cmp(&b.name))
            });
        }
        t
    }

    /// The router for a request, as Traefik picks it: the highest-priority router of the
    /// entrypoint whose host and path prefix match. `host` may carry a `:port`.
    pub fn find(&self, secure: bool, host: &str, path: &str) -> Option<Arc<Router>> {
        let host = canonical_host(host);
        let list = if secure { &self.secure } else { &self.web };
        list.iter()
            .find(|r| {
                path.starts_with(&r.path_prefix) && r.hosts.iter().any(|p| host_matches(p, &host))
            })
            .cloned()
    }
}

/// Lowercase, without the port.
fn canonical_host(host: &str) -> String {
    let host = match host.rsplit_once(':') {
        Some((name, port))
            if !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && !name.ends_with(':') =>
        {
            name
        }
        _ => host,
    };
    host.to_ascii_lowercase()
}

fn host_matches(pattern: &str, host: &str) -> bool {
    match pattern.strip_prefix("*.") {
        // HostRegexp(`^[a-z0-9-]+\.rest$`): exactly one label.
        Some(rest) => host
            .strip_suffix(rest)
            .and_then(|l| l.strip_suffix('.'))
            .is_some_and(|l| {
                !l.is_empty()
                    && l.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            }),
        // Traefik's Host matcher tolerates a trailing dot on the request.
        None => host == pattern || host.strip_suffix('.') == Some(pattern),
    }
}

fn host_rule(domains: &[String]) -> String {
    domains
        .iter()
        .map(|d| match d.strip_prefix("*.") {
            // A wildcard covers a single level, as certificates do.
            Some(rest) => format!("HostRegexp(`^[a-z0-9-]+\\.{}$`)", rest.replace('.', r"\.")),
            None => format!("Host(`{d}`)"),
        })
        .collect::<Vec<_>>()
        .join(" || ")
}

/// The backend of a route URL. `None` if the URL has no host or port.
fn upstream(url: &str, pass_host: bool, verify: bool) -> Option<Upstream> {
    let u = url::Url::parse(url).ok()?;
    Some(Upstream {
        scheme: u.scheme().to_string(),
        host: u.host_str()?.to_string(),
        port: u.port_or_known_default()?,
        pass_host,
        verify,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::proxy::route::{MW_DENY, Route, dns_resolver};
    use crate::routing::{access_list_middlewares, proxy_host_route, site_route};
    use crate::store::ProxyHost;

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn table(routes: Vec<Route>) -> RouteTable {
        RouteTable::build(&Dynamic {
            routes,
            ..Default::default()
        })
    }

    fn router(t: &RouteTable, secure: bool, name: &str) -> Option<Arc<Router>> {
        let list = if secure { &t.secure } else { &t.web };
        list.iter().find(|r| r.name == name).cloned()
    }

    fn host(id: i64, domain: &str, scheme: &str, fwd: &str, port: i64) -> ProxyHost {
        ProxyHost {
            id,
            domains: strs(&[domain]),
            forward_scheme: scheme.into(),
            forward_host: fwd.into(),
            forward_port: port,
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn build_dynamic() {
        let hosts = [
            ProxyHost {
                domains: strs(&["a.com", "www.a.com"]),
                preserve_host: true,
                ssl: true,
                force_https: true,
                hsts: true,
                ..host(1, "", "http", "web", 3000)
            },
            ProxyHost {
                skip_tls_verify: true,
                ..host(2, "b.com", "https", "10.0.0.5", 8443)
            },
            ProxyHost {
                enabled: false,
                ..host(3, "off.com", "http", "x", 80)
            },
            host(4, "v6.com", "http", "fd00::1", 80),
        ];
        let t = table(hosts.iter().filter_map(proxy_host_route).collect());

        assert!(
            router(&t, false, "ph-3").is_none(),
            "a disabled host must not generate routers"
        );

        let r1 = router(&t, false, "ph-1").unwrap();
        assert_eq!(r1.rule, "Host(`a.com`) || Host(`www.a.com`)");
        assert_eq!(
            r1.steps,
            [Step::RedirectHttps],
            "the HTTP router must only redirect to HTTPS"
        );
        let sec = router(&t, true, "ph-1-secure").unwrap();
        let up = sec.upstream.as_ref().unwrap();
        assert_eq!(
            format!("{}://{}:{}", up.scheme, up.host, up.port),
            "http://web:3000"
        );
        assert!(sec.steps.contains(&Step::Hsts));
        assert!(t.cert_requests.contains(&CertRequest {
            resolver: CERT_RESOLVER.into(),
            domains: strs(&["a.com", "www.a.com"])
        }));

        assert!(
            router(&t, true, "ph-2-secure").is_none(),
            "without SSL there must be no secure router"
        );
        let up2 = router(&t, false, "ph-2").unwrap().upstream.clone().unwrap();
        assert!(
            !up2.pass_host,
            "without preserve_host the upstream's Host is sent"
        );
        assert!(!up2.verify, "skip_tls_verify must not verify the upstream");

        assert_eq!(
            router(&t, false, "ph-4")
                .unwrap()
                .upstream
                .as_ref()
                .unwrap()
                .host,
            "[fd00::1]"
        );
    }

    #[test]
    fn site_route_compresses_and_preserves_host() {
        let site = crate::routing::Site {
            id: 3,
            domains: strs(&["web.com"]),
            ssl: true,
            force_https: true,
            ..Default::default()
        };
        let rt =
            site_route(&site, "http://127.0.0.1:8099").expect("a site with domains has a route");
        let t = table(vec![rt]);
        let secure = router(&t, true, "site-3-secure").unwrap();
        assert_eq!(
            secure.steps.first(),
            Some(&Step::Compress),
            "sites must be compressed"
        );
        assert!(
            secure.upstream.as_ref().unwrap().pass_host,
            "the static server needs the original Host"
        );
        assert_eq!(
            router(&t, false, "site-3").unwrap().steps,
            [Step::RedirectHttps],
            "the HTTP router only redirects"
        );
        assert!(
            site_route(
                &crate::routing::Site {
                    id: 4,
                    ..Default::default()
                },
                "x"
            )
            .is_none()
        );
    }

    #[test]
    fn access_list_order() {
        let mut mws = BTreeMap::new();
        let users = BTreeMap::from([("oswa".to_string(), "$2a$10$x".to_string())]);
        let names = access_list_middlewares(4, &strs(&["10.0.0.0/8"]), &users, &mut mws);
        assert_eq!(names, ["acl-4-ip", "acl-4-auth"]);
        let rt = Route {
            name: "ph-1".into(),
            domains: strs(&["a.com"]),
            url: "http://x".into(),
            ssl: true,
            force_https: true,
            compress: true,
            middlewares: names,
            ..Default::default()
        };
        let t = RouteTable::build(&Dynamic {
            routes: vec![rt],
            middlewares: mws,
            ..Default::default()
        });
        let steps = &router(&t, true, "ph-1-secure").unwrap().steps;
        assert_eq!(
            steps,
            &[
                Step::IpAllow(vec!["10.0.0.0/8".parse().unwrap()]),
                Step::BasicAuth(vec![("oswa".into(), "$2a$10$x".into())]),
                Step::Compress
            ],
            "access must be checked before compressing"
        );
    }

    #[test]
    fn missing_middleware_denies() {
        let rt = Route {
            name: "ph-1".into(),
            domains: strs(&["a.com"]),
            url: "http://x".into(),
            middlewares: strs(&[MW_DENY]),
            ..Default::default()
        };
        assert_eq!(
            router(&table(vec![rt]), false, "ph-1").unwrap().steps,
            [Step::Deny]
        );
    }

    #[test]
    fn redirect_route() {
        let redirect = Redirect {
            target: "https://new.com".into(),
            permanent: true,
            preserve_path: true,
        };
        let rt = Route {
            name: "rd-1".into(),
            domains: strs(&["old.com"]),
            ssl: true,
            force_https: true,
            redirect: Some(redirect.clone()),
            ..Default::default()
        };
        let t = table(vec![rt]);
        for (secure, name) in [(false, "rd-1"), (true, "rd-1-secure")] {
            let r = router(&t, secure, name).unwrap();
            assert_eq!(
                r.steps.last(),
                Some(&Step::Redirect(redirect.clone())),
                "{name} must redirect"
            );
            assert!(r.upstream.is_none(), "{name} has no backend");
        }
    }

    #[test]
    fn strip_prefix_follows_the_access_list() {
        let rt = Route {
            name: "ph-1-loc0".into(),
            domains: strs(&["a.com"]),
            url: "http://x".into(),
            path_prefix: "/api".into(),
            strip_prefix: true,
            compress: true,
            middlewares: strs(&[MW_DENY]),
            ..Default::default()
        };
        let r = router(&table(vec![rt]), false, "ph-1-loc0").unwrap();
        assert_eq!(r.rule, "(Host(`a.com`)) && PathPrefix(`/api`)");
        assert_eq!(
            r.steps,
            [Step::Deny, Step::StripPrefix("/api".into()), Step::Compress]
        );
    }

    #[test]
    fn wildcard_and_resolvers() {
        let t = table(vec![
            Route {
                name: "wildcard".into(),
                domains: strs(&["*.example.com", "example.com"]),
                url: "http://x".into(),
                ssl: true,
                resolver: dns_resolver("cloudflare"),
                ..Default::default()
            },
            Route {
                name: "concrete".into(),
                domains: strs(&["app.example.com"]),
                url: "http://y".into(),
                ssl: true,
                resolver: NO_RESOLVER.into(),
                ..Default::default()
            },
        ]);
        let w = router(&t, true, "wildcard-secure").unwrap();
        assert_eq!(
            w.rule,
            r"HostRegexp(`^[a-z0-9-]+\.example\.com$`) || Host(`example.com`)"
        );
        assert_eq!(
            w.priority, 1,
            "the wildcard must not swallow the concrete hosts"
        );
        assert_eq!(
            t.cert_requests,
            [CertRequest {
                resolver: "dns-cloudflare".into(),
                domains: strs(&["*.example.com", "example.com"])
            }],
            "a custom certificate asks nothing of Let's Encrypt"
        );
    }

    // A long location of a wildcard does not beat the domain's concrete host.
    #[test]
    fn wildcard_location_below_concrete_host() {
        let t = table(vec![
            Route {
                name: "wildcard".into(),
                domains: strs(&["*.example.com"]),
                url: "http://x".into(),
                path_prefix: "/api/v1/internal-service".into(),
                ..Default::default()
            },
            Route {
                name: "concrete".into(),
                domains: strs(&["app.example.com"]),
                url: "http://y".into(),
                ..Default::default()
            },
            Route {
                name: "concrete-loc".into(),
                domains: strs(&["app.example.com"]),
                url: "http://z".into(),
                path_prefix: "/api".into(),
                ..Default::default()
            },
        ]);
        let prio = |name| router(&t, false, name).unwrap().priority;
        assert!(prio("wildcard") < prio("concrete"));
        assert!(prio("concrete-loc") > prio("concrete"));
        let order: Vec<_> = t.web.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            order,
            ["concrete-loc", "concrete", "wildcard"],
            "routers sorted by priority, highest first"
        );
    }

    #[test]
    fn find_matches_like_traefik() {
        let t = table(vec![
            Route {
                name: "app".into(),
                domains: strs(&["app.test"]),
                url: "http://a".into(),
                ..Default::default()
            },
            Route {
                name: "app-api".into(),
                domains: strs(&["app.test"]),
                url: "http://b".into(),
                path_prefix: "/api".into(),
                ..Default::default()
            },
            Route {
                name: "app-api2".into(),
                domains: strs(&["app.test"]),
                url: "http://c".into(),
                path_prefix: "/api/v2".into(),
                ..Default::default()
            },
            Route {
                name: "wild".into(),
                domains: strs(&["*.wild.test"]),
                url: "http://w".into(),
                ..Default::default()
            },
            Route {
                name: "v6".into(),
                domains: strs(&["[::1]"]),
                url: "http://v".into(),
                ..Default::default()
            },
        ]);
        let found = |host, path| t.find(false, host, path).map(|r| r.name.clone());
        assert_eq!(
            found("APP.test:8080", "/"),
            Some("app".into()),
            "case-insensitive, port ignored"
        );
        assert_eq!(
            found("app.test.", "/"),
            Some("app".into()),
            "a trailing dot is tolerated"
        );
        assert_eq!(found("app.test", "/api/x"), Some("app-api".into()));
        assert_eq!(
            found("app.test", "/api/v2x"),
            Some("app-api2".into()),
            "the longest matching prefix wins"
        );
        assert_eq!(found("x.wild.test", "/"), Some("wild".into()));
        assert_eq!(found("X.Wild.Test:443", "/"), Some("wild".into()));
        assert_eq!(
            found("a.b.wild.test", "/"),
            None,
            "a wildcard covers one level"
        );
        assert_eq!(found("wild.test", "/"), None);
        assert_eq!(found("[::1]:80", "/"), Some("v6".into()));
        assert_eq!(found("other.test", "/"), None);
        assert!(
            t.find(true, "app.test", "/").is_none(),
            "no SSL, no secure router"
        );
    }

    #[test]
    fn cert_requests() {
        let rt = Route {
            name: "ph-1".into(),
            domains: strs(&["a.com"]),
            url: "http://x".into(),
            ssl: true,
            ..Default::default()
        };
        let loc = Route {
            name: "ph-1-loc0".into(),
            path_prefix: "/api".into(),
            ..rt.clone()
        };
        let t = table(vec![rt, loc]);
        assert_eq!(
            t.cert_requests,
            [CertRequest {
                resolver: CERT_RESOLVER.into(),
                domains: strs(&["a.com"])
            }]
        );
    }
}
