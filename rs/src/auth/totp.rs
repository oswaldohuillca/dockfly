//! TOTP (RFC 6238): SHA-1, 6 digits, 30-second steps, as the Go server.

use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

const PERIOD: i64 = 30;
const DIGITS: usize = 6;
/// Also accepts the previous and the next code, in case the phone's clock is off.
const SKEW: i64 = 1;

fn decode(secret: &str) -> Option<Vec<u8>> {
    BASE32_NOPAD.decode(secret.to_uppercase().as_bytes()).ok()
}

/// A random 160-bit secret in base32.
pub fn new_secret() -> String {
    let mut b = [0u8; 20];
    rand::fill(&mut b[..]);
    BASE32_NOPAD.encode(&b)
}

fn code(key: &[u8], step: i64) -> String {
    let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(&(step as u64).to_be_bytes());
    let sum = mac.finalize().into_bytes();
    let off = (sum[sum.len() - 1] & 0x0f) as usize;
    let n = u32::from_be_bytes(sum[off..off + 4].try_into().unwrap()) & 0x7fff_ffff;
    format!("{:06}", n % 1_000_000)
}

/// The code for `secret_b32` at `unix_time` (what the phone app would show); empty if the secret is invalid.
pub fn generate(secret_b32: &str, unix_time: i64) -> String {
    decode(secret_b32).map_or_else(String::new, |key| code(&key, unix_time.div_euclid(PERIOD)))
}

/// Checks `code` and returns the step it belongs to. A step at or before
/// `last_step` (already used) is not accepted again.
pub fn verify(secret_b32: &str, code_in: &str, unix_time: i64, last_step: i64) -> Option<i64> {
    let code_in = code_in.trim().replace(' ', "");
    if code_in.len() != DIGITS {
        return None;
    }
    let key = decode(secret_b32)?;
    let cur = unix_time.div_euclid(PERIOD);
    (cur - SKEW..=cur + SKEW)
        .filter(|&s| s > last_step)
        .find(|&s| bool::from(code(&key, s).as_bytes().ct_eq(code_in.as_bytes())))
}

/// `n` recovery codes like "abcde-12345".
pub fn new_recovery_codes(n: usize) -> Vec<String> {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789"; // no 0/o, no 1/l/i
    (0..n)
        .map(|_| {
            let mut b = [0u8; 10];
            rand::fill(&mut b[..]);
            let s: String = b.iter().map(|&x| ALPHABET[x as usize % ALPHABET.len()] as char).collect();
            format!("{}-{}", &s[..5], &s[5..])
        })
        .collect()
}

/// Normalizes and hashes a recovery code (plain SHA-256: they carry ~50 bits of entropy).
pub fn hash_recovery_code(code: &str) -> String {
    let norm = code.trim().replace(' ', "").to_lowercase().replace('-', "");
    Sha256::digest(norm.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Vectors from appendix B of RFC 6238 (SHA-1, 8 digits: here the last 6).
    #[test]
    fn rfc6238_vectors() {
        let secret = BASE32_NOPAD.encode(b"12345678901234567890");
        for (unix, want) in [
            (59, "287082"),
            (1111111109, "081804"),
            (1111111111, "050471"),
            (1234567890, "005924"),
            (2000000000, "279037"),
            (20000000000, "353130"),
        ] {
            assert_eq!(verify(&secret, want, unix, 0), Some(unix / 30), "t={unix}");
            assert_eq!(generate(&secret, unix), want);
        }
    }

    #[test]
    fn window_and_replay() {
        let secret = new_secret();
        let key = decode(&secret).unwrap();
        let now = 1_800_000_000;
        let cur = now / 30;
        assert!(verify(&secret, &code(&key, cur - 1), now, 0).is_some(), "previous code");
        assert!(verify(&secret, &code(&key, cur - 2), now, 0).is_none(), "a minute ago");
        let step = verify(&secret, &code(&key, cur), now, 0).unwrap();
        assert!(verify(&secret, &code(&key, cur), now, step).is_none(), "replay");
        assert!(verify(&secret, "12345", now, 0).is_none());
    }

    #[test]
    fn recovery_codes() {
        let codes = new_recovery_codes(10);
        let mut seen = std::collections::HashSet::new();
        for c in &codes {
            assert!(c.len() == 11 && c.as_bytes()[5] == b'-' && seen.insert(c.clone()), "{c}");
        }
        let messy = format!(" {} ", codes[0].replace('-', "").to_uppercase());
        assert_eq!(hash_recovery_code(&codes[0]), hash_recovery_code(&messy));
    }
}
