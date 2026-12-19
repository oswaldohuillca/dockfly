//! Passwords and HMAC-signed sessions, compatible with the Go server.

pub mod totp;

use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

pub const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const BCRYPT_COST: u32 = 10;

#[derive(Debug, PartialEq, Eq)]
pub struct InvalidSession;

impl std::fmt::Display for InvalidSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid session")
    }
}

impl std::error::Error for InvalidSession {}

/// Like Go's `GenerateFromPassword`, fails on passwords over 72 bytes instead of truncating them
/// (the crate's own `non_truncating_hash` also rejects 72, which Go accepts).
pub fn hash_password(password: &str) -> Result<String, bcrypt::BcryptError> {
    if password.len() > 72 {
        return Err(bcrypt::BcryptError::Truncation(password.len()));
    }
    // `$2a$` like Go's bcrypt (the crate writes `$2b$`); both verify the same.
    Ok(bcrypt::hash_with_result(password, BCRYPT_COST)?.format_for_version(bcrypt::Version::TwoA))
}

pub fn check_password(hash: &str, password: &str) -> bool {
    bcrypt::verify(password, hash).unwrap_or(false)
}

/// A valid hash that matches no real password, to keep login timing the same
/// when the user does not exist. Computed on first use.
pub fn dummy_hash() -> &'static str {
    static H: OnceLock<String> = OnceLock::new();
    H.get_or_init(|| hash_password("dockfly-dummy-password").expect("short password"))
}

fn unix(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Issues and validates tokens `userID.version.expiry.signature`; the version
/// invalidates every session of a user (when the password changes).
pub struct Signer {
    secret: Vec<u8>,
}

impl Signer {
    pub fn new(secret: Vec<u8>) -> Self {
        Self { secret }
    }

    /// Reads the secret from `path`, or creates a new one so sessions survive restarts.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        let secret = crate::keyfile::read_or_create(path, 32, "secret key")?;
        if secret.len() < 32 {
            bail!("secret key in {} is too short", path.display());
        }
        Ok(Self::new(secret))
    }

    pub fn issue(&self, user_id: i64, version: i64) -> (String, SystemTime) {
        let expires = SystemTime::now() + SESSION_TTL;
        let payload = format!("{user_id}.{version}.{}", unix(expires));
        (format!("{payload}.{}", self.sign(&payload)), expires)
    }

    pub fn verify(&self, token: &str) -> Result<(i64, i64), InvalidSession> {
        self.verify_at(token, SystemTime::now())
    }

    /// Like `verify`, with the clock injected.
    pub fn verify_at(&self, token: &str, now: SystemTime) -> Result<(i64, i64), InvalidSession> {
        let payload = self.check_signature(token)?;
        let parts: Vec<&str> = payload.split('.').collect();
        let [id, version, exp] = parts[..] else { return Err(InvalidSession) };
        let num = |s: &str| s.parse::<i64>().map_err(|_| InvalidSession);
        let (id, version, exp) = (num(id)?, num(version)?, num(exp)?);
        if unix(now) > exp {
            return Err(InvalidSession);
        }
        Ok((id, version))
    }

    /// Signs a single-purpose token (e.g. "mfa"); its form can never be mistaken for a session.
    pub fn issue_ticket(&self, purpose: &str, user_id: i64, ttl: Duration) -> String {
        let payload = format!("{purpose}.{user_id}.{}", unix(SystemTime::now() + ttl));
        format!("{payload}.{}", self.sign(&payload))
    }

    pub fn verify_ticket(&self, purpose: &str, token: &str) -> Result<i64, InvalidSession> {
        self.verify_ticket_at(purpose, token, SystemTime::now())
    }

    pub fn verify_ticket_at(&self, purpose: &str, token: &str, now: SystemTime) -> Result<i64, InvalidSession> {
        let payload = self.check_signature(token)?;
        let rest = payload.strip_prefix(purpose).and_then(|r| r.strip_prefix('.')).ok_or(InvalidSession)?;
        let (id, exp) = rest.split_once('.').ok_or(InvalidSession)?;
        let exp: i64 = exp.parse().map_err(|_| InvalidSession)?;
        if unix(now) > exp {
            return Err(InvalidSession);
        }
        id.parse().map_err(|_| InvalidSession)
    }

    /// Returns the payload when the trailing signature is valid.
    fn check_signature<'a>(&self, token: &'a str) -> Result<&'a str, InvalidSession> {
        let (payload, sig) = token.rsplit_once('.').ok_or(InvalidSession)?;
        if bool::from(sig.as_bytes().ct_eq(self.sign(payload).as_bytes())) { Ok(payload) } else { Err(InvalidSession) }
    }

    fn sign(&self, payload: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.secret).expect("HMAC accepts any key length");
        mac.update(payload.as_bytes());
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_and_sessions_are_not_interchangeable() {
        let s = Signer::new(b"k".repeat(32));
        let tk = s.issue_ticket("mfa", 42, Duration::from_secs(60));
        assert_eq!(s.verify_ticket("mfa", &tk), Ok(42));
        assert!(s.verify(&tk).is_err(), "a ticket must not work as a session");
        let (session, _) = s.issue(42, 0);
        assert!(s.verify_ticket("mfa", &session).is_err(), "a session must not work as a ticket");
        assert!(s.verify_ticket("other", &tk).is_err());
        let past = SystemTime::now() - Duration::from_secs(2);
        let expired = s.issue_ticket("mfa", 42, Duration::ZERO);
        assert!(s.verify_ticket_at("mfa", &expired, SystemTime::now() + Duration::from_secs(2)).is_err());
        assert!(s.verify_ticket_at("mfa", &tk, past).is_ok());
        assert!(s.verify_ticket("mfa", &tk.replacen(".42.", ".43.", 1)).is_err());
    }

    #[test]
    fn session_round_trip_expiry_and_tamper() {
        let s = Signer::new(b"k".repeat(32));
        let (t, exp) = s.issue(7, 3);
        assert_eq!(s.verify(&t), Ok((7, 3)));
        assert!(s.verify_at(&t, exp + Duration::from_secs(1)).is_err());
        assert!(s.verify(&t.replacen("7.", "8.", 1)).is_err());
        assert!(s.verify("nodots").is_err());
        assert!(Signer::new(b"x".repeat(32)).verify(&t).is_err());
    }

    #[test]
    fn hashes_use_2a() {
        assert!(hash_password("pw").unwrap().starts_with("$2a$10$"));
    }

    #[test]
    fn passwords() {
        let h = hash_password("pw").unwrap();
        assert!(hash_password(&"p".repeat(72)).is_ok());
        assert!(hash_password(&"p".repeat(73)).is_err());
        assert!(check_password(&h, "pw"));
        assert!(!check_password(&h, "other"));
        assert!(!check_password("not a hash", "pw"));
        assert!(!check_password(dummy_hash(), "pw"));
    }

    #[test]
    fn short_secret_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.key");
        Signer::load_or_create(&path).unwrap();
        std::fs::write(&path, b"short").unwrap();
        assert!(Signer::load_or_create(&path).err().unwrap().to_string().contains("is too short"));
    }
}
