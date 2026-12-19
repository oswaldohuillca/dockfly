# go-v0.9.0 fixture

Data directory written by the Go server (built from main at v0.9.0) on a fresh
install, then stopped with SIGTERM so the WAL is checkpointed. Test-only values;
nothing here protects a real system.

Files: `dockfly.db`, `secret.key` (session HMAC key), `encryption.key` (AES-256-GCM key).

Run with Traefik enabled (cookie name has the `__Host-` prefix); 22 migrations applied in one group.

- Admin email: `admin@example.com`
- Admin name: `Fixture Admin`
- Admin password: `fixture-password-1`
- TOTP secret (base32): `D5S3TU2ED5EHV27SYSOG3I6ACYTBYN2V` (enabled)
- Recovery codes: `dqpdp-m3fp6 5w9tc-ddm3v t6g5x-myn5z qdgqm-d3kzm tb5sy-8yer7 3b4dt-z3t7q pv263-yw9yv agmpg-5mg2e zf62g-hgc6q afs4w-a3mtm`
- API token (admin role, no expiry, name `fixture`, prefix `dfy_c2c2d3`):
  `dfy_c2c2d35cf82f11e2b68a18bd5a71cf0a6437cbd7bbaa06af`
- Session cookie issued by `POST /api/auth/login/2fa` (user 1, session version 0, expires 2026-12-26 00:00:53 UTC):
  `__Host-dockfly_session=1.0.1798243253.BaRChb2DhA-sY5R-KOMAKOFGMViw_CSg0yImVsTGbjA`
  It verifies with `secret.key` until its expiry; a later test should check the signature, not the expiry.
