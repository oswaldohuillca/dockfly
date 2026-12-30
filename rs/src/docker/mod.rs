//! A Docker client with the Go client's method set and error texts (Go's `internal/docker`),
//! over bollard.

pub mod apps;
pub mod archive;
pub mod client;
pub mod containers;
pub mod exec;
mod recreate;

use std::fmt;
use std::io;

use serde::{Serialize, Serializer};

pub use apps::{AppSpec, ContainerInfo};
pub use client::{AsyncReadWrite, Container, Docker, SelfInfo};
pub use containers::{ContainerSpec, with_default_tag};
pub use exec::ContainerUsage;

/// A failed Docker call. `Api` keeps Go's text (`docker: 404 No such container: x`), which reaches
/// deploy logs and error details; bollard's own errors display their own text.
#[derive(Debug)]
pub enum Error {
    /// Docker answered with an error status.
    Api { status: u16, message: String },
    /// An error Docker reported inside a stream (a pull, a build, a wait), as Go's `errors.New(msg)`.
    Other(String),
    /// Connecting, a timeout, an unreadable answer…
    Client(bollard::errors::Error),
}

impl Error {
    pub fn is_not_found(&self) -> bool {
        self.status() == Some(404)
    }

    pub fn status(&self) -> Option<u16> {
        match self {
            Error::Api { status, .. } => Some(*status),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Api { status, message } => write!(f, "docker: {status} {message}"),
            Error::Other(message) => f.write_str(message),
            Error::Client(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for Error {}

impl From<bollard::errors::Error> for Error {
    fn from(e: bollard::errors::Error) -> Self {
        use bollard::errors::Error as B;
        match e {
            B::DockerResponseServerError { status_code, message } => Error::Api { status: status_code, message },
            B::DockerStreamError { error } => Error::Other(error),
            e => Error::Client(e),
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Other(e.to_string())
    }
}

/// `mb` MiB in bytes; a huge value saturates instead of wrapping into a negative or zero limit.
pub fn memory_bytes(mb: i64) -> i64 {
    mb.saturating_mul(1 << 20)
}

/// Serializes a float as Go's `encoding/json`: an integral value has no `.0` (`cpus: 1`).
pub fn go_float<S: Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
    // shortcut: integral values past 2^53 go out as serde_json writes them (Go never sees those here).
    if v.fract() == 0.0 && v.abs() < (1u64 << 53) as f64 {
        s.serialize_i64(*v as i64)
    } else {
        s.serialize_f64(*v)
    }
}

/// Go marshals an empty (nil) slice as `null`.
fn null_if_empty<T: Serialize, S: Serializer>(v: &[T], s: S) -> Result<S::Ok, S::Error> {
    if v.is_empty() { s.serialize_none() } else { v.serialize(s) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize)]
    struct F(#[serde(serialize_with = "go_float")] f64);

    #[test]
    fn float_json_matches_go() {
        for (v, want) in [(1.0, "1"), (0.5, "0.5"), (2.25, "2.25"), (0.0, "0"), (16.0, "16")] {
            assert_eq!(serde_json::to_string(&F(v)).unwrap(), want, "{v}");
        }
    }

    #[test]
    fn memory_limit_saturates() {
        assert_eq!(memory_bytes(i64::MAX), i64::MAX);
        assert_eq!(memory_bytes(2048), 2048 << 20);
        assert!(memory_bytes(i64::MAX / 2) > 0);
    }

    #[test]
    fn errors_keep_go_text() {
        let e = Error::from(bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            message: "No such container: x".into(),
        });
        assert_eq!(e.to_string(), "docker: 404 No such container: x");
        assert!(e.is_not_found());
        let e = Error::from(bollard::errors::Error::DockerStreamError { error: "manifest unknown".into() });
        assert_eq!(e.to_string(), "manifest unknown");
        assert!(!e.is_not_found());
    }
}
