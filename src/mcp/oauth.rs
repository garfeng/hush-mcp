use crate::error::ApiError;
use crate::mcp::audit::{McpAuditEvent, McpAuditLogger};
use crate::mcp::handshake::McpHandshakeManager;
use crate::mcp::store::McpClientStore;
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64_URL};
use base64::Engine;
use chrono::Utc;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

pub const SCOPE_READ: &str = "lsh:read";
pub const SCOPE_EXEC: &str = "lsh:exec";
pub const SCOPE_WRITE: &str = "lsh:write";
pub const DEFAULT_ACCESS_TOKEN_TTL_SECS: i64 = 3600;
const AUTH_CODE_TTL: Duration = Duration::from_secs(300);
const CSRF_TTL: Duration = Duration::from_secs(600);

#[derive(Debug, Clone)]
pub struct AuthPrincipal {
    pub client_id: String,
    pub subject: String,
    pub scopes: Vec<String>,
}

impl AuthPrincipal {
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }

    pub fn can_read(&self) -> bool {
        self.has_scope(SCOPE_READ) || self.has_scope(SCOPE_EXEC) || self.has_scope(SCOPE_WRITE)
    }

    pub fn can_exec(&self) -> bool {
        self.has_scope(SCOPE_EXEC)
    }

    pub fn can_write(&self) -> bool {
        self.has_scope(SCOPE_WRITE)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    typ: Option<String>,
    #[serde(default)]
    kid: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JwtClaims {
    iss: String,
    sub: String,
    aud: Value,
    exp: i64,
    iat: i64,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    jti: String,
}

#[derive(Debug, Clone)]
struct PendingAuthCode {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    scopes: Vec<String>,
    resource: String,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct CsrfEntry {
    client_id: String,
    client_name: String,
    redirect_uri: String,
    code_challenge: String,
    state: String,
    scope: String,
    resource: String,
    expires_at: Instant,
}

#[derive(Debug, Clone, Deserialize)]
struct JwksDoc {
    keys: Vec<JwkKey>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct JwkKey {
    #[serde(default)]
    kid: Option<String>,
    kty: String,
    #[serde(default)]
    crv: Option<String>,
    #[serde(default)]
    n: Option<String>,
    #[serde(default)]
    e: Option<String>,
    #[serde(default)]
    x: Option<String>,
    #[serde(default)]
    y: Option<String>,
}

pub struct McpOAuthServer {
    pub public_url: String,
    pub workspace_root: String,
    pub store: Arc<McpClientStore>,
    pub handshake: Arc<McpHandshakeManager>,
    pub audit: Arc<McpAuditLogger>,
    pub external_issuer: Option<String>,
    pub external_jwks_url: Option<String>,
    pub external_audience: Option<String>,
    pub allowed_subs: Vec<String>,
    pub readonly_mode: bool,
    codes: Mutex<HashMap<String, PendingAuthCode>>,
    csrf_tokens: Mutex<HashMap<String, CsrfEntry>>,
    jwks_cache: Mutex<Option<(Instant, JwksDoc)>>,
}

impl McpOAuthServer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        public_url: String,
        workspace_root: String,
        store: Arc<McpClientStore>,
        handshake: Arc<McpHandshakeManager>,
        audit: Arc<McpAuditLogger>,
        external_issuer: Option<String>,
        external_jwks_url: Option<String>,
        external_audience: Option<String>,
        allowed_subs: Vec<String>,
        readonly_mode: bool,
    ) -> Self {
        Self {
            public_url: public_url.trim_end_matches('/').to_string(),
            workspace_root,
            store,
            handshake,
            audit,
            external_issuer: external_issuer.filter(|s| !s.trim().is_empty()),
            external_jwks_url: external_jwks_url.filter(|s| !s.trim().is_empty()),
            external_audience: external_audience.filter(|s| !s.trim().is_empty()),
            allowed_subs,
            readonly_mode,
            codes: Mutex::new(HashMap::new()),
            csrf_tokens: Mutex::new(HashMap::new()),
            jwks_cache: Mutex::new(None),
        }
    }

    pub fn is_external_oidc(&self) -> bool {
        self.external_issuer.is_some()
    }

    pub fn effective_jwks_url(&self) -> Option<String> {
        if let Some(url) = &self.external_jwks_url {
            return Some(url.clone());
        }
        self.external_issuer
            .as_ref()
            .map(|iss| format!("{}/.well-known/jwks.json", iss.trim_end_matches('/')))
    }

    pub fn resource_url(&self) -> String {
        format!("{}/mcp", self.public_url)
    }

    pub fn issuer(&self) -> String {
        self.external_issuer
            .clone()
            .unwrap_or_else(|| self.public_url.clone())
    }

    /// RFC 9728 Protected Resource Metadata
    pub fn protected_resource_metadata(&self) -> Value {
        json!({
            "resource": self.resource_url(),
            "authorization_servers": [self.issuer()],
            "scopes_supported": if self.readonly_mode {
                vec![SCOPE_READ]
            } else {
                vec![SCOPE_READ, SCOPE_EXEC, SCOPE_WRITE]
            },
            "bearer_methods_supported": ["header"],
        })
    }

    /// RFC 8414 Authorization Server Metadata
    pub fn authorization_server_metadata(&self) -> Value {
        let base = &self.public_url;
        json!({
            "issuer": self.issuer(),
            "authorization_endpoint": format!("{}/oauth/authorize", base),
            "token_endpoint": format!("{}/oauth/token", base),
            "registration_endpoint": format!("{}/oauth/register", base),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": if self.readonly_mode {
                vec![SCOPE_READ]
            } else {
                vec![SCOPE_READ, SCOPE_EXEC, SCOPE_WRITE]
            },
        })
    }

    pub fn www_authenticate_header(&self, error: Option<&str>, desc: Option<&str>) -> String {
        let meta_url = format!("{}/.well-known/oauth-protected-resource", self.public_url);
        let mut parts = vec![format!(r#"Bearer resource_metadata="{}""#, meta_url)];
        if let Some(e) = error {
            parts.push(format!(r#"error="{}""#, e));
        }
        if let Some(d) = desc {
            let clean = d.replace('"', "'");
            parts.push(format!(r#"error_description="{}""#, clean));
        }
        parts.join(", ")
    }

    pub fn www_authenticate_insufficient_scope(&self, required_scope: &str, desc: &str) -> String {
        let meta_url = format!("{}/.well-known/oauth-protected-resource", self.public_url);
        let clean = desc.replace('"', "'");
        format!(
            r#"Bearer resource_metadata="{}", error="insufficient_scope", scope="{}", error_description="{}""#,
            meta_url, required_scope, clean
        )
    }

    /// RFC 7591 Dynamic Client Registration
    pub fn register_client(&self, req: &Value) -> Result<Value, (u16, Value)> {
        if self.is_external_oidc() {
            return Err((
                400,
                json!({"error": "unsupported_operation", "error_description": "external OIDC mode does not support local registration"}),
            ));
        }
        if !self.handshake.is_open() {
            self.audit.log(McpAuditEvent {
                event: "oauth_register_denied_window_closed".to_string(),
                denied_reason: "pairing window is closed".to_string(),
                ..Default::default()
            });
            return Err((
                403,
                json!({"error": "access_denied", "error_description": "pairing window is closed; run 'wait handshake' in the lsh mcp terminal first"}),
            ));
        }
        let redirect_uris: Vec<String> = req
            .get("redirect_uris")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        if redirect_uris.is_empty() {
            return Err((
                400,
                json!({"error": "invalid_redirect_uri", "error_description": "redirect_uris is required"}),
            ));
        }
        for uri in &redirect_uris {
            if !is_valid_redirect_uri(uri) {
                return Err((
                    400,
                    json!({"error": "invalid_redirect_uri", "error_description": format!("redirect_uri '{}' must be https or localhost", uri)}),
                ));
            }
        }

        let client_name = req
            .get("client_name")
            .and_then(|v| v.as_str())
            .unwrap_or("MCP Client");
        let client = self
            .store
            .register_client(client_name, redirect_uris.clone())
            .map_err(|e| {
                (
                    500,
                    json!({"error": "server_error", "error_description": e.message}),
                )
            })?;

        self.audit.log(McpAuditEvent {
            event: "oauth_client_registered".to_string(),
            client_id: client.client_id.clone(),
            detail: format!("name={}", client.client_name),
            ..Default::default()
        });

        Ok(json!({
            "client_id": client.client_id,
            "client_name": client.client_name,
            "redirect_uris": client.redirect_uris,
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
        }))
    }

    /// GET /oauth/authorize -> render static HTML consent page with one-time CSRF token.
    pub fn render_authorize_page(
        &self,
        params: &HashMap<String, String>,
    ) -> Result<String, (u16, String)> {
        if !self.handshake.is_open() {
            self.audit.log(McpAuditEvent {
                event: "oauth_authorize_denied_window_closed".to_string(),
                denied_reason: "pairing window is closed".to_string(),
                ..Default::default()
            });
            return Err((
                403,
                "Pairing window is closed. Run 'wait handshake' in the lsh mcp terminal first.".to_string(),
            ));
        }
        let client_id = params.get("client_id").map(|s| s.trim()).unwrap_or("");
        let redirect_uri = params.get("redirect_uri").map(|s| s.trim()).unwrap_or("");
        let response_type = params.get("response_type").map(|s| s.trim()).unwrap_or("");
        let code_challenge = params.get("code_challenge").map(|s| s.trim()).unwrap_or("");
        let code_challenge_method = params
            .get("code_challenge_method")
            .map(|s| s.trim())
            .unwrap_or("");
        let state = params.get("state").cloned().unwrap_or_default();
        let scope = params
            .get("scope")
            .cloned()
            .unwrap_or_else(|| self.default_scope_string());
        let resource = params
            .get("resource")
            .cloned()
            .unwrap_or_else(|| self.resource_url());

        if response_type != "code" {
            return Err((400, "unsupported response_type (expected 'code')".to_string()));
        }
        if code_challenge.is_empty() || code_challenge_method != "S256" {
            return Err((400, "PKCE S256 code_challenge is required".to_string()));
        }
        let Some(client) = self.store.get_client(client_id) else {
            return Err((400, "unknown client_id".to_string()));
        };
        if !client.redirect_uris.iter().any(|u| u == redirect_uri) {
            return Err((400, "redirect_uri mismatch".to_string()));
        }

        let allowed_requested = self.filter_requested_scopes(&scope);
        let csrf = random_token_hex(24);
        self.audit.register_secret(&csrf);
        {
            let mut map = self.csrf_tokens.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            map.retain(|_, v| v.expires_at > now);
            map.insert(
                csrf.clone(),
                CsrfEntry {
                    client_id: client_id.to_string(),
                    client_name: client.client_name.clone(),
                    redirect_uri: redirect_uri.to_string(),
                    code_challenge: code_challenge.to_string(),
                    state: state.clone(),
                    scope: allowed_requested.join(" "),
                    resource,
                    expires_at: now + CSRF_TTL,
                },
            );
        }

        let html = self.render_consent_html(
            &client.client_name,
            &client.client_id,
            redirect_uri,
            &allowed_requested,
            &csrf,
            None,
        );
        Ok(html)
    }

    fn render_consent_html(
        &self,
        client_name: &str,
        client_id: &str,
        redirect_uri: &str,
        requested_scopes: &[String],
        csrf: &str,
        error_msg: Option<&str>,
    ) -> String {
        let window_open = self.handshake.is_open();
        let status_banner = if window_open {
            "<p class=\"open\">Pairing window is OPEN. Enter the one-time Handshake Key shown in your lsh terminal.</p>"
        } else {
            "<p class=\"closed\">Pairing window is CLOSED. Run <code>wait handshake</code> in the lsh mcp terminal first.</p>"
        };
        let error_html = match error_msg {
            Some(msg) => format!("<p class=\"error\"><strong>Error:</strong> {}</p>", html_escape(msg)),
            None => String::new(),
        };

        let mut scope_boxes = String::new();
        if requested_scopes.iter().any(|s| s == SCOPE_READ) {
            scope_boxes.push_str(
                "<label class=\"cb\"><input type=\"checkbox\" name=\"scope_read\" value=\"lsh:read\" checked> <code>lsh:read</code> — read files, context, and history</label>",
            );
        }
        if !self.readonly_mode && requested_scopes.iter().any(|s| s == SCOPE_EXEC) {
            scope_boxes.push_str(
                "<label class=\"cb\"><input type=\"checkbox\" name=\"scope_exec\" value=\"lsh:exec\" checked> <code>lsh:exec</code> — execute shell commands &amp; batch exec steps</label>",
            );
        }
        if !self.readonly_mode && requested_scopes.iter().any(|s| s == SCOPE_WRITE) {
            scope_boxes.push_str(
                "<label class=\"cb\"><input type=\"checkbox\" name=\"scope_write\" value=\"lsh:write\" checked> <code>lsh:write</code> — apply patches &amp; write files</label>",
            );
        }

        format!(
            r#"<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><title>Authorize lsh MCP Client</title>
<style>body{{font-family:system-ui,sans-serif;max-width:520px;margin:40px auto;padding:0 16px}}.open{{color:#137333}}.closed,.error{{color:#b3261e}}.cb{{display:block;margin:6px 0}}input[type=text]{{width:100%;padding:8px;font-size:16px;margin:8px 0;box-sizing:border-box}}button{{padding:10px 18px;font-size:15px;margin-right:8px}}fieldset{{border:1px solid #ccc;padding:10px 14px;margin:12px 0}}</style>
</head>
<body>
<h1>Authorize MCP Client</h1>
<p>Client: <strong>{name}</strong> (<code>{cid}</code>)</p>
<p>Redirect URI: <code>{redir}</code></p>
<p>Workspace root: <code>{root}</code></p>
<p>Requested scopes: <code>{scope}</code></p>
{banner}
{error_html}
<form method="POST" action="/oauth/authorize">
<input type="hidden" name="csrf_token" value="{csrf}">
<fieldset><legend>Granted scopes (uncheck to restrict)</legend>{scope_boxes}</fieldset>
<label>Handshake Key:<input type="text" name="handshake_key" placeholder="XXXX-XXXX-XXXX" required autocomplete="off"></label>
<button type="submit" name="decision" value="approve">Approve</button>
<button type="submit" name="decision" value="deny">Deny</button>
</form>
</body>
</html>"#,
            name = html_escape(client_name),
            cid = html_escape(client_id),
            redir = html_escape(redirect_uri),
            root = html_escape(&self.workspace_root),
            scope = html_escape(&requested_scopes.join(" ")),
            banner = status_banner,
            error_html = error_html,
            csrf = html_escape(csrf),
            scope_boxes = scope_boxes,
        )
    }

    /// POST /oauth/authorize -> verify one-time CSRF + Handshake Key, issue authorization code, return redirect URL.
    /// Err tuple is `(status_code, body, is_html)`.
    pub fn handle_authorize_post(
        &self,
        form: &HashMap<String, String>,
        client_ip: &str,
    ) -> Result<String, (u16, String, bool)> {
        let csrf = form.get("csrf_token").map(|s| s.trim()).unwrap_or("");
        let decision = form.get("decision").map(|s| s.trim()).unwrap_or("approve");
        let handshake_key = form.get("handshake_key").map(|s| s.trim()).unwrap_or("");

        // Peek first so wrong key attempts while window remains open can retry with the same CSRF token.
        let entry = {
            let map = self.csrf_tokens.lock().unwrap_or_else(|e| e.into_inner());
            map.get(csrf).cloned()
        };
        let Some(entry) = entry else {
            return Err((400, "invalid or expired csrf_token".to_string(), false));
        };
        if Instant::now() >= entry.expires_at {
            self.csrf_tokens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(csrf);
            return Err((400, "csrf_token expired".to_string(), false));
        }

        if decision == "deny" {
            self.csrf_tokens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(csrf);
            self.audit.log(McpAuditEvent {
                event: "oauth_authorize_denied".to_string(),
                client_id: entry.client_id,
                client_ip: client_ip.to_string(),
                ..Default::default()
            });
            return Ok(build_redirect_url(
                &entry.redirect_uri,
                &[
                    ("error", "access_denied"),
                    ("state", entry.state.as_str()),
                ],
            ));
        }

        let (ok, reason) = self.handshake.verify_and_consume(handshake_key);
        if !ok {
            self.audit.log(McpAuditEvent {
                event: "oauth_handshake_failed".to_string(),
                client_id: entry.client_id.clone(),
                client_ip: client_ip.to_string(),
                denied_reason: reason.clone(),
                ..Default::default()
            });
            if self.handshake.is_open() {
                let allowed_requested = self.filter_requested_scopes(&entry.scope);
                let retry_html = self.render_consent_html(
                    &entry.client_name,
                    &entry.client_id,
                    &entry.redirect_uri,
                    &allowed_requested,
                    csrf,
                    Some(&reason),
                );
                return Err((403, retry_html, true));
            }
            self.csrf_tokens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(csrf);
            return Err((403, reason, false));
        }

        // Handshake succeeded: consume CSRF token now.
        self.csrf_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(csrf);

        let allowed_requested = self.filter_requested_scopes(&entry.scope);
        let scopes = self.resolve_granted_scopes(form, &allowed_requested);
        if let Err(e) = self.store.authorize_client(&entry.client_id, scopes.clone()) {
            return Err((500, e.message, false));
        }

        let code = random_token_hex(24);
        self.audit.register_secret(&code);
        {
            let mut map = self.codes.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            map.retain(|_, v| v.expires_at > now);
            map.insert(
                code.clone(),
                PendingAuthCode {
                    client_id: entry.client_id.clone(),
                    redirect_uri: entry.redirect_uri.clone(),
                    code_challenge: entry.code_challenge,
                    scopes,
                    resource: entry.resource,
                    expires_at: now + AUTH_CODE_TTL,
                },
            );
        }

        self.audit.log(McpAuditEvent {
            event: "oauth_client_authorized".to_string(),
            client_id: entry.client_id,
            client_ip: client_ip.to_string(),
            ..Default::default()
        });

        Ok(build_redirect_url(
            &entry.redirect_uri,
            &[("code", code.as_str()), ("state", entry.state.as_str())],
        ))
    }

    fn resolve_granted_scopes(
        &self,
        form: &HashMap<String, String>,
        allowed_requested: &[String],
    ) -> Vec<String> {
        let mut selected = Vec::new();
        if let Some(gs) = form.get("granted_scope").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            for tok in gs.split_whitespace() {
                if allowed_requested.iter().any(|a| a == tok) && !selected.iter().any(|s| s == tok) {
                    selected.push(tok.to_string());
                }
            }
            if !selected.is_empty() {
                return selected;
            }
        }
        let has_checkbox_fields = form.contains_key("scope_read")
            || form.contains_key("scope_exec")
            || form.contains_key("scope_write");
        if has_checkbox_fields {
            for key in ["scope_read", "scope_exec", "scope_write"] {
                if let Some(val) = form.get(key) {
                    let v = val.trim();
                    if allowed_requested.iter().any(|a| a == v) && !selected.iter().any(|s| s == v) {
                        selected.push(v.to_string());
                    }
                }
            }
            if !selected.is_empty() {
                return selected;
            }
        }
        allowed_requested.to_vec()
    }

    /// POST /oauth/token -> supports `authorization_code` (with PKCE S256) and `refresh_token` (with rotation).
    pub fn handle_token(
        &self,
        form: &HashMap<String, String>,
        client_ip: &str,
    ) -> Result<Value, (u16, Value)> {
        let grant_type = form.get("grant_type").map(|s| s.trim()).unwrap_or("");
        match grant_type {
            "authorization_code" => self.handle_auth_code_grant(form, client_ip),
            "refresh_token" => self.handle_refresh_grant(form, client_ip),
            _ => Err((
                400,
                json!({"error": "unsupported_grant_type", "error_description": "supported: authorization_code, refresh_token"}),
            )),
        }
    }

    fn handle_auth_code_grant(
        &self,
        form: &HashMap<String, String>,
        client_ip: &str,
    ) -> Result<Value, (u16, Value)> {
        let code = form.get("code").map(|s| s.trim()).unwrap_or("");
        let client_id = form.get("client_id").map(|s| s.trim()).unwrap_or("");
        let redirect_uri = form.get("redirect_uri").map(|s| s.trim()).unwrap_or("");
        let code_verifier = form.get("code_verifier").map(|s| s.trim()).unwrap_or("");

        let pending = {
            let mut map = self.codes.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            map.retain(|_, v| v.expires_at > now);
            map.remove(code)
        };
        let Some(pending) = pending else {
            return Err((
                400,
                json!({"error": "invalid_grant", "error_description": "invalid or consumed authorization code"}),
            ));
        };
        if Instant::now() >= pending.expires_at {
            return Err((
                400,
                json!({"error": "invalid_grant", "error_description": "authorization code expired"}),
            ));
        }
        if pending.client_id != client_id || pending.redirect_uri != redirect_uri {
            return Err((
                400,
                json!({"error": "invalid_grant", "error_description": "client_id or redirect_uri mismatch"}),
            ));
        }
        if !verify_pkce_s256(code_verifier, &pending.code_challenge) {
            self.audit.log(McpAuditEvent {
                event: "oauth_pkce_failed".to_string(),
                client_id: client_id.to_string(),
                client_ip: client_ip.to_string(),
                denied_reason: "pkce verification failed".to_string(),
                ..Default::default()
            });
            return Err((
                400,
                json!({"error": "invalid_grant", "error_description": "PKCE S256 verification failed"}),
            ));
        }
        if self.store.is_revoked(client_id) {
            return Err((
                401,
                json!({"error": "invalid_client", "error_description": "client is revoked"}),
            ));
        }

        let access_token = self
            .mint_access_token(client_id, &pending.scopes, &pending.resource)
            .map_err(|e| (500, json!({"error": "server_error", "error_description": e.message})))?;
        let refresh_token = format!("lsh_rt_{}", random_token_hex(32));
        self.audit.register_secret(&access_token);
        self.audit.register_secret(&refresh_token);

        self.store
            .add_refresh_token(client_id, &refresh_token)
            .map_err(|e| (500, json!({"error": "server_error", "error_description": e.message})))?;

        self.audit.log(McpAuditEvent {
            event: "oauth_token_issued".to_string(),
            client_id: client_id.to_string(),
            client_ip: client_ip.to_string(),
            detail: "grant=authorization_code".to_string(),
            ..Default::default()
        });

        Ok(json!({
            "access_token": access_token,
            "token_type": "Bearer",
            "expires_in": DEFAULT_ACCESS_TOKEN_TTL_SECS,
            "refresh_token": refresh_token,
            "scope": pending.scopes.join(" "),
        }))
    }

    fn handle_refresh_grant(
        &self,
        form: &HashMap<String, String>,
        client_ip: &str,
    ) -> Result<Value, (u16, Value)> {
        let refresh_token = form.get("refresh_token").map(|s| s.trim()).unwrap_or("");
        let client_id = form.get("client_id").map(|s| s.trim()).unwrap_or("");
        if refresh_token.is_empty() || client_id.is_empty() {
            return Err((
                400,
                json!({"error": "invalid_request", "error_description": "client_id and refresh_token are required"}),
            ));
        }
        if self.store.is_revoked(client_id) {
            return Err((
                401,
                json!({"error": "invalid_grant", "error_description": "client has been revoked"}),
            ));
        }
        let Some(cli) = self.store.get_client(client_id) else {
            return Err((
                401,
                json!({"error": "invalid_grant", "error_description": "unknown client"}),
            ));
        };

        let new_refresh = format!("lsh_rt_{}", random_token_hex(32));
        self.audit.register_secret(&new_refresh);
        let rotated = self
            .store
            .rotate_refresh_token(client_id, refresh_token, &new_refresh)
            .map_err(|e| (500, json!({"error": "server_error", "error_description": e.message})))?;
        if !rotated {
            self.audit.log(McpAuditEvent {
                event: "oauth_refresh_denied".to_string(),
                client_id: client_id.to_string(),
                client_ip: client_ip.to_string(),
                denied_reason: "invalid or already rotated refresh_token".to_string(),
                ..Default::default()
            });
            return Err((
                401,
                json!({"error": "invalid_grant", "error_description": "invalid or revoked refresh_token"}),
            ));
        }

        let scopes = if cli.scopes.is_empty() {
            self.filter_requested_scopes(&self.default_scope_string())
        } else {
            cli.scopes
        };
        let access_token = self
            .mint_access_token(client_id, &scopes, &self.resource_url())
            .map_err(|e| (500, json!({"error": "server_error", "error_description": e.message})))?;
        self.audit.register_secret(&access_token);

        self.audit.log(McpAuditEvent {
            event: "oauth_token_refreshed".to_string(),
            client_id: client_id.to_string(),
            client_ip: client_ip.to_string(),
            ..Default::default()
        });

        Ok(json!({
            "access_token": access_token,
            "token_type": "Bearer",
            "expires_in": DEFAULT_ACCESS_TOKEN_TTL_SECS,
            "refresh_token": new_refresh,
            "scope": scopes.join(" "),
        }))
    }

    pub fn mint_access_token(
        &self,
        client_id: &str,
        scopes: &[String],
        resource: &str,
    ) -> Result<String, ApiError> {
        let now = Utc::now().timestamp();
        let header = JwtHeader {
            alg: "HS256".to_string(),
            typ: Some("JWT".to_string()),
            kid: None,
        };
        let claims = JwtClaims {
            iss: self.issuer(),
            sub: client_id.to_string(),
            aud: Value::String(resource.to_string()),
            exp: now + DEFAULT_ACCESS_TOKEN_TTL_SECS,
            iat: now,
            client_id: client_id.to_string(),
            scope: scopes.join(" "),
            jti: random_token_hex(12),
        };
        let h_b64 = B64_URL.encode(
            serde_json::to_vec(&header).map_err(|e| ApiError::internal(e.to_string()))?,
        );
        let c_b64 = B64_URL.encode(
            serde_json::to_vec(&claims).map_err(|e| ApiError::internal(e.to_string()))?,
        );
        let signing_input = format!("{}.{}", h_b64, c_b64);
        let mut mac = HmacSha256::new_from_slice(self.store.signing_secret())
            .map_err(|e| ApiError::internal(format!("hmac init: {}", e)))?;
        mac.update(signing_input.as_bytes());
        let sig = B64_URL.encode(mac.finalize().into_bytes());
        Ok(format!("{}.{}", signing_input, sig))
    }

    pub fn verify_bearer_token(&self, token: &str) -> Result<AuthPrincipal, String> {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 3 {
            return Err("malformed JWT".to_string());
        }
        let header_bytes = B64_URL
            .decode(parts[0])
            .map_err(|_| "invalid JWT header encoding".to_string())?;
        let claims_bytes = B64_URL
            .decode(parts[1])
            .map_err(|_| "invalid JWT claims encoding".to_string())?;
        let sig_bytes = B64_URL
            .decode(parts[2])
            .map_err(|_| "invalid JWT signature encoding".to_string())?;

        let header: JwtHeader =
            serde_json::from_slice(&header_bytes).map_err(|_| "invalid JWT header JSON".to_string())?;
        let claims: JwtClaims =
            serde_json::from_slice(&claims_bytes).map_err(|_| "invalid JWT claims JSON".to_string())?;

        let signing_input = format!("{}.{}", parts[0], parts[1]);

        if self.is_external_oidc() {
            self.verify_external_jwt(&header, &claims, signing_input.as_bytes(), &sig_bytes)?;
        } else {
            if header.alg != "HS256" {
                return Err("unsupported JWT alg".to_string());
            }
            let mut mac = HmacSha256::new_from_slice(self.store.signing_secret())
                .map_err(|_| "hmac error".to_string())?;
            mac.update(signing_input.as_bytes());
            let expected = mac.finalize().into_bytes();
            if sig_bytes.len() != expected.len()
                || !bool::from(sig_bytes.as_slice().ct_eq(&expected[..]))
            {
                return Err("invalid JWT signature".to_string());
            }
            if claims.iss != self.issuer() {
                return Err("JWT issuer mismatch".to_string());
            }
            let cid = if !claims.client_id.is_empty() {
                claims.client_id.clone()
            } else {
                claims.sub.clone()
            };
            if self.store.is_revoked(&cid) {
                return Err("client has been revoked".to_string());
            }
            self.store.touch_client(&cid);
        }

        let now = Utc::now().timestamp();
        if claims.exp <= now {
            return Err("JWT expired".to_string());
        }

        // Audience check
        let expected_aud = self
            .external_audience
            .clone()
            .unwrap_or_else(|| self.resource_url());
        if !aud_matches(&claims.aud, &expected_aud) && !aud_matches(&claims.aud, &self.public_url) {
            return Err("JWT audience mismatch".to_string());
        }

        // Allowed subject whitelist check (--oauth-allow-sub)
        if !self.allowed_subs.is_empty() && !self.allowed_subs.iter().any(|s| s == &claims.sub) {
            return Err(format!("JWT subject '{}' is not in allowed_subs", claims.sub));
        }

        let scopes: Vec<String> = claims
            .scope
            .split_whitespace()
            .map(|s| s.to_string())
            .collect();
        let client_id = if !claims.client_id.is_empty() {
            claims.client_id
        } else {
            claims.sub.clone()
        };
        Ok(AuthPrincipal {
            client_id,
            subject: claims.sub,
            scopes,
        })
    }

    fn verify_external_jwt(
        &self,
        header: &JwtHeader,
        claims: &JwtClaims,
        signing_input: &[u8],
        sig_bytes: &[u8],
    ) -> Result<(), String> {
        let Some(expected_iss) = &self.external_issuer else {
            return Err("external issuer not configured".to_string());
        };
        if claims.iss.trim_end_matches('/') != expected_iss.trim_end_matches('/') {
            return Err("OIDC issuer mismatch".to_string());
        }
        let jwks = self.fetch_jwks()?;
        let key = jwks
            .keys
            .iter()
            .find(|k| match (&header.kid, &k.kid) {
                (Some(a), Some(b)) => a == b,
                (None, _) => true,
                _ => false,
            })
            .ok_or_else(|| "matching JWK not found".to_string())?;

        match header.alg.as_str() {
            "RS256" => {
                use rsa::pkcs1v15::{Signature, VerifyingKey};
                use rsa::signature::Verifier;
                use rsa::{BigUint, RsaPublicKey};
                let n = B64_URL
                    .decode(key.n.as_deref().unwrap_or(""))
                    .map_err(|_| "invalid JWK n".to_string())?;
                let e = B64_URL
                    .decode(key.e.as_deref().unwrap_or(""))
                    .map_err(|_| "invalid JWK e".to_string())?;
                let pub_key = RsaPublicKey::new(BigUint::from_bytes_be(&n), BigUint::from_bytes_be(&e))
                    .map_err(|e| format!("invalid RSA key: {}", e))?;
                let vk = VerifyingKey::<Sha256>::new(pub_key);
                let sig = Signature::try_from(sig_bytes).map_err(|_| "invalid RSA sig".to_string())?;
                vk.verify(signing_input, &sig)
                    .map_err(|_| "RS256 signature verification failed".to_string())
            }
            "ES256" => {
                use p256::ecdsa::signature::Verifier;
                use p256::ecdsa::{Signature, VerifyingKey};
                use p256::EncodedPoint;
                let x = B64_URL
                    .decode(key.x.as_deref().unwrap_or(""))
                    .map_err(|_| "invalid JWK x".to_string())?;
                let y = B64_URL
                    .decode(key.y.as_deref().unwrap_or(""))
                    .map_err(|_| "invalid JWK y".to_string())?;
                let mut uncompressed = Vec::with_capacity(1 + x.len() + y.len());
                uncompressed.push(0x04);
                uncompressed.extend_from_slice(&x);
                uncompressed.extend_from_slice(&y);
                let pt = EncodedPoint::from_bytes(&uncompressed)
                    .map_err(|_| "invalid P-256 point".to_string())?;
                let vk = VerifyingKey::from_encoded_point(&pt)
                    .map_err(|_| "invalid P-256 verifying key".to_string())?;
                let sig = Signature::from_slice(sig_bytes)
                    .map_err(|_| "invalid ES256 signature".to_string())?;
                vk.verify(signing_input, &sig)
                    .map_err(|_| "ES256 signature verification failed".to_string())
            }
            "EdDSA" => {
                use ed25519_dalek::{Signature, Verifier, VerifyingKey};
                let x = B64_URL
                    .decode(key.x.as_deref().unwrap_or(""))
                    .map_err(|_| "invalid JWK x".to_string())?;
                let pk_arr: [u8; 32] = x
                    .try_into()
                    .map_err(|_| "invalid Ed25519 key length".to_string())?;
                let vk = VerifyingKey::from_bytes(&pk_arr)
                    .map_err(|_| "invalid Ed25519 verifying key".to_string())?;
                let sig = Signature::from_slice(sig_bytes)
                    .map_err(|_| "invalid EdDSA signature".to_string())?;
                vk.verify(signing_input, &sig)
                    .map_err(|_| "EdDSA signature verification failed".to_string())
            }
            other => Err(format!("unsupported external JWT alg '{}'", other)),
        }
    }

    fn fetch_jwks(&self) -> Result<JwksDoc, String> {
        let Some(url) = self.effective_jwks_url() else {
            return Err("JWKS URL not configured".to_string());
        };
        if let Ok(guard) = self.jwks_cache.lock() {
            if let Some((fetched_at, doc)) = guard.as_ref() {
                if fetched_at.elapsed() < Duration::from_secs(300) {
                    return Ok(doc.clone());
                }
            }
        }
        let resp = ureq::get(&url)
            .timeout(Duration::from_secs(10))
            .call()
            .map_err(|e| format!("fetch JWKS failed: {}", e))?;
        let doc: JwksDoc = resp
            .into_json()
            .map_err(|e| format!("parse JWKS failed: {}", e))?;
        if let Ok(mut guard) = self.jwks_cache.lock() {
            *guard = Some((Instant::now(), doc.clone()));
        }
        Ok(doc)
    }

    fn default_scope_string(&self) -> String {
        if self.readonly_mode {
            SCOPE_READ.to_string()
        } else {
            format!("{} {} {}", SCOPE_READ, SCOPE_EXEC, SCOPE_WRITE)
        }
    }

    fn filter_requested_scopes(&self, requested: &str) -> Vec<String> {
        let mut out = Vec::new();
        for tok in requested.split_whitespace() {
            if tok == SCOPE_READ && !out.contains(&SCOPE_READ.to_string()) {
                out.push(SCOPE_READ.to_string());
            } else if tok == SCOPE_EXEC
                && !self.readonly_mode
                && !out.contains(&SCOPE_EXEC.to_string())
            {
                out.push(SCOPE_EXEC.to_string());
            } else if tok == SCOPE_WRITE
                && !self.readonly_mode
                && !out.contains(&SCOPE_WRITE.to_string())
            {
                out.push(SCOPE_WRITE.to_string());
            }
        }
        if out.is_empty() {
            out.push(SCOPE_READ.to_string());
        }
        out
    }
}

pub fn verify_pkce_s256(verifier: &str, challenge: &str) -> bool {
    if verifier.len() < 43 || verifier.len() > 128 {
        return false;
    }
    let mut h = Sha256::new();
    h.update(verifier.as_bytes());
    let computed = B64_URL.encode(h.finalize());
    computed.len() == challenge.len()
        && bool::from(computed.as_bytes().ct_eq(challenge.as_bytes()))
}

pub fn compute_pkce_s256(verifier: &str) -> String {
    let mut h = Sha256::new();
    h.update(verifier.as_bytes());
    B64_URL.encode(h.finalize())
}

fn is_valid_redirect_uri(uri: &str) -> bool {
    let lower = uri.to_ascii_lowercase();
    if lower.starts_with("https://") {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("http://") {
        let host = rest
            .split('/')
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("");
        return matches!(host, "localhost" | "127.0.0.1" | "[::1]");
    }
    false
}

fn aud_matches(aud: &Value, expected: &str) -> bool {
    let exp = expected.trim_end_matches('/');
    match aud {
        Value::String(s) => s.trim_end_matches('/') == exp,
        Value::Array(arr) => arr
            .iter()
            .any(|v| v.as_str().map(|s| s.trim_end_matches('/') == exp).unwrap_or(false)),
        _ => false,
    }
}

fn random_token_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn build_redirect_url(base: &str, params: &[(&str, &str)]) -> String {
    let sep = if base.contains('?') { '&' } else { '?' };
    let query: Vec<String> = params
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{}={}", k, url_encode_component(v)))
        .collect();
    if query.is_empty() {
        base.to_string()
    } else {
        format!("{}{}{}", base, sep, query.join("&"))
    }
}

fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

#[allow(dead_code)]
fn _b64_std_keep() {
    let _ = B64_STD.encode(b"");
}
