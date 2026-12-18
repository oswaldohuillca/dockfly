use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use ipnet::IpNet;

// Fields are consumed by later tasks.
#[allow(dead_code)]
#[derive(Debug)]
pub struct Config {
    pub data_dir: PathBuf,
    pub database_path: PathBuf,
    pub listen: SocketAddr,
    pub trusted_proxies: Vec<IpNet>,
}

impl Config {
    pub fn from_env() -> Result<Config> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Config> {
        // Like the Go `env`: an empty value counts as unset.
        let var = |k: &str| get(k).filter(|v| !v.is_empty());

        let data_dir = PathBuf::from(var("DOCKFLY_DATA_DIR").unwrap_or_else(|| "/data".into()));
        let database_path = match var("DOCKFLY_DATABASE_URL") {
            Some(u) if u.contains("://") => {
                bail!("DOCKFLY_DATABASE_URL: only SQLite is supported, got {u:?}")
            }
            Some(p) => PathBuf::from(p),
            None => data_dir.join("dockfly.db"),
        };

        let listen = var("DOCKFLY_LISTEN").unwrap_or_else(|| ":81".into());
        let listen = match listen.strip_prefix(':') {
            Some(port) => format!("0.0.0.0:{port}"),
            None => listen,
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

        Ok(Config { data_dir, database_path, listen, trusted_proxies })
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
    fn trusted_proxies_accept_ips_and_cidrs() {
        let c = with(&[("DOCKFLY_TRUSTED_PROXIES", "10.0.0.0/8, 127.0.0.1,")]).unwrap();
        assert_eq!(c.trusted_proxies, ["10.0.0.0/8".parse().unwrap(), "127.0.0.1/32".parse().unwrap()]);
        assert!(with(&[("DOCKFLY_TRUSTED_PROXIES", "nope")]).is_err());
    }
}
