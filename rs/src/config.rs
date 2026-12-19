use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use ipnet::IpNet;

#[derive(Debug)]
pub struct Config {
    pub data_dir: PathBuf,
    pub database_path: PathBuf,
    pub listen: SocketAddr,
    pub trusted_proxies: Vec<IpNet>,
    /// The raw `DOCKFLY_LISTEN` (the panel's address as the user wrote it).
    pub listen_addr: String,
    pub http_addr: String,
    pub https_addr: String,
    pub acme_email: String,
    pub acme_staging: bool,
    /// `false` in development (`DOCKFLY_PROXY=off`): no listeners, no ACME.
    pub proxy: bool,
    /// Where the proxy reaches the static-site server.
    pub static_addr: String,
}

impl Default for Config {
    /// Go's defaults.
    fn default() -> Self {
        Config {
            data_dir: "/data".into(),
            database_path: "/data/dockfly.db".into(),
            listen: SocketAddr::from(([0, 0, 0, 0], 81)),
            trusted_proxies: Vec::new(),
            listen_addr: ":81".into(),
            http_addr: ":80".into(),
            https_addr: ":443".into(),
            acme_email: String::new(),
            acme_staging: false,
            proxy: true,
            static_addr: "127.0.0.1:8099".into(),
        }
    }
}

impl Config {
    pub fn from_env() -> Result<Config> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Config> {
        // Like the Go `env`: an empty value counts as unset.
        let var = |k: &str| get(k).filter(|v| !v.is_empty());

        let mut c = Config::default();
        let data_dir = PathBuf::from(var("DOCKFLY_DATA_DIR").unwrap_or_else(|| "/data".into()));
        let database_path = match var("DOCKFLY_DATABASE_URL") {
            Some(u) if u.contains("://") => {
                bail!("DOCKFLY_DATABASE_URL: only SQLite is supported, got {u:?}")
            }
            Some(p) => PathBuf::from(p),
            None => data_dir.join("dockfly.db"),
        };

        let listen_addr = var("DOCKFLY_LISTEN").unwrap_or_else(|| ":81".into());
        let listen = match listen_addr.strip_prefix(':') {
            Some(port) => format!("0.0.0.0:{port}"),
            None => listen_addr.clone(),
        };
        let listen = listen
            .parse()
            .with_context(|| format!("DOCKFLY_LISTEN: invalid address {listen:?}"))?;

        let mut trusted_proxies = Vec::new();
        for p in var("DOCKFLY_TRUSTED_PROXIES").unwrap_or_default().split(',') {
            let p = p.trim();
            if p.is_empty() {
                continue;
            }
            let net = p
                .parse::<IpNet>()
                .or_else(|_| p.parse::<IpAddr>().map(IpNet::from))
                .with_context(|| {
                    format!("DOCKFLY_TRUSTED_PROXIES: invalid range {p:?} (use an IP or CIDR, e.g. 10.0.0.0/8)")
                })?;
            trusted_proxies.push(net);
        }

        for old in ["DOCKFLY_TRAEFIK_BIN", "DOCKFLY_TRAEFIK_LOG_LEVEL"] {
            if var(old).is_some() {
                tracing::warn!("{old} is ignored: Dockfly has its own proxy now");
            }
        }
        let off = |k: &str| var(k).as_deref() == Some("off");
        if let Some(v) = var("DOCKFLY_HTTP_ADDR") {
            c.http_addr = v;
        }
        if let Some(v) = var("DOCKFLY_HTTPS_ADDR") {
            c.https_addr = v;
        }
        if let Some(v) = var("DOCKFLY_STATIC_ADDR") {
            c.static_addr = v;
        }
        c.acme_email = var("DOCKFLY_ACME_EMAIL").unwrap_or_default();
        c.acme_staging = var("DOCKFLY_ACME_STAGING").as_deref() == Some("true");
        c.proxy = !(off("DOCKFLY_PROXY") || off("DOCKFLY_TRAEFIK"));
        Ok(Config { data_dir, database_path, listen, trusted_proxies, listen_addr, ..c })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(vars: &'static [(&'static str, &'static str)]) -> Result<Config> {
        Config::from_lookup(|k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()))
    }

    #[test]
    fn defaults_and_sqlite_only() {
        let c = with(&[]).unwrap();
        assert_eq!(c.data_dir, PathBuf::from("/data"));
        assert_eq!(c.database_path, PathBuf::from("/data/dockfly.db"));
        assert_eq!(c.listen, "0.0.0.0:81".parse().unwrap());
        assert!(c.trusted_proxies.is_empty());

        let e = with(&[("DOCKFLY_DATABASE_URL", "postgres://x")]).unwrap_err();
        assert!(e.to_string().contains("SQLite"));
    }

    #[test]
    fn proxy_defaults() {
        let c = with(&[]).unwrap();
        assert_eq!((c.http_addr.as_str(), c.https_addr.as_str(), c.acme_email.as_str()), (":80", ":443", ""));
        assert!(!c.acme_staging && c.proxy);
        assert_eq!((c.static_addr.as_str(), c.listen_addr.as_str()), ("127.0.0.1:8099", ":81"));
        assert!(!with(&[("DOCKFLY_PROXY", "off")]).unwrap().proxy);
        assert!(!with(&[("DOCKFLY_TRAEFIK", "off")]).unwrap().proxy);
        assert!(with(&[("DOCKFLY_ACME_STAGING", "true")]).unwrap().acme_staging);
    }

    #[test]
    fn trusted_proxies_accept_ips_and_cidrs() {
        let c = with(&[("DOCKFLY_TRUSTED_PROXIES", "10.0.0.0/8, 127.0.0.1,")]).unwrap();
        assert_eq!(c.trusted_proxies, ["10.0.0.0/8".parse().unwrap(), "127.0.0.1/32".parse().unwrap()]);
        assert!(with(&[("DOCKFLY_TRUSTED_PROXIES", "nope")]).is_err());
    }
}
