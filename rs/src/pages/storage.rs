//! Where deployments live: `<root>/<siteID>/<deploymentID>/`. Task 4 fills in the bodies.
// Task 4 removes this: the placeholder bodies do not read every field yet.
#![allow(dead_code)]

use std::io;
use std::path::PathBuf;

use super::{Limits, Staging};

fn unsupported<T>() -> io::Result<T> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "not implemented yet"))
}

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
    pub fn path(&self) -> &std::path::Path {
        &self.path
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

    pub fn new_staging(&self, _site: i64) -> io::Result<Staging> {
        unsupported()
    }

    pub fn spool(&self, _site: i64) -> io::Result<SpoolFile> {
        unsupported()
    }

    pub fn commit(&self, _staging: Staging, _site: i64, _deployment: i64) -> io::Result<()> {
        unsupported()
    }

    pub fn remove_deployment(&self, _site: i64, _deployment: i64) -> io::Result<()> {
        unsupported()
    }

    pub fn remove_site(&self, _site: i64) -> io::Result<()> {
        unsupported()
    }

    /// Deletes every `.staging-*` left in the site folders.
    pub fn clean_staging(&self) -> io::Result<()> {
        unsupported()
    }
}
