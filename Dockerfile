# syntax=docker/dockerfile:1
# Static musl binary, no Traefik: Pingora serves :80/:443 in-process.
# The crate (rs/) embeds ../web/dist, so the frontend is built first.

# --- 1. Frontend ---
FROM node:24-alpine AS web
WORKDIR /src/web
COPY web/package.json web/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY web/ ./
RUN npm run build

# --- 2. Backend (static musl binary with the panel embedded) ---
FROM rust:1-alpine AS api
RUN apk add --no-cache musl-dev cmake build-base
WORKDIR /src/rs
# Link-time optimization: full by default (smallest binary, slowest link); release.yml passes
# LTO=thin CODEGEN_UNITS=16 for edge images, which link several times faster.
ARG LTO=true
ARG CODEGEN_UNITS=1
ENV CARGO_PROFILE_RELEASE_LTO=$LTO CARGO_PROFILE_RELEASE_CODEGEN_UNITS=$CODEGEN_UNITS
# Dependencies first, with an empty crate: this layer stays cached until Cargo.toml or
# Cargo.lock change, so a code change only rebuilds Dockfly itself.
COPY rs/Cargo.toml rs/Cargo.lock ./
COPY rs/vendor ./vendor
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
    && cargo build --release --locked && rm -rf src
COPY --from=web /src/web/dist /src/web/dist
COPY rs ./
# Compiled in (`dockfly::VERSION`): the panel compares it with the latest release.
ARG VERSION=dev
ENV DOCKFLY_VERSION=$VERSION
RUN touch src/main.rs src/lib.rs && cargo build --release --locked

# --- 3. Final image ---
FROM scratch
COPY --from=api /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/
COPY --from=api /src/rs/target/release/dockfly /usr/local/bin/dockfly
ENV DOCKFLY_DATA_DIR=/data
VOLUME /data
EXPOSE 80 443 81
# The self-update's helper waits for this: keep the path and the subcommand.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD ["/usr/local/bin/dockfly", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/dockfly"]
