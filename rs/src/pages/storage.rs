//! Where deployments live: `<root>/<siteID>/<deploymentID>/`.

use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::Mode;

use super::{Limits, Staging};

const STAGING_PREFIX: &str = ".staging-";

#[derive(Debug)]
pub struct Storage {
    root: PathBuf,
    limits: Limits,
}

/// A `.staging-upload-*.zip` file that deletes itself on drop.
#[derive(Debug)]
pub struct SpoolFile {
    path: PathBuf,
}

impl SpoolFile {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SpoolFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Storage {
    pub fn new(root: PathBuf, limits: Limits) -> Storage {
        Storage { root, limits }
    }

    pub fn site_dir(&self, site: i64) -> PathBuf {
        self.root.join(site.to_string())
    }

    pub fn deployment_dir(&self, site: i64, deployment: i64) -> PathBuf {
        self.site_dir(site).join(deployment.to_string())
    }

    /// Creates a temporary folder for a new deployment.
    pub fn new_staging(&self, site: i64) -> io::Result<Staging> {
        let dir = self.create_site_dir(site)?.join(format!("{STAGING_PREFIX}{}", rand::random::<u64>()));
        DirBuilder::new().mode(0o700).create(&dir)?;
        Staging::open(dir.clone(), self.limits).inspect_err(|_| {
            let _ = fs::remove_dir(&dir);
        })
    }

    /// Creates an empty file for an uploaded .zip, whose index sits at the end.
    pub fn spool(&self, site: i64) -> io::Result<SpoolFile> {
        let name = format!("{STAGING_PREFIX}upload-{}.zip", rand::random::<u64>());
        let path = self.create_site_dir(site)?.join(name);
        File::options().write(true).create_new(true).mode(0o600).open(&path)?;
        Ok(SpoolFile { path })
    }

    fn create_site_dir(&self, site: i64) -> io::Result<PathBuf> {
        let dir = self.site_dir(site);
        DirBuilder::new().recursive(true).mode(0o755).create(&dir)?;
        Ok(dir)
    }

    /// Publishes the deployment at its final location with a rename, which is atomic. On failure
    /// the staging folder is deleted.
    pub fn commit(&self, staging: Staging, site: i64, deployment: i64) -> io::Result<()> {
        rustix::fs::fchmod(&staging.root, Mode::from_raw_mode(0o755))?;
        fs::rename(&staging.dir, self.deployment_dir(site, deployment))
    }

    pub fn remove_deployment(&self, site: i64, deployment: i64) -> io::Result<()> {
        remove_tree(&self.deployment_dir(site, deployment))
    }

    pub fn remove_site(&self, site: i64) -> io::Result<()> {
        remove_tree(&self.site_dir(site))
    }

    /// Deletes every `.staging-*` that a crash or a restart left in the site folders.
    pub fn clean_staging(&self) -> io::Result<()> {
        let sites = match fs::read_dir(&self.root) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            sites => sites?,
        };
        for site in sites {
            let site = site?;
            if !site.file_type()?.is_dir() {
                continue;
            }
            for entry in fs::read_dir(site.path())? {
                let entry = entry?;
                if !entry.file_name().as_encoded_bytes().starts_with(STAGING_PREFIX.as_bytes()) {
                    continue;
                }
                // Like Go, a leftover that cannot be deleted does not stop the startup.
                let _ = if entry.file_type()?.is_dir() {
                    fs::remove_dir_all(entry.path())
                } else {
                    fs::remove_file(entry.path())
                };
            }
        }
        Ok(())
    }
}

/// Deletes a folder; one that does not exist is fine.
fn remove_tree(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::DEFAULT_LIMITS;

    fn storage() -> (tempfile::TempDir, Storage) {
        let tmp = tempfile::tempdir().unwrap();
        let storage = Storage::new(tmp.path().join("sites"), DEFAULT_LIMITS);
        (tmp, storage)
    }

    #[test]
    fn clean_staging_deletes_only_leftovers() {
        let (_tmp, st) = storage();
        st.clean_staging().unwrap(); // no sites/ yet

        let mut s = st.new_staging(1).unwrap();
        s.add("index.html", &mut &b"x"[..]).unwrap();
        st.commit(s, 1, 5).unwrap();
        // As a crash leaves them: nothing gets dropped.
        let mut s = st.new_staging(1).unwrap();
        s.add("a/b", &mut &b"x"[..]).unwrap();
        std::mem::forget(s);
        std::mem::forget(st.spool(1).unwrap());
        fs::create_dir(st.site_dir(1).join(".staging-9.hoist")).unwrap();
        fs::write(st.root.join("stray-file"), "").unwrap();

        st.clean_staging().unwrap();
        let left: Vec<_> = fs::read_dir(st.site_dir(1)).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["5"]);
    }

    #[test]
    fn clean_staging_reports_other_errors() {
        let (_tmp, st) = storage();
        fs::write(&st.root, "not a folder").unwrap();
        st.clean_staging().unwrap_err();
    }

    #[test]
    fn spool_deletes_itself() {
        let (_tmp, st) = storage();
        let spool = st.spool(3).unwrap();
        let path = spool.path().to_owned();
        assert_eq!(path.parent().unwrap(), st.site_dir(3));
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".staging-upload-") && name.ends_with(".zip"), "{name}");
        assert!(path.exists());
        drop(spool);
        assert!(!path.exists());
    }

    #[test]
    fn removing_twice_is_fine() {
        let (_tmp, st) = storage();
        for deployment in [1, 2] {
            st.commit(st.new_staging(1).unwrap(), 1, deployment).unwrap();
        }
        for _ in 0..2 {
            st.remove_deployment(1, 1).unwrap();
            assert!(!st.deployment_dir(1, 1).exists() && st.deployment_dir(1, 2).exists());
        }
        for _ in 0..2 {
            st.remove_site(1).unwrap();
            assert!(!st.site_dir(1).exists());
        }
    }
}
