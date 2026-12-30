use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result};

/// Reads the key at `path`, or creates a random `len`-byte one (mode 0600) if it does not exist.
pub(crate) fn read_or_create(path: &Path, len: usize, what: &str) -> Result<Vec<u8>> {
    match std::fs::read(path) {
        Ok(key) => Ok(key),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut key = vec![0u8; len];
            rand::fill(&mut key[..]);
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .and_then(|mut f| f.write_all(&key))
                .with_context(|| format!("saving {what}"))?;
            Ok(key)
        }
        Err(e) => Err(e.into()),
    }
}
