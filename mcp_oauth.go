//go:build !nomcp

package main

import (
	"bytes"
	"context"
	"crypto"
	"crypto/ecdsa"
	"crypto/ed25519"
	"crypto/elliptic"
	"crypto/hmac"
	"crypto/rand"
	"crypto/rsa"
	"crypto/sha256"
	"crypto/subtle"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"html/template"
	"io"
	"math/big"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"time"
)

const (
	scopeLshRead  = "lsh:read"
	scopeLshExec  = "lsh:exec"
	scopeLshWrite = "lsh:write"
)

var allLshScopes = []string{scopeLshRead, scopeLshExec, scopeLshWrite}

type mcpPrincipalKey struct{}

// MCPPrincipal represents an authenticated caller attached to a request context.
type MCPPrincipal struct {
	ClientID string
	ClientIP string
	Scopes   map[string]bool
	ReadOnly bool // server-wide --readonly overrides any token scope
}

func (p *MCPPrincipal) HasScope(s string) bool {
	if p == nil {
		return false
	}
	if p.ReadOnly && (s == scopeLshExec || s == scopeLshWrite) {
		return false
	}
	return p.Scopes[s]
}

func (p *MCPPrincipal) CanExec() bool {
	return p.HasScope(scopeLshExec)
}

func (p *MCPPrincipal) CanWrite() bool {
	return p.HasScope(scopeLshWrite)
}

func withMCPPrincipal(ctx context.Context, p *MCPPrincipal) context.Context {
	return context.WithValue(ctx, mcpPrincipalKey{}, p)
}

func mcpPrincipalFromContext(ctx context.Context) *MCPPrincipal {
	if ctx == nil {
		return nil
	}
	p, _ := ctx.Value(mcpPrincipalKey{}).(*MCPPrincipal)
	return p
}

// MCPOAuthConfig configures either built-in OAuth 2.1 AS or external OIDC/JWKS verification.
type MCPOAuthConfig struct {
	PublicURL        string
	WorkspaceRoot    string
	ReadOnly         bool
	TrustProxy       bool
	AllowedOrigins   []string
	AccessTokenTTL   time.Duration

	// External OIDC / JWKS mode (optional; when OAuthIssuer is set, built-in AS is bypassed).
	OAuthIssuer   string
	OAuthAudience string
	OAuthJWKSURL  string
	OAuthAllowSub []string
}

type pendingAuthRequest struct {
	ReqID         string
	CSRFToken     string
	ClientID      string
	ClientName    string
	RedirectURI   string
	State         string
	CodeChallenge string
	Requested     []string
	ExpiresAt     time.Time
}

type issuedAuthCode struct {
	Code          string
	ClientID      string
	RedirectURI   string
	CodeChallenge string
	Scopes        []string
	ExpiresAt     time.Time
}

type MCPOAuthServer struct {
	cfg       MCPOAuthConfig
	store     *MCPClientStore
	handshake *MCPHandshakeManager
	audit     *MCPAuditLogger
	limiter   *MCPRateLimiter

	mu           sync.Mutex
	pendingAuths map[string]*pendingAuthRequest
	authCodes    map[string]*issuedAuthCode

	// External OIDC JWKS cache.
	jwksMu      sync.Mutex
	jwksKeys    map[string]crypto.PublicKey
	jwksFetched time.Time
	httpClient  *http.Client
}

func NewMCPOAuthServer(cfg MCPOAuthConfig, store *MCPClientStore, hm *MCPHandshakeManager, audit *MCPAuditLogger, limiter *MCPRateLimiter) *MCPOAuthServer {
	cfg.PublicURL = strings.TrimRight(strings.TrimSpace(cfg.PublicURL), "/")
	if cfg.AccessTokenTTL <= 0 {
		cfg.AccessTokenTTL = time.Hour
	}
	return &MCPOAuthServer{
		cfg:          cfg,
		store:        store,
		handshake:    hm,
		audit:        audit,
		limiter:      limiter,
		pendingAuths: make(map[string]*pendingAuthRequest),
		authCodes:    make(map[string]*issuedAuthCode),
		jwksKeys:     make(map[string]crypto.PublicKey),
		httpClient:   &http.Client{Timeout: 10 * time.Second},
	}
}

func (a *MCPOAuthServer) isExternalOIDC() bool {
	return strings.TrimSpace(a.cfg.OAuthIssuer) != ""
}

func (a *MCPOAuthServer) resourceURL() string {
	return a.cfg.PublicURL + "/mcp"
}

func (a *MCPOAuthServer) protectedResourceMetadataURL() string {
	return a.cfg.PublicURL + "/.well-known/oauth-protected-resource"
}

func (a *MCPOAuthServer) RegisterRoutes(mux *http.ServeMux) {
	mux.HandleFunc("/.well-known/oauth-protected-resource", a.handleProtectedResourceMetadata)
	if !a.isExternalOIDC() {
		mux.HandleFunc("/.well-known/oauth-authorization-server", a.handleAuthServerMetadata)
		mux.HandleFunc("/oauth/register", a.handleRegister)
		mux.HandleFunc("/oauth/authorize", a.handleAuthorize)
		mux.HandleFunc("/oauth/token", a.handleToken)
	}
}

func writeJSONResponse(w http.ResponseWriter, status int, payload any) {
	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(payload)
}

func (a *MCPOAuthServer) handleProtectedResourceMetadata(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	authServer := a.cfg.PublicURL
	if a.isExternalOIDC() {
		authServer = strings.TrimRight(a.cfg.OAuthIssuer, "/")
	}
	writeJSONResponse(w, http.StatusOK, map[string]any{
		"resource":                 a.resourceURL(),
		"authorization_servers":    []string{authServer},
		"scopes_supported":         allLshScopes,
		"bearer_methods_supported": []string{"header"},
	})
}

func (a *MCPOAuthServer) handleAuthServerMetadata(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	writeJSONResponse(w, http.StatusOK, map[string]any{
		"issuer":                                a.cfg.PublicURL,
		"authorization_endpoint":                a.cfg.PublicURL + "/oauth/authorize",
		"token_endpoint":                        a.cfg.PublicURL + "/oauth/token",
		"registration_endpoint":                 a.cfg.PublicURL + "/oauth/register",
		"response_types_supported":              []string{"code"},
		"grant_types_supported":                 []string{"authorization_code", "refresh_token"},
		"code_challenge_methods_supported":      []string{"S256"},
		"token_endpoint_auth_methods_supported": []string{"none"},
		"scopes_supported":                      allLshScopes,
	})
}

func (a *MCPOAuthServer) handleRegister(w http.ResponseWriter, r *http.Request) {
	ip := extractClientIP(r, a.cfg.TrustProxy)
	if !a.limiter.Allow("ip:" + ip) {
		writeJSONResponse(w, http.StatusTooManyRequests, map[string]string{"error": "slow_down"})
		return
	}
	if r.Method != http.MethodPost {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	if a.handshake == nil || !a.handshake.IsOpen() {
		a.audit.Log(MCPAuditEvent{
			Event:        "oauth_register_denied",
			ClientIP:     ip,
			DeniedReason: "pairing_window_closed",
		})
		writeJSONResponse(w, http.StatusForbidden, map[string]string{
			"error":             "access_denied",
			"error_description": "new client registration is closed; run 'wait handshake' in the lsh mcp terminal",
		})
		return
	}
	var req struct {
		ClientName   string   `json:"client_name"`
		RedirectURIs []string `json:"redirect_uris"`
	}
	if err := json.NewDecoder(io.LimitReader(r.Body, 16384)).Decode(&req); err != nil {
		writeJSONResponse(w, http.StatusBadRequest, map[string]string{
			"error":             "invalid_client_metadata",
			"error_description": "invalid JSON body",
		})
		return
	}
	if len(req.RedirectURIs) == 0 {
		writeJSONResponse(w, http.StatusBadRequest, map[string]string{
			"error":             "invalid_redirect_uri",
			"error_description": "at least one redirect_uri is required",
		})
		return
	}
	for _, ru := range req.RedirectURIs {
		if !isSafeRedirectURI(ru) {
			writeJSONResponse(w, http.StatusBadRequest, map[string]string{
				"error":             "invalid_redirect_uri",
				"error_description": fmt.Sprintf("unsafe redirect_uri %q", ru),
			})
			return
		}
	}
	client, err := a.store.RegisterClient(req.ClientName, req.RedirectURIs)
	if err != nil {
		writeJSONResponse(w, http.StatusInternalServerError, map[string]string{"error": "server_error"})
		return
	}
	a.audit.Log(MCPAuditEvent{
		Event:    "oauth_client_registered",
		ClientID: client.ClientID,
		ClientIP: ip,
		Detail:   fmt.Sprintf("name=%q", client.ClientName),
	})
	writeJSONResponse(w, http.StatusCreated, map[string]any{
		"client_id":                  client.ClientID,
		"client_name":                client.ClientName,
		"redirect_uris":              client.RedirectURIs,
		"token_endpoint_auth_method": "none",
		"grant_types":                []string{"authorization_code", "refresh_token"},
		"response_types":             []string{"code"},
	})
}

func isSafeRedirectURI(raw string) bool {
	u, err := url.Parse(strings.TrimSpace(raw))
	if err != nil || u.Scheme == "" {
		return false
	}
	s := strings.ToLower(u.Scheme)
	if s == "javascript" || s == "data" || s == "vbscript" {
		return false
	}
	if s == "http" {
		return isLoopbackListenAddr(u.Host)
	}
	return true
}

const authorizePageHTML = `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>lsh MCP Authorization</title>
<style>
  body { font-family: system-ui, -apple-system, sans-serif; background: #0f172a; color: #e2e8f0; margin: 0; padding: 24px; }
  .card { max-width: 520px; margin: 32px auto; background: #1e293b; border: 1px solid #334155; border-radius: 12px; padding: 24px; }
  h1 { margin: 0 0 12px; font-size: 20px; color: #f8fafc; }
  .meta { background: #0f172a; border-radius: 8px; padding: 12px; margin: 12px 0; font-size: 13px; line-height: 1.6; word-break: break-all; }
  .err { background: #7f1d1d; color: #fecaca; padding: 10px 12px; border-radius: 8px; margin-bottom: 12px; font-size: 13px; }
  label.scope { display: block; margin: 6px 0; font-size: 14px; }
  input[type="text"] { width: 100%; box-sizing: border-box; padding: 10px 12px; margin: 8px 0 16px; border-radius: 8px; border: 1px solid #475569; background: #0f172a; color: #f8fafc; font-family: monospace; font-size: 16px; letter-spacing: 1px; }
  .actions { display: flex; gap: 12px; }
  button { flex: 1; padding: 10px 16px; border: none; border-radius: 8px; font-size: 14px; font-weight: 600; cursor: pointer; }
  .approve { background: #2563eb; color: white; }
  .deny { background: #475569; color: #f8fafc; }
</style>
</head>
<body>
<div class="card">
  <h1>Authorize lsh MCP Client</h1>
  {{if .ErrorMsg}}<div class="err">{{.ErrorMsg}}</div>{{end}}
  <div class="meta">
    <div><strong>Client:</strong> {{.ClientName}} (<code>{{.ClientID}}</code>)</div>
    <div><strong>Redirect URI:</strong> <code>{{.RedirectURI}}</code></div>
    <div><strong>Workspace Root:</strong> <code>{{.WorkspaceRoot}}</code></div>
  </div>
  <form method="POST" action="/oauth/authorize">
    <input type="hidden" name="req_id" value="{{.ReqID}}">
    <input type="hidden" name="csrf_token" value="{{.CSRFToken}}">
    <div style="margin: 12px 0;">
      <strong>Requested Scopes:</strong>
      {{range .Scopes}}
      <label class="scope"><input type="checkbox" name="scope" value="{{.Name}}" {{if .Checked}}checked{{end}}> <code>{{.Name}}</code> — {{.Desc}}</label>
      {{end}}
    </div>
    <label for="handshake_key"><strong>One-Time Handshake Key (from terminal):</strong></label>
    <input id="handshake_key" name="handshake_key" type="text" autocomplete="off" placeholder="XXXX-XXXX-XXXX">
    <div class="actions">
      <button type="submit" name="decision" value="approve" class="approve">Approve</button>
      <button type="submit" name="decision" value="deny" class="deny">Deny</button>
    </div>
  </form>
</div>
</body>
</html>`

var authorizeTmpl = template.Must(template.New("authorize").Parse(authorizePageHTML))

type scopeCheckbox struct {
	Name    string
	Desc    string
	Checked bool
}

func scopeCheckboxes(requested []string, readOnly bool) []scopeCheckbox {
	reqSet := map[string]bool{}
	for _, s := range requested {
		reqSet[s] = true
	}
	if len(reqSet) == 0 {
		reqSet[scopeLshRead] = true
	}
	items := []scopeCheckbox{
		{Name: scopeLshRead, Desc: "Read workspace context, history & read-only batch", Checked: reqSet[scopeLshRead]},
	}
	if !readOnly {
		items = append(items,
			scopeCheckbox{Name: scopeLshExec, Desc: "Execute commands via lsh_run & batch @run/@build/@test", Checked: reqSet[scopeLshExec]},
			scopeCheckbox{Name: scopeLshWrite, Desc: "Apply atomic diffs via lsh_patch", Checked: reqSet[scopeLshWrite]},
		)
	}
	return items
}

func (a *MCPOAuthServer) handleAuthorize(w http.ResponseWriter, r *http.Request) {
	ip := extractClientIP(r, a.cfg.TrustProxy)
	if !a.limiter.Allow("ip:" + ip) {
		http.Error(w, "too many requests", http.StatusTooManyRequests)
		return
	}
	w.Header().Set("Content-Security-Policy", "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'")
	w.Header().Set("X-Frame-Options", "DENY")
	w.Header().Set("Cache-Control", "no-store")

	switch r.Method {
	case http.MethodGet:
		a.handleAuthorizeGET(w, r, ip)
	case http.MethodPost:
		a.handleAuthorizePOST(w, r, ip)
	default:
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
	}
}

func (a *MCPOAuthServer) handleAuthorizeGET(w http.ResponseWriter, r *http.Request, ip string) {
	if a.handshake == nil || !a.handshake.IsOpen() {
		a.audit.Log(MCPAuditEvent{
			Event:        "oauth_authorize_denied",
			ClientIP:     ip,
			ClientID:     r.URL.Query().Get("client_id"),
			DeniedReason: "pairing_window_closed",
		})
		writeJSONResponse(w, http.StatusForbidden, map[string]string{
			"error":             "access_denied",
			"error_description": "pairing window is closed; run 'wait handshake' in the lsh mcp terminal",
		})
		return
	}
	q := r.URL.Query()
	respType := q.Get("response_type")
	clientID := strings.TrimSpace(q.Get("client_id"))
	redirectURI := strings.TrimSpace(q.Get("redirect_uri"))
	state := q.Get("state")
	challenge := strings.TrimSpace(q.Get("code_challenge"))
	method := strings.TrimSpace(q.Get("code_challenge_method"))
	scopeStr := strings.TrimSpace(q.Get("scope"))

	if respType != "code" {
		writeJSONResponse(w, http.StatusBadRequest, map[string]string{"error": "unsupported_response_type"})
		return
	}
	client, ok := a.store.GetClient(clientID)
	if !ok {
		writeJSONResponse(w, http.StatusBadRequest, map[string]string{"error": "invalid_client"})
		return
	}
	if !contains(client.RedirectURIs, redirectURI) {
		writeJSONResponse(w, http.StatusBadRequest, map[string]string{"error": "invalid_redirect_uri"})
		return
	}
	if method != "S256" || len(challenge) < 32 {
		redirectOAuthError(w, r, redirectURI, state, "invalid_request", "PKCE S256 code_challenge is required")
		return
	}

	reqScopes := parseValidScopes(scopeStr, a.cfg.ReadOnly)
	reqID := randomBase64URL(18)
	csrfToken := randomBase64URL(24)
	a.audit.RegisterSecret(csrfToken)

	a.mu.Lock()
	a.pruneExpiredLocked()
	a.pendingAuths[reqID] = &pendingAuthRequest{
		ReqID:         reqID,
		CSRFToken:     csrfToken,
		ClientID:      client.ClientID,
		ClientName:    client.ClientName,
		RedirectURI:   redirectURI,
		State:         state,
		CodeChallenge: challenge,
		Requested:     reqScopes,
		ExpiresAt:     time.Now().Add(5 * time.Minute),
	}
	a.mu.Unlock()

	a.renderAuthorizePage(w, http.StatusOK, client.ClientID, client.ClientName, redirectURI, reqID, csrfToken, reqScopes, "")
}

func (a *MCPOAuthServer) handleAuthorizePOST(w http.ResponseWriter, r *http.Request, ip string) {
	if err := validateOriginHeader(r, a.cfg.PublicURL, a.cfg.AllowedOrigins); err != nil {
		a.audit.Log(MCPAuditEvent{Event: "oauth_authorize_denied", ClientIP: ip, DeniedReason: "invalid_origin"})
		http.Error(w, "forbidden origin", http.StatusForbidden)
		return
	}
	if err := r.ParseForm(); err != nil {
		http.Error(w, "invalid form", http.StatusBadRequest)
		return
	}
	reqID := strings.TrimSpace(r.FormValue("req_id"))
	csrfToken := strings.TrimSpace(r.FormValue("csrf_token"))
	decision := strings.ToLower(strings.TrimSpace(r.FormValue("decision")))
	handshakeKey := r.FormValue("handshake_key")

	a.mu.Lock()
	a.pruneExpiredLocked()
	pending, ok := a.pendingAuths[reqID]
	if ok {
		delete(a.pendingAuths, reqID)
	}
	a.mu.Unlock()

	if !ok || time.Now().After(pending.ExpiresAt) {
		a.audit.Log(MCPAuditEvent{Event: "oauth_authorize_denied", ClientIP: ip, DeniedReason: "invalid_or_expired_request"})
		writeJSONResponse(w, http.StatusForbidden, map[string]string{"error": "access_denied", "error_description": "authorization request expired or invalid"})
		return
	}
	if len(csrfToken) == 0 || len(csrfToken) != len(pending.CSRFToken) || subtle.ConstantTimeCompare([]byte(csrfToken), []byte(pending.CSRFToken)) != 1 {
		a.audit.Log(MCPAuditEvent{Event: "oauth_authorize_denied", ClientID: pending.ClientID, ClientIP: ip, DeniedReason: "csrf_mismatch"})
		writeJSONResponse(w, http.StatusForbidden, map[string]string{"error": "access_denied", "error_description": "invalid CSRF token"})
		return
	}
	if decision == "deny" {
		a.audit.Log(MCPAuditEvent{Event: "oauth_authorize_denied", ClientID: pending.ClientID, ClientIP: ip, DeniedReason: "user_denied"})
		redirectOAuthError(w, r, pending.RedirectURI, pending.State, "access_denied", "authorization denied by administrator")
		return
	}
	if decision != "approve" {
		writeJSONResponse(w, http.StatusBadRequest, map[string]string{"error": "invalid_request"})
		return
	}

	if a.handshake == nil {
		writeJSONResponse(w, http.StatusForbidden, map[string]string{"error": "access_denied"})
		return
	}
	verified, reason := a.handshake.VerifyAndConsume(handshakeKey)
	if !verified {
		a.audit.Log(MCPAuditEvent{
			Event:        "oauth_handshake_failed",
			ClientID:     pending.ClientID,
			ClientIP:     ip,
			DeniedReason: reason,
		})
		if a.handshake.IsOpen() {
			// Re-issue a fresh CSRF token so the admin can retry within the remaining attempts.
			newReqID := randomBase64URL(18)
			newCSRF := randomBase64URL(24)
			a.audit.RegisterSecret(newCSRF)
			retry := *pending
			retry.ReqID = newReqID
			retry.CSRFToken = newCSRF
			a.mu.Lock()
			a.pendingAuths[newReqID] = &retry
			a.mu.Unlock()
			a.renderAuthorizePage(w, http.StatusForbidden, retry.ClientID, retry.ClientName, retry.RedirectURI, newReqID, newCSRF, retry.Requested, reason)
			return
		}
		writeJSONResponse(w, http.StatusForbidden, map[string]string{
			"error":             "access_denied",
			"error_description": reason,
		})
		return
	}

	// Determine approved scopes.
	selected := r.Form["scope"]
	approved := parseValidScopes(strings.Join(selected, " "), a.cfg.ReadOnly)
	if len(approved) == 0 {
		approved = []string{scopeLshRead}
	}
	if err := a.store.AuthorizeClient(pending.ClientID, approved); err != nil {
		writeJSONResponse(w, http.StatusInternalServerError, map[string]string{"error": "server_error"})
		return
	}

	code := randomBase64URL(32)
	a.mu.Lock()
	a.authCodes[code] = &issuedAuthCode{
		Code:          code,
		ClientID:      pending.ClientID,
		RedirectURI:   pending.RedirectURI,
		CodeChallenge: pending.CodeChallenge,
		Scopes:        approved,
		ExpiresAt:     time.Now().Add(5 * time.Minute),
	}
	a.mu.Unlock()

	a.audit.Log(MCPAuditEvent{
		Event:    "oauth_client_authorized",
		ClientID: pending.ClientID,
		ClientIP: ip,
		Detail:   "scopes=" + strings.Join(approved, ","),
	})

	u, _ := url.Parse(pending.RedirectURI)
	q := u.Query()
	q.Set("code", code)
	if pending.State != "" {
		q.Set("state", pending.State)
	}
	u.RawQuery = q.Encode()
	http.Redirect(w, r, u.String(), http.StatusFound)
}

func (a *MCPOAuthServer) renderAuthorizePage(w http.ResponseWriter, status int, clientID, clientName, redirectURI, reqID, csrfToken string, requested []string, errMsg string) {
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	w.WriteHeader(status)
	_ = authorizeTmpl.Execute(w, map[string]any{
		"ClientID":      clientID,
		"ClientName":    clientName,
		"RedirectURI":   redirectURI,
		"WorkspaceRoot": a.cfg.WorkspaceRoot,
		"ReqID":         reqID,
		"CSRFToken":     csrfToken,
		"Scopes":        scopeCheckboxes(requested, a.cfg.ReadOnly),
		"ErrorMsg":      errMsg,
	})
}

func (a *MCPOAuthServer) handleToken(w http.ResponseWriter, r *http.Request) {
	ip := extractClientIP(r, a.cfg.TrustProxy)
	if !a.limiter.Allow("ip:" + ip) {
		writeJSONResponse(w, http.StatusTooManyRequests, map[string]string{"error": "slow_down"})
		return
	}
	if r.Method != http.MethodPost {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	params := map[string]string{}
	ct := strings.ToLower(r.Header.Get("Content-Type"))
	if strings.Contains(ct, "application/json") {
		_ = json.NewDecoder(io.LimitReader(r.Body, 16384)).Decode(&params)
	} else {
		_ = r.ParseForm()
		for k, v := range r.Form {
			if len(v) > 0 {
				params[k] = v[0]
			}
		}
	}

	grantType := strings.TrimSpace(params["grant_type"])
	switch grantType {
	case "authorization_code":
		a.handleTokenAuthCode(w, ip, params)
	case "refresh_token":
		a.handleTokenRefresh(w, ip, params)
	default:
		writeJSONResponse(w, http.StatusBadRequest, map[string]string{"error": "unsupported_grant_type"})
	}
}

func (a *MCPOAuthServer) handleTokenAuthCode(w http.ResponseWriter, ip string, params map[string]string) {
	code := strings.TrimSpace(params["code"])
	clientID := strings.TrimSpace(params["client_id"])
	redirectURI := strings.TrimSpace(params["redirect_uri"])
	verifier := strings.TrimSpace(params["code_verifier"])

	a.mu.Lock()
	a.pruneExpiredLocked()
	issued, ok := a.authCodes[code]
	if ok {
		delete(a.authCodes, code)
	}
	a.mu.Unlock()

	if !ok || time.Now().After(issued.ExpiresAt) {
		writeJSONResponse(w, http.StatusBadRequest, map[string]string{"error": "invalid_grant", "error_description": "invalid or expired authorization code"})
		return
	}
	if issued.ClientID != clientID || issued.RedirectURI != redirectURI {
		writeJSONResponse(w, http.StatusBadRequest, map[string]string{"error": "invalid_grant", "error_description": "client_id or redirect_uri mismatch"})
		return
	}
	if !verifyPKCES256(verifier, issued.CodeChallenge) {
		a.audit.Log(MCPAuditEvent{Event: "oauth_token_denied", ClientID: clientID, ClientIP: ip, DeniedReason: "pkce_mismatch"})
		writeJSONResponse(w, http.StatusBadRequest, map[string]string{"error": "invalid_grant", "error_description": "PKCE S256 verification failed"})
		return
	}
	if a.store.IsRevoked(clientID) {
		writeJSONResponse(w, http.StatusUnauthorized, map[string]string{"error": "invalid_grant", "error_description": "client revoked"})
		return
	}

	accessTok, err := a.signAccessToken(clientID, issued.Scopes)
	if err != nil {
		writeJSONResponse(w, http.StatusInternalServerError, map[string]string{"error": "server_error"})
		return
	}
	refreshTok := "lsh_rt_" + randomBase64URL(32)
	if err := a.store.AddRefreshToken(clientID, refreshTok); err != nil {
		writeJSONResponse(w, http.StatusInternalServerError, map[string]string{"error": "server_error"})
		return
	}
	a.audit.RegisterSecret(accessTok)
	a.audit.RegisterSecret(refreshTok)
	a.audit.Log(MCPAuditEvent{Event: "oauth_token_issued", ClientID: clientID, ClientIP: ip, Detail: "grant=authorization_code"})

	writeJSONResponse(w, http.StatusOK, map[string]any{
		"access_token":  accessTok,
		"token_type":    "Bearer",
		"expires_in":    int(a.cfg.AccessTokenTTL.Seconds()),
		"refresh_token": refreshTok,
		"scope":         strings.Join(issued.Scopes, " "),
	})
}

func (a *MCPOAuthServer) handleTokenRefresh(w http.ResponseWriter, ip string, params map[string]string) {
	clientID := strings.TrimSpace(params["client_id"])
	oldRefresh := strings.TrimSpace(params["refresh_token"])
	if clientID == "" || oldRefresh == "" {
		writeJSONResponse(w, http.StatusBadRequest, map[string]string{"error": "invalid_request"})
		return
	}
	if a.store.IsRevoked(clientID) {
		a.audit.Log(MCPAuditEvent{Event: "oauth_refresh_denied", ClientID: clientID, ClientIP: ip, DeniedReason: "client_revoked"})
		writeJSONResponse(w, http.StatusUnauthorized, map[string]string{"error": "invalid_grant", "error_description": "client revoked"})
		return
	}
	newRefresh := "lsh_rt_" + randomBase64URL(32)
	ok, err := a.store.RotateRefreshToken(clientID, oldRefresh, newRefresh)
	if err != nil {
		writeJSONResponse(w, http.StatusInternalServerError, map[string]string{"error": "server_error"})
		return
	}
	if !ok {
		a.audit.Log(MCPAuditEvent{Event: "oauth_refresh_denied", ClientID: clientID, ClientIP: ip, DeniedReason: "invalid_refresh_token"})
		writeJSONResponse(w, http.StatusUnauthorized, map[string]string{"error": "invalid_grant", "error_description": "invalid or revoked refresh token"})
		return
	}
	client, exists := a.store.GetClient(clientID)
	if !exists {
		writeJSONResponse(w, http.StatusUnauthorized, map[string]string{"error": "invalid_grant"})
		return
	}
	accessTok, err := a.signAccessToken(clientID, client.Scopes)
	if err != nil {
		writeJSONResponse(w, http.StatusInternalServerError, map[string]string{"error": "server_error"})
		return
	}
	a.audit.RegisterSecret(accessTok)
	a.audit.RegisterSecret(newRefresh)
	a.audit.Log(MCPAuditEvent{Event: "oauth_token_refreshed", ClientID: clientID, ClientIP: ip})

	writeJSONResponse(w, http.StatusOK, map[string]any{
		"access_token":  accessTok,
		"token_type":    "Bearer",
		"expires_in":    int(a.cfg.AccessTokenTTL.Seconds()),
		"refresh_token": newRefresh,
		"scope":         strings.Join(client.Scopes, " "),
	})
}

// WrapMCPHandler wraps the Streamable HTTP MCP handler with Origin check, rate limiting,
// Bearer OAuth 2.1 verification, revocation checking, and scope enforcement.
func (a *MCPOAuthServer) WrapMCPHandler(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		ip := extractClientIP(r, a.cfg.TrustProxy)
		if err := validateOriginHeader(r, a.cfg.PublicURL, a.cfg.AllowedOrigins); err != nil {
			a.audit.Log(MCPAuditEvent{Event: "mcp_origin_denied", ClientIP: ip, DeniedReason: err.Error()})
			http.Error(w, "forbidden origin", http.StatusForbidden)
			return
		}
		if !a.limiter.Allow("ip:" + ip) {
			http.Error(w, "rate limit exceeded", http.StatusTooManyRequests)
			return
		}

		rawToken := extractBearerToken(r)
		if rawToken == "" {
			a.writeUnauthorized(w, "missing bearer token")
			return
		}
		principal, err := a.verifyBearerToken(r.Context(), rawToken, ip)
		if err != nil {
			a.audit.Log(MCPAuditEvent{Event: "mcp_auth_failed", ClientIP: ip, DeniedReason: err.Error()})
			a.writeUnauthorized(w, err.Error())
			return
		}
		if !a.limiter.Allow("cli:" + principal.ClientID) {
			http.Error(w, "rate limit exceeded", http.StatusTooManyRequests)
			return
		}

		// Peek POST JSON-RPC body to enforce HTTP 403 insufficient_scope for tools/call before dispatch.
		if r.Method == http.MethodPost && r.Body != nil {
			bodyBytes, readErr := io.ReadAll(io.LimitReader(r.Body, 4*1024*1024))
			_ = r.Body.Close()
			if readErr == nil {
				r.Body = io.NopCloser(bytes.NewReader(bodyBytes))
				if reqScope, toolName := requiredScopeForMCPRequest(bodyBytes); reqScope != "" && !principal.HasScope(reqScope) {
					a.audit.Log(MCPAuditEvent{
						Event:        "mcp_scope_denied",
						ClientID:     principal.ClientID,
						ClientIP:     ip,
						Tool:         toolName,
						DeniedReason: "insufficient_scope:" + reqScope,
					})
					w.Header().Set("WWW-Authenticate", fmt.Sprintf(`Bearer error="insufficient_scope", scope="%s", resource_metadata="%s"`, reqScope, a.protectedResourceMetadataURL()))
					writeJSONResponse(w, http.StatusForbidden, map[string]string{
						"error":             "insufficient_scope",
						"error_description": fmt.Sprintf("tool %s requires scope %s", toolName, reqScope),
					})
					return
				}
			}
		}

		next.ServeHTTP(w, r.WithContext(withMCPPrincipal(r.Context(), principal)))
	})
}

func (a *MCPOAuthServer) writeUnauthorized(w http.ResponseWriter, desc string) {
	w.Header().Set("WWW-Authenticate", fmt.Sprintf(`Bearer resource_metadata="%s"`, a.protectedResourceMetadataURL()))
	writeJSONResponse(w, http.StatusUnauthorized, map[string]string{
		"error":             "invalid_token",
		"error_description": desc,
	})
}

func requiredScopeForMCPRequest(body []byte) (scope string, tool string) {
	var rpc struct {
		Method string `json:"method"`
		Params struct {
			Name string `json:"name"`
		} `json:"params"`
	}
	if err := json.Unmarshal(body, &rpc); err != nil {
		return "", ""
	}
	if rpc.Method != "tools/call" {
		return "", ""
	}
	switch rpc.Params.Name {
	case "lsh_patch":
		return scopeLshWrite, rpc.Params.Name
	case "lsh_run":
		return scopeLshExec, rpc.Params.Name
	case "lsh_ctx", "lsh_history", "lsh_batch":
		return scopeLshRead, rpc.Params.Name
	default:
		return "", rpc.Params.Name
	}
}

func extractBearerToken(r *http.Request) string {
	auth := strings.TrimSpace(r.Header.Get("Authorization"))
	if len(auth) < 7 || !strings.EqualFold(auth[:7], "Bearer ") {
		return ""
	}
	return strings.TrimSpace(auth[7:])
}

// ---- Built-in HS256 JWT signing & verification -----------------------------

type mcpJWTClaims struct {
	Iss   string `json:"iss"`
	Sub   string `json:"sub"`
	Aud   any    `json:"aud"`
	Scope string `json:"scope,omitempty"`
	Scp   any    `json:"scp,omitempty"`
	Iat   int64  `json:"iat"`
	Exp   int64  `json:"exp"`
	Nbf   int64  `json:"nbf,omitempty"`
	Jti   string `json:"jti,omitempty"`
}

func (a *MCPOAuthServer) signAccessToken(clientID string, scopes []string) (string, error) {
	now := time.Now().UTC()
	header := base64.RawURLEncoding.EncodeToString([]byte(`{"alg":"HS256","typ":"JWT"}`))
	claims := mcpJWTClaims{
		Iss:   a.cfg.PublicURL,
		Sub:   clientID,
		Aud:   a.resourceURL(),
		Scope: strings.Join(scopes, " "),
		Iat:   now.Unix(),
		Exp:   now.Add(a.cfg.AccessTokenTTL).Unix(),
		Jti:   randomBase64URL(16),
	}
	cb, err := json.Marshal(claims)
	if err != nil {
		return "", err
	}
	payload := base64.RawURLEncoding.EncodeToString(cb)
	signingInput := header + "." + payload
	mac := hmac.New(sha256.New, a.store.SigningSecret())
	_, _ = mac.Write([]byte(signingInput))
	sig := base64.RawURLEncoding.EncodeToString(mac.Sum(nil))
	return signingInput + "." + sig, nil
}

func (a *MCPOAuthServer) verifyBearerToken(ctx context.Context, rawToken, ip string) (*MCPPrincipal, error) {
	if a.isExternalOIDC() {
		return a.verifyExternalOIDCToken(ctx, rawToken, ip)
	}
	parts := strings.Split(rawToken, ".")
	if len(parts) != 3 {
		return nil, errors.New("malformed jwt")
	}
	signingInput := parts[0] + "." + parts[1]
	sig, err := base64.RawURLEncoding.DecodeString(parts[2])
	if err != nil {
		return nil, errors.New("invalid signature encoding")
	}
	mac := hmac.New(sha256.New, a.store.SigningSecret())
	_, _ = mac.Write([]byte(signingInput))
	expected := mac.Sum(nil)
	if !hmac.Equal(sig, expected) {
		return nil, errors.New("invalid token signature")
	}
	payloadBytes, err := base64.RawURLEncoding.DecodeString(parts[1])
	if err != nil {
		return nil, errors.New("invalid payload encoding")
	}
	var claims mcpJWTClaims
	if err := json.Unmarshal(payloadBytes, &claims); err != nil {
		return nil, errors.New("invalid claims")
	}
	now := time.Now().Unix()
	if claims.Exp <= now {
		return nil, errors.New("token expired")
	}
	if claims.Iss != a.cfg.PublicURL {
		return nil, errors.New("issuer mismatch")
	}
	if !audMatches(claims.Aud, a.resourceURL()) {
		return nil, errors.New("audience mismatch")
	}
	if claims.Sub == "" || a.store.IsRevoked(claims.Sub) {
		return nil, errors.New("client revoked or unauthorized")
	}
	a.store.TouchClient(claims.Sub)
	scopes := make(map[string]bool)
	for _, s := range strings.Fields(claims.Scope) {
		scopes[s] = true
	}
	return &MCPPrincipal{
		ClientID: claims.Sub,
		ClientIP: ip,
		Scopes:   scopes,
		ReadOnly: a.cfg.ReadOnly,
	}, nil
}

// ---- External OIDC / JWKS pure-Go verification -----------------------------

func (a *MCPOAuthServer) verifyExternalOIDCToken(ctx context.Context, rawToken, ip string) (*MCPPrincipal, error) {
	parts := strings.Split(rawToken, ".")
	if len(parts) != 3 {
		return nil, errors.New("malformed jwt")
	}
	hb, err := base64.RawURLEncoding.DecodeString(parts[0])
	if err != nil {
		return nil, errors.New("invalid jwt header")
	}
	var hdr struct {
		Alg string `json:"alg"`
		Kid string `json:"kid"`
	}
	if err := json.Unmarshal(hb, &hdr); err != nil {
		return nil, errors.New("invalid jwt header json")
	}
	pb, err := base64.RawURLEncoding.DecodeString(parts[1])
	if err != nil {
		return nil, errors.New("invalid jwt payload")
	}
	var claims mcpJWTClaims
	if err := json.Unmarshal(pb, &claims); err != nil {
		return nil, errors.New("invalid jwt claims")
	}
	sig, err := base64.RawURLEncoding.DecodeString(parts[2])
	if err != nil {
		return nil, errors.New("invalid jwt signature")
	}

	pubKey, err := a.lookupJWKSKey(ctx, hdr.Kid)
	if err != nil {
		return nil, err
	}
	signingInput := []byte(parts[0] + "." + parts[1])
	if err := verifyAsymmetricJWT(hdr.Alg, pubKey, signingInput, sig); err != nil {
		return nil, err
	}
	now := time.Now().Unix()
	if claims.Exp <= now || (claims.Nbf > 0 && claims.Nbf > now+30) {
		return nil, errors.New("token expired or not yet valid")
	}
	if strings.TrimRight(claims.Iss, "/") != strings.TrimRight(a.cfg.OAuthIssuer, "/") {
		return nil, errors.New("issuer mismatch")
	}
	wantAud := firstNonEmpty(a.cfg.OAuthAudience, a.resourceURL())
	if !audMatches(claims.Aud, wantAud) {
		return nil, errors.New("audience mismatch")
	}
	if len(a.cfg.OAuthAllowSub) > 0 && !contains(a.cfg.OAuthAllowSub, claims.Sub) {
		return nil, errors.New("subject not allowed")
	}
	scopes := map[string]bool{}
	for _, s := range strings.Fields(claims.Scope) {
		scopes[s] = true
	}
	if arr, ok := claims.Scp.([]any); ok {
		for _, it := range arr {
			if s, ok := it.(string); ok {
				scopes[s] = true
			}
		}
	}
	if len(scopes) == 0 {
		scopes[scopeLshRead] = true
	}
	return &MCPPrincipal{
		ClientID: claims.Sub,
		ClientIP: ip,
		Scopes:   scopes,
		ReadOnly: a.cfg.ReadOnly,
	}, nil
}

func (a *MCPOAuthServer) lookupJWKSKey(ctx context.Context, kid string) (crypto.PublicKey, error) {
	a.jwksMu.Lock()
	if time.Since(a.jwksFetched) < 5*time.Minute && len(a.jwksKeys) > 0 {
		if k, ok := a.jwksKeys[kid]; ok {
			a.jwksMu.Unlock()
			return k, nil
		}
		if kid == "" && len(a.jwksKeys) == 1 {
			for _, k := range a.jwksKeys {
				a.jwksMu.Unlock()
				return k, nil
			}
		}
	}
	a.jwksMu.Unlock()

	jwksURL := strings.TrimSpace(a.cfg.OAuthJWKSURL)
	if jwksURL == "" {
		jwksURL = strings.TrimRight(a.cfg.OAuthIssuer, "/") + "/.well-known/jwks.json"
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, jwksURL, nil)
	if err != nil {
		return nil, err
	}
	resp, err := a.httpClient.Do(req)
	if err != nil {
		return nil, fmt.Errorf("fetch jwks: %w", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("jwks returned status %d", resp.StatusCode)
	}
	var doc struct {
		Keys []struct {
			Kty string `json:"kty"`
			Kid string `json:"kid"`
			Crv string `json:"crv"`
			N   string `json:"n"`
			E   string `json:"e"`
			X   string `json:"x"`
			Y   string `json:"y"`
		} `json:"keys"`
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, 512*1024)).Decode(&doc); err != nil {
		return nil, fmt.Errorf("parse jwks: %w", err)
	}
	parsed := make(map[string]crypto.PublicKey)
	for _, k := range doc.Keys {
		switch k.Kty {
		case "RSA":
			nb, err1 := base64.RawURLEncoding.DecodeString(k.N)
			eb, err2 := base64.RawURLEncoding.DecodeString(k.E)
			if err1 == nil && err2 == nil {
				eVal := 0
				for _, b := range eb {
					eVal = (eVal << 8) | int(b)
				}
				parsed[k.Kid] = &rsa.PublicKey{N: new(big.Int).SetBytes(nb), E: eVal}
			}
		case "EC":
			if k.Crv == "P-256" {
				xb, err1 := base64.RawURLEncoding.DecodeString(k.X)
				yb, err2 := base64.RawURLEncoding.DecodeString(k.Y)
				if err1 == nil && err2 == nil {
					parsed[k.Kid] = &ecdsa.PublicKey{Curve: elliptic.P256(), X: new(big.Int).SetBytes(xb), Y: new(big.Int).SetBytes(yb)}
				}
			}
		case "OKP":
			if k.Crv == "Ed25519" {
				xb, err1 := base64.RawURLEncoding.DecodeString(k.X)
				if err1 == nil && len(xb) == ed25519.PublicKeySize {
					parsed[k.Kid] = ed25519.PublicKey(xb)
				}
			}
		}
	}
	a.jwksMu.Lock()
	a.jwksKeys = parsed
	a.jwksFetched = time.Now()
	a.jwksMu.Unlock()

	if k, ok := parsed[kid]; ok {
		return k, nil
	}
	if kid == "" && len(parsed) == 1 {
		for _, k := range parsed {
			return k, nil
		}
	}
	return nil, errors.New("matching jwks key not found")
}

func verifyAsymmetricJWT(alg string, pub crypto.PublicKey, input, sig []byte) error {
	switch alg {
	case "RS256":
		rk, ok := pub.(*rsa.PublicKey)
		if !ok {
			return errors.New("key type mismatch for RS256")
		}
		h := sha256.Sum256(input)
		return rsa.VerifyPKCS1v15(rk, crypto.SHA256, h[:], sig)
	case "ES256":
		ek, ok := pub.(*ecdsa.PublicKey)
		if !ok || len(sig) != 64 {
			return errors.New("key type or sig length mismatch for ES256")
		}
		h := sha256.Sum256(input)
		r := new(big.Int).SetBytes(sig[:32])
		s := new(big.Int).SetBytes(sig[32:])
		if !ecdsa.Verify(ek, h[:], r, s) {
			return errors.New("invalid ES256 signature")
		}
		return nil
	case "EdDSA":
		edk, ok := pub.(ed25519.PublicKey)
		if !ok {
			return errors.New("key type mismatch for EdDSA")
		}
		if !ed25519.Verify(edk, input, sig) {
			return errors.New("invalid EdDSA signature")
		}
		return nil
	default:
		return fmt.Errorf("unsupported jwt alg %q", alg)
	}
}

func audMatches(aud any, want string) bool {
	if want == "" {
		return true
	}
	switch v := aud.(type) {
	case string:
		return strings.TrimRight(v, "/") == strings.TrimRight(want, "/")
	case []any:
		for _, it := range v {
			if s, ok := it.(string); ok && strings.TrimRight(s, "/") == strings.TrimRight(want, "/") {
				return true
			}
		}
	}
	return false
}

func verifyPKCES256(verifier, challenge string) bool {
	if len(verifier) < 43 || len(verifier) > 128 {
		return false
	}
	sum := sha256.Sum256([]byte(verifier))
	computed := base64.RawURLEncoding.EncodeToString(sum[:])
	return len(computed) == len(challenge) && subtle.ConstantTimeCompare([]byte(computed), []byte(challenge)) == 1
}

func parseValidScopes(raw string, readOnly bool) []string {
	allowed := map[string]bool{scopeLshRead: true}
	if !readOnly {
		allowed[scopeLshExec] = true
		allowed[scopeLshWrite] = true
	}
	seen := map[string]bool{}
	var out []string
	for _, s := range strings.Fields(raw) {
		if allowed[s] && !seen[s] {
			seen[s] = true
			out = append(out, s)
		}
	}
	if len(out) == 0 {
		out = []string{scopeLshRead}
	}
	return out
}

func randomBase64URL(nBytes int) string {
	b := make([]byte, nBytes)
	_, _ = rand.Read(b)
	return base64.RawURLEncoding.EncodeToString(b)
}

func redirectOAuthError(w http.ResponseWriter, r *http.Request, redirectURI, state, errCode, errDesc string) {
	u, err := url.Parse(redirectURI)
	if err != nil {
		writeJSONResponse(w, http.StatusBadRequest, map[string]string{"error": errCode, "error_description": errDesc})
		return
	}
	q := u.Query()
	q.Set("error", errCode)
	if errDesc != "" {
		q.Set("error_description", errDesc)
	}
	if state != "" {
		q.Set("state", state)
	}
	u.RawQuery = q.Encode()
	http.Redirect(w, r, u.String(), http.StatusFound)
}

func (a *MCPOAuthServer) pruneExpiredLocked() {
	now := time.Now()
	for k, v := range a.pendingAuths {
		if now.After(v.ExpiresAt) {
			delete(a.pendingAuths, k)
		}
	}
	for k, v := range a.authCodes {
		if now.After(v.ExpiresAt) {
			delete(a.authCodes, k)
		}
	}
}
