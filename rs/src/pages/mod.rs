//! Static sites: deployment storage, staging of uploads and the loopback HTTP server that
//! serves them (Go's `internal/pages`).

pub mod rules;
pub mod server;
pub mod staging;
pub mod storage;

pub use staging::{StagedFile, Staging, StagingError};
pub use storage::{SpoolFile, Storage};

/// Bounds how much a deployment may take up once uncompressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_files: usize,
    pub max_bytes: u64,
}

/// 20,000 files and 1 GiB.
pub const DEFAULT_LIMITS: Limits = Limits { max_files: 20_000, max_bytes: 1 << 30 };
