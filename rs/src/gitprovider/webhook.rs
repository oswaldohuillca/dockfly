//! Verifying and parsing push webhooks.

use std::fmt;

use axum::http::HeaderMap;
use data_encoding::HEXLOWER;
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use sha2::Sha256;
use subtle::ConstantTimeEq;

use super::http::go_json;
use super::{Commit, Push, first_line};

/// The signature or token is missing or wrong, or no secret is configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadSignature;

impl fmt::Display for BadSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid webhook signature")
    }
}

impl std::error::Error for BadSignature {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebhookError {
    BadSignature,
    /// The sender is right but the body is not the expected JSON.
    BadBody,
}

impl From<BadSignature> for WebhookError {
    fn from(_: BadSignature) -> Self {
        WebhookError::BadSignature
    }
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> &'a [u8] {
    h.get(name).map(|v| v.as_bytes()).unwrap_or_default()
}

/// Checks the HMAC-SHA256 signature of a GitHub webhook.
pub fn verify_github(h: &HeaderMap, body: &[u8], secret: &str) -> Result<(), BadSignature> {
    let sig = header(h, "x-hub-signature-256").strip_prefix(b"sha256=").ok_or(BadSignature)?;
    if secret.is_empty() {
        return Err(BadSignature);
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key length");
    mac.update(body);
    let want = HEXLOWER.encode(&mac.finalize().into_bytes());
    if bool::from(sig.ct_eq(want.as_bytes())) { Ok(()) } else { Err(BadSignature) }
}

/// Verifies the signature and extracts the push. `None` is an event that is not a push to a branch
/// (ping, tags…), which must be answered with 2xx but otherwise ignored.
pub fn parse_github(h: &HeaderMap, body: &[u8], secret: &str) -> Result<Option<Push>, WebhookError> {
    verify_github(h, body, secret)?;
    parse_github_push(h, body)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Installation {
    id: i64,
}

/// Extracts the push from an already verified webhook.
pub fn parse_github_push(h: &HeaderMap, body: &[u8]) -> Result<Option<Push>, WebhookError> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Raw {
        r#ref: String,
        deleted: bool,
        head_commit: Option<HeadCommit>,
        repository: Repository,
        installation: Installation,
    }
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Repository {
        full_name: String,
    }
    if header(h, "x-github-event") != b"push" {
        return Ok(None);
    }
    let p: Raw = go_json(body).map_err(|_| WebhookError::BadBody)?;
    let Some(branch) = p.r#ref.strip_prefix("refs/heads/") else { return Ok(None) };
    let commit = match p.head_commit {
        _ if p.deleted => Commit::default(),
        Some(c) => Commit { sha: c.id, message: first_line(&c.message) },
        None => return Ok(None),
    };
    Ok(Some(Push {
        branch: branch.into(),
        commit,
        deleted: p.deleted,
        repo: p.repository.full_name,
        installation_id: p.installation.id,
    }))
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct HeadCommit {
    id: String,
    message: String,
}

/// The installation that was removed, if the (already verified) webhook says that someone
/// uninstalled the GitHub App from their account.
pub fn parse_github_installation_deleted(h: &HeaderMap, body: &[u8]) -> Option<i64> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Raw {
        action: String,
        installation: Installation,
    }
    if header(h, "x-github-event") != b"installation" {
        return None;
    }
    let p: Raw = go_json(body).ok()?;
    (p.action == "deleted").then_some(p.installation.id)
}

/// Verifies the secret token of a GitLab webhook and extracts the push. As with GitHub, `None` is
/// an event to ignore.
pub fn parse_gitlab(h: &HeaderMap, body: &[u8], secret: &str) -> Result<Option<Push>, WebhookError> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Raw {
        r#ref: String,
        /// Null when the branch is deleted.
        checkout_sha: String,
        commits: Vec<HeadCommit>,
    }
    if secret.is_empty() || !bool::from(header(h, "x-gitlab-token").ct_eq(secret.as_bytes())) {
        return Err(WebhookError::BadSignature);
    }
    if header(h, "x-gitlab-event") != b"Push Hook" {
        return Ok(None);
    }
    let p: Raw = go_json(body).map_err(|_| WebhookError::BadBody)?;
    let Some(branch) = p.r#ref.strip_prefix("refs/heads/") else { return Ok(None) };
    let message = p.commits.iter().rfind(|c| c.id == p.checkout_sha).map(|c| first_line(&c.message)).unwrap_or_default();
    Ok(Some(Push {
        branch: branch.into(),
        deleted: p.checkout_sha.is_empty(),
        commit: if p.checkout_sha.is_empty() { Commit::default() } else { Commit { sha: p.checkout_sha, message } },
        ..Default::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs.iter().map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap())).collect()
    }

    fn hex_mac(secret: &str, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        HEXLOWER.encode(&mac.finalize().into_bytes())
    }

    fn github(event: &str, secret: &str, body: &[u8]) -> HeaderMap {
        headers(&[("x-github-event", event), ("x-hub-signature-256", &format!("sha256={}", hex_mac(secret, body)))])
    }

    #[test]
    fn webhook_signatures() {
        let body = b"{}";
        let good = hex_mac("s", body);
        let check = |sig: &str| verify_github(&headers(&[("x-hub-signature-256", sig)]), body, "s");
        assert_eq!(check(&format!("sha256={good}")), Ok(()));
        for bad in [
            format!("sha256={}", hex_mac("other", body)),
            good.clone(),
            format!("sha256={}", good.to_uppercase()), // GitHub sends lower case, and Go takes nothing else
            format!("sha256={}", &good[..62]),
            "sha256=".into(),
            String::new(),
        ] {
            assert_eq!(check(&bad), Err(BadSignature), "{bad}");
        }
        assert_eq!(verify_github(&HeaderMap::new(), body, "s"), Err(BadSignature));
        for sig in [format!("sha256={}", hex_mac("", body)), "sha256=".into(), String::new()] {
            assert_eq!(verify_github(&headers(&[("x-hub-signature-256", &sig)]), body, ""), Err(BadSignature));
        }

        let gitlab = |token: &str, secret| parse_gitlab(&headers(&[("x-gitlab-token", token)]), body, secret);
        assert_eq!(gitlab("tk", "tk"), Ok(None));
        for (token, secret) in [("other", "tk"), ("t", "tk"), ("", "tk"), ("", ""), ("tk", "")] {
            assert_eq!(gitlab(token, secret), Err(WebhookError::BadSignature), "{token:?} {secret:?}");
        }
        assert_eq!(parse_gitlab(&HeaderMap::new(), body, "tk"), Err(WebhookError::BadSignature));
        assert_eq!(parse_gitlab(&HeaderMap::new(), body, ""), Err(WebhookError::BadSignature));
    }

    #[test]
    fn github_webhook() {
        let body = br#"{"ref":"refs/heads/main","after":"abc","deleted":false,"head_commit":{"id":"abc","message":"New home page\n\nbody"}}"#;
        let h = github("push", "s3cr3t", body);
        let push = parse_github(&h, body, "s3cr3t").unwrap().unwrap();
        assert_eq!((push.branch.as_str(), push.commit.sha.as_str(), push.commit.message.as_str()), ("main", "abc", "New home page"));

        assert_eq!(parse_github(&h, body, "another-secret"), Err(WebhookError::BadSignature));
        let tampered = [&body[..body.len() - 1], b" }"].concat();
        assert_eq!(parse_github(&h, &tampered, "s3cr3t"), Err(WebhookError::BadSignature));
        assert_eq!(parse_github(&h, body, ""), Err(WebhookError::BadSignature));

        for (event, body) in [
            ("ping", &br#"{"zen":"x"}"#[..]),
            ("push", br#"{"ref":"refs/tags/v1","head_commit":{"id":"a"}}"#),
            ("push", br#"{"ref":"refs/heads/main","head_commit":null}"#),
        ] {
            assert_eq!(parse_github(&github(event, "s", body), body, "s"), Ok(None), "{event}");
        }
        let garbage = b"{";
        assert_eq!(parse_github(&github("push", "s", garbage), garbage, "s"), Err(WebhookError::BadBody));

        let del = br#"{"ref":"refs/heads/old","deleted":true,"head_commit":null,"repository":{"full_name":"u/r"}}"#;
        let p = parse_github(&github("push", "s", del), del, "s").unwrap().unwrap();
        assert!(p.deleted && p.branch == "old" && p.repo == "u/r" && p.commit == Commit::default());
    }

    #[test]
    fn gitlab_webhook() {
        let body = br#"{"object_kind":"push","ref":"refs/heads/main","checkout_sha":"b2",
            "commits":[{"id":"b1","message":"old"},{"id":"b2","message":"Last change\n"}]}"#;
        let h = headers(&[("x-gitlab-event", "Push Hook"), ("x-gitlab-token", "tk")]);
        let push = parse_gitlab(&h, body, "tk").unwrap().unwrap();
        assert_eq!((push.branch.as_str(), push.commit.sha.as_str(), push.commit.message.as_str()), ("main", "b2", "Last change"));
        assert_eq!(parse_gitlab(&h, body, "other"), Err(WebhookError::BadSignature));
        assert_eq!(parse_gitlab(&h, br#"{"ref":"refs/tags/v1"}"#, "tk"), Ok(None));
        let p = parse_gitlab(&h, br#"{"ref":"refs/heads/old","checkout_sha":null,"commits":[]}"#, "tk").unwrap().unwrap();
        assert!(p.deleted && p.branch == "old");
    }

    #[test]
    fn github_app_events() {
        let push = headers(&[("x-github-event", "push")]);
        let body = br#"{"ref":"refs/heads/main","head_commit":{"id":"a1","message":"m"},
            "repository":{"full_name":"my-org/web"},"installation":{"id":9}}"#;
        let p = parse_github_push(&push, body).unwrap().unwrap();
        assert_eq!((p.repo.as_str(), p.installation_id), ("my-org/web", 9));

        let h = headers(&[("x-github-event", "installation")]);
        let deleted = br#"{"action":"deleted","installation":{"id":9}}"#;
        assert_eq!(parse_github_installation_deleted(&h, deleted), Some(9));
        assert_eq!(parse_github_installation_deleted(&push, deleted), None);
        assert_eq!(parse_github_installation_deleted(&h, br#"{"action":"created","installation":{"id":9}}"#), None);
    }
}
