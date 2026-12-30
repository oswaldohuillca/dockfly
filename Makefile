VERSION ?= dev

.PHONY: web build dev dev-web dev-all test image up

web:
	cd web && npm ci && npm run build

build: web
	cd rs && DOCKFLY_VERSION=$(VERSION) cargo build --release --locked

# Backend on :8181 with the proxy off; serve the frontend with `cd web && npm run dev`.
dev:
	cd rs && DOCKFLY_DATA_DIR=../data DOCKFLY_LISTEN=:8181 DOCKFLY_PROXY=off cargo run

dev-web:
	cd web && npm run dev

# Backend and frontend at once; Ctrl+C stops both.
dev-all:
	$(MAKE) -j2 dev dev-web

test:
	cd rs && cargo test

image:
	docker build --build-arg VERSION=$(VERSION) -t dockfly:$(VERSION) .

up:
	docker compose up -d --build
