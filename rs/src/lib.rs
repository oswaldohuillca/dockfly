pub mod acme;
pub mod agent;
pub mod api;
pub mod apps;
pub mod backup;
pub mod auth;
pub mod build_container;
pub mod builder;
pub mod cli;
pub mod commands;
pub mod config;
pub mod dbbackup;
pub mod docker;
pub mod dockerproxy;
pub mod egress;
pub mod gitauth;
pub mod gitprovider;
mod keyfile;
pub mod notify;
pub mod objstore;
pub mod pages;
pub mod probe;
pub mod proxy;
pub mod routing;
pub mod secrets;
pub mod selfupdate;
pub mod serve;
pub mod store;
pub mod sysinfo;
pub mod traffic;
pub mod tunnel;
pub mod web;

/// The version this binary was built as (`DOCKFLY_VERSION` at build time).
pub const VERSION: &str = match option_env!("DOCKFLY_VERSION") {
    Some(v) => v,
    None => "dev",
};

/// Installs the process-wide rustls provider (ring). reqwest is built without one; safe to call repeatedly.
#[allow(deprecated)] // the plan pins ring; the replacement needs a newer rustls feature
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
