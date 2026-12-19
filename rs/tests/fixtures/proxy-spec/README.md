# proxy-spec

`snapshot.json` and `cases.json` record what Traefik 3.7.16 (langres, go1.26.10) does with the
configuration Go generates from the snapshot. Written by `TestCaptureProxySpec` in
`internal/proxyspec`; the test refuses any Traefik that is not 3.7.

After a recapture, rerun `rs/tests/fixtures/make-go-proxy-fixture.sh` and commit everything:
certificates and password hashes are regenerated each time.
