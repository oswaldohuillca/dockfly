//! Domain validation shared by proxy hosts, redirects and certificates (Go's `domains.go`).

use std::net::IpAddr;
use std::sync::LazyLock;

use axum::http::StatusCode;
use regex::Regex;

use super::ApiError;

pub const INVALID_DOMAIN: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "invalid_domain", "Invalid domain: {domain}");
pub const NO_DOMAINS: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "no_domains", "Enter at least one domain");
/// `{kind}` is proxy_host, site, app or redirect.
pub const DOMAIN_IN_USE: ApiError =
    ApiError::new(StatusCode::CONFLICT, "domain_in_use", "The domain {domain} is already used by another {kind}");

static DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}|localhost)$").expect("valid regex")
});
// DNS names (RFC 1123) and Docker container names.
static HOST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9](?:[a-zA-Z0-9_.-]{0,251}[a-zA-Z0-9])?$").expect("valid regex"));

/// Lowercases, drops the trailing dot and the duplicates, and validates every domain.
pub fn normalize_domains(input: &[String]) -> Result<Vec<String>, ApiError> {
    let mut out: Vec<String> = Vec::new();
    for d in input {
        let d = d.trim().to_lowercase();
        let d = d.strip_suffix('.').unwrap_or(&d).to_string();
        if d.is_empty() || out.contains(&d) {
            continue;
        }
        // A single-level wildcard is allowed: *.example.com.
        let bare = d.strip_prefix("*.").unwrap_or(&d);
        if !DOMAIN.is_match(bare) || bare.contains('*') {
            return Err(INVALID_DOMAIN.with("domain", d));
        }
        out.push(d);
    }
    if out.is_empty() {
        return Err(NO_DOMAINS);
    }
    Ok(out)
}

/// An IP address, a DNS name or a container name.
pub fn is_valid_host(h: &str) -> bool {
    h.parse::<IpAddr>().is_ok() || HOST.is_match(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn normalize() {
        assert_eq!(normalize_domains(&v(&[" App.Test.com. ", "app.test.com", ""])).unwrap(), v(&["app.test.com"]));
        assert!(normalize_domains(&v(&["*.a.com", "localhost"])).is_ok());
        for bad in ["*.*.a.com", "a_b.com", "-a.com"] {
            let e = normalize_domains(&v(&[bad])).unwrap_err();
            assert_eq!(e.code, "invalid_domain");
            assert_eq!(e.params["domain"], bad);
        }
        assert_eq!(normalize_domains(&[]).unwrap_err().code, "no_domains");
    }

    #[test]
    fn hosts() {
        for ok in ["fd00::1", "web", "a.b-c_d"] {
            assert!(is_valid_host(ok), "{ok}");
        }
        for bad in ["http://x", "a/b", ""] {
            assert!(!is_valid_host(bad), "{bad}");
        }
    }
}
