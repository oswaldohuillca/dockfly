//! Encrypts the sensitive data stored in the database (tokens, TOTP secrets).
//! Values are `nonce(12) || AES-256-GCM ciphertext`, as the Go server wrote them.

use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Result, bail};

const KEY_SIZE: usize = 32;
const NONCE_SIZE: usize = 12;

#[derive(Debug, PartialEq, Eq)]
pub struct DecryptError;

impl std::fmt::Display for DecryptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("could not decrypt: wrong key or corrupted data")
    }
}

impl std::error::Error for DecryptError {}

pub struct SecretBox {
    cipher: Aes256Gcm,
}

impl SecretBox {
    /// Reads the key from `path` or generates a new one.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        let key = crate::keyfile::read_or_create(path, KEY_SIZE, "encryption key")?;
        if key.len() != KEY_SIZE {
            bail!("the encryption key {} must be {KEY_SIZE} bytes long", path.display());
        }
        Self::new(&key)
    }

    pub fn new(key: &[u8]) -> Result<Self> {
        match Aes256Gcm::new_from_slice(key) {
            Ok(cipher) => Ok(Self { cipher }),
            Err(_) => bail!("the encryption key must be {KEY_SIZE} bytes long"),
        }
    }

    /// Encrypts and authenticates `plaintext`. The result is nonce || ciphertext.
    pub fn seal(&self, plaintext: &[u8]) -> Vec<u8> {
        let mut raw = [0u8; NONCE_SIZE];
        rand::fill(&mut raw[..]);
        let nonce = Nonce::try_from(&raw[..]).expect("nonce size");
        let mut out = raw.to_vec();
        out.extend(self.cipher.encrypt(&nonce, plaintext).expect("AES-GCM encryption does not fail"));
        out
    }

    pub fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, DecryptError> {
        if sealed.len() < NONCE_SIZE {
            return Err(DecryptError);
        }
        let (nonce, ct) = sealed.split_at(NONCE_SIZE);
        self.cipher.decrypt(&Nonce::try_from(nonce).map_err(|_| DecryptError)?, ct).map_err(|_| DecryptError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k");
        let b = SecretBox::load_or_create(&path).unwrap();
        let mut sealed = b.seal(b"ghp_secret");
        assert!(!sealed.windows(10).any(|w| w == b"ghp_secret"));
        assert_ne!(b.seal(b"x"), b.seal(b"x"), "every encryption must use a different nonce");

        let b2 = SecretBox::load_or_create(&path).unwrap();
        assert_eq!(b2.open(&sealed).unwrap(), b"ghp_secret");

        *sealed.last_mut().unwrap() ^= 1;
        assert_eq!(b2.open(&sealed), Err(DecryptError));

        let other = SecretBox::load_or_create(&path.with_file_name("other")).unwrap();
        assert_eq!(other.open(&b.seal(b"x")), Err(DecryptError));
        assert_eq!(b.open(b"short"), Err(DecryptError));
    }

    #[test]
    fn key_file_is_private_and_length_checked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k");
        SecretBox::load_or_create(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::write(&path, b"too short").unwrap();
        let err = SecretBox::load_or_create(&path).err().unwrap().to_string();
        assert!(err.contains("must be 32 bytes long"), "{err}");
    }
}
