//! What the panel pushes to an agent in `PUT /routes`: the routes and the middlewares they name,
//! as JSON. Streams and custom certificates stay on the panel's own server.

use std::collections::BTreeMap;

use ipnet::IpNet;
use serde::{Deserialize, Serialize};

use crate::proxy::route::{Dynamic, Middleware, Route};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Routes {
    pub routes: Vec<Route>,
    pub middlewares: BTreeMap<String, WireMiddleware>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireMiddleware {
    IpAllow { ranges: Vec<String> },
    /// (user, bcrypt hash) pairs.
    BasicAuth { users: Vec<(String, String)> },
    Deny,
}

impl Routes {
    /// The routes with only the middlewares they name: one server never receives another's
    /// access-list hashes.
    pub fn from_plan(routes: &[Route], all: &BTreeMap<String, Middleware>) -> Routes {
        let middlewares = routes
            .iter()
            .flat_map(|r| &r.middlewares)
            .filter_map(|name| all.get(name).map(|m| (name.clone(), WireMiddleware::from(m))))
            .collect();
        Routes { routes: routes.to_vec(), middlewares }
    }

    /// What the agent's proxy loads. A range that does not parse is an error.
    pub fn into_dynamic(self) -> Result<Dynamic, String> {
        let mut middlewares = BTreeMap::new();
        for (name, m) in self.middlewares {
            let m = match m {
                WireMiddleware::IpAllow { ranges } => Middleware::IpAllow(
                    ranges
                        .iter()
                        .map(|r| r.parse::<IpNet>().map_err(|_| format!("middleware {name}: invalid range {r:?}")))
                        .collect::<Result<_, _>>()?,
                ),
                WireMiddleware::BasicAuth { users } => Middleware::BasicAuth(users),
                WireMiddleware::Deny => Middleware::Deny,
            };
            middlewares.insert(name, m);
        }
        Ok(Dynamic { routes: self.routes, middlewares, streams: Vec::new(), custom_certs: Vec::new() })
    }
}

impl From<&Middleware> for WireMiddleware {
    fn from(m: &Middleware) -> WireMiddleware {
        match m {
            Middleware::IpAllow(nets) => WireMiddleware::IpAllow { ranges: nets.iter().map(ToString::to_string).collect() },
            Middleware::BasicAuth(users) => WireMiddleware::BasicAuth { users: users.clone() },
            Middleware::Deny => WireMiddleware::Deny,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::route::Redirect;

    fn route(name: &str, mws: &[&str]) -> Route {
        Route {
            name: name.into(),
            domains: vec!["a.test".into(), "*.a.test".into()],
            url: "http://web:3000".into(),
            preserve_host: true,
            skip_tls_verify: true,
            ssl: true,
            force_https: true,
            hsts: true,
            compress: true,
            middlewares: mws.iter().map(|s| s.to_string()).collect(),
            path_prefix: "/api".into(),
            strip_prefix: true,
            redirect: None,
            resolver: "letsencrypt".into(),
        }
    }

    fn all() -> BTreeMap<String, Middleware> {
        BTreeMap::from([
            ("l1-ip".to_string(), Middleware::IpAllow(vec!["10.0.0.0/8".parse().unwrap(), "2001:db8::/32".parse().unwrap()])),
            ("l1-auth".to_string(), Middleware::BasicAuth(vec![("ana".into(), "$2y$05$hash".into())])),
            ("dockfly-deny".to_string(), Middleware::Deny),
            ("l2-ip".to_string(), Middleware::IpAllow(vec!["192.168.0.0/16".parse().unwrap()])),
        ])
    }

    #[test]
    fn routes_round_trip() {
        let mut redirect = route("r", &[]);
        redirect.redirect = Some(Redirect { target: "https://b.test".into(), permanent: true, preserve_path: true });
        let plan = [route("a", &["l1-ip", "l1-auth", "dockfly-deny"]), redirect];
        let wire = Routes::from_plan(&plan, &all());
        let json = serde_json::to_string(&wire).unwrap();
        let back: Routes = serde_json::from_str(&json).unwrap();
        assert_eq!(back, wire);
        let dynamic = back.into_dynamic().unwrap();
        assert_eq!(dynamic.routes, plan);
        assert_eq!(dynamic.middlewares["l1-ip"], all()["l1-ip"]);
        assert_eq!(dynamic.middlewares["l1-auth"], all()["l1-auth"]);
        assert_eq!(dynamic.middlewares["dockfly-deny"], Middleware::Deny);
        assert!(dynamic.streams.is_empty() && dynamic.custom_certs.is_empty());
    }

    #[test]
    fn from_plan_keeps_only_used_middlewares() {
        let wire = Routes::from_plan(&[route("a", &["l1-ip", "gone"])], &all());
        assert_eq!(wire.middlewares.keys().collect::<Vec<_>>(), ["l1-ip"]);
    }

    #[test]
    fn bad_cidr_is_an_error() {
        let wire = Routes {
            routes: vec![],
            middlewares: BTreeMap::from([("x".to_string(), WireMiddleware::IpAllow { ranges: vec!["10.0.0.0/99".into()] })]),
        };
        assert!(wire.into_dynamic().is_err());
    }
}
