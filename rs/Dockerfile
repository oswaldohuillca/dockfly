# syntax=docker/dockerfile:1
# Build from the repo root: docker build -f rs/Dockerfile -t dockfly-rs .
# Static musl binary, no Traefik: Pingora serves :80/:443 in-process.
# The crate embeds ../web/dist and ../internal/store/migrations, so it needs the whole tree.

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
WORKDIR /src
COPY internal/store/migrations ./internal/store/migrations
COPY --from=web /src/web/dist ./web/dist
COPY rs ./rs
WORKDIR /src/rs
# Compiled in (`dockfly::VERSION`): the panel compares it with the latest release.
ARG DOCKFLY_VERSION=dev
ENV DOCKFLY_VERSION=$DOCKFLY_VERSION
RUN cargo build --release --locked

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
