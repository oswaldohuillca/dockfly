# Dockfly (Rust port)

Phase 1 of the Rust port: setup, login + 2FA, logout, sessions, users, invites,
password change and API tokens, plus the embedded panel. It reads the same data
directory as the Go server. Routes of later phases answer with a JSON 404.
Traefik is not included yet.

## Build and run

The crate embeds `../web/dist` and `../internal/store/migrations`, so build the panel first.

    (cd web && npm ci && npm run build)
    cd rs && cargo build --release
    DOCKFLY_DATA_DIR=/path/to/data DOCKFLY_LISTEN=127.0.0.1:81 target/release/dockfly

Image (build from the repo root):

    docker build -f rs/Dockerfile -t dockfly-rs .
    docker run -v dockfly-data:/data -p 81:81 dockfly-rs

## Test

    cd rs && cargo test && cargo clippy --all-targets -- -D warnings

## Measurements (amd64, phase 1)

| | Rust (this) | Go `ghcr.io/oswaldohuillca/dockfly:latest` |
|---|---|---|
| Binary | 4.7 MB (release, glibc) | n/a |
| Image, uncompressed | 7.5 MB | 264 MB |
| Image, `docker save \| gzip` | 2.4 MB | 58.8 MB |
| Idle RSS (`docker stats`) | 1.6 MiB | 123 MiB |

The Go image bundles Traefik and runs it, so the comparison is not like for like.
