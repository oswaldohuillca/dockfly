pub mod acme;
pub mod api;
pub mod auth;
pub mod config;
mod keyfile;
pub mod proxy;
pub mod routing;
pub mod secrets;
pub mod serve;
pub mod store;
pub mod web;

/// Installs the process-wide rustls provider (ring). reqwest is built without one; safe to call repeatedly.
#[allow(deprecated)] // the plan pins ring; the replacement needs a newer rustls feature
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
