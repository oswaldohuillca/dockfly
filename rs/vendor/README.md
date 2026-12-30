# Vendored crates

## pingora-proxy 0.9.1

The published crate (Apache-2.0, https://github.com/cloudflare/pingora) without its examples, benches
and dev-dependencies, plus one fix backported from Pingora's main branch: `src/proxy_h1.rs`, marked
`DOCKFLY PATCH`.

Without it, an upstream that answers `101` before the proxy has handled the end of the (empty) request
body gets its websocket closed at once. `a_websocket_survives_an_upstream_that_answers_at_once` in
`tests/proxy_behavior.rs` covers it.

Delete this folder and the `[patch.crates-io]` entry in `Cargo.toml` once a release after 0.9.1 has
the fix.
