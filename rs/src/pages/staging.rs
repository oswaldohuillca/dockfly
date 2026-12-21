//! A deployment being written. Task 4 fills in the bodies.
// Task 4 removes this: the placeholder bodies do not read every field yet.
#![allow(dead_code)]

use std::fmt;
use std::io::{self, Read, Seek};
use std::path::PathBuf;

use super::Limits;

// Task 4 removes these: until it reads archives and walks directories, nothing else uses the crates.
use {rustix as _, tar as _, zip as _};

/// `Invalid` is the uploaded content's fault (a 400); `Io` is the server's.
#[derive(Debug)]
pub enum StagingError {
    /// Go's text without the `invalid deployment: ` prefix.
    Invalid(String),
    Io(io::Error),
}

impl fmt::Display for StagingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StagingError::Invalid(m) => f.write_str(m),
            StagingError::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for StagingError {}

impl From<io::Error> for StagingError {
    fn from(e: io::Error) -> Self {
        StagingError::Io(e)
    }
}

fn unsupported<T>() -> Result<T, StagingError> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "not implemented yet").into())
}

#[derive(Debug)]
pub struct Staging {
    dir: PathBuf,
    limits: Limits,
    files: usize,
    bytes: u64,
}

/// A file being written into a `Staging`; its bytes count against the limits.
#[derive(Debug)]
pub struct StagedFile<'a> {
    staging: &'a mut Staging,
}

impl StagedFile<'_> {
    pub fn write(&mut self, _chunk: &[u8]) -> Result<(), StagingError> {
        unsupported()
    }
}

impl Staging {
    pub fn add(&mut self, _name: &str, _r: &mut dyn Read) -> Result<(), StagingError> {
        unsupported()
    }

    /// `None` for an ignored name, whose data the caller discards.
    pub fn create(&mut self, _name: &str) -> Result<Option<StagedFile<'_>>, StagingError> {
        unsupported()
    }

    pub fn add_zip(&mut self, _r: impl Read + Seek) -> Result<(), StagingError> {
        unsupported()
    }

    pub fn add_tar(&mut self, _r: impl Read, _prefix: &str) -> Result<(), StagingError> {
        unsupported()
    }

    /// Returns the file count and the total bytes.
    pub fn finish(&mut self) -> Result<(i64, i64), StagingError> {
        unsupported()
    }
}
