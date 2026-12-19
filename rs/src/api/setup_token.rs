//! Setup code: while there are no users, creating the administrator requires
//! a code only someone with access to the server knows (it is in the log and
//! in `<data>/setup-token`). That way nobody can get ahead of the owner on a
//! freshly installed panel exposed to the internet.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use anyhow::Result;
use data_encoding::BASE32;
use subtle::ConstantTimeEq;

use super::AppState;

const FILE: &str = "setup-token";

impl AppState {
    /// Generates (or reuses) the code if the installation has no users yet.
    /// Returns the code ("" when it is already set up).
    pub async fn prepare_setup_token(&self) -> Result<String> {
        if self.store.count_users().await? > 0 {
            return Ok(String::new());
        }
        let path = self.config.data_dir.join(FILE);
        let token = match std::fs::read_to_string(&path) {
            Ok(t) if t.trim().len() >= 16 => t.trim().to_string(),
            Ok(_) => self.write_new_token(&path)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => self.write_new_token(&path)?,
            Err(e) => return Err(e.into()),
        };
        *self.setup_token.lock().unwrap() = token.clone();
        Ok(token)
    }

    fn write_new_token(&self, path: &std::path::Path) -> Result<String> {
        let mut b = [0u8; 15];
        rand::fill(&mut b[..]);
        let raw = BASE32.encode(&b).to_lowercase(); // 24 characters
        let token = format!("{}-{}-{}-{}", &raw[..6], &raw[6..12], &raw[12..18], &raw[18..]);
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        writeln!(f, "{token}")?;
        Ok(token)
    }

    /// Checks the code for the initial signup. With none prepared (tests, or
    /// Dockfly started with users already) none is required.
    pub(super) fn check_setup_token(&self, given: &str) -> bool {
        let want = self.setup_token.lock().unwrap();
        if want.is_empty() {
            return true;
        }
        let norm = |t: &str| t.trim().replace(' ', "").to_lowercase();
        norm(given).as_bytes().ct_eq(norm(&want).as_bytes()).into()
    }

    /// Deletes the code once there is an administrator.
    pub(super) fn clear_setup_token(&self) {
        self.setup_token.lock().unwrap().clear();
        let _ = std::fs::remove_file(self.config.data_dir.join(FILE));
    }
}
