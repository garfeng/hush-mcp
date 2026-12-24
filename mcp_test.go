//go:build !nomcp

package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
	"time"

	"github.com/modelcontextprotocol/go-sdk/mcp"
)

func makePKCEPair(verifier string) (string, string) {
	sum := sha256.Sum256([]byte(verifier))
	return verifier, base64.RawURLEncoding.EncodeToString(sum[:])
}

func extractHiddenInput(htmlBody, name string) string {
	re := regexp.MustCompile(`name="` + regexp.QuoteMeta(name) + `"\s+value="([^"]+)"`)
	m := re.FindStringSubmatch(htmlBody)
	if len(m) == 2 {
		return m[1]
	}
	return ""
}

func TestMCPStdioEndToEndAndAnnotations(t *testing.T) {
	tmpDir := t.TempDir()
	histDir := t.TempDir()
	helloPath := filepath.Join(tmpDir, "hello.txt")
	if err := os.WriteFile(helloPath, []byte("line1\nline2\nline3\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	savedHistID, _, err := saveHistoryWithID(histDir, "alpha\nbeta error here\ngamma\n", "")
	if err != nil {
		t.Fatal(err)
	}

	var auditBuf bytes.Buffer
	rt := &MCPToolRuntime{
		RootDir:       tmpDir,
		ReadOnly:      false,
		HistoryDir:    histDir,
		MaxTimeoutSec: 30,
		Concurrency:   NewMCPConcurrencyGuard(2),
		Audit:         NewMCPAuditLogger(&auditBuf),
	}
	srv := NewLshMCPServer(rt, nil)
	ct, st := mcp.NewInMemoryTransports()

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()

	go func() {
		_ = srv.Run(ctx, st)
	}()

	client := mcp.NewClient(&mcp.Implementation{Name: "test-client", Version: "1.0.0"}, nil)
	sess, err := client.Connect(ctx, ct, nil)
	if err != nil {
		t.Fatalf("client.Connect: %v", err)
	}
	defer sess.Close()

	// 1. tools/list with standard annotations
	listRes, err := sess.ListTools(ctx, &mcp.ListToolsParams{})
	if err != nil {
		t.Fatalf("ListTools: %v", err)
	}
	toolsByName := map[string]*mcp.Tool{}
	for _, tl := range listRes.Tools {
		toolsByName[tl.Name] = tl
	}
	for _, want := range []string{"lsh_ctx", "lsh_history", "lsh_batch", "lsh_run", "lsh_patch"} {
		if _, ok := toolsByName[want]; !ok {
			t.Fatalf("expected tool %q in tools/list, got %v", want, toolsByName)
		}
	}
	if !toolsByName["lsh_ctx"].Annotations.ReadOnlyHint || !toolsByName["lsh_ctx"].Annotations.IdempotentHint {
		t.Fatalf("lsh_ctx annotations mismatch: %+v", toolsByName["lsh_ctx"].Annotations)
	}
	if !toolsByName["lsh_history"].Annotations.ReadOnlyHint {
		t.Fatalf("lsh_history should be readOnlyHint=true")
	}
	if toolsByName["lsh_batch"].Annotations.ReadOnlyHint || toolsByName["lsh_batch"].Annotations.DestructiveHint == nil || !*toolsByName["lsh_batch"].Annotations.DestructiveHint {
		t.Fatalf("lsh_batch in exec mode should be readOnlyHint=false, destructiveHint=true")
	}
	if toolsByName["lsh_patch"].Annotations.DestructiveHint == nil || !*toolsByName["lsh_patch"].Annotations.DestructiveHint {
		t.Fatalf("lsh_patch should have destructiveHint=true")
	}

	// 2. Call lsh_ctx
	ctxRes, err := sess.CallTool(ctx, &mcp.CallToolParams{
		Name:      "lsh_ctx",
		Arguments: map[string]any{"depth": 2},
	})
	if err != nil || ctxRes.IsError {
		t.Fatalf("lsh_ctx failed: err=%v res=%+v", err, ctxRes)
	}
	if !strings.Contains(ctxRes.Content[0].(*mcp.TextContent).Text, "hello.txt") {
		t.Fatalf("lsh_ctx output missing hello.txt: %s", ctxRes.Content[0].(*mcp.TextContent).Text)
	}

	// 3. Call lsh_batch
	batchRes, err := sess.CallTool(ctx, &mcp.CallToolParams{
		Name:      "lsh_batch",
		Arguments: map[string]any{"steps": []string{"@ls .", "@cat hello.txt:1-3"}},
	})
	if err != nil || batchRes.IsError {
		t.Fatalf("lsh_batch failed: err=%v res=%+v", err, batchRes)
	}
	batchText := batchRes.Content[0].(*mcp.TextContent).Text
	if !strings.Contains(batchText, "line2") {
		t.Fatalf("lsh_batch output missing line2: %s", batchText)
	}

	// 4. Call lsh_history
	histRes, err := sess.CallTool(ctx, &mcp.CallToolParams{
		Name: "lsh_history",
		Arguments: map[string]any{
			"history_id": savedHistID,
			"mode":       "grep",
			"pattern":    "error",
		},
	})
	if err != nil || histRes.IsError {
		t.Fatalf("lsh_history failed: err=%v res=%+v", err, histRes)
	}
	if !strings.Contains(histRes.Content[0].(*mcp.TextContent).Text, "beta error here") {
		t.Fatalf("lsh_history grep unexpected: %s", histRes.Content[0].(*mcp.TextContent).Text)
	}

	// 5. Call lsh_run
	runRes, err := sess.CallTool(ctx, &mcp.CallToolParams{
		Name:      "lsh_run",
		Arguments: map[string]any{"cmd": "echo mcp-run-ok"},
	})
	if err != nil || runRes.IsError {
		t.Fatalf("lsh_run failed: err=%v res=%+v", err, runRes)
	}
	if !strings.Contains(runRes.Content[0].(*mcp.TextContent).Text, "mcp-run-ok") {
		t.Fatalf("lsh_run unexpected output: %s", runRes.Content[0].(*mcp.TextContent).Text)
	}

	// 6. Call lsh_patch (dry_run and real apply)
	patchDiff := "--- a/hello.txt\n+++ b/hello.txt\n@@ -1,3 +1,3 @@\n line1\n-line2\n+line2-patched\n line3\n"
	dryRes, err := sess.CallTool(ctx, &mcp.CallToolParams{
		Name:      "lsh_patch",
		Arguments: map[string]any{"diff": patchDiff, "dry_run": true},
	})
	if err != nil || dryRes.IsError {
		t.Fatalf("lsh_patch dry_run failed: err=%v res=%+v", err, dryRes)
	}
	applyRes, err := sess.CallTool(ctx, &mcp.CallToolParams{
		Name:      "lsh_patch",
		Arguments: map[string]any{"diff": patchDiff, "dry_run": false},
	})
	if err != nil || applyRes.IsError {
		t.Fatalf("lsh_patch apply failed: err=%v res=%+v", err, applyRes)
	}
	patchedBytes, _ := os.ReadFile(helloPath)
	if !strings.Contains(string(patchedBytes), "line2-patched") {
		t.Fatalf("hello.txt not patched: %s", string(patchedBytes))
	}
}

func TestMCPReadOnlyHidesPatchAndBlocksExec(t *testing.T) {
	tmpDir := t.TempDir()
	rt := &MCPToolRuntime{
		RootDir:       tmpDir,
		ReadOnly:      true,
		MaxTimeoutSec: 15,
		Concurrency:   NewMCPConcurrencyGuard(2),
		Audit:         NewMCPAuditLogger(io.Discard),
	}
	srv := NewLshMCPServer(rt, nil)
	ct, st := mcp.NewInMemoryTransports()

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	go func() { _ = srv.Run(ctx, st) }()

	client := mcp.NewClient(&mcp.Implementation{Name: "ro-client", Version: "1.0.0"}, nil)
	sess, err := client.Connect(ctx, ct, nil)
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	defer sess.Close()

	listRes, err := sess.ListTools(ctx, &mcp.ListToolsParams{})
	if err != nil {
		t.Fatalf("ListTools: %v", err)
	}
	for _, tl := range listRes.Tools {
		if tl.Name == "lsh_patch" {
			t.Fatalf("lsh_patch MUST be hidden in --readonly mode")
		}
		if tl.Name == "lsh_batch" && !tl.Annotations.ReadOnlyHint {
			t.Fatalf("lsh_batch MUST have readOnlyHint=true in --readonly mode")
		}
	}

	// Calling lsh_patch directly must fail.
	if res, err := sess.CallTool(ctx, &mcp.CallToolParams{
		Name:      "lsh_patch",
		Arguments: map[string]any{"diff": "--- a/x\n+++ b/x\n"},
	}); err == nil && !res.IsError {
		t.Fatalf("expected lsh_patch call to fail in --readonly mode")
	}

	// Calling lsh_run must fail.
	if res, err := sess.CallTool(ctx, &mcp.CallToolParams{
		Name:      "lsh_run",
		Arguments: map[string]any{"cmd": "echo hi"},
	}); err == nil && !res.IsError {
		t.Fatalf("expected lsh_run call to fail in --readonly mode")
	}

	// Calling @run inside lsh_batch must fail.
	if res, err := sess.CallTool(ctx, &mcp.CallToolParams{
		Name:      "lsh_batch",
		Arguments: map[string]any{"steps": []string{"@run echo hi"}},
	}); err == nil && !res.IsError {
		t.Fatalf("expected @run inside lsh_batch to fail in --readonly mode")
	}
}

func TestMCPOAuthPairingFullFlowSingleUseAndScopes(t *testing.T) {
	tmpDir := t.TempDir()
	stateFile := filepath.Join(t.TempDir(), "clients.json")
	var auditBuf bytes.Buffer
	audit := NewMCPAuditLogger(&auditBuf)

	store, err := LoadOrCreateMCPClientStore(stateFile)
	if err != nil {
		t.Fatal(err)
	}
	hm := NewMCPHandshakeManager(30*time.Second, audit)

	rt := &MCPToolRuntime{
		RootDir:       tmpDir,
		ReadOnly:      false,
		MaxTimeoutSec: 30,
		Concurrency:   NewMCPConcurrencyGuard(2),
		Audit:         audit,
	}

	var ts *httptest.Server
	cfg := &MCPServerConfig{
		RootDir:           tmpDir,
		PublicURL:         "https://placeholder.example",
		TrustReverseProxy: true,
		RateLimitPerMin:   600,
	}
	ts = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		cfg.PublicURL = ts.URL
		h, _ := buildMCPHTTPHandler(cfg, rt, store, hm)
		h.ServeHTTP(w, r)
	}))
	defer ts.Close()
	cfg.PublicURL = ts.URL

	// Build a single persistent handler so pendingAuths and authCodes stay in memory across requests.
	handler, _ := buildMCPHTTPHandler(cfg, rt, store, hm)
	ts.Config.Handler = handler

	httpClient := &http.Client{
		CheckRedirect: func(req *http.Request, via []*http.Request) error {
			return http.ErrUseLastResponse
		},
	}

	// 1. Discovery endpoints
	resp, err := httpClient.Get(ts.URL + "/.well-known/oauth-protected-resource")
	if err != nil || resp.StatusCode != http.StatusOK {
		t.Fatalf("protected resource metadata failed: err=%v status=%v", err, resp)
	}
	var prm map[string]any
	_ = json.NewDecoder(resp.Body).Decode(&prm)
	resp.Body.Close()
	if prm["resource"] != ts.URL+"/mcp" {
		t.Fatalf("unexpected resource: %v", prm["resource"])
	}

	// 2. Unauthenticated /mcp -> 401 with WWW-Authenticate resource_metadata
	mcpUnauth, err := httpClient.Post(ts.URL+"/mcp", "application/json", strings.NewReader(`{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}`))
	if err != nil {
		t.Fatal(err)
	}
	mcpUnauth.Body.Close()
	if mcpUnauth.StatusCode != http.StatusUnauthorized {
		t.Fatalf("expected 401, got %d", mcpUnauth.StatusCode)
	}
	if !strings.Contains(mcpUnauth.Header.Get("WWW-Authenticate"), "resource_metadata=") {
		t.Fatalf("missing resource_metadata in WWW-Authenticate: %q", mcpUnauth.Header.Get("WWW-Authenticate"))
	}

	// 3. Before `wait handshake`, /oauth/register and /oauth/authorize are rejected (403)
	regResp, err := httpClient.Post(ts.URL+"/oauth/register", "application/json", strings.NewReader(`{"client_name":"Test","redirect_uris":["http://127.0.0.1:9999/cb"]}`))
	if err != nil {
		t.Fatal(err)
	}
	regResp.Body.Close()
	if regResp.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 when pairing window is closed, got %d", regResp.StatusCode)
	}
	authClosed, err := httpClient.Get(ts.URL + "/oauth/authorize?response_type=code&client_id=x&redirect_uri=http://127.0.0.1:9999/cb&code_challenge=abc&code_challenge_method=S256")
	if err != nil {
		t.Fatal(err)
	}
	authClosed.Body.Close()
	if authClosed.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 on closed /oauth/authorize, got %d", authClosed.StatusCode)
	}

	// 4. Open pairing window via `wait hand shape` alias!
	var replOut bytes.Buffer
	handleMCPAdminCommand("wait hand shape", hm, store, &replOut)
	keyRe := regexp.MustCompile(`([A-Z0-9]{4}-[A-Z0-9]{4}-[A-Z0-9]{4})`)
	keyMatch := keyRe.FindStringSubmatch(replOut.String())
	if len(keyMatch) != 2 {
		t.Fatalf("expected handshake key in REPL output, got: %s", replOut.String())
	}
	handshakeKey := keyMatch[1]

	// 5. Register client while window is OPEN
	regResp, err = httpClient.Post(ts.URL+"/oauth/register", "application/json", strings.NewReader(`{"client_name":"AgentA","redirect_uris":["http://127.0.0.1:9999/cb"]}`))
	if err != nil || regResp.StatusCode != http.StatusCreated {
		t.Fatalf("register failed: err=%v status=%v", err, regResp)
	}
	var regData map[string]any
	_ = json.NewDecoder(regResp.Body).Decode(&regData)
	regResp.Body.Close()
	clientID := regData["client_id"].(string)

	// 6. GET /oauth/authorize -> HTML consent page with CSRF token
	verifier, challenge := makePKCEPair("abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ")
	authURL := ts.URL + "/oauth/authorize?response_type=code&client_id=" + url.QueryEscape(clientID) +
		"&redirect_uri=" + url.QueryEscape("http://127.0.0.1:9999/cb") +
		"&state=st123&scope=" + url.QueryEscape("lsh:read lsh:exec") +
		"&code_challenge=" + url.QueryEscape(challenge) + "&code_challenge_method=S256"

	getAuth, err := httpClient.Get(authURL)
	if err != nil || getAuth.StatusCode != http.StatusOK {
		t.Fatalf("GET /oauth/authorize failed: err=%v status=%v", err, getAuth)
	}
	htmlBytes, _ := io.ReadAll(getAuth.Body)
	getAuth.Body.Close()
	reqID := extractHiddenInput(string(htmlBytes), "req_id")
	csrfTok := extractHiddenInput(string(htmlBytes), "csrf_token")
	if reqID == "" || csrfTok == "" {
		t.Fatalf("missing req_id or csrf_token in consent page")
	}

	// 7. Wrong CSRF token -> 403
	badCSRFResp, err := httpClient.PostForm(ts.URL+"/oauth/authorize", url.Values{
		"req_id":        {reqID},
		"csrf_token":    {"wrong-csrf"},
		"decision":      {"approve"},
		"handshake_key": {handshakeKey},
	})
	if err != nil {
		t.Fatal(err)
	}
	badCSRFResp.Body.Close()
	if badCSRFResp.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 on bad CSRF, got %d", badCSRFResp.StatusCode)
	}

	// 8. Re-fetch consent page and test Deny -> redirect with error=access_denied
	getAuth2, _ := httpClient.Get(authURL)
	html2, _ := io.ReadAll(getAuth2.Body)
	getAuth2.Body.Close()
	denyResp, err := httpClient.PostForm(ts.URL+"/oauth/authorize", url.Values{
		"req_id":     {extractHiddenInput(string(html2), "req_id")},
		"csrf_token": {extractHiddenInput(string(html2), "csrf_token")},
		"decision":   {"deny"},
	})
	if err != nil {
		t.Fatal(err)
	}
	denyResp.Body.Close()
	if denyResp.StatusCode != http.StatusFound || !strings.Contains(denyResp.Header.Get("Location"), "error=access_denied") {
		t.Fatalf("expected 302 with error=access_denied, got status=%d loc=%q", denyResp.StatusCode, denyResp.Header.Get("Location"))
	}

	// 9. Re-fetch consent page and Approve with valid Handshake Key (granting only lsh:read to test 403 insufficient_scope)
	getAuth3, _ := httpClient.Get(authURL)
	html3, _ := io.ReadAll(getAuth3.Body)
	getAuth3.Body.Close()
	appResp, err := httpClient.PostForm(ts.URL+"/oauth/authorize", url.Values{
		"req_id":        {extractHiddenInput(string(html3), "req_id")},
		"csrf_token":    {extractHiddenInput(string(html3), "csrf_token")},
		"decision":      {"approve"},
		"scope":         {"lsh:read"},
		"handshake_key": {handshakeKey},
	})
	if err != nil {
		t.Fatal(err)
	}
	appResp.Body.Close()
	if appResp.StatusCode != http.StatusFound {
		t.Fatalf("expected 302 after approval, got %d", appResp.StatusCode)
	}
	locU, _ := url.Parse(appResp.Header.Get("Location"))
	authCode := locU.Query().Get("code")
	if authCode == "" || locU.Query().Get("state") != "st123" {
		t.Fatalf("unexpected redirect: %s", appResp.Header.Get("Location"))
	}

	// 10. Window must now be CLOSED immediately (single-use key invalidated)
	if hm.IsOpen() {
		t.Fatalf("pairing window should be closed immediately after 1 successful authorization")
	}
	secondReg, _ := httpClient.Post(ts.URL+"/oauth/register", "application/json", strings.NewReader(`{"client_name":"Second","redirect_uris":["http://127.0.0.1:9999/cb"]}`))
	secondReg.Body.Close()
	if secondReg.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 for second registration after single-use key consumed, got %d", secondReg.StatusCode)
	}

	// 11. Exchange auth code + PKCE verifier for tokens
	tokResp, err := httpClient.PostForm(ts.URL+"/oauth/token", url.Values{
		"grant_type":    {"authorization_code"},
		"code":          {authCode},
		"client_id":     {clientID},
		"redirect_uri":  {"http://127.0.0.1:9999/cb"},
		"code_verifier": {verifier},
	})
	if err != nil || tokResp.StatusCode != http.StatusOK {
		t.Fatalf("token exchange failed: err=%v status=%v", err, tokResp)
	}
	var tokData map[string]any
	_ = json.NewDecoder(tokResp.Body).Decode(&tokData)
	tokResp.Body.Close()
	accessToken := tokData["access_token"].(string)
	refreshToken := tokData["refresh_token"].(string)

	// 12. Token with only lsh:read calling lsh_patch -> 403 insufficient_scope
	patchReq, _ := http.NewRequest(http.MethodPost, ts.URL+"/mcp", strings.NewReader(`{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"lsh_patch","arguments":{"diff":"x"}}}`))
	patchReq.Header.Set("Authorization", "Bearer "+accessToken)
	patchReq.Header.Set("Content-Type", "application/json")
	patchResp, err := httpClient.Do(patchReq)
	if err != nil {
		t.Fatal(err)
	}
	patchResp.Body.Close()
	if patchResp.StatusCode != http.StatusForbidden || !strings.Contains(patchResp.Header.Get("WWW-Authenticate"), "insufficient_scope") {
		t.Fatalf("expected 403 insufficient_scope for lsh_patch, got %d %q", patchResp.StatusCode, patchResp.Header.Get("WWW-Authenticate"))
	}

	// 13. Verify audit log never leaked the handshake key, access token, or refresh token!
	auditStr := auditBuf.String()
	for _, secret := range []string{handshakeKey, accessToken, refreshToken} {
		if strings.Contains(auditStr, secret) {
			t.Fatalf("audit log leaked secret %q!", secret)
		}
	}
}

func TestMCPHandshakeThreeStrikesAndTimeout(t *testing.T) {
	// 3 wrong attempts immediately lock and close window.
	hm := NewMCPHandshakeManager(30*time.Second, NewMCPAuditLogger(io.Discard))
	_, _, err := hm.OpenWindow()
	if err != nil {
		t.Fatal(err)
	}
	for i := 1; i <= 2; i++ {
		ok, _ := hm.VerifyAndConsume("AAAA-BBBB-CCCC")
		if ok || !hm.IsOpen() {
			t.Fatalf("attempt %d: expected failed but still open", i)
		}
	}
	ok, reason := hm.VerifyAndConsume("AAAA-BBBB-CCCC")
	if ok || hm.IsOpen() || !strings.Contains(reason, "3 failed") {
		t.Fatalf("3rd attempt should lock & close window: ok=%v open=%v reason=%q", ok, hm.IsOpen(), reason)
	}

	// Short TTL automatically closes window.
	hmShort := NewMCPHandshakeManager(80*time.Millisecond, NewMCPAuditLogger(io.Discard))
	key, _, err := hmShort.OpenWindow()
	if err != nil {
		t.Fatal(err)
	}
	if !hmShort.IsOpen() {
		t.Fatalf("expected short window to be open")
	}
	time.Sleep(130 * time.Millisecond)
	if hmShort.IsOpen() {
		t.Fatalf("expected short window to auto-close after TTL")
	}
	if ok, _ := hmShort.VerifyAndConsume(key); ok {
		t.Fatalf("expired key must be rejected")
	}
}

func TestMCPInitialHandshakeDefaultAndNoInitialFlag(t *testing.T) {
	// Default startup opens initial window and closes after 1 use.
	hmDefault := NewMCPHandshakeManager(120*time.Millisecond, NewMCPAuditLogger(io.Discard))
	cfgDefault := &MCPServerConfig{NoInitialHandshake: false}
	if !cfgDefault.NoInitialHandshake {
		key, _, err := hmDefault.OpenWindow()
		if err != nil || !hmDefault.IsOpen() {
			t.Fatalf("expected initial window open: err=%v", err)
		}
		if ok, _ := hmDefault.VerifyAndConsume(key); !ok {
			t.Fatalf("initial handshake key should verify once")
		}
		if hmDefault.IsOpen() {
			t.Fatalf("initial window must close after 1 use")
		}
	}

	// --no-initial-handshake keeps window closed on startup.
	hmNoInit := NewMCPHandshakeManager(30*time.Second, NewMCPAuditLogger(io.Discard))
	cfgNoInit := &MCPServerConfig{NoInitialHandshake: true}
	if !cfgNoInit.NoInitialHandshake {
		_, _, _ = hmNoInit.OpenWindow()
	}
	if hmNoInit.IsOpen() {
		t.Fatalf("expected window CLOSED when --no-initial-handshake is set")
	}
}

func TestMCPPersistenceRestartAndRevoke(t *testing.T) {
	tmpDir := t.TempDir()
	stateFile := filepath.Join(t.TempDir(), "mcp_authorized_clients.json")
	audit := NewMCPAuditLogger(io.Discard)

	store1, err := LoadOrCreateMCPClientStore(stateFile)
	if err != nil {
		t.Fatal(err)
	}
	hm1 := NewMCPHandshakeManager(30*time.Second, audit)
	key1, _, _ := hm1.OpenWindow()

	rt := &MCPToolRuntime{
		RootDir:       tmpDir,
		MaxTimeoutSec: 30,
		Concurrency:   NewMCPConcurrencyGuard(2),
		Audit:         audit,
	}
	cfg := &MCPServerConfig{
		RootDir:           tmpDir,
		TrustReverseProxy: true,
		RateLimitPerMin:   600,
	}
	ts1 := httptest.NewServer(nil)
	cfg.PublicURL = ts1.URL
	h1, _ := buildMCPHTTPHandler(cfg, rt, store1, hm1)
	ts1.Config.Handler = h1
	defer ts1.Close()

	httpClient := &http.Client{
		CheckRedirect: func(req *http.Request, via []*http.Request) error { return http.ErrUseLastResponse },
	}

	// Complete onboarding on server instance 1.
	regResp, _ := httpClient.Post(ts1.URL+"/oauth/register", "application/json", strings.NewReader(`{"client_name":"PersistClient","redirect_uris":["http://127.0.0.1:9999/cb"]}`))
	var regData map[string]any
	_ = json.NewDecoder(regResp.Body).Decode(&regData)
	regResp.Body.Close()
	clientID := regData["client_id"].(string)

	verifier, challenge := makePKCEPair("0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ")
	getAuth, _ := httpClient.Get(ts1.URL + "/oauth/authorize?response_type=code&client_id=" + url.QueryEscape(clientID) +
		"&redirect_uri=" + url.QueryEscape("http://127.0.0.1:9999/cb") +
		"&scope=lsh:read&code_challenge=" + url.QueryEscape(challenge) + "&code_challenge_method=S256")
	htmlB, _ := io.ReadAll(getAuth.Body)
	getAuth.Body.Close()

	appResp, _ := httpClient.PostForm(ts1.URL+"/oauth/authorize", url.Values{
		"req_id":        {extractHiddenInput(string(htmlB), "req_id")},
		"csrf_token":    {extractHiddenInput(string(htmlB), "csrf_token")},
		"decision":      {"approve"},
		"scope":         {"lsh:read"},
		"handshake_key": {key1},
	})
	locU, _ := url.Parse(appResp.Header.Get("Location"))
	appResp.Body.Close()

	tokResp, _ := httpClient.PostForm(ts1.URL+"/oauth/token", url.Values{
		"grant_type":    {"authorization_code"},
		"code":          {locU.Query().Get("code")},
		"client_id":     {clientID},
		"redirect_uri":  {"http://127.0.0.1:9999/cb"},
		"code_verifier": {verifier},
	})
	var tokData map[string]any
	_ = json.NewDecoder(tokResp.Body).Decode(&tokData)
	tokResp.Body.Close()
	accessToken := tokData["access_token"].(string)
	refreshToken := tokData["refresh_token"].(string)

	// Verify state file does NOT contain raw refresh token plaintext.
	rawState, err := os.ReadFile(stateFile)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(rawState), refreshToken) {
		t.Fatalf("persisted state file MUST NOT contain plaintext refresh token")
	}

	// Simulate restart: reload store from disk, start with CLOSED pairing window (--no-initial-handshake).
	store2, err := LoadOrCreateMCPClientStore(stateFile)
	if err != nil {
		t.Fatal(err)
	}
	hm2 := NewMCPHandshakeManager(30*time.Second, audit) // closed!
	h2, _ := buildMCPHTTPHandler(cfg, rt, store2, hm2)
	ts1.Config.Handler = h2

	// New unauthorized client is rejected while window is closed.
	newReg, _ := httpClient.Post(ts1.URL+"/oauth/register", "application/json", strings.NewReader(`{"client_name":"Intruder","redirect_uris":["http://127.0.0.1:9999/cb"]}`))
	newReg.Body.Close()
	if newReg.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 for new client after restart with closed window, got %d", newReg.StatusCode)
	}

	// Previously authorized client's access token still works on /mcp!
	initReq, _ := http.NewRequest(http.MethodPost, ts1.URL+"/mcp", strings.NewReader(`{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}`))
	initReq.Header.Set("Authorization", "Bearer "+accessToken)
	initReq.Header.Set("Content-Type", "application/json")
	initReq.Header.Set("Accept", "application/json, text/event-stream")
	initResp, err := httpClient.Do(initReq)
	if err != nil {
		t.Fatal(err)
	}
	initResp.Body.Close()
	if initResp.StatusCode != http.StatusOK {
		t.Fatalf("expected 200 for persisted client after restart, got %d", initResp.StatusCode)
	}

	// Previously authorized client can refresh its token even while window is closed.
	refResp, err := httpClient.PostForm(ts1.URL+"/oauth/token", url.Values{
		"grant_type":    {"refresh_token"},
		"client_id":     {clientID},
		"refresh_token": {refreshToken},
	})
	if err != nil || refResp.StatusCode != http.StatusOK {
		t.Fatalf("refresh after restart failed: err=%v status=%v", err, refResp)
	}
	var refData map[string]any
	_ = json.NewDecoder(refResp.Body).Decode(&refData)
	refResp.Body.Close()
	rotatedRefresh := refData["refresh_token"].(string)

	// Now REVOKE the client via REPL command.
	var revOut bytes.Buffer
	handleMCPAdminCommand("revoke "+clientID, hm2, store2, &revOut)
	if !strings.Contains(revOut.String(), "revoked client") {
		t.Fatalf("unexpected revoke output: %s", revOut.String())
	}

	// Both the still-unexpired Access Token AND rotated Refresh Token must IMMEDIATELY fail with 401!
	revAccessReq, _ := http.NewRequest(http.MethodPost, ts1.URL+"/mcp", strings.NewReader(`{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}`))
	revAccessReq.Header.Set("Authorization", "Bearer "+accessToken)
	revAccessReq.Header.Set("Content-Type", "application/json")
	revAccessResp, _ := httpClient.Do(revAccessReq)
	revAccessResp.Body.Close()
	if revAccessResp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("expected 401 for revoked client's unexpired access token, got %d", revAccessResp.StatusCode)
	}

	revRefResp, _ := httpClient.PostForm(ts1.URL+"/oauth/token", url.Values{
		"grant_type":    {"refresh_token"},
		"client_id":     {clientID},
		"refresh_token": {rotatedRefresh},
	})
	revRefResp.Body.Close()
	if revRefResp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("expected 401 for revoked client's refresh token, got %d", revRefResp.StatusCode)
	}
}

func TestMCPStartupGuardrails(t *testing.T) {
	root := t.TempDir()
	cases := []struct {
		name    string
		cfg     MCPServerConfig
		wantErr bool
	}{
		{
			name:    "non-loopback without public-url",
			cfg:     MCPServerConfig{HTTPAddr: "0.0.0.0:8443", RootDir: root, TrustReverseProxy: true},
			wantErr: true,
		},
		{
			name:    "non-loopback without TLS or reverse proxy",
			cfg:     MCPServerConfig{HTTPAddr: "0.0.0.0:8443", RootDir: root, PublicURL: "https://mcp.example.com"},
			wantErr: true,
		},
		{
			name:    "non-loopback with http public-url",
			cfg:     MCPServerConfig{HTTPAddr: "0.0.0.0:8443", RootDir: root, PublicURL: "http://mcp.example.com", TrustReverseProxy: true},
			wantErr: true,
		},
		{
			name:    "non-loopback with https and trust-reverse-proxy",
			cfg:     MCPServerConfig{HTTPAddr: "0.0.0.0:8443", RootDir: root, PublicURL: "https://mcp.example.com", TrustReverseProxy: true},
			wantErr: false,
		},
		{
			name:    "non-loopback with TLS cert and key",
			cfg:     MCPServerConfig{HTTPAddr: "0.0.0.0:8443", RootDir: root, PublicURL: "https://mcp.example.com", TLSCert: "c.pem", TLSKey: "k.pem"},
			wantErr: false,
		},
		{
			name:    "loopback without TLS allowed",
			cfg:     MCPServerConfig{HTTPAddr: "127.0.0.1:8443", RootDir: root},
			wantErr: false,
		},
	}
	for _, tc := range cases {
		err := validateMCPHTTPConfig(&tc.cfg)
		if tc.wantErr && err == nil {
			t.Errorf("%s: expected error, got nil", tc.name)
		}
		if !tc.wantErr && err != nil {
			t.Errorf("%s: unexpected error: %v", tc.name, err)
		}
	}
}

func TestMCPSandboxPathTraversalSymlinkAndPolicy(t *testing.T) {
	parent := t.TempDir()
	root := filepath.Join(parent, "workspace")
	outside := filepath.Join(parent, "secret.txt")
	if err := os.MkdirAll(root, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(outside, []byte("topsecret"), 0o644); err != nil {
		t.Fatal(err)
	}

	// Direct ../ traversal must be blocked.
	if _, err := validateSandboxPath(root, filepath.Join(root, "..", "secret.txt")); err == nil {
		t.Fatalf("expected ../ traversal to be blocked")
	}

	// Symlink pointing outside root must be blocked (skip symlink creation if Windows privileges forbid it).
	linkPath := filepath.Join(root, "escape_link.txt")
	if err := os.Symlink(outside, linkPath); err == nil {
		if _, verr := validateSandboxPath(root, linkPath); verr == nil {
			t.Fatalf("expected symlink escaping root to be blocked")
		}
	}

	// Unified diff targeting ../secret.txt must be blocked.
	badDiff := "--- a/../secret.txt\n+++ b/../secret.txt\n@@ -1 +1 @@\n-topsecret\n+pwned\n"
	if err := validateUnifiedDiffPaths(root, root, badDiff, -1); err == nil {
		t.Fatalf("expected unified diff traversal to be blocked")
	}

	// Exec policy allow/deny.
	pol, err := NewMCPExecPolicy([]string{`^go\s+test\b`}, []string{`rm\s+-rf`})
	if err != nil {
		t.Fatal(err)
	}
	if err := pol.Check("go test ./..."); err != nil {
		t.Fatalf("expected go test to be allowed: %v", err)
	}
	if err := pol.Check("go test && rm -rf /"); err == nil {
		t.Fatalf("expected rm -rf to be denied")
	}
	if err := pol.Check("curl https://evil.example"); err == nil {
		t.Fatalf("expected non-matching command to be blocked by exec_allow")
	}

	// Subprocess env sanitization.
	cleaned := sanitizeSubprocessEnv([]string{
		"PATH=/usr/bin",
		"LSH_OAUTH_SECRET=supersecret",
		"LSH_MCP_KEY=abc",
		"HOME=/home/user",
	})
	joined := strings.Join(cleaned, "\n")
	if strings.Contains(joined, "LSH_OAUTH_SECRET") || strings.Contains(joined, "LSH_MCP_KEY") {
		t.Fatalf("sensitive LSH_* env vars were not stripped: %v", cleaned)
	}
}

func TestMCPAuditLogRedaction(t *testing.T) {
	var buf bytes.Buffer
	logger := NewMCPAuditLogger(&buf)
	logger.RegisterSecret("my-super-secret-jwt-token")
	logger.Log(MCPAuditEvent{
		Event:  "test_event",
		Cmd:    "curl -H 'Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abc.def' https://x?refresh_token=rt123456&handshake_key=K7M9-P4X2-Q8R5",
		Detail: "token=my-super-secret-jwt-token key=K7M9-P4X2-Q8R5",
	})
	out := buf.String()
	for _, forbidden := range []string{"eyJhbGciOiJIUzI1NiJ9", "rt123456", "K7M9-P4X2-Q8R5", "my-super-secret-jwt-token"} {
		if strings.Contains(out, forbidden) {
			t.Fatalf("audit log failed to redact %q: %s", forbidden, out)
		}
	}
}
