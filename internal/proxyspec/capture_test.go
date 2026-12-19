// Package proxyspec records what real Traefik does with the configuration Go
// generates. The Rust proxy (rs/) must reproduce the recorded behavior.
//
// The capture is skipped unless DOCKFLY_CAPTURE=1 and TRAEFIK_BIN point at a
// Traefik v3.7 binary:
//
//	DOCKFLY_CAPTURE=1 TRAEFIK_BIN=/path/to/traefik go test ./internal/proxyspec -run TestCaptureProxySpec
//
// After a recapture, rerun rs/tests/fixtures/make-go-proxy-fixture.sh and commit
// everything: certificates and password hashes are regenerated each time.
package proxyspec

import (
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/rsa"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/base64"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"io"
	"math/big"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"

	"golang.org/x/crypto/bcrypt"

	"github.com/dockfly/dockfly/internal/routing"
	"github.com/dockfly/dockfly/internal/store"
	"github.com/dockfly/dockfly/internal/traefik"
)

const (
	httpAddr  = "127.0.0.1:18080"
	httpsAddr = "127.0.0.1:18443"
	// Traefik's own certificate, recorded as "default" so the comparison needs no Traefik literal.
	traefikDefaultCN = "TRAEFIK DEFAULT CERT"
)

var upstreamPorts = map[string]int{"a": 19101, "b": 19102, "c": 19103, "w": 19104, "s": 19105, "tls": 19106}

// ---- fixture file formats ----

type caseReq struct {
	Method  string            `json:"method"`
	Scheme  string            `json:"scheme"`
	Host    string            `json:"host"`
	SNI     string            `json:"sni,omitempty"`
	Path    string            `json:"path"`
	Headers map[string]string `json:"headers"`
}

type upstreamSeen struct {
	Name    string            `json:"name"`
	Method  string            `json:"method"`
	Path    string            `json:"path"`
	Host    string            `json:"host"`
	Headers map[string]string `json:"headers"`
}

type caseExpect struct {
	Status   int               `json:"status"`
	Headers  map[string]string `json:"headers"`
	Body     *string           `json:"body,omitempty"`
	CertCN   string            `json:"cert_cn,omitempty"`
	Upstream *upstreamSeen     `json:"upstream,omitempty"`
}

type specCase struct {
	Name    string     `json:"name"`
	Request caseReq    `json:"request"`
	Expect  caseExpect `json:"expect"`
}

// ---- certificates ----

func pemBlock(typ string, der []byte) []byte {
	return pem.EncodeToMemory(&pem.Block{Type: typ, Bytes: der})
}

func ecKeyPEM(t *testing.T, k *ecdsa.PrivateKey) []byte {
	t.Helper()
	der, err := x509.MarshalECPrivateKey(k)
	if err != nil {
		t.Fatal(err)
	}
	return pemBlock("EC PRIVATE KEY", der)
}

func selfSigned(t *testing.T, tpl *x509.Certificate, pub, priv any) []byte {
	t.Helper()
	tpl.SerialNumber = big.NewInt(time.Now().UnixNano())
	tpl.KeyUsage = x509.KeyUsageDigitalSignature
	tpl.ExtKeyUsage = []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth}
	der, err := x509.CreateCertificate(rand.Reader, tpl, tpl, pub, priv)
	if err != nil {
		t.Fatal(err)
	}
	return pemBlock("CERTIFICATE", der)
}

func newEC(t *testing.T) *ecdsa.PrivateKey {
	t.Helper()
	k, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	return k
}

func writeFile(t *testing.T, path string, data []byte) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, data, 0o644); err != nil {
		t.Fatal(err)
	}
}

func writeJSON(t *testing.T, path string, v any) {
	t.Helper()
	data, err := json.MarshalIndent(v, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	writeFile(t, path, append(data, '\n'))
}

// writeCerts writes every certificate fixture under dir.
func writeCerts(t *testing.T, dir string) {
	t.Helper()
	from, to := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC), time.Date(2099, 1, 1, 0, 0, 0, 0, time.UTC)

	own := newEC(t)
	writeFile(t, filepath.Join(dir, "own.crt"), selfSigned(t, &x509.Certificate{
		Subject: pkix.Name{CommonName: "own.com"}, DNSNames: []string{"own.com", "*.own.com"}, NotBefore: from, NotAfter: to,
	}, &own.PublicKey, own))
	writeFile(t, filepath.Join(dir, "own.key"), ecKeyPEM(t, own))
	writeFile(t, filepath.Join(dir, "other.key"), ecKeyPEM(t, newEC(t))) // does not match any certificate

	rk, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}
	pkcs8, err := x509.MarshalPKCS8PrivateKey(rk)
	if err != nil {
		t.Fatal(err)
	}
	writeFile(t, filepath.Join(dir, "rsa.crt"), selfSigned(t, &x509.Certificate{
		Subject: pkix.Name{CommonName: "rsa.test"}, NotBefore: from, NotAfter: to,
	}, &rk.PublicKey, rk))
	writeFile(t, filepath.Join(dir, "rsa.key"), pemBlock("PRIVATE KEY", pkcs8))

	// No subject and no SANs: a certificate that names no domain.
	nd := newEC(t)
	writeFile(t, filepath.Join(dir, "nodomain.crt"), selfSigned(t, &x509.Certificate{NotBefore: from, NotAfter: to}, &nd.PublicKey, nd))
	writeFile(t, filepath.Join(dir, "nodomain.key"), ecKeyPEM(t, nd))

	// The five certificates of traefik.TestCertStatus, at now = 2026-10-20T12:00:00Z.
	now := time.Date(2026, 10, 20, 12, 0, 0, 0, time.UTC)
	day := 24 * time.Hour
	statusCert := func(domain string, nb, na time.Time, issuer string) map[string]any {
		k := newEC(t)
		c := selfSigned(t, &x509.Certificate{
			Subject: pkix.Name{CommonName: issuer}, DNSNames: []string{domain}, NotBefore: nb, NotAfter: na,
		}, &k.PublicKey, k)
		return map[string]any{"domain": map[string]any{"main": domain}, "certificate": base64.StdEncoding.EncodeToString(c)}
	}
	writeJSON(t, filepath.Join(dir, "status-acme.json"), map[string]any{traefik.CertResolver: map[string]any{"Certificates": []any{
		statusCert("ok.com", now.Add(-10*day), now.Add(80*day), "R11"),
		statusCert("soon.com", now.Add(-80*day), now.Add(5*day), "R11"),
		statusCert("expired.com", now.Add(-100*day), now.Add(-day), "R11"),
		statusCert("renewing.com", now.Add(-70*day), now.Add(20*day), "(STAGING) Ersatz Edamame E1"),
		statusCert("old.com", now.Add(-day), now.Add(89*day), "R11"),
	}}})

	// A Traefik v3.7 acme.json: an RSA account per resolver and certificates with keys.
	acct, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}
	account := func(n int) map[string]any {
		return map[string]any{
			"Email": "admin@example.com",
			"Registration": map[string]any{
				"body": map[string]any{"status": "valid", "contact": []string{"mailto:admin@example.com"}},
				"uri":  fmt.Sprintf("https://acme-v02.api.letsencrypt.org/acme/acct/%d", 1000+n),
			},
			"PrivateKey": base64.StdEncoding.EncodeToString(x509.MarshalPKCS1PrivateKey(acct)),
			"KeyType":    "4096",
		}
	}
	stored := func(main string, sans []string) map[string]any {
		k := newEC(t)
		names := append([]string{main}, sans...)
		c := selfSigned(t, &x509.Certificate{
			Subject: pkix.Name{CommonName: strings.TrimPrefix(main, "*.")}, DNSNames: names, NotBefore: from, NotAfter: to,
		}, &k.PublicKey, k)
		domain := map[string]any{"main": main}
		if len(sans) > 0 {
			domain["sans"] = sans
		}
		return map[string]any{
			"domain":      domain,
			"certificate": base64.StdEncoding.EncodeToString(c),
			"key":         base64.StdEncoding.EncodeToString(ecKeyPEM(t, k)),
			"Store":       "default",
		}
	}
	writeJSON(t, filepath.Join(dir, "traefik-acme.json"), map[string]any{
		"letsencrypt":    map[string]any{"Account": account(1), "Certificates": []any{stored("imported.test", nil)}},
		"dns-cloudflare": map[string]any{"Account": account(2), "Certificates": []any{stored("*.imported.test", []string{"imported.test"})}},
	})
}

// ---- upstreams ----

type upstream struct {
	name string
	hits chan upstreamSeen
}

// seenHeaders keeps the headers the spec records, matched case-insensitively
// (Go's server canonicalizes names, but X_Forwarded_For is only a lookalike).
func seenHeaders(r *http.Request) map[string]string {
	out := map[string]string{}
	for _, want := range []string{"X-Forwarded-For", "X-Forwarded-Proto", "X-Forwarded-Host", "X-Forwarded-Port",
		"X-Forwarded-Prefix", "X-Real-Ip", "Authorization", "X_Forwarded_For"} {
		for k, v := range r.Header {
			if strings.EqualFold(k, want) {
				out[want] = strings.Join(v, ", ")
				if want == "Authorization" {
					out[want] = "present"
				}
			}
		}
	}
	return out
}

func startUpstream(t *testing.T, name string, useTLS bool) *upstream {
	t.Helper()
	u := &upstream{name: name, hits: make(chan upstreamSeen, 16)}
	srv := &http.Server{Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seen := upstreamSeen{Name: name, Method: r.Method, Path: r.URL.RequestURI(), Host: r.Host, Headers: seenHeaders(r)}
		u.hits <- seen // before answering, so the capture never races the response
		switch {
		case name == "s" && r.URL.Path == "/big":
			w.Header().Set("Content-Type", "text/html; charset=utf-8")
			io.WriteString(w, strings.Repeat("<p>big</p>\n", 4096)[:4096])
		case name == "s" && r.URL.Path == "/small":
			w.Header().Set("Content-Type", "text/html; charset=utf-8")
			io.WriteString(w, strings.Repeat("s", 100))
		default:
			w.Header().Set("Content-Type", "application/json")
			json.NewEncoder(w).Encode(seen)
		}
	})}
	ln, err := net.Listen("tcp", fmt.Sprintf("127.0.0.1:%d", upstreamPorts[name]))
	if err != nil {
		t.Fatal(err)
	}
	if useTLS {
		k := newEC(t)
		certPEM := selfSigned(t, &x509.Certificate{
			Subject: pkix.Name{CommonName: "upstream.local"}, IPAddresses: []net.IP{net.ParseIP("127.0.0.1")},
			NotBefore: time.Now().Add(-time.Hour), NotAfter: time.Now().Add(24 * time.Hour),
		}, &k.PublicKey, k)
		pair, err := tls.X509KeyPair(certPEM, ecKeyPEM(t, k))
		if err != nil {
			t.Fatal(err)
		}
		ln = tls.NewListener(ln, &tls.Config{Certificates: []tls.Certificate{pair}})
	}
	go srv.Serve(ln)
	t.Cleanup(func() { srv.Close() })
	return u
}

// ---- the snapshot ----

type resolverEntry struct {
	Domains  []string `json:"domains"`
	Resolver string   `json:"resolver"`
}

type certEntry struct {
	Domains []string `json:"domains"`
	Cert    string   `json:"cert"`
	Key     string   `json:"key"`
}

type previewEntry struct {
	ID      int64  `json:"id"`
	Preview string `json:"preview"`
}

type previewsFile struct {
	Domain       string                    `json:"domain"`
	AccessListID *int64                    `json:"access_list_id"`
	BySite       map[string][]previewEntry `json:"by_site"`
}

type snapshotFile struct {
	Hosts          []*store.ProxyHost    `json:"hosts"`
	Sites          []*store.Site         `json:"sites"`
	Apps           []*store.App          `json:"apps"`
	Redirects      []*store.RedirectHost `json:"redirects"`
	Streams        []*store.Stream       `json:"streams"`
	AccessLists    []*store.AccessList   `json:"access_lists"`
	Previews       previewsFile          `json:"previews"`
	StaticURL      string                `json:"static_url"`
	Resolvers      []resolverEntry       `json:"resolvers"`
	CustomCerts    []certEntry           `json:"custom_certs"`
	TrustedProxies []string              `json:"trusted_proxies"`
}

func i64(v int64) *int64 { return &v }

func upURL(name string) (host string, port int) {
	return "127.0.0.1", upstreamPorts[name]
}

func buildSnapshot(t *testing.T) snapshotFile {
	t.Helper()
	at := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	hash := func(pw string) string {
		h, err := bcrypt.GenerateFromPassword([]byte(pw), bcrypt.DefaultCost)
		if err != nil {
			t.Fatal(err)
		}
		return string(h)
	}
	host := func(id int64, domains []string, target string, mod func(*store.ProxyHost)) *store.ProxyHost {
		h, p := upURL(target)
		ph := &store.ProxyHost{
			ID: id, Domains: domains, TargetType: "external", ForwardScheme: "http", ForwardHost: h, ForwardPort: p,
			PreserveHost: true, Enabled: true, Locations: []store.ProxyLocation{}, CreatedAt: at, UpdatedAt: at,
		}
		if mod != nil {
			mod(ph)
		}
		return ph
	}
	loc := func(path, target string, mod func(*store.ProxyLocation)) store.ProxyLocation {
		h, p := upURL(target)
		l := store.ProxyLocation{
			Path: path, TargetType: "external", ForwardScheme: "http", ForwardHost: h, ForwardPort: p, Access: store.LocationAccessInherit,
		}
		if mod != nil {
			mod(&l)
		}
		return l
	}
	redirect := func(id int64, domain, target string, permanent, preservePath, ssl bool) *store.RedirectHost {
		return &store.RedirectHost{ID: id, Domains: []string{domain}, Target: target, Permanent: permanent,
			PreservePath: preservePath, SSL: ssl, Enabled: true, CreatedAt: at, UpdatedAt: at}
	}

	return snapshotFile{
		Hosts: []*store.ProxyHost{
			host(1, []string{"plain.test"}, "a", nil),
			host(2, []string{"nohost.test"}, "b", func(h *store.ProxyHost) { h.PreserveHost = false }),
			host(3, []string{"secure.own.com"}, "a", func(h *store.ProxyHost) { h.SSL, h.ForceHTTPS, h.HSTS = true, true, true }),
			host(4, []string{"tls.test"}, "tls", func(h *store.ProxyHost) { h.ForwardScheme, h.SkipTLSVerify = "https", true }),
			host(5, []string{"app.test"}, "a", func(h *store.ProxyHost) {
				h.AccessListID = i64(1)
				h.Locations = []store.ProxyLocation{
					loc("/api/v2", "b", func(l *store.ProxyLocation) { l.StripPrefix, l.Access = true, store.LocationAccessPublic }),
					loc("/admin", "c", func(l *store.ProxyLocation) { l.Access, l.AccessListID = store.LocationAccessList, i64(2) }),
					loc("/api", "c", nil),
				}
			}),
			host(6, []string{"ip.test"}, "a", func(h *store.ProxyHost) { h.AccessListID = i64(3) }),
			host(7, []string{"gone.test"}, "a", func(h *store.ProxyHost) { h.AccessListID = i64(99) }),
			host(8, []string{"*.wild.test"}, "w", func(h *store.ProxyHost) {
				h.Locations = []store.ProxyLocation{loc("/very/long/location/path", "c", nil)}
			}),
			host(9, []string{"app.wild.test"}, "a", nil),
		},
		Sites: []*store.Site{{
			ID: 1, Name: "site", Domains: []string{"site.test"}, Locations: []store.ProxyLocation{}, CreatedAt: at, UpdatedAt: at,
		}},
		Apps: []*store.App{},
		Redirects: []*store.RedirectHost{
			redirect(1, "old.test", "https://new.test", true, true, false),
			redirect(2, "temp.test", "https://new.test/landing", false, false, false),
			redirect(3, "oldssl.own.com", "https://new.test", true, false, true),
		},
		Streams: []*store.Stream{},
		AccessLists: []*store.AccessList{
			{ID: 1, Name: "team", Users: []store.AccessUser{{Username: "ana", PasswordHash: hash("secret1")}}, AllowIPs: []string{"10.0.0.0/8"}, CreatedAt: at},
			{ID: 2, Name: "admins", Users: []store.AccessUser{{Username: "bob", PasswordHash: hash("secret2")}}, AllowIPs: []string{}, CreatedAt: at},
			{ID: 3, Name: "local", Users: []store.AccessUser{}, AllowIPs: []string{"127.0.0.1/32"}, CreatedAt: at},
		},
		Previews:  previewsFile{BySite: map[string][]previewEntry{}},
		StaticURL: fmt.Sprintf("http://127.0.0.1:%d", upstreamPorts["s"]),
		Resolvers: []resolverEntry{
			{Domains: []string{"secure.own.com"}, Resolver: traefik.NoResolver},
			{Domains: []string{"oldssl.own.com"}, Resolver: traefik.NoResolver},
		},
		CustomCerts:    []certEntry{{Domains: []string{"own.com", "*.own.com"}, Cert: "own.crt", Key: "own.key"}},
		TrustedProxies: []string{},
	}
}

// ---- the cases ----

func get(name, host, path string, headers map[string]string) specCase {
	return specCase{Name: name, Request: caseReq{Method: "GET", Scheme: "http", Host: host, Path: path, Headers: headers}}
}

func secure(c specCase) specCase {
	c.Request.Scheme = "https"
	c.Request.SNI = c.Request.Host
	return c
}

func withSNI(c specCase, sni string) specCase {
	c.Request.SNI = sni
	return c
}

func basic(user, pass string) map[string]string {
	return map[string]string{"Authorization": "Basic " + base64.StdEncoding.EncodeToString([]byte(user+":"+pass))}
}

func buildCases() []specCase {
	var cases []specCase
	for _, h := range []string{"plain.test", "nohost.test", "secure.own.com", "tls.test", "app.test", "ip.test", "gone.test",
		"x.wild.test", "app.wild.test", "old.test", "temp.test", "oldssl.own.com", "site.test"} {
		cases = append(cases, get("http "+h, h, "/", nil))
	}

	post := get("http POST secure.own.com", "secure.own.com", "/submit", nil)
	post.Request.Method = "POST"
	cases = append(cases,
		get("http secure.own.com with path and query", "secure.own.com", "/a/b?c=d", nil),
		post,
		secure(get("https secure.own.com", "secure.own.com", "/", nil)),
		secure(get("https plain.test has no TLS route", "plain.test", "/", nil)),

		get("http unknown host", "unknown.test", "/", nil),
		secure(get("https unknown SNI", "unknown.test", "/", nil)),
		secure(get("https unknown host under the custom certificate", "unknown.own.com", "/", nil)),

		get("http Host with an explicit port", "plain.test:8080", "/", nil),
		withSNI(secure(get("https Host with an explicit port", "secure.own.com:8443", "/", nil)), "secure.own.com"),
		get("http nohost.test with a path", "nohost.test", "/x/y?z=1", nil),

		get("app.test / is denied by the IP list even with credentials", "app.test", "/", basic("ana", "secret1")),
		get("app.test /admin without credentials", "app.test", "/admin/x", nil),
		get("app.test /admin with credentials", "app.test", "/admin/x", basic("bob", "secret2")),
		get("app.test /admin with wrong credentials", "app.test", "/admin/x", basic("bob", "nope")),
		get("app.test /admin with another list's credentials", "app.test", "/admin/x", basic("ana", "secret1")),
		get("app.test /api/v2 strips the prefix", "app.test", "/api/v2/x?q=1", nil),
		get("app.test /api/v2 exactly", "app.test", "/api/v2", nil),
		get("app.test /api/v2 wins over /api", "app.test", "/api/v2/deep/er", basic("ana", "secret1")),
		get("app.test /api inherits the host's list", "app.test", "/api/x", nil),
		get("app.test PathPrefix is a string prefix (/api/v2x matches /api/v2)", "app.test", "/api/v2x", nil),

		get("ip.test no credentials", "ip.test", "/", nil),
		get("ip.test with X-Forwarded-For", "ip.test", "/", map[string]string{"X-Forwarded-For": "1.2.3.4"}),
		get("ip.test with X_Forwarded_For", "ip.test", "/", map[string]string{"X_Forwarded_For": "1.2.3.4"}),
		get("gone.test missing access list", "gone.test", "/", nil),

		get("x.wild.test", "x.wild.test", "/", nil),
		get("x.wild.test location", "x.wild.test", "/very/long/location/path/z", nil),
		get("app.wild.test", "app.wild.test", "/", nil),
		get("app.wild.test long location stays on the concrete host", "app.wild.test", "/very/long/location/path", nil),
		get("a.b.wild.test is two levels", "a.b.wild.test", "/", nil),

		get("old.test preserves the path", "old.test", "/a/b?c=d", nil),
		get("temp.test is temporary and drops the path", "temp.test", "/x", nil),
		secure(get("https oldssl.own.com", "oldssl.own.com", "/p?q=1", nil)),
		get("http oldssl.own.com with path", "oldssl.own.com", "/p?q=1", nil),

		get("site.test /big compressed", "site.test", "/big", map[string]string{"Accept-Encoding": "gzip, br, zstd"}),
		get("site.test /small is not compressed", "site.test", "/small", map[string]string{"Accept-Encoding": "gzip, br, zstd"}),
		get("site.test /big gzip only", "site.test", "/big", map[string]string{"Accept-Encoding": "gzip"}),
		get("site.test /big without Accept-Encoding", "site.test", "/big", nil),

		get("tls.test upstream with skip_tls_verify", "tls.test", "/t?u=1", nil),
	)
	return cases
}

// send performs one case against Traefik and records what came back.
func send(t *testing.T, c specCase, ups map[string]*upstream) caseExpect {
	t.Helper()
	for _, u := range ups {
		for len(u.hits) > 0 {
			<-u.hits
		}
	}
	addr := httpAddr
	if c.Request.Scheme == "https" {
		addr = httpsAddr
	}
	client := &http.Client{
		Timeout: 10 * time.Second,
		Transport: &http.Transport{
			DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
				return (&net.Dialer{Timeout: 5 * time.Second}).DialContext(ctx, "tcp", addr)
			},
			TLSClientConfig:    &tls.Config{InsecureSkipVerify: true, ServerName: c.Request.SNI},
			DisableCompression: true, // we choose Accept-Encoding and look at the raw answer
			DisableKeepAlives:  true,
		},
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}
	req, err := http.NewRequest(c.Request.Method, c.Request.Scheme+"://"+c.Request.Host+c.Request.Path, nil)
	if err != nil {
		t.Fatalf("%s: %v", c.Name, err)
	}
	for k, v := range c.Request.Headers {
		req.Header[k] = []string{v} // verbatim: X_Forwarded_For must not be canonicalized
	}
	resp, err := client.Do(req)
	if err != nil {
		t.Fatalf("%s: %v", c.Name, err)
	}
	defer resp.Body.Close()
	body, _ := io.ReadAll(resp.Body)

	exp := caseExpect{Status: resp.StatusCode, Headers: map[string]string{}}
	for _, h := range []string{"Location", "Strict-Transport-Security", "WWW-Authenticate", "Content-Encoding"} {
		if v := resp.Header.Get(h); v != "" {
			exp.Headers[h] = v
		}
	}
	if resp.TLS != nil && len(resp.TLS.PeerCertificates) > 0 {
		exp.CertCN = resp.TLS.PeerCertificates[0].Subject.CommonName
		if exp.CertCN == traefikDefaultCN {
			exp.CertCN = "default"
		}
	}
	var hits []upstreamSeen
	for _, u := range ups {
		for len(u.hits) > 0 {
			hits = append(hits, <-u.hits)
		}
	}
	switch len(hits) {
	case 0:
		s := string(body) // answered by the proxy itself
		exp.Body = &s
	case 1:
		exp.Upstream = &hits[0]
	default:
		t.Fatalf("%s: %d upstreams were hit: %+v", c.Name, len(hits), hits)
	}
	return exp
}

func TestCaptureProxySpec(t *testing.T) {
	bin := os.Getenv("TRAEFIK_BIN")
	if os.Getenv("DOCKFLY_CAPTURE") != "1" || bin == "" {
		t.Skip("set DOCKFLY_CAPTURE=1 and TRAEFIK_BIN to capture Traefik's behavior")
	}
	if out, err := exec.Command(bin, "version").CombinedOutput(); err != nil || !strings.Contains(string(out), "3.7") {
		t.Fatalf("TRAEFIK_BIN must be Traefik v3.7, got %v:\n%s", err, out)
	}
	fixtures, err := filepath.Abs("../../rs/tests/fixtures")
	if err != nil {
		t.Fatal(err)
	}
	certDir := filepath.Join(fixtures, "certs")
	writeCerts(t, certDir)

	ups := map[string]*upstream{}
	for name := range upstreamPorts {
		ups[name] = startUpstream(t, name, name == "tls")
	}

	snap := buildSnapshot(t)
	rsnap := routing.Snapshot{
		Hosts: snap.Hosts, Sites: snap.Sites, Apps: snap.Apps, Redirects: snap.Redirects, Streams: snap.Streams,
		AccessLists: snap.AccessLists, StaticURL: snap.StaticURL,
		Resolver: func(domains []string) string {
			for _, r := range snap.Resolvers {
				if strings.Join(r.Domains, ",") == strings.Join(domains, ",") {
					return r.Resolver
				}
			}
			t.Fatalf("no resolver recorded for %v", domains)
			return ""
		},
	}
	for _, c := range snap.CustomCerts {
		rsnap.Certificates = append(rsnap.Certificates, traefik.CertFile{Cert: filepath.Join(certDir, c.Cert), Key: filepath.Join(certDir, c.Key)})
	}
	plan := routing.Build(rsnap)

	dataDir := t.TempDir()
	opts := traefik.Options{DataDir: dataDir, HTTPAddr: httpAddr, HTTPSAddr: httpsAddr, LogLevel: "INFO", TrustedProxies: snap.TrustedProxies}
	if err := traefik.WriteStatic(opts); err != nil {
		t.Fatal(err)
	}
	if err := traefik.WriteDynamic(opts, plan.Dynamic); err != nil {
		t.Fatal(err)
	}

	logPath := filepath.Join(dataDir, "traefik.log")
	logFile, err := os.Create(logPath)
	if err != nil {
		t.Fatal(err)
	}
	defer logFile.Close()
	cmd := exec.Command(bin, "--configFile="+opts.StaticFile())
	cmd.Stdout, cmd.Stderr = logFile, logFile
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	exited := make(chan struct{})
	go func() { cmd.Wait(); close(exited) }()
	t.Cleanup(func() {
		_ = cmd.Process.Signal(syscall.SIGTERM)
		select {
		case <-exited:
		case <-time.After(10 * time.Second):
			_ = cmd.Process.Kill()
			<-exited
		}
	})

	// Ready when both ports answer and the file provider has loaded the routes.
	ready := false
	for deadline := time.Now().Add(30 * time.Second); time.Now().Before(deadline) && !ready; time.Sleep(200 * time.Millisecond) {
		select {
		case <-exited:
			log, _ := os.ReadFile(logPath)
			t.Fatalf("traefik exited early:\n%s", log)
		default:
		}
		for _, a := range []string{httpAddr, httpsAddr} {
			c, err := net.DialTimeout("tcp", a, time.Second)
			if err != nil {
				goto retry
			}
			c.Close()
		}
		if r, err := http.NewRequest("GET", "http://"+httpAddr+"/", nil); err == nil {
			r.Host = "plain.test"
			if resp, err := http.DefaultClient.Do(r); err == nil {
				resp.Body.Close()
				ready = resp.StatusCode == 200
			}
		}
		if ready {
			// The custom certificate loads together with the routes; check it too.
			conn, err := tls.Dial("tcp", httpsAddr, &tls.Config{InsecureSkipVerify: true, ServerName: "secure.own.com"})
			ready = err == nil && conn.ConnectionState().PeerCertificates[0].Subject.CommonName == "own.com"
			if conn != nil {
				conn.Close()
			}
		}
	retry:
	}
	if !ready {
		log, _ := os.ReadFile(logPath)
		t.Fatalf("traefik did not become ready:\n%s", log)
	}

	cases := buildCases()
	for i := range cases {
		cases[i].Expect = send(t, cases[i], ups)
		if cases[i].Request.Headers == nil {
			cases[i].Request.Headers = map[string]string{}
		}
	}

	specDir := filepath.Join(fixtures, "proxy-spec")
	writeJSON(t, filepath.Join(specDir, "snapshot.json"), snap)
	writeJSON(t, filepath.Join(specDir, "cases.json"), cases)
	t.Logf("recorded %d cases", len(cases))
}
