package api

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"sync"
	"testing"

	"github.com/modelcontextprotocol/go-sdk/mcp"
)

type bearerTransport string

func (b bearerTransport) RoundTrip(r *http.Request) (*http.Response, error) {
	r = r.Clone(r.Context())
	r.Header.Set("Authorization", "Bearer "+string(b))
	return http.DefaultTransport.RoundTrip(r)
}

// mcpSession connects a real MCP client to the panel with an API token.
func mcpSession(t *testing.T, url, token string) *mcp.ClientSession {
	t.Helper()
	cs, err := mcp.NewClient(&mcp.Implementation{Name: "test"}, nil).Connect(context.Background(),
		&mcp.StreamableClientTransport{Endpoint: url + "/mcp", HTTPClient: &http.Client{Transport: bearerTransport(token)}}, nil)
	if err != nil {
		t.Fatalf("connecting: %v", err)
	}
	t.Cleanup(func() { cs.Close() })
	return cs
}

// tool calls a tool and returns its text and whether it reported an error.
func tool(t *testing.T, cs *mcp.ClientSession, name string, args any) (string, bool) {
	t.Helper()
	res, err := cs.CallTool(context.Background(), &mcp.CallToolParams{Name: name, Arguments: args})
	if err != nil {
		t.Fatalf("%s: %v", name, err)
	}
	var out strings.Builder
	for _, c := range res.Content {
		if tc, ok := c.(*mcp.TextContent); ok {
			out.WriteString(tc.Text)
		}
	}
	return out.String(), res.IsError
}

func TestMCP(t *testing.T) {
	ts, _ := testServer(t)
	admin := newClient(t, ts)
	admin.do("POST", "/api/setup", adminJSON)
	newToken := func(role string) string {
		code, body := admin.do("POST", "/api/tokens", `{"name":"agent","role":"`+role+`"}`)
		if code != 201 {
			t.Fatalf("creating a %s token: %d %v", role, code, body)
		}
		return body["token"].(string)
	}

	// Without a valid token there is no MCP at all.
	if resp, err := http.Post(ts.URL+"/mcp", "application/json", strings.NewReader(`{}`)); err != nil || resp.StatusCode != 401 {
		t.Fatalf("no token: %v %v", resp, err)
	}

	deployer := mcpSession(t, ts.URL, newToken("deployer"))
	tools, err := deployer.ListTools(context.Background(), nil)
	if err != nil || len(tools.Tools) != 11 {
		t.Fatalf("tools: %v %v", tools, err)
	}

	out, failed := tool(t, deployer, "create_app", map[string]any{"name": "web", "source": "image", "image": "nginx:1.27"})
	if failed || !strings.Contains(out, `"name":"web"`) {
		t.Fatalf("create_app: %s", out)
	}
	// The API's validation and its message reach the agent.
	if out, failed := tool(t, deployer, "create_app", map[string]any{"name": "Bad Name", "source": "image", "image": "nginx"}); !failed || out == "" {
		t.Errorf("invalid app: %q (error %v)", out, failed)
	}
	if out, failed := tool(t, deployer, "list_apps", nil); failed || !strings.Contains(out, `"web"`) {
		t.Errorf("list_apps: %s", out)
	}

	// set_env merges on the server and never returns a value.
	tool(t, deployer, "set_env", map[string]any{"app_id": 1, "set": map[string]string{"A": "secret-a", "B": "secret-b"}})
	out, failed = tool(t, deployer, "set_env", map[string]any{"app_id": 1, "set": map[string]string{"C": "secret-c"}, "remove": []string{"A"}})
	if failed || out != `{"variables":["B","C"]}` {
		t.Errorf("set_env: %s", out)
	}
	if _, env := admin.do("GET", "/api/apps/1/env", ""); env["B"] != "secret-b" || env["C"] != "secret-c" || len(env) != 2 {
		t.Errorf("stored env: %v", env)
	}
	// Saving the variables must not touch the rest of the app.
	if _, app := admin.do("GET", "/api/apps/1", ""); app["app"].(map[string]any)["image"] != "nginx:1.27" {
		t.Errorf("app after set_env: %v", app)
	}

	if out, failed := tool(t, deployer, "get_deployment", map[string]any{"deployment_id": 999}); !failed {
		t.Errorf("unknown deployment: %s", out)
	}

	// A viewer token reads but does not deploy: the role check is the API's.
	viewer := mcpSession(t, ts.URL, newToken("viewer"))
	if out, failed := tool(t, viewer, "list_apps", nil); failed {
		t.Errorf("viewer list_apps: %s", out)
	}
	for name, args := range map[string]any{
		"create_app": map[string]any{"name": "x", "source": "image", "image": "nginx"},
		"deploy_app": map[string]any{"app_id": 1},
		"set_env":    map[string]any{"app_id": 1, "set": map[string]string{"X": "1"}},
	} {
		if out, failed := tool(t, viewer, name, args); !failed {
			t.Errorf("viewer %s must be refused: %s", name, out)
		}
	}
}

// rawMCP posts a raw body to /mcp, for what a well-behaved client never sends.
func rawMCP(t *testing.T, url, method, body string, header ...string) (int, string) {
	t.Helper()
	req, _ := http.NewRequest(method, url, strings.NewReader(body))
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Accept", "application/json, text/event-stream")
	for i := 0; i+1 < len(header); i += 2 {
		req.Header.Add(header[i], header[i+1])
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatalf("%s %s: %v", method, url, err)
	}
	defer resp.Body.Close()
	data, _ := io.ReadAll(resp.Body)
	return resp.StatusCode, string(data)
}

func callBody(name, args string) string {
	return `{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"` + name + `","arguments":` + args + `}}`
}

// TestMCPAttacks tries to get in without a token, to climb roles, to read
// secrets and to knock the server over.
func TestMCPAttacks(t *testing.T) {
	ts, _ := testServer(t)
	admin := newClient(t, ts)
	admin.do("POST", "/api/setup", adminJSON)
	newToken := func(role string) (string, float64) {
		code, body := admin.do("POST", "/api/tokens", `{"name":"agent","role":"`+role+`"}`)
		if code != 201 {
			t.Fatalf("creating a %s token: %d %v", role, code, body)
		}
		return body["token"].(string), body["api_token"].(map[string]any)["id"].(float64)
	}
	viewerTok, _ := newToken("viewer")
	deployerTok, _ := newToken("deployer")
	list := callBody("list_apps", "{}")

	// --- Getting in without a valid token ---
	var cookie string
	for _, c := range admin.http.Jar.Cookies(mustURL(t, ts.URL)) {
		cookie = c.Name + "=" + c.Value
	}
	if cookie == "" {
		t.Fatal("no admin session cookie to attack with")
	}
	attempts := 0
	for name, h := range map[string][]string{
		"nothing":            nil,
		"garbage":            {"Authorization", "Bearer x"},
		"right prefix":       {"Authorization", "Bearer dfy_" + strings.Repeat("0", 48)},
		"empty token":        {"Authorization", "Bearer "},
		"basic":              {"Authorization", "Basic " + viewerTok},
		"no scheme":          {"Authorization", viewerTok},
		"other header":       {"X-Api-Key", viewerTok},
		"admin cookie alone": {"Cookie", cookie}, // CSRF: the panel session must not open /mcp
		"cookie + bad token": {"Cookie", cookie, "Authorization", "Bearer dfy_bad"},
		"sql in token":       {"Authorization", "Bearer dfy_' OR '1'='1"},
	} {
		for _, target := range []string{"/mcp", "/mcp/", "/mcp/x", "/mcp?token=" + viewerTok} {
			for _, method := range []string{"POST", "GET", "DELETE", "PUT"} {
				// Each from its own IP: the limit on bad tokens would answer
				// 429 after ten and hide what the token check does.
				attempts++
				req := httptest.NewRequest(method, target, strings.NewReader(list))
				req.RemoteAddr = fmt.Sprintf("10.0.%d.%d:1234", attempts/256, attempts%256)
				req.Header.Set("Content-Type", "application/json")
				for i := 0; i+1 < len(h); i += 2 {
					req.Header.Add(h[i], h[i+1])
				}
				rec := httptest.NewRecorder()
				ts.Config.Handler.ServeHTTP(rec, req)
				if rec.Code != 401 {
					t.Errorf("%s: %s %s = %d %s, want 401", name, method, target, rec.Code, rec.Body)
				}
			}
		}
	}

	// --- Two Authorization headers: the gate and the tools must read the same one ---
	if _, body := rawMCP(t, ts.URL+"/mcp", "POST", callBody("create_app", `{"name":"smuggled","source":"image","image":"nginx"}`),
		"Authorization", "Bearer "+viewerTok, "Authorization", "Bearer "+deployerTok); strings.Contains(body, `"name":"smuggled"`) {
		t.Errorf("viewer token first, deployer second created an app: %s", body)
	}
	if code, body := rawMCP(t, ts.URL+"/mcp", "POST", list,
		"Authorization", "Bearer dfy_bad", "Authorization", "Bearer "+deployerTok); code != 401 {
		t.Errorf("bad token first: %d %s", code, body)
	}

	// --- Secrets ---
	deployer := mcpSession(t, ts.URL, deployerTok)
	viewer := mcpSession(t, ts.URL, viewerTok)
	full := map[string]any{"name": "web", "source": "image", "image": "nginx:1.27", "port": 8080, "domains": []string{"web.example.com"},
		"volumes": []map[string]string{{"name": "data", "path": "/data"}}, "command": "nginx -g 'daemon off;'",
		"memory_mb": 256, "cpus": 0.5, "health_path": "/healthz", "env": map[string]string{"KEEP": "s3cr3t-keep"}}
	if out, failed := tool(t, deployer, "create_app", full); failed {
		t.Fatalf("create_app: %s", out)
	}
	_, before := admin.do("GET", "/api/apps/1", "")
	if out, failed := tool(t, deployer, "set_env", map[string]any{"app_id": 1, "set": map[string]string{"DB": "s3cr3t-db"}}); failed || strings.Contains(out, "s3cr3t") {
		t.Errorf("set_env: %s", out)
	}
	// set_env rewrites the whole app: nothing but the variables may change.
	_, after := admin.do("GET", "/api/apps/1", "")
	b, a := before["app"].(map[string]any), after["app"].(map[string]any)
	delete(b, "updated_at")
	delete(a, "updated_at")
	if bj, aj := mustJSON(b), mustJSON(a); bj != aj {
		t.Errorf("set_env changed the app:\n before %s\n after  %s", bj, aj)
	}
	if _, env := admin.do("GET", "/api/apps/1/env", ""); env["KEEP"] != "s3cr3t-keep" || env["DB"] != "s3cr3t-db" {
		t.Errorf("env after set_env: %v", env)
	}
	// No tool hands a value back, whatever the role; errors do not either.
	for _, cs := range []*mcp.ClientSession{viewer, deployer} {
		for name, args := range map[string]any{
			"list_apps": nil, "get_app": map[string]any{"app_id": 1}, "get_deployment": map[string]any{"deployment_id": 1},
			"set_env": map[string]any{"app_id": 1, "set": map[string]string{"BAD NAME": "s3cr3t-err"}},
		} {
			if out, _ := tool(t, cs, name, args); strings.Contains(out, "s3cr3t") {
				t.Errorf("%s leaks a variable value: %s", name, out)
			}
		}
	}

	// --- Climbing roles ---
	for name, args := range map[string]any{
		"create_app":   map[string]any{"name": "x", "source": "image", "image": "nginx"},
		"deploy_app":   map[string]any{"app_id": 1},
		"rollback_app": map[string]any{"app_id": 1, "deployment_id": 1},
		"build_site":   map[string]any{"site_id": 1},
		"set_env":      map[string]any{"app_id": 1, "remove": []string{"KEEP"}},
	} {
		if out, failed := tool(t, viewer, name, args); !failed {
			t.Errorf("viewer %s must be refused: %s", name, out)
		}
	}
	if _, env := admin.do("GET", "/api/apps/1/env", ""); env["KEEP"] != "s3cr3t-keep" {
		t.Errorf("a viewer removed a variable: %v", env)
	}
	// A deployer cannot link a repository (the Git accounts are the admin's).
	if out, failed := tool(t, deployer, "create_app", map[string]any{"name": "repo", "source": "git", "connection_id": 1, "repo": "o/private", "branch": "main"}); !failed {
		t.Errorf("deployer linked a repository: %s", out)
	}

	// --- Hostile input: every one must be answered, and the server must survive ---
	auth := []string{"Authorization", "Bearer " + deployerTok}
	for _, body := range []string{
		``, `{`, `null`, `[]`, `[` + list + `,` + list + `]`, `{"jsonrpc":"2.0","id":1,"method":"nope"}`,
		`{"jsonrpc":"2.0","id":1,"method":"tools/call"}`,
		`{"jsonrpc":"2.0","id":1,"method":"tools/call","params":null}`,
		callBody("nope", "{}"), callBody("get_app", "null"), callBody("get_app", "[]"), callBody("get_app", `"1"`),
		callBody("get_app", `{"app_id":"1/../../tokens"}`), callBody("get_app", `{"app_id":1.5}`),
		callBody("get_app", `{"app_id":1e30}`), callBody("get_app", `{"app_id":-1}`),
		callBody("get_app", `{"app_id":9223372036854775807}`), callBody("get_app", `{"app_id":1,"extra":true}`),
		callBody("get_deployment", `{"deployment_id":-9223372036854775808}`), callBody("get_build", `{"build_id":0}`),
		callBody("set_env", `{"app_id":1,"set":null,"remove":null}`), callBody("set_env", `{"app_id":1,"set":{"A":1}}`),
		callBody("set_env", `{"app_id":1,"set":{"A=B":"x","":"y","A\nB":"z"}}`),
		callBody("create_app", `{"name":"../../etc","source":"image","image":"nginx"}`),
		callBody("create_app", `{"name":"inj","source":"image","image":"nginx; rm -rf /"}`),
		callBody("create_app", `{"name":"vol","source":"image","image":"nginx","volumes":[{"name":"/var/run/docker.sock","path":"/sock"}]}`),
		callBody("create_app", `{"name":"srv","source":"image","image":"nginx","server_id":999}`),
		callBody("create_app", strings.Repeat(`{"a":`, 5000)+`1`+strings.Repeat(`}`, 5000)),
	} {
		code, out := rawMCP(t, ts.URL+"/mcp", "POST", body, auth...)
		if code >= 500 {
			t.Errorf("%.80s → %d %.200s", body, code, out)
		}
		for _, bad := range []string{`"name":"../../etc"`, `"name":"inj"`, `"name":"vol"`, `"name":"srv"`, "token_hash", "password"} {
			if strings.Contains(out, bad) {
				t.Errorf("%.80s → %.300s", body, out)
			}
		}
	}
	if code, _ := rawMCP(t, ts.URL+"/mcp", "POST", callBody("get_app", `{"app_id":1,"pad":"`+strings.Repeat("A", 5<<20)+`"}`), auth...); code != 413 {
		t.Errorf("5 MiB body: %d, want 413", code)
	}
	if _, apps := admin.do("GET", "/api/apps/1/env", ""); len(apps) != 2 {
		t.Errorf("hostile input changed the variables: %v", apps)
	}
	if out, failed := tool(t, deployer, "list_apps", nil); failed || strings.Count(out, `"id":`) < 1 {
		t.Errorf("server after hostile input: %s", out)
	}

	// --- Parallel set_env calls (agents do that) must not lose each other's variables ---
	var wg sync.WaitGroup
	for i := range 20 {
		wg.Go(func() {
			rawMCP(t, ts.URL+"/mcp", "POST", callBody("set_env", fmt.Sprintf(`{"app_id":1,"set":{"K%d":"v"}}`, i)), auth...)
		})
	}
	wg.Wait()
	if _, env := admin.do("GET", "/api/apps/1/env", ""); len(env) != 22 {
		t.Errorf("20 parallel set_env on 2 variables left %d", len(env))
	}

	// --- A revoked token stops working at once, even on an open session ---
	tok, id := newToken("deployer")
	cs := mcpSession(t, ts.URL, tok)
	if code, _ := admin.do("DELETE", fmt.Sprintf("/api/tokens/%d", int64(id)), ""); code != 204 {
		t.Fatalf("revoking: %d", code)
	}
	if res, err := cs.CallTool(context.Background(), &mcp.CallToolParams{Name: "list_apps"}); err == nil && !res.IsError {
		t.Errorf("revoked token still lists apps: %v", res.Content)
	}
}

func mustURL(t *testing.T, raw string) *url.URL {
	u, err := url.Parse(raw)
	if err != nil {
		t.Fatal(err)
	}
	return u
}

func mustJSON(v any) string {
	b, _ := json.Marshal(v)
	return string(b)
}

// A panic in a tool runs in the SDK's goroutine: it must come back as an
// error instead of killing the process.
func TestMCPRecoversPanic(t *testing.T) {
	s := &Server{Log: slog.New(slog.NewTextHandler(io.Discard, nil))}
	srv := mcp.NewServer(&mcp.Implementation{Name: "t"}, nil)
	srv.AddReceivingMiddleware(s.mcpRecover)
	mcp.AddTool(srv, &mcp.Tool{Name: "boom"}, func(context.Context, *mcp.CallToolRequest, mcpNone) (*mcp.CallToolResult, any, error) {
		panic("boom")
	})
	ts := httptest.NewServer(mcp.NewStreamableHTTPHandler(func(*http.Request) *mcp.Server { return srv },
		&mcp.StreamableHTTPOptions{Stateless: true, JSONResponse: true, DisableLocalhostProtection: true}))
	defer ts.Close()
	if _, out := rawMCP(t, ts.URL, "POST", callBody("boom", "{}")); !strings.Contains(out, `"error"`) {
		t.Errorf("panicking tool: %s", out)
	}
}

// Bad tokens are limited per IP; the limit refuses before looking the token
// up, so it also stops a valid one from that IP until the window passes.
func TestMCPLimitsBadTokens(t *testing.T) {
	ts, _ := testServer(t)
	admin := newClient(t, ts)
	admin.do("POST", "/api/setup", adminJSON)
	_, body := admin.do("POST", "/api/tokens", `{"name":"agent","role":"viewer"}`)
	good := []string{"Authorization", "Bearer " + body["token"].(string)}
	list := callBody("list_apps", "{}")

	// Valid calls never count, however many.
	for range authAttempts * 2 {
		if code, out := rawMCP(t, ts.URL+"/mcp", "POST", list, good...); code != 200 {
			t.Fatalf("valid token: %d %s", code, out)
		}
	}
	for i := range authAttempts {
		if code, _ := rawMCP(t, ts.URL+"/mcp", "POST", list, "Authorization", "Bearer dfy_bad"); code != 401 {
			t.Fatalf("bad token %d: %d, want 401", i, code)
		}
	}
	if code, _ := rawMCP(t, ts.URL+"/mcp", "POST", list, "Authorization", "Bearer dfy_bad"); code != 429 {
		t.Errorf("bad token past the limit: %d, want 429", code)
	}
	if code, _ := rawMCP(t, ts.URL+"/mcp", "POST", list, good...); code != 429 {
		t.Errorf("limited IP with a valid token: %d, want 429", code)
	}
}
