use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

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
    /// Largest upload the panel accepts (`DOCKFLY_MAX_UPLOAD_MB`).
    pub max_upload_mb: u64,
    /// How long a build may run (`DOCKFLY_BUILD_TIMEOUT_MIN`).
    pub build_timeout: Duration,
    /// Builds that run at once (`DOCKFLY_BUILD_CONCURRENCY`).
    pub build_concurrency: usize,
    /// The Docker API: a unix socket path or `tcp://host:port` (`DOCKFLY_DOCKER_SOCKET`).
    pub docker_socket: String,
    /// The network where the proxy and the apps meet (`DOCKFLY_NETWORK`).
    pub docker_network: String,
    /// Memory and CPUs of a build container (`DOCKFLY_BUILD_MEMORY_MB`, `DOCKFLY_BUILD_CPUS`).
    pub build_memory_mb: i64,
    pub build_cpus: f64,
    /// `DOCKFLY_BUILD_EGRESS=open`: builds reach the network directly, not through the egress proxy.
    pub build_egress_open: bool,
    /// `DOCKFLY_COMPOSE_PROXY` is not `0`: the Compose helper talks to the Docker proxy, not the socket.
    pub compose_proxy: bool,
    /// The Docker socket's path on the host, which the Compose helper mounts without the proxy.
    pub host_docker_socket: String,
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
            max_upload_mb: 512,
            build_timeout: Duration::from_secs(15 * 60),
            build_concurrency: 1,
            docker_socket: "/var/run/docker.sock".into(),
            docker_network: "dockfly".into(),
            build_memory_mb: 2048,
            build_cpus: 2.0,
            build_egress_open: false,
            compose_proxy: true,
            host_docker_socket: "/var/run/docker.sock".into(),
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
        c.max_upload_mb = match var("DOCKFLY_MAX_UPLOAD_MB") {
            Some(v) => v.parse::<u64>().ok().filter(|n| *n >= 1).context("DOCKFLY_MAX_UPLOAD_MB must be a positive number")?,
            None => c.max_upload_mb,
        };
        // Go reads these as floats: 0.5 minutes is a valid timeout.
        let positive = |key: &str| -> Result<Option<f64>> {
            match var(key) {
                Some(v) => match v.parse::<f64>() {
                    Ok(n) if n.is_finite() && n > 0.0 => Ok(Some(n)),
                    _ => bail!("{key} must be a positive number"),
                },
                None => Ok(None),
            }
        };
        if let Some(m) = positive("DOCKFLY_BUILD_TIMEOUT_MIN")? {
            c.build_timeout = Duration::try_from_secs_f64(m * 60.0)
                .map_err(|_| anyhow::anyhow!("DOCKFLY_BUILD_TIMEOUT_MIN must be a positive number"))?;
        }
        if let Some(n) = positive("DOCKFLY_BUILD_CONCURRENCY")? {
            if n > u32::MAX as f64 {
                bail!("DOCKFLY_BUILD_CONCURRENCY must be a positive number");
            }
            c.build_concurrency = (n as usize).max(1); // like Go's builder.New: below 1 means 1
        }
        if let Some(mb) = positive("DOCKFLY_BUILD_MEMORY_MB")? {
            c.build_memory_mb = mb as i64; // like Go's int64(num(...)): truncated, saturating
        }
        if let Some(cpus) = positive("DOCKFLY_BUILD_CPUS")? {
            c.build_cpus = cpus;
        }
        if let Some(v) = var("DOCKFLY_DOCKER_SOCKET") {
            c.docker_socket = v;
        }
        if let Some(v) = var("DOCKFLY_NETWORK") {
            c.docker_network = v;
        }
        if let Some(v) = var("DOCKFLY_HOST_DOCKER_SOCKET") {
            c.host_docker_socket = v;
        }
        c.build_egress_open = var("DOCKFLY_BUILD_EGRESS").as_deref() == Some("open");
        c.compose_proxy = var("DOCKFLY_COMPOSE_PROXY").as_deref() != Some("0");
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
    fn build_settings_must_be_positive() {
        let c = with(&[]).unwrap();
        assert_eq!((c.max_upload_mb, c.build_timeout, c.build_concurrency), (512, Duration::from_secs(900), 1));
        for k in ["DOCKFLY_MAX_UPLOAD_MB", "DOCKFLY_BUILD_TIMEOUT_MIN", "DOCKFLY_BUILD_CONCURRENCY"] {
            for v in ["0", "-1", "x", "1e20"] {
                let vars: &'static [(&str, &str)] = Box::leak(Box::new([(k, v)]));
                assert_eq!(with(vars).unwrap_err().to_string(), format!("{k} must be a positive number"), "{k}={v}");
            }
        }
        assert_eq!(with(&[("DOCKFLY_BUILD_CONCURRENCY", "0.5")]).unwrap().build_concurrency, 1);
        let c = with(&[("DOCKFLY_MAX_UPLOAD_MB", "7"), ("DOCKFLY_BUILD_TIMEOUT_MIN", "0.5"), ("DOCKFLY_BUILD_CONCURRENCY", "3")]).unwrap();
        assert_eq!((c.max_upload_mb, c.build_timeout, c.build_concurrency), (7, Duration::from_secs(30), 3));
    }

    #[test]
    fn docker_settings() {
        let c = with(&[]).unwrap();
        assert_eq!((c.docker_socket.as_str(), c.docker_network.as_str()), ("/var/run/docker.sock", "dockfly"));
        assert_eq!((c.build_memory_mb, c.build_cpus), (2048, 2.0));
        assert!(!c.build_egress_open && c.compose_proxy);
        assert_eq!(c.host_docker_socket, "/var/run/docker.sock");
        for k in ["DOCKFLY_BUILD_MEMORY_MB", "DOCKFLY_BUILD_CPUS"] {
            for v in ["0", "-1", "x"] {
                let vars: &'static [(&str, &str)] = Box::leak(Box::new([(k, v)]));
                assert_eq!(with(vars).unwrap_err().to_string(), format!("{k} must be a positive number"), "{k}={v}");
            }
        }
        let c = with(&[
            ("DOCKFLY_BUILD_CPUS", "1.5"),
            ("DOCKFLY_BUILD_MEMORY_MB", "512"),
            ("DOCKFLY_DOCKER_SOCKET", "tcp://socket-proxy:2375"),
            ("DOCKFLY_NETWORK", "net"),
            ("DOCKFLY_HOST_DOCKER_SOCKET", "/run/docker.sock"),
            ("DOCKFLY_BUILD_EGRESS", "open"),
            ("DOCKFLY_COMPOSE_PROXY", "0"),
        ])
        .unwrap();
        assert_eq!((c.build_cpus, c.build_memory_mb), (1.5, 512));
        assert_eq!((c.docker_socket.as_str(), c.docker_network.as_str()), ("tcp://socket-proxy:2375", "net"));
        assert_eq!(c.host_docker_socket, "/run/docker.sock");
        assert!(c.build_egress_open && !c.compose_proxy);
        // Anything but "open" keeps the filter; anything but "0" keeps the proxy.
        let c = with(&[("DOCKFLY_BUILD_EGRESS", "filtered"), ("DOCKFLY_COMPOSE_PROXY", "1")]).unwrap();
        assert!(!c.build_egress_open && c.compose_proxy);
    }

    #[test]
    fn trusted_proxies_accept_ips_and_cidrs() {
        let c = with(&[("DOCKFLY_TRUSTED_PROXIES", "10.0.0.0/8, 127.0.0.1,")]).unwrap();
        assert_eq!(c.trusted_proxies, ["10.0.0.0/8".parse().unwrap(), "127.0.0.1/32".parse().unwrap()]);
        assert!(with(&[("DOCKFLY_TRUSTED_PROXIES", "nope")]).is_err());
    }
}
