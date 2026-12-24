//go:build !nomcp

package main

import (
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"syscall"
	"time"

	"github.com/modelcontextprotocol/go-sdk/mcp"
)

type stringSliceFlag []string

func (s *stringSliceFlag) String() string { return strings.Join(*s, ",") }
func (s *stringSliceFlag) Set(v string) error {
	if strings.TrimSpace(v) != "" {
		*s = append(*s, strings.TrimSpace(v))
	}
	return nil
}

// MCPServerConfig holds all parsed flags for `lsh mcp`.
type MCPServerConfig struct {
	HTTPAddr            string
	RootDir             string
	PublicURL           string
	ReadOnly            bool
	TLSCert             string
	TLSKey              string
	TrustReverseProxy   bool
	NoInitialHandshake  bool
	HandshakeTTLSec     int
	StateFile           string
	AuditLogPath        string
	MaxTimeoutSec       int
	MaxConcurrency      int
	RateLimitPerMin     int
	AllowedOrigins      []string
	ExecAllow           []string
	ExecDeny            []string

	// External OIDC / JWKS options
	OAuthIssuer   string
	OAuthAudience string
	OAuthJWKSURL  string
	OAuthAllowSub []string
}

// validateMCPHTTPConfig enforces mandatory security guardrails before starting the HTTP MCP server.
func validateMCPHTTPConfig(cfg *MCPServerConfig) error {
	if strings.TrimSpace(cfg.HTTPAddr) == "" {
		return nil
	}
	if strings.TrimSpace(cfg.RootDir) == "" {
		return errors.New("--root workspace directory is required in --http mode")
	}
	nonLoopback := !isLoopbackListenAddr(cfg.HTTPAddr)
	if nonLoopback {
		if strings.TrimSpace(cfg.PublicURL) == "" {
			return errors.New("refusing to bind non-loopback address without OAuth (--public-url is required)")
		}
		pu, err := url.Parse(cfg.PublicURL)
		if err != nil || !strings.EqualFold(pu.Scheme, "https") || pu.Host == "" {
			return errors.New("non-loopback --public-url must be a valid https:// URL")
		}
		hasTLS := strings.TrimSpace(cfg.TLSCert) != "" && strings.TrimSpace(cfg.TLSKey) != ""
		if !hasTLS && !cfg.TrustReverseProxy {
			return errors.New("refusing to expose plain HTTP on non-loopback address: provide --tls-cert & --tls-key, or pass --trust-reverse-proxy")
		}
	}
	if (cfg.TLSCert != "" && cfg.TLSKey == "") || (cfg.TLSCert == "" && cfg.TLSKey != "") {
		return errors.New("--tls-cert and --tls-key must be specified together")
	}
	if strings.TrimSpace(cfg.PublicURL) == "" {
		scheme := "http"
		if cfg.TLSCert != "" {
			scheme = "https"
		}
		cfg.PublicURL = scheme + "://" + cfg.HTTPAddr
	}
	return nil
}

func cmdMCP(opts *GlobalOptions, args []string) int {
	if len(args) > 0 && strings.EqualFold(args[0], "clients") {
		return cmdMCPClients(args[1:])
	}

	fs := newFlagSet("mcp")
	cfg := &MCPServerConfig{
		ReadOnly:        opts != nil && opts.ReadOnly,
		HandshakeTTLSec: 120,
		MaxTimeoutSec:   120,
		MaxConcurrency:  4,
		RateLimitPerMin: 120,
	}
	var allowFlags, denyFlags, originFlags, allowSubFlags stringSliceFlag

	fs.StringVar(&cfg.HTTPAddr, "http", "", "")
	fs.StringVar(&cfg.RootDir, "root", "", "")
	fs.StringVar(&cfg.PublicURL, "public-url", "", "")
	fs.BoolVar(&cfg.ReadOnly, "readonly", cfg.ReadOnly, "")
	fs.BoolVar(&cfg.ReadOnly, "read-only", cfg.ReadOnly, "")
	fs.StringVar(&cfg.TLSCert, "tls-cert", "", "")
	fs.StringVar(&cfg.TLSKey, "tls-key", "", "")
	fs.BoolVar(&cfg.TrustReverseProxy, "trust-reverse-proxy", false, "")
	fs.BoolVar(&cfg.NoInitialHandshake, "no-initial-handshake", false, "")
	fs.IntVar(&cfg.HandshakeTTLSec, "handshake-ttl", 120, "")
	fs.StringVar(&cfg.StateFile, "state-file", "", "")
	fs.StringVar(&cfg.AuditLogPath, "audit-log", "", "")
	fs.IntVar(&cfg.MaxTimeoutSec, "max-timeout", 120, "")
	fs.IntVar(&cfg.MaxConcurrency, "max-concurrency", 4, "")
	fs.IntVar(&cfg.RateLimitPerMin, "rate-limit", 120, "")
	fs.Var(&originFlags, "allowed-origin", "")
	fs.Var(&allowFlags, "exec-allow", "")
	fs.Var(&denyFlags, "exec-deny", "")
	fs.StringVar(&cfg.OAuthIssuer, "oauth-issuer", "", "")
	fs.StringVar(&cfg.OAuthAudience, "oauth-audience", "", "")
	fs.StringVar(&cfg.OAuthJWKSURL, "oauth-jwks-url", "", "")
	fs.Var(&allowSubFlags, "oauth-allow-sub", "")

	if err := parseFlags(fs, args); err != nil {
		if isHelpErr(err) {
			printMCPUsage()
			return 0
		}
		printError(nil, usageErr("mcp: %v", err))
		return 2
	}
	cfg.AllowedOrigins = originFlags
	cfg.ExecAllow = allowFlags
	cfg.ExecDeny = denyFlags
	cfg.OAuthAllowSub = allowSubFlags

	if strings.TrimSpace(cfg.RootDir) == "" {
		if opts != nil && strings.TrimSpace(opts.Cwd) != "" {
			cfg.RootDir = opts.Cwd
		} else if wd, err := os.Getwd(); err == nil {
			cfg.RootDir = wd
		}
	}
	absRoot, err := filepath.Abs(cfg.RootDir)
	if err != nil {
		fmt.Fprintf(os.Stderr, "lsh mcp: invalid --root: %v\n", err)
		return 2
	}
	if st, serr := os.Stat(absRoot); serr != nil || !st.IsDir() {
		fmt.Fprintf(os.Stderr, "lsh mcp: --root %q is not an accessible directory\n", absRoot)
		return 2
	}
	cfg.RootDir = absRoot

	// Merge .lsh.toml [mcp] exec_allow / exec_deny with CLI flags.
	tomlAllow, tomlDeny := loadMCPPolicyFromTOML(cfg.RootDir)
	allAllow := append(tomlAllow, cfg.ExecAllow...)
	allDeny := append(tomlDeny, cfg.ExecDeny...)
	execPolicy, err := NewMCPExecPolicy(allAllow, allDeny)
	if err != nil {
		fmt.Fprintf(os.Stderr, "lsh mcp: %v\n", err)
		return 2
	}

	auditWriter := os.Stderr
	if strings.TrimSpace(cfg.AuditLogPath) != "" {
		f, ferr := os.OpenFile(cfg.AuditLogPath, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o600)
		if ferr != nil {
			fmt.Fprintf(os.Stderr, "lsh mcp: cannot open --audit-log: %v\n", ferr)
			return 1
		}
		defer f.Close()
		auditWriter = f
	}
	audit := NewMCPAuditLogger(auditWriter)

	historyDir := ""
	if opts != nil {
		historyDir = opts.HistoryDir
	}
	rt := &MCPToolRuntime{
		RootDir:       cfg.RootDir,
		ReadOnly:      cfg.ReadOnly,
		HistoryDir:    historyDir,
		MaxTimeoutSec: cfg.MaxTimeoutSec,
		ExecPolicy:    execPolicy,
		Concurrency:   NewMCPConcurrencyGuard(cfg.MaxConcurrency),
		Audit:         audit,
	}

	if strings.TrimSpace(cfg.HTTPAddr) == "" {
		return runMCPStdio(rt)
	}
	return runMCPHTTP(cfg, rt)
}

func runMCPStdio(rt *MCPToolRuntime) int {
	ctx, cancel := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer cancel()

	srv := NewLshMCPServer(rt, nil)
	rt.Audit.Log(MCPAuditEvent{Event: "mcp_stdio_started", Detail: fmt.Sprintf("root=%s readonly=%v", rt.RootDir, rt.ReadOnly)})
	if err := srv.Run(ctx, &mcp.StdioTransport{}); err != nil && !errors.Is(err, context.Canceled) {
		fmt.Fprintf(os.Stderr, "lsh mcp stdio error: %v\n", err)
		return 1
	}
	return 0
}

// buildMCPHTTPHandler constructs the complete HTTP mux (OAuth 2.1 + Streamable HTTP /mcp)
// so both production startup and integration tests share the exact same wiring.
func buildMCPHTTPHandler(cfg *MCPServerConfig, rt *MCPToolRuntime, store *MCPClientStore, hm *MCPHandshakeManager) (http.Handler, *MCPOAuthServer) {
	limiter := NewMCPRateLimiter(cfg.RateLimitPerMin, maxInt(10, cfg.RateLimitPerMin/4))
	oauthSrv := NewMCPOAuthServer(MCPOAuthConfig{
		PublicURL:      cfg.PublicURL,
		WorkspaceRoot:  cfg.RootDir,
		ReadOnly:       cfg.ReadOnly,
		TrustProxy:     cfg.TrustReverseProxy,
		AllowedOrigins: cfg.AllowedOrigins,
		OAuthIssuer:    cfg.OAuthIssuer,
		OAuthAudience:  cfg.OAuthAudience,
		OAuthJWKSURL:   cfg.OAuthJWKSURL,
		OAuthAllowSub:  cfg.OAuthAllowSub,
	}, store, hm, rt.Audit, limiter)

	streamable := mcp.NewStreamableHTTPHandler(func(r *http.Request) *mcp.Server {
		p := mcpPrincipalFromContext(r.Context())
		return NewLshMCPServer(rt, p)
	}, nil)

	mux := http.NewServeMux()
	oauthSrv.RegisterRoutes(mux)
	mux.Handle("/mcp", oauthSrv.WrapMCPHandler(streamable))
	return mux, oauthSrv
}

func runMCPHTTP(cfg *MCPServerConfig, rt *MCPToolRuntime) int {
	if err := validateMCPHTTPConfig(cfg); err != nil {
		fmt.Fprintf(os.Stderr, "lsh mcp startup blocked: %v\n", err)
		return 2
	}

	var store *MCPClientStore
	var hm *MCPHandshakeManager
	externalOIDC := strings.TrimSpace(cfg.OAuthIssuer) != ""

	if !externalOIDC {
		var err error
		store, err = LoadOrCreateMCPClientStore(cfg.StateFile)
		if err != nil {
			fmt.Fprintf(os.Stderr, "lsh mcp: failed to load client store: %v\n", err)
			return 1
		}
		hm = NewMCPHandshakeManager(time.Duration(cfg.HandshakeTTLSec)*time.Second, rt.Audit)
		hm.onAutoClose = func() {
			fmt.Fprintln(os.Stderr, "\n[lsh mcp] pairing window expired and closed. Type 'wait handshake' to open a new 2-min window.")
		}
	}

	handler, _ := buildMCPHTTPHandler(cfg, rt, store, hm)
	httpSrv := &http.Server{
		Addr:              cfg.HTTPAddr,
		Handler:           handler,
		ReadHeaderTimeout: 15 * time.Second,
	}
	if cfg.TLSCert != "" {
		httpSrv.TLSConfig = &tls.Config{MinVersion: tls.VersionTLS12}
	}

	fmt.Fprintf(os.Stderr, "[lsh mcp] Streamable HTTP listening on %s\n", cfg.HTTPAddr)
	fmt.Fprintf(os.Stderr, "[lsh mcp] public_url=%s  root=%s  readonly=%v\n", cfg.PublicURL, cfg.RootDir, cfg.ReadOnly)
	if !externalOIDC {
		fmt.Fprintf(os.Stderr, "[lsh mcp] authorized_clients=%d  state_file=%s\n", store.AuthorizedCount(), store.Path())
		if !cfg.NoInitialHandshake {
			if key, exp, err := hm.OpenWindow(); err == nil {
				fmt.Fprint(os.Stderr, formatHandshakeBanner(key, exp, true))
			}
		} else {
			fmt.Fprintln(os.Stderr, "[lsh mcp] pairing_window=CLOSED (--no-initial-handshake); type 'wait handshake' to pair a new client.")
		}
		fmt.Fprintln(os.Stderr, "[lsh mcp] interactive commands: wait_handshake | cancel | status | clients | revoke <id|all> | help")
	} else {
		fmt.Fprintf(os.Stderr, "[lsh mcp] external OIDC mode: issuer=%s\n", cfg.OAuthIssuer)
	}

	stopREPL := make(chan struct{})
	if !externalOIDC {
		go runMCPAdminREPL(os.Stdin, os.Stderr, hm, store, stopREPL)
	}

	sigCh := make(chan os.Signal, 1)
	signal.Notify(sigCh, os.Interrupt, syscall.SIGTERM)
	errCh := make(chan error, 1)
	go func() {
		if cfg.TLSCert != "" {
			errCh <- httpSrv.ListenAndServeTLS(cfg.TLSCert, cfg.TLSKey)
		} else {
			errCh <- httpSrv.ListenAndServe()
		}
	}()

	select {
	case sig := <-sigCh:
		fmt.Fprintf(os.Stderr, "\n[lsh mcp] received %s, shutting down...\n", sig)
		close(stopREPL)
		if hm != nil {
			hm.Cancel()
		}
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_ = httpSrv.Shutdown(ctx)
		return 0
	case err := <-errCh:
		close(stopREPL)
		if err != nil && !errors.Is(err, http.ErrServerClosed) {
			fmt.Fprintf(os.Stderr, "lsh mcp server error: %v\n", err)
			return 1
		}
		return 0
	}
}

// cmdMCPClients provides offline CLI management of authorized MCP clients.
func cmdMCPClients(args []string) int {
	fs := newFlagSet("mcp clients")
	stateFile := fs.String("state-file", "", "")
	if err := parseFlags(fs, args); err != nil {
		if isHelpErr(err) {
			fmt.Println("usage: lsh mcp clients [list | revoke <client_id|all> | delete <client_id>] [--state-file PATH]")
			return 0
		}
		printError(nil, usageErr("mcp clients: %v", err))
		return 2
	}
	store, err := LoadOrCreateMCPClientStore(*stateFile)
	if err != nil {
		printError(nil, err)
		return 1
	}
	rest := fs.Args()
	if len(rest) == 0 || strings.EqualFold(rest[0], "list") {
		printAuthorizedClientsTable(store, os.Stdout)
		return 0
	}
	action := strings.ToLower(rest[0])
	if (action == "revoke" || action == "delete") && len(rest) >= 2 {
		handleMCPAdminCommand(action+" "+rest[1], nil, store, os.Stdout)
		return 0
	}
	printError(nil, usageErr("usage: lsh mcp clients [list | revoke <client_id|all> | delete <client_id>] [--state-file PATH]"))
	return 2
}

func maxInt(a, b int) int {
	if a > b {
		return a
	}
	return b
}

func printMCPUsage() {
	fmt.Println(`usage:
  lsh mcp [--readonly] [--root DIR]                                         # Local stdio MCP server (default)
  lsh mcp --http <addr> --root <dir> --public-url <https://...> [options]   # Remote Streamable HTTP + OAuth 2.1
  lsh mcp clients [list | revoke <client_id|all> | delete <client_id>]      # Manage persisted authorized clients

HTTP & Security Options:
  --http <addr>                Listen address for Streamable HTTP (/mcp), e.g. 127.0.0.1:8443 or 0.0.0.0:8443
  --root <dir>                 Workspace root directory (hard sandbox; blocks ../ and symlink escape)
  --public-url <url>           Public base URL (https:// required for non-loopback)
  --tls-cert / --tls-key       TLS certificate and private key (required for non-loopback unless --trust-reverse-proxy)
  --trust-reverse-proxy        Trust TLS termination by reverse proxy (Caddy/Nginx/Cloudflare Tunnel)
  --no-initial-handshake       Start with pairing window CLOSED (default opens a 2-min one-time window on startup)
  --handshake-ttl <sec>        Pairing window duration in seconds (default 120)
  --state-file <path>          Authorized clients cache path (default ~/.lsh/mcp_authorized_clients.json, 0600)
  --readonly                   Force read-only mode (overrides all token scopes; hides lsh_patch)
  --exec-allow / --exec-deny   Repeatable regex rules for shell command allow/deny policy (also via .lsh.toml [mcp])
  --max-timeout <sec>          Max per-command timeout in seconds (default 120)
  --max-concurrency <N>        Max concurrent subprocesses (default 4)
  --rate-limit <N>             Requests per minute per IP/client (default 120)
  --allowed-origin <url>       Additional allowed Origin header value
  --audit-log <path>           Write structured redacted JSON audit logs to file (default stderr)

External OIDC / JWKS Options (optional; replaces built-in OAuth 2.1 AS):
  --oauth-issuer <url>         External OIDC issuer URL
  --oauth-audience <aud>       Expected JWT audience
  --oauth-jwks-url <url>       JWKS endpoint URL (defaults to <issuer>/.well-known/jwks.json)
  --oauth-allow-sub <sub...>   Repeatable allowed JWT subject allowlist`)
}
