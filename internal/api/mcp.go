package api

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"net/http"
	"os"
	"slices"
	"strconv"
	"sync"

	"github.com/go-chi/chi/v5"
	"github.com/go-chi/httprate"
	"github.com/google/jsonschema-go/jsonschema"
	"github.com/modelcontextprotocol/go-sdk/mcp"

	"github.com/dockfly/dockfly/internal/store"
)

// MCP endpoint (/mcp): lets an AI agent deploy with an API token. Each tool
// calls the REST API in-process with the agent's own token, so validation,
// roles and error messages are the API's, never a second copy.

// mcpLogTail is how much of a build or deploy log a tool returns: the end is
// where the failure is, and the whole log would flood the agent's context.
const mcpLogTail = 16 << 10

const mcpInstructions = `Dockfly deploys apps (containers) and static sites on the user's own server.
Typical flow: list_apps or create_app, then deploy_app, then get_deployment until its status is "live" or "failed" (read the log to see why).
An app from a Git repository needs a connection: see list_git_connections.`

type (
	mcpNone struct{}
	mcpApp  struct {
		AppID int64 `json:"app_id" jsonschema:"numeric id of the app, from list_apps"`
	}
	mcpRollback struct {
		AppID        int64 `json:"app_id" jsonschema:"numeric id of the app"`
		DeploymentID int64 `json:"deployment_id" jsonschema:"an earlier deployment of this app, from get_app"`
	}
	mcpDeployment struct {
		DeploymentID int64 `json:"deployment_id" jsonschema:"id returned by deploy_app, create_app or rollback_app"`
	}
	mcpSetEnv struct {
		AppID  int64             `json:"app_id" jsonschema:"numeric id of the app"`
		Set    map[string]string `json:"set,omitempty" jsonschema:"variables to add or replace"`
		Remove []string          `json:"remove,omitempty" jsonschema:"names of variables to delete"`
	}
	mcpSite struct {
		SiteID int64 `json:"site_id" jsonschema:"numeric id of the site, from list_sites"`
	}
	mcpBuild struct {
		BuildID int64 `json:"build_id" jsonschema:"id returned by build_site"`
	}
)

// recorder is the ResponseWriter of an in-process API call.
type recorder struct {
	header http.Header
	status int
	body   bytes.Buffer
}

func (r *recorder) Header() http.Header         { return r.header }
func (r *recorder) WriteHeader(status int)      { r.status = status }
func (r *recorder) Write(p []byte) (int, error) { return r.body.Write(p) }

type mcpServer struct {
	s   *Server
	api http.Handler
	// envMu makes set_env's read-merge-write atomic: an agent calls tools in
	// parallel, and two merges of the same app would drop one's variables.
	envMu sync.Mutex
}

// mcpRecover turns a panic in a tool into an error. The SDK runs tools in its
// own goroutines, out of the reach of the router's recoverer: without this a
// single panic would take the whole panel down.
func (s *Server) mcpRecover(next mcp.MethodHandler) mcp.MethodHandler {
	return func(ctx context.Context, method string, req mcp.Request) (res mcp.Result, err error) {
		defer func() {
			if v := recover(); v != nil {
				s.Log.Error("panic in MCP handler", "panic", v, "method", method)
				res, err = nil, errInternal
			}
		}()
		return next(ctx, method, req)
	}
}

// call runs an API request with the token the agent sent and returns the
// response body, or the API's error message.
func (m *mcpServer) call(ctx context.Context, req *mcp.CallToolRequest, method, path string, body any) ([]byte, error) {
	var payload io.Reader
	if body != nil {
		raw, err := json.Marshal(body)
		if err != nil {
			return nil, err
		}
		payload = bytes.NewReader(raw)
	}
	// ctx still carries the routing state of /mcp: without clearing it the
	// router would resume there instead of matching path from the top.
	ctx = context.WithValue(ctx, chi.RouteCtxKey, (*chi.Context)(nil))
	r, err := http.NewRequestWithContext(ctx, method, path, payload)
	if err != nil {
		return nil, err
	}
	r.Header.Set("Authorization", req.Extra.Header.Get("Authorization"))
	r.Header.Set("Content-Type", "application/json")
	rec := &recorder{header: http.Header{}, status: http.StatusOK}
	m.api.ServeHTTP(rec, r)
	if rec.status >= 400 {
		var e struct {
			Error string `json:"error"`
		}
		if json.Unmarshal(rec.body.Bytes(), &e) != nil || e.Error == "" {
			e.Error = http.StatusText(rec.status)
		}
		return nil, errors.New(e.Error)
	}
	return rec.body.Bytes(), nil
}

// allow applies the API's own token and role check to a tool that reads
// something no JSON route serves (the logs are streamed).
func (m *mcpServer) allow(ctx context.Context, req *mcp.CallToolRequest, method, path string) error {
	r, _ := http.NewRequestWithContext(ctx, method, path, nil)
	r.Header = req.Extra.Header
	u, t, ok := m.s.bearerUser(r)
	if !ok {
		return errBadAPIToken
	}
	if store.RoleRank(effectiveRole(u, t)) < store.RoleRank(requiredRole(method, path)) {
		return errRoleForbidden
	}
	return nil
}

func text(body []byte) *mcp.CallToolResult {
	if len(body) == 0 {
		body = []byte("ok")
	}
	return &mcp.CallToolResult{Content: []mcp.Content{&mcp.TextContent{Text: string(body)}}}
}

// tailFile returns the end of a log; "" when it does not exist yet.
func tailFile(path string) string {
	f, err := os.Open(path)
	if err != nil {
		return ""
	}
	defer f.Close()
	if st, err := f.Stat(); err == nil && st.Size() > mcpLogTail {
		_, _ = f.Seek(-mcpLogTail, io.SeekEnd)
	}
	b, _ := io.ReadAll(f)
	return string(b)
}

// withLog answers with a build or deployment and the end of its log.
func withLog(status any, log string) (*mcp.CallToolResult, any, error) {
	body, err := json.Marshal(map[string]any{"status": status, "log": log})
	return text(body), nil, err
}

// simple registers a tool that is exactly one API call without a body.
func simple[In any](m *mcpServer, srv *mcp.Server, tool *mcp.Tool, method string, path func(In) string) {
	mcp.AddTool(srv, tool, func(ctx context.Context, req *mcp.CallToolRequest, in In) (*mcp.CallToolResult, any, error) {
		out, err := m.call(ctx, req, method, path(in), nil)
		if err != nil {
			return nil, nil, err
		}
		return text(out), nil, nil
	})
}

func readOnly(title string) *mcp.ToolAnnotations {
	return &mcp.ToolAnnotations{Title: title, ReadOnlyHint: true}
}

// mcpHandler serves /mcp. api is the panel's router, which the tools call.
func (s *Server) mcpHandler(api http.Handler) http.Handler {
	m := &mcpServer{s: s, api: api}
	srv := mcp.NewServer(&mcp.Implementation{Name: "dockfly", Version: s.Version}, &mcp.ServerOptions{Instructions: mcpInstructions})
	srv.AddReceivingMiddleware(s.mcpRecover)

	simple(m, srv, &mcp.Tool{Name: "list_apps", Description: "List the apps with their state, domains and current deployment.",
		Annotations: readOnly("List apps")}, http.MethodGet, func(mcpNone) string { return "/api/apps" })
	simple(m, srv, &mcp.Tool{Name: "get_app", Description: "One app with its settings and its last 20 deployments.",
		Annotations: readOnly("Get app")}, http.MethodGet, func(in mcpApp) string { return fmt.Sprintf("/api/apps/%d", in.AppID) })
	simple(m, srv, &mcp.Tool{Name: "list_git_connections", Description: "GitHub and GitLab accounts linked to Dockfly; create_app needs the id of one to deploy from a repository.",
		Annotations: readOnly("List Git connections")}, http.MethodGet, func(mcpNone) string { return "/api/git/connections" })
	simple(m, srv, &mcp.Tool{Name: "list_sites", Description: "List the static sites.",
		Annotations: readOnly("List sites")}, http.MethodGet, func(mcpNone) string { return "/api/sites" })

	// Only name and source are always needed; the rest depends on the source.
	appSchema, err := jsonschema.For[appInput](nil)
	if err != nil {
		panic(err)
	}
	appSchema.Required = []string{"name", "source"}
	mcp.AddTool(srv, &mcp.Tool{Name: "create_app", InputSchema: appSchema,
		Description: `Create an app. source "image" needs image; "git" (Dockerfile) and "compose" need connection_id, repo and branch. ` +
			`Set port and domains to publish it on the web, and deploy to start the first deployment right away.`,
		Annotations: &mcp.ToolAnnotations{Title: "Create app"}},
		func(ctx context.Context, req *mcp.CallToolRequest, in appInput) (*mcp.CallToolResult, any, error) {
			out, err := m.call(ctx, req, http.MethodPost, "/api/apps", in)
			if err != nil {
				return nil, nil, err
			}
			return text(out), nil, nil
		})

	simple(m, srv, &mcp.Tool{Name: "deploy_app", Description: "Deploy the app again: pulls the image or builds the repository's latest commit. Returns the deployment; follow it with get_deployment.",
		Annotations: &mcp.ToolAnnotations{Title: "Deploy app"}}, http.MethodPost, func(in mcpApp) string { return fmt.Sprintf("/api/apps/%d/deploy", in.AppID) })
	simple(m, srv, &mcp.Tool{Name: "rollback_app", Description: "Put an earlier deployment of the app back, reusing its image without building.",
		Annotations: &mcp.ToolAnnotations{Title: "Roll back app"}}, http.MethodPost,
		func(in mcpRollback) string {
			return fmt.Sprintf("/api/apps/%d/deployments/%d/redeploy", in.AppID, in.DeploymentID)
		})
	simple(m, srv, &mcp.Tool{Name: "build_site", Description: "Build and publish a site linked to a repository. Returns the build; follow it with get_build.",
		Annotations: &mcp.ToolAnnotations{Title: "Build site"}}, http.MethodPost, func(in mcpSite) string { return fmt.Sprintf("/api/sites/%d/builds", in.SiteID) })

	mcp.AddTool(srv, &mcp.Tool{Name: "get_deployment", Description: "Status of an app deployment (queued, running, live, failed…) and the end of its log.",
		Annotations: readOnly("Get deployment")},
		func(ctx context.Context, req *mcp.CallToolRequest, in mcpDeployment) (*mcp.CallToolResult, any, error) {
			if err := m.allow(ctx, req, http.MethodGet, "/api/app-deployments/0/logs"); err != nil {
				return nil, nil, err
			}
			d, err := s.Store.GetAppDeployment(ctx, in.DeploymentID)
			if err != nil {
				return nil, nil, errDeploymentNotFound
			}
			return withLog(d, tailFile(s.Apps.LogPath(d.ID)))
		})
	mcp.AddTool(srv, &mcp.Tool{Name: "get_build", Description: "Status of a site build and the end of its log.",
		Annotations: readOnly("Get build")},
		func(ctx context.Context, req *mcp.CallToolRequest, in mcpBuild) (*mcp.CallToolResult, any, error) {
			if err := m.allow(ctx, req, http.MethodGet, "/api/builds/0/logs"); err != nil {
				return nil, nil, err
			}
			b, err := s.Store.GetBuild(ctx, in.BuildID)
			if err != nil {
				return nil, nil, errBuildNotFound
			}
			return withLog(b, tailFile(s.Builds.LogPath(b.ID)))
		})

	mcp.AddTool(srv, &mcp.Tool{Name: "set_env", Description: "Add, replace or delete environment variables of an app. Returns the variable names only, never the values. Takes effect on the next deploy_app.",
		Annotations: &mcp.ToolAnnotations{Title: "Set environment variables"}}, m.setEnv)

	handler := mcp.NewStreamableHTTPHandler(func(*http.Request) *mcp.Server { return srv }, &mcp.StreamableHTTPOptions{
		// Each request stands alone and carries its token: nothing to keep
		// between calls, and plain JSON answers pass through any proxy.
		Stateless:    true,
		JSONResponse: true,
		// The panel sits behind Traefik on localhost with a public Host, which
		// this check would reject. It guards servers without authentication
		// against DNS rebinding; here every request needs the API token.
		DisableLocalhostProtection: true,
	})
	// Only the failures count, so a working agent is never slowed down; an IP
	// past the limit is refused before its token is even looked up.
	failures := httprate.NewRateLimiter(authAttempts, authWindow)
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		ip, _ := keyByClientIP(r)
		if _, rate, _ := failures.Status(ip); rate >= authAttempts {
			w.Header().Set("Retry-After", strconv.Itoa(int(authWindow.Seconds())))
			writeError(w, http.StatusTooManyRequests, errTooManyAttempts)
			return
		}
		if _, _, ok := s.bearerUser(r); !ok {
			failures.OnLimit(w, r, ip)
			w.Header().Set("WWW-Authenticate", "Bearer")
			writeError(w, http.StatusUnauthorized, errBadAPIToken)
			return
		}
		handler.ServeHTTP(w, r)
	})
}

// setEnv merges the change into the app's variables on the server, so the
// current values never travel to the agent (and from there to its model).
func (m *mcpServer) setEnv(ctx context.Context, req *mcp.CallToolRequest, in mcpSetEnv) (*mcp.CallToolResult, any, error) {
	m.envMu.Lock()
	defer m.envMu.Unlock()
	path := fmt.Sprintf("/api/apps/%d", in.AppID)
	raw, err := m.call(ctx, req, http.MethodGet, path, nil)
	if err != nil {
		return nil, nil, err
	}
	// The app comes back with the field names the update takes, except the
	// Git connection.
	var current struct {
		App struct {
			appInput
			GitConnectionID *int64 `json:"git_connection_id"`
		} `json:"app"`
	}
	if err := json.Unmarshal(raw, &current); err != nil {
		return nil, nil, err
	}
	update := current.App.appInput
	if id := current.App.GitConnectionID; id != nil {
		update.ConnectionID = *id
	}
	raw, err = m.call(ctx, req, http.MethodGet, path+"/env", nil)
	if err != nil {
		return nil, nil, err
	}
	env := map[string]string{}
	if err := json.Unmarshal(raw, &env); err != nil {
		return nil, nil, err
	}
	maps.Copy(env, in.Set)
	for _, name := range in.Remove {
		delete(env, name)
	}
	update.Env = env
	if _, err := m.call(ctx, req, http.MethodPut, path, update); err != nil {
		return nil, nil, err
	}
	names, _ := json.Marshal(map[string]any{"variables": slices.Sorted(maps.Keys(env))})
	return text(names), nil, nil
}
