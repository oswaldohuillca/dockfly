package pages

// TestCapturePagesSpec records how Server answers a set of requests so the Rust
// static server (rs/) can be tested against Go. It is skipped unless
// DOCKFLY_CAPTURE=1:
//
//	DOCKFLY_CAPTURE=1 go test ./internal/pages -run TestCapturePagesSpec
//
// It rewrites rs/tests/fixtures/pages-spec/ and the output is deterministic.
// Production runs Go in a scratch image with no mime tables, so the
// Content-Type of a file whose extension is outside Go's built-in table (or
// that has none) is the content sniff. The capture records that answer
// whatever the host has in /etc/mime.types.

import (
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path"
	"path/filepath"
	"strings"
	"testing"
	"time"
	"unicode/utf8"
)

var captureMTime = time.Date(2020, 1, 2, 3, 4, 5, 0, time.UTC)

// Headers kept in the recording: the ones the server sets plus the ones the
// _headers files of the trees set.
var recordedHeaders = []string{
	"Allow", "Cache-Control", "Content-Type", "Content-Length", "Content-Range", "Accept-Ranges",
	"Location", "ETag", "Last-Modified", "X-Content-Type-Options",
	"X-Frame-Options", "X-Custom", "X-Cookie-Rule", "Set-Cookie",
}

// Extensions of Go 1.26.10's built-in mime table (builtinTypesLower in src/mime/type.go);
// they apply in a scratch image too. The other extensions are sniffed.
var builtinExt = map[string]bool{
	".ai": true, ".apk": true, ".apng": true, ".avif": true, ".bin": true, ".bmp": true, ".com": true,
	".css": true, ".csv": true, ".doc": true, ".docx": true, ".ehtml": true, ".eml": true,
	".eps": true, ".exe": true, ".flac": true, ".gif": true, ".gz": true, ".htm": true, ".html": true,
	".ico": true, ".ics": true, ".jfif": true, ".jpeg": true, ".jpg": true, ".js": true,
	".json": true, ".m4a": true, ".mjs": true, ".mp3": true, ".mp4": true, ".oga": true, ".ogg": true,
	".ogv": true, ".opus": true, ".pdf": true, ".pjp": true, ".pjpeg": true, ".png": true,
	".ppt": true, ".pptx": true, ".ps": true, ".rdf": true, ".rtf": true, ".shtml": true,
	".svg": true, ".text": true, ".tif": true, ".tiff": true, ".txt": true, ".vtt": true,
	".wasm": true, ".wav": true, ".webm": true, ".webp": true, ".xbl": true, ".xbm": true,
	".xht": true, ".xhtml": true, ".xls": true, ".xlsx": true, ".xml": true, ".xsl": true,
	".zip": true,
}

const (
	png  = "\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89"
	webp = "RIFF\x1a\x00\x00\x00WEBPVP8 \x0e\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
)

var captureTrees = map[string]map[string]string{
	"site": {
		"index.html":       "<!doctype html><h1>home</h1>\n",
		"about.html":       "<!doctype html><h1>about</h1>\n",
		"docs/index.html":  "<!doctype html><h1>docs</h1>\n",
		"404.html":         "<!doctype html><h1>custom 404</h1>\n",
		"style.css":        "body{color:red}\n",
		"app.js":           "console.log(1)\n",
		"mod.mjs":          "export default 1\n",
		"data.json":        "{\"a\":1}\n",
		"logo.svg":         "<svg xmlns=\"http://www.w3.org/2000/svg\"/>\n",
		"pic.png":          png,
		"pic.webp":         webp,
		"font.woff2":       "wOF2\x00\x01\x00\x00\x00\x00\x00\x10",
		"mod.wasm":         "\x00asm\x01\x00\x00\x00",
		"notes.txt":        "plain notes\n",
		"feed.xml":         "<?xml version=\"1.0\"?><feed/>\n",
		"site.webmanifest": "{\"name\":\"x\"}\n",
		"file.xyz":         "unknown extension text\n",
		"noext":            "text without extension\n",
		"noext-bin":        png,
		"noext-html":       "<!DOCTYPE html><p>sniffed</p>\n",
		".env":             "SECRET=1\n",
		".well-known/x":    "verification\n",
		"a b.txt":          "with space\n",
		"ñandú.txt":        "non ascii\n",
		"range.txt":        "0123456789abcdef",
		// Binary bytes that do not sniff to the type the built-in table gives their extension.
		"pic.gif":     "\x00\x01\x02\x03GIF",
		"doc.pdf":     "\x00\x01\x02\x03PDF",
		"favicon.ico": "\x01\x02\x03\x04ICO",
	},
	"bare": {"index.html": "<!doctype html><h1>bare</h1>\n"},
	"rules": {
		"index.html":  "<!doctype html><h1>rules home</h1>\n",
		"about.html":  "<!doctype html><h1>rules about</h1>\n",
		"real.html":   "<!doctype html><h1>real</h1>\n",
		"cookie.html": "<!doctype html><h1>cookie</h1>\n",
		"data.unk":    "plain data\n",
		"raw.unk":     "<!DOCTYPE html><p>raw</p>\n",
		"pic.gif":     "\x00\x01\x02\x03GIF",
		"_redirects": `# comment
/old /new 301
/temp /new 302
/see /new 303
/tmp307 /new 307
/perm308 /new 308
/default /new
/blog/* /posts/:splat 301
/user/:id /profile/:id 302
/withq /target?x=1 301
/noq /target 301
/rw/* /real.html 200
/rwmissing /nothere.html 200
/about /real.html 200
/real /new 301
/force /new 301!
/evil //evil.com 301
/back /a\b 301
/abs /https://x 301
/rw-unk /raw.unk 200
/rw-gif /pic.gif 200
`,
		"_headers": `/*
  X-Frame-Options: DENY
  X-Custom: all
/about
  X-Custom: about
  Cache-Control: public, max-age=60
/index.html
  ! X-Content-Type-Options
/real.html
  ! Cache-Control
/data.unk
  Content-Type: application/x-custom
/cookie
  Set-Cookie: a=b
  X-Cookie-Rule: yes
`,
	},
}

type specRoute struct {
	Dir          string `json:"dir"`
	SPA          bool   `json:"spa"`
	DeploymentID int64  `json:"deployment_id"`
}

type specReq struct {
	Method  string            `json:"method"`
	Host    string            `json:"host"`
	Path    string            `json:"path"`
	Headers map[string]string `json:"headers"`
}

type specExpect struct {
	Status  int               `json:"status"`
	Headers map[string]string `json:"headers"`
	Body    string            `json:"body"`
	BodyB64 string            `json:"body_base64,omitempty"`
	// Set only for a request with several ranges: Go answers multipart/byteranges
	// and the Rust server deliberately answers the whole file with 200.
	ContentTypePrefix string `json:"content_type_prefix,omitempty"`
	RustDiffers       bool   `json:"rust_differs,omitempty"`
}

type specCase struct {
	Name    string     `json:"name"`
	Request specReq    `json:"request"`
	Expect  specExpect `json:"expect"`
}

type specFile struct {
	MTimeUnix int64                `json:"mtime_unix"`
	Routes    map[string]specRoute `json:"routes"`
	Cases     []specCase           `json:"cases"`
}

func TestCapturePagesSpec(t *testing.T) {
	if os.Getenv("DOCKFLY_CAPTURE") != "1" {
		t.Skip("set DOCKFLY_CAPTURE=1 to record the static server's behavior")
	}
	out, err := filepath.Abs("../../rs/tests/fixtures/pages-spec")
	if dir := os.Getenv("DOCKFLY_CAPTURE_OUT"); dir != "" {
		out, err = filepath.Abs(dir)
	}
	if err != nil {
		t.Fatal(err)
	}
	if entries, err := os.ReadDir(out); err == nil && len(entries) > 0 {
		if _, err := os.Stat(filepath.Join(out, "cases.json")); err != nil {
			t.Fatalf("%s exists, is not empty and has no cases.json: refusing to delete it", out)
		}
	}
	if err := os.RemoveAll(out); err != nil {
		t.Fatal(err)
	}
	for name, files := range captureTrees {
		for rel, content := range files {
			p := filepath.Join(out, "sites", name, rel)
			if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(p, []byte(content), 0o644); err != nil {
				t.Fatal(err)
			}
			if err := os.Chtimes(p, captureMTime, captureMTime); err != nil {
				t.Fatal(err)
			}
		}
	}

	routes := map[string]specRoute{
		"site.example.com":       {"site", false, 1},
		"spa.example.com":        {"site", true, 2},
		"bare.example.com":       {"bare", false, 3},
		"spabare.example.com":    {"bare", true, 4},
		"rules.example.com":      {"rules", false, 5},
		"empty.example.com":      {"", false, 0},
		"gone.example.com":       {"gone", false, 6}, // folder missing on purpose
		"*.wild.example.com":     {"site", false, 7},
		"exact.wild.example.com": {"bare", false, 8},
	}
	table := map[string]Route{}
	for host, r := range routes {
		dir := ""
		if r.Dir != "" {
			dir = filepath.Join(out, "sites", r.Dir)
		}
		table[host] = Route{Dir: dir, DeploymentID: r.DeploymentID, SPA: r.SPA}
	}
	srv := &Server{}
	srv.SetRoutes(table)
	ts := httptest.NewServer(srv)
	defer ts.Close()
	client := &http.Client{
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
		Transport:     &http.Transport{DisableCompression: true},
	}

	etag := func(depID int64, size int) string {
		return fmt.Sprintf(`"%d-%x-%x"`, depID, size, captureMTime.UnixNano())
	}
	lastMod := captureMTime.UTC().Format(http.TimeFormat)

	var reqs []specCase
	add := func(name, host, path string, hdr ...string) {
		h := map[string]string{}
		for i := 0; i < len(hdr); i += 2 {
			h[hdr[i]] = hdr[i+1]
		}
		reqs = append(reqs, specCase{Name: name, Request: specReq{Method: "GET", Host: host, Path: path, Headers: h}})
	}
	addM := func(method, name, host, path string) {
		add(name, host, path)
		reqs[len(reqs)-1].Request.Method = method
	}
	const s, sp, b, sb, r = "site.example.com", "spa.example.com", "bare.example.com", "spabare.example.com", "rules.example.com"

	add("root", s, "/")
	add("about-html", s, "/about")
	add("about-explicit", s, "/about.html")
	add("docs-no-slash", s, "/docs")
	add("docs-slash", s, "/docs/")
	add("docs-index-explicit", s, "/docs/index.html")
	add("missing-404html", s, "/nope")
	add("missing-spa-404html", sp, "/nope")
	add("missing-bare", b, "/nope")
	add("missing-spa-bare", sb, "/nope")
	add("missing-nested-spa", sp, "/a/b/c")
	add("root-bare", b, "/")
	addM("HEAD", "head-root", s, "/")
	addM("HEAD", "head-missing", s, "/nope")
	addM("POST", "post-root", s, "/")
	addM("PUT", "put-root", s, "/")
	addM("OPTIONS", "options-root", s, "/")
	add("unknown-host", "nope.example.com", "/")
	add("host-with-port", "site.example.com:8080", "/")
	add("host-upper", "SITE.Example.COM", "/")
	add("wildcard-one-level", "x.wild.example.com", "/")
	add("wildcard-upper", "X.WILD.example.com:81", "/about")
	add("wildcard-two-levels", "x.y.wild.example.com", "/")
	add("wildcard-exact-wins", "exact.wild.example.com", "/")
	add("wildcard-apex", "wild.example.com", "/")
	add("no-deployment", "empty.example.com", "/")
	add("no-deployment-path", "empty.example.com", "/x")
	add("missing-folder", "gone.example.com", "/")

	for _, p := range []string{"/.env", "/_redirects", "/_headers", "/.well-known/x", "/../x", "/%2e%2e/x", "/a%2fb",
		"//x", "//about", "/a%20b.txt", "/%C3%B1and%C3%BA.txt", "/./about", "/docs/../about", "/about/", "/.env/", "/docs/.env"} {
		add("path "+p, s, p)
	}
	add("hidden-redirects-in-rules", r, "/_redirects")
	add("hidden-headers-in-rules", r, "/_headers")

	for _, f := range []string{"index.html", "style.css", "app.js", "mod.mjs", "data.json", "logo.svg", "pic.png", "pic.webp",
		"font.woff2", "mod.wasm", "pic.gif", "doc.pdf", "favicon.ico", "notes.txt", "feed.xml", "site.webmanifest", "file.xyz", "noext", "noext-bin", "noext-html"} {
		add("type "+f, s, "/"+f)
	}

	add("range-first", s, "/range.txt", "Range", "bytes=0-3")
	add("range-middle", s, "/range.txt", "Range", "bytes=4-7")
	add("range-suffix", s, "/range.txt", "Range", "bytes=-4")
	add("range-open-end", s, "/range.txt", "Range", "bytes=10-")
	add("range-past-end-clamped", s, "/range.txt", "Range", "bytes=10-999")
	add("range-unsatisfiable", s, "/range.txt", "Range", "bytes=100-200")
	add("range-bad-unit", s, "/range.txt", "Range", "items=0-1")
	add("range-multiple", s, "/range.txt", "Range", "bytes=0-1,4-5")
	addM("HEAD", "head-range", s, "/range.txt")
	reqs[len(reqs)-1].Request.Headers["Range"] = "bytes=0-3"

	// "<!doctype html><h1>about</h1>\n" is 30 bytes in the site tree.
	aboutTag := etag(1, len(captureTrees["site"]["about.html"]))
	add("inm-match", s, "/about", "If-None-Match", aboutTag)
	add("inm-weak", s, "/about", "If-None-Match", "W/"+aboutTag)
	add("inm-star", s, "/about", "If-None-Match", "*")
	add("inm-mismatch", s, "/about", "If-None-Match", `"other"`)
	add("inm-list", s, "/about", "If-None-Match", `"a", `+aboutTag)
	add("ims-equal", s, "/about", "If-Modified-Since", lastMod)
	add("ims-older", s, "/about", "If-Modified-Since", captureMTime.Add(-time.Hour).UTC().Format(http.TimeFormat))
	add("ims-newer", s, "/about", "If-Modified-Since", captureMTime.Add(time.Hour).UTC().Format(http.TimeFormat))
	add("ims-invalid", s, "/about", "If-Modified-Since", "yesterday")
	add("inm-beats-ims", s, "/about", "If-None-Match", `"other"`, "If-Modified-Since", lastMod)
	add("if-range-match", s, "/range.txt", "Range", "bytes=0-3", "If-Range", etag(1, 16))
	add("if-range-mismatch", s, "/range.txt", "Range", "bytes=0-3", "If-Range", `"other"`)
	add("inm-on-404html", s, "/nope", "If-None-Match", "*")

	for _, p := range []string{"/old", "/temp", "/see", "/tmp307", "/perm308", "/default", "/blog/a/b", "/blog/", "/user/42",
		"/user/42/x", "/withq", "/noq", "/force", "/evil", "/back", "/abs", "/real", "/real.html"} {
		add("rule "+p, r, p)
	}
	add("rule-query-appended", r, "/old?a=1&b=2")
	add("rule-query-not-appended", r, "/withq?a=1")
	add("rule-query-splat", r, "/blog/x?y=1")
	add("rewrite-splat", r, "/rw/anything")
	add("rewrite-missing-target", r, "/rwmissing")
	add("rewrite-to-unknown-ext", r, "/rw-unk")
	add("rewrite-to-gif", r, "/rw-gif")
	add("headers-content-type-unknown-ext", r, "/data.unk")
	add("rules-gif", r, "/pic.gif")
	add("rewrite-existing-file-wins", r, "/about")
	add("rewrite-existing-file-explicit", r, "/about.html")
	add("rules-index", r, "/")
	add("rules-index-explicit-removes-nosniff", r, "/index.html")
	add("rules-missing", r, "/zzz")
	add("headers-cookie", r, "/cookie")
	add("headers-star-on-missing", r, "/zzz")

	cases := make([]specCase, 0, len(reqs))
	for _, c := range reqs {
		req, err := http.NewRequest(c.Request.Method, ts.URL+c.Request.Path, nil)
		if err != nil {
			t.Fatalf("%s: %v", c.Name, err)
		}
		req.Host = c.Request.Host
		for k, v := range c.Request.Headers {
			req.Header.Set(k, v)
		}
		resp, err := client.Do(req)
		if err != nil {
			t.Fatalf("%s: %v", c.Name, err)
		}
		body, _ := io.ReadAll(resp.Body)
		resp.Body.Close()

		exp := specExpect{Status: resp.StatusCode, Headers: map[string]string{}}
		for _, h := range recordedHeaders {
			vals := resp.Header.Values(h)
			if len(vals) == 0 {
				continue
			}
			v := strings.Join(vals, ", ")
			if h == "ETag" {
				// The last part is the mtime; keep the deployment ID and size.
				parts := strings.Split(strings.Trim(v, `"`), "-")
				v = `"` + strings.Join(parts[:2], "-") + `"`
			}
			exp.Headers[h] = v
		}
		if utf8.Valid(body) {
			exp.Body = string(body)
		} else {
			exp.BodyB64 = base64.StdEncoding.EncodeToString(body)
		}
		if resp.StatusCode == 200 || resp.StatusCode == 206 {
			exp.Headers["Content-Type"] = tableLessType(srv, c, exp.Headers["Content-Type"])
		}
		if c.Name == "range-multiple" {
			exp = specExpect{Status: resp.StatusCode, Headers: map[string]string{}, ContentTypePrefix: "multipart/byteranges", RustDiffers: true}
			if !strings.HasPrefix(resp.Header.Get("Content-Type"), "multipart/byteranges") {
				t.Fatalf("range-multiple: unexpected %d %q", resp.StatusCode, resp.Header.Get("Content-Type"))
			}
		}
		c.Expect = exp
		cases = append(cases, c)
	}

	data, err := json.MarshalIndent(specFile{MTimeUnix: captureMTime.Unix(), Routes: routes, Cases: cases}, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(out, "cases.json"), append(data, '\n'), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Logf("recorded %d cases", len(cases))
}

// tableLessType returns the Content-Type a host with no mime tables gives: for
// a file outside Go's built-in table, the sniff of its first 512 bytes.
func tableLessType(srv *Server, c specCase, got string) string {
	route, ok := srv.lookup(c.Request.Host)
	if !ok || route.Dir == "" {
		return got
	}
	root, err := os.OpenRoot(route.Dir)
	if err != nil {
		return got
	}
	defer root.Close()
	raw, _, _ := strings.Cut(c.Request.Path, "?")
	u, err := url.PathUnescape(raw)
	if err != nil {
		return got
	}
	// Same steps as ServeHTTP: a 200 rewrite only applies when the path is not a file.
	urlPath := path.Clean("/" + u)
	rules := loadRules(route.Dir)
	for _, h := range rules.Headers {
		if _, set := h.Set["Content-Type"]; set && h.from.MatchString(urlPath) {
			return got // a _headers rule chose the type
		}
	}
	name, status := resolve(root, urlPath, false)
	target := urlPath
	if to, code, ok := rules.Match(urlPath); ok && code == http.StatusOK {
		target = to
	}
	if status != http.StatusOK {
		name, status = resolve(root, target, route.SPA)
	}
	if name == "" || status != http.StatusOK || builtinExt[strings.ToLower(path.Ext(name))] {
		return got
	}
	f, err := root.Open(name)
	if err != nil {
		return got
	}
	defer f.Close()
	buf := make([]byte, 512)
	n, _ := io.ReadFull(f, buf)
	return http.DetectContentType(buf[:n])
}
