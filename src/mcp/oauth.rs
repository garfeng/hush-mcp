use crate::error::ApiError;
use crate::mcp::audit::{McpAuditEvent, McpAuditLogger};
use crate::mcp::handshake::McpHandshakeManager;
use crate::mcp::store::McpClientStore;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64_URL;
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

pub use crate::mcp::tools::{AuthPrincipal, SCOPE_EXEC, SCOPE_READ, SCOPE_WRITE};
pub const DEFAULT_ACCESS_TOKEN_TTL_SECS: i64 = 3600;
const AUTH_CODE_TTL: Duration = Duration::from_secs(300);
const CSRF_TTL: Duration = Duration::from_secs(600);
const MAX_TTL_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JwtHeader { alg: String, #[serde(default)] typ: Option<String>, #[serde(default)] kid: Option<String> }

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JwtClaims {
    iss: String, sub: String, aud: Value, exp: i64, iat: i64,
    #[serde(default)] nbf: Option<i64>,
    #[serde(default)] client_id: String,
    #[serde(default)] scope: String,
    #[serde(default)] scp: Vec<String>,
    #[serde(default)] jti: String,
}

#[derive(Debug, Clone)]
struct PendingAuthCode { client_id: String, redirect_uri: String, code_challenge: String, scopes: Vec<String>, resource: String }

#[derive(Debug, Clone)]
struct CsrfEntry { client_id: String, client_name: String, redirect_uri: String, code_challenge: String, state: String, scope: String, resource: String }

struct TtlMap<V> {
    map: Mutex<HashMap<String, (Instant, V)>>,
}

impl<V: Clone> TtlMap<V> {
    fn new() -> Self { Self { map: Mutex::new(HashMap::new()) } }
    fn insert(&self, key: String, val: V, ttl: Duration) {
        let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        m.retain(|_, (exp, _)| *exp > now);
        if m.len() >= MAX_TTL_ENTRIES { m.clear(); }
        m.insert(key, (now + ttl, val));
    }
    fn peek(&self, key: &str) -> Option<V> {
        let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if m.get(key).is_some_and(|(exp, _)| *exp <= now) { m.remove(key); return None; }
        m.get(key).map(|(_, v)| v.clone())
    }
    fn take(&self, key: &str) -> Option<V> {
        let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        m.retain(|_, (exp, _)| *exp > now);
        m.remove(key).and_then(|(exp, v)| (exp > now).then_some(v))
    }
    fn remove(&self, key: &str) { self.map.lock().unwrap_or_else(|e| e.into_inner()).remove(key); }
}

#[derive(Debug, Clone, Deserialize)]
struct JwksDoc { keys: Vec<JwkKey> }

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct JwkKey {
    #[serde(default)] kid: Option<String>, kty: String,
    #[serde(default)] crv: Option<String>, #[serde(default)] n: Option<String>,
    #[serde(default)] e: Option<String>, #[serde(default)] x: Option<String>, #[serde(default)] y: Option<String>,
}

fn oauth_err(status: u16, code: &str, desc: impl Into<String>) -> (u16, Value) {
    (status, json!({ "error": code, "error_description": desc.into() }))
}
fn get_trimmed<'a>(m: &'a HashMap<String, String>, k: &str) -> &'a str {
    m.get(k).map(|s| s.trim()).unwrap_or("")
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
    codes: TtlMap<PendingAuthCode>,
    csrf_tokens: TtlMap<CsrfEntry>,
    jwks_cache: Mutex<Option<(Instant, Arc<JwksDoc>)>>,
}

impl McpOAuthServer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        public_url: String, workspace_root: String, store: Arc<McpClientStore>,
        handshake: Arc<McpHandshakeManager>, audit: Arc<McpAuditLogger>,
        external_issuer: Option<String>, external_jwks_url: Option<String>,
        external_audience: Option<String>, allowed_subs: Vec<String>, readonly_mode: bool,
    ) -> Self {
        Self {
            public_url: public_url.trim_end_matches('/').to_string(), workspace_root, store, handshake, audit,
            external_issuer: external_issuer.filter(|s| !s.trim().is_empty()),
            external_jwks_url: external_jwks_url.filter(|s| !s.trim().is_empty()),
            external_audience: external_audience.filter(|s| !s.trim().is_empty()),
            allowed_subs, readonly_mode,
            codes: TtlMap::new(), csrf_tokens: TtlMap::new(), jwks_cache: Mutex::new(None),
        }
    }

    pub fn is_external_oidc(&self) -> bool { self.external_issuer.is_some() }
    pub fn resource_url(&self) -> String { format!("{}/mcp", self.public_url) }
    pub fn issuer(&self) -> String { self.external_issuer.clone().unwrap_or_else(|| self.public_url.clone()) }
    pub fn effective_jwks_url(&self) -> Option<String> {
        self.external_jwks_url.clone().or_else(|| self.external_issuer.as_ref().map(|iss| format!("{}/.well-known/jwks.json", iss.trim_end_matches('/'))))
    }

    fn allowed_scopes(&self) -> &'static [&'static str] {
        if self.readonly_mode { &[SCOPE_READ] } else { &[SCOPE_READ, SCOPE_EXEC, SCOPE_WRITE] }
    }

    pub fn protected_resource_metadata(&self) -> Value {
        json!({ "resource": self.resource_url(), "authorization_servers": [self.issuer()], "scopes_supported": self.allowed_scopes(), "bearer_methods_supported": ["header"] })
    }

    pub fn authorization_server_metadata(&self) -> Value {
        if self.is_external_oidc() {
            return json!({ "issuer": self.issuer(), "jwks_uri": self.effective_jwks_url(), "scopes_supported": self.allowed_scopes() });
        }
        let b = &self.public_url;
        json!({
            "issuer": self.issuer(),
            "authorization_endpoint": format!("{}/oauth/authorize", b),
            "token_endpoint": format!("{}/oauth/token", b),
            "registration_endpoint": format!("{}/oauth/register", b),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": self.allowed_scopes(),
        })
    }

    pub fn www_authenticate_header(&self, error: Option<&str>, desc: Option<&str>) -> String {
        let mut parts = vec![format!(r#"Bearer resource_metadata="{}/.well-known/oauth-protected-resource""#, self.public_url)];
        if let Some(e) = error { parts.push(format!(r#"error="{}""#, e)); }
        if let Some(d) = desc { parts.push(format!(r#"error_description="{}""#, d.replace('"', "'"))); }
        parts.join(", ")
    }

    pub fn www_authenticate_insufficient_scope(&self, required_scope: &str, desc: &str) -> String {
        format!(
            r#"Bearer resource_metadata="{}/.well-known/oauth-protected-resource", error="insufficient_scope", scope="{}", error_description="{}""#,
            self.public_url, required_scope, desc.replace('"', "'")
        )
    }

    pub fn register_client(&self, req: &Value) -> Result<Value, (u16, Value)> {
        if self.is_external_oidc() {
            return Err(oauth_err(400, "unsupported_operation", "external OIDC mode does not support local registration"));
        }
        if !self.handshake.is_open() {
            self.audit.log(McpAuditEvent { event: "oauth_register_denied_window_closed".into(), denied_reason: "pairing window is closed".into(), ..Default::default() });
            return Err(oauth_err(403, "access_denied", "pairing window is closed; run 'wait handshake' in the lsh mcp terminal first"));
        }
        let redirect_uris: Vec<String> = req.get("redirect_uris").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        if redirect_uris.is_empty() {
            return Err(oauth_err(400, "invalid_redirect_uri", "redirect_uris is required"));
        }
        for uri in &redirect_uris {
            if !is_valid_redirect_uri(uri) {
                return Err(oauth_err(400, "invalid_redirect_uri", format!("redirect_uri '{}' must be https or localhost without fragments/userinfo", uri)));
            }
        }
        let client_name = req.get("client_name").and_then(|v| v.as_str()).unwrap_or("MCP Client");
        let client = self.store.register_client(client_name, redirect_uris).map_err(|e| oauth_err(500, "server_error", e.message))?;
        self.audit.log(McpAuditEvent { event: "oauth_client_registered".into(), client_id: client.client_id.clone(), detail: format!("name={}", client.client_name), ..Default::default() });
        Ok(json!({
            "client_id": client.client_id, "client_name": client.client_name, "redirect_uris": client.redirect_uris,
            "token_endpoint_auth_method": "none", "grant_types": ["authorization_code", "refresh_token"], "response_types": ["code"],
        }))
    }

    pub fn render_authorize_page(&self, params: &HashMap<String, String>) -> Result<String, (u16, String)> {
        if self.is_external_oidc() { return Err((400, "external OIDC mode does not serve /oauth/authorize".into())); }
        if !self.handshake.is_open() {
            self.audit.log(McpAuditEvent { event: "oauth_authorize_denied_window_closed".into(), denied_reason: "pairing window is closed".into(), ..Default::default() });
            return Err((403, "Pairing window is closed. Run 'wait handshake' in the lsh mcp terminal first.".into()));
        }
        let (client_id, redirect_uri, response_type, code_challenge, method) = (
            get_trimmed(params, "client_id"), get_trimmed(params, "redirect_uri"), get_trimmed(params, "response_type"),
            get_trimmed(params, "code_challenge"), get_trimmed(params, "code_challenge_method"),
        );
        if response_type != "code" { return Err((400, "unsupported response_type (expected 'code')".into())); }
        if code_challenge.is_empty() || method != "S256" { return Err((400, "PKCE S256 code_challenge is required".into())); }
        let client = self.store.get_client(client_id).ok_or_else(|| (400, "unknown client_id".into()))?;
        if !client.redirect_uris.iter().any(|u| u == redirect_uri) { return Err((400, "redirect_uri mismatch".into())); }

        let scope = params.get("scope").cloned().unwrap_or_else(|| self.allowed_scopes().join(" "));
        let resource = params.get("resource").filter(|r| r.trim_end_matches('/') == self.resource_url() || r.trim_end_matches('/') == self.public_url)
            .cloned().unwrap_or_else(|| self.resource_url());
        let allowed_requested = self.filter_requested_scopes(&scope);
        let csrf = random_token_hex(24);
        self.audit.register_secret(&csrf);
        self.csrf_tokens.insert(csrf.clone(), CsrfEntry {
            client_id: client_id.into(), client_name: client.client_name.clone(), redirect_uri: redirect_uri.into(),
            code_challenge: code_challenge.into(), state: params.get("state").cloned().unwrap_or_default(),
            scope: allowed_requested.join(" "), resource,
        }, CSRF_TTL);
        Ok(self.render_consent_html(&client.client_name, &client.client_id, redirect_uri, &allowed_requested, &csrf, None))
    }

    fn render_consent_html(&self, client_name: &str, client_id: &str, redirect_uri: &str, requested_scopes: &[String], csrf: &str, error_msg: Option<&str>) -> String {
        let banner = if self.handshake.is_open() {
            "<p class=\"open\">Pairing window is OPEN. Enter the one-time Handshake Key shown in your lsh terminal.</p>"
        } else {
            "<p class=\"closed\">Pairing window is CLOSED. Run <code>wait handshake</code> in the lsh mcp terminal first.</p>"
        };
        let error_html = error_msg.map(|m| format!("<p class=\"error\"><strong>Error:</strong> {}</p>", html_escape(m))).unwrap_or_default();
        const SCOPE_META: &[(&str, &str, &str)] = &[
            (SCOPE_READ, "scope_read", "read files, context, and history"),
            (SCOPE_EXEC, "scope_exec", "execute shell commands &amp; batch exec steps"),
            (SCOPE_WRITE, "scope_write", "apply patches &amp; write files"),
        ];
        let mut scope_boxes = String::new();
        for &(sc, field, label) in SCOPE_META {
            if self.allowed_scopes().contains(&sc) && requested_scopes.iter().any(|s| s == sc) {
                scope_boxes.push_str(&format!("<label class=\"cb\"><input type=\"checkbox\" name=\"{field}\" value=\"{sc}\" checked> <code>{sc}</code> — {label}</label>"));
            }
        }
        format!(
            r#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8"><title>Authorize lsh MCP Client</title><style>body{{font-family:system-ui,sans-serif;max-width:520px;margin:40px auto;padding:0 16px}}.open{{color:#137333}}.closed,.error{{color:#b3261e}}.cb{{display:block;margin:6px 0}}input[type=text]{{width:100%;padding:8px;font-size:16px;margin:8px 0;box-sizing:border-box}}button{{padding:10px 18px;font-size:15px;margin-right:8px}}fieldset{{border:1px solid #ccc;padding:10px 14px;margin:12px 0}}</style></head><body><h1>Authorize MCP Client</h1><p>Client: <strong>{name}</strong> (<code>{cid}</code>)</p><p>Redirect URI: <code>{redir}</code></p><p>Workspace root: <code>{root}</code></p><p>Requested scopes: <code>{scope}</code></p>{banner}{error_html}<form method="POST" action="/oauth/authorize"><input type="hidden" name="csrf_token" value="{csrf}"><input type="hidden" name="scope_form" value="1"><fieldset><legend>Granted scopes (uncheck to restrict)</legend>{scope_boxes}</fieldset><label>Handshake Key:<input type="text" name="handshake_key" placeholder="XXXX-XXXX-XXXX" required autocomplete="off"></label><button type="submit" name="decision" value="approve">Approve</button><button type="submit" name="decision" value="deny">Deny</button></form></body></html>"#,
            name = html_escape(client_name), cid = html_escape(client_id), redir = html_escape(redirect_uri),
            root = html_escape(&self.workspace_root), scope = html_escape(&requested_scopes.join(" ")),
            csrf = html_escape(csrf),
        )
    }

    pub fn handle_authorize_post(&self, form: &HashMap<String, String>, client_ip: &str) -> Result<String, (u16, String, bool)> {
        if self.is_external_oidc() { return Err((400, "external OIDC mode does not serve /oauth/authorize".into(), false)); }
        let (csrf, decision, key) = (get_trimmed(form, "csrf_token"), get_trimmed(form, "decision"), get_trimmed(form, "handshake_key"));
        let entry = self.csrf_tokens.peek(csrf).ok_or_else(|| (400, "invalid or expired csrf_token".into(), false))?;

        if decision == "deny" {
            self.csrf_tokens.remove(csrf);
            self.audit.log(McpAuditEvent { event: "oauth_authorize_denied".into(), client_id: entry.client_id, client_ip: client_ip.into(), ..Default::default() });
            return Ok(build_redirect_url(&entry.redirect_uri, &[("error", "access_denied"), ("state", &entry.state)]));
        }

        let allowed_requested = self.filter_requested_scopes(&entry.scope);
        let scopes = self.resolve_granted_scopes(form, &allowed_requested).map_err(|msg| {
            let html = self.render_consent_html(&entry.client_name, &entry.client_id, &entry.redirect_uri, &allowed_requested, csrf, Some(&msg));
            (400, html, true)
        })?;

        let (ok, reason) = self.handshake.verify_and_consume(key);
        if !ok {
            self.audit.log(McpAuditEvent { event: "oauth_handshake_failed".into(), client_id: entry.client_id.clone(), client_ip: client_ip.into(), denied_reason: reason.clone(), ..Default::default() });
            if self.handshake.is_open() {
                let html = self.render_consent_html(&entry.client_name, &entry.client_id, &entry.redirect_uri, &allowed_requested, csrf, Some(&reason));
                return Err((403, html, true));
            }
            self.csrf_tokens.remove(csrf);
            return Err((403, reason, false));
        }

        self.csrf_tokens.remove(csrf);
        self.store.authorize_client(&entry.client_id, scopes.clone()).map_err(|e| (500, e.message, false))?;
        let code = random_token_hex(24);
        self.audit.register_secret(&code);
        self.codes.insert(code.clone(), PendingAuthCode {
            client_id: entry.client_id.clone(), redirect_uri: entry.redirect_uri.clone(),
            code_challenge: entry.code_challenge, scopes, resource: entry.resource,
        }, AUTH_CODE_TTL);
        self.audit.log(McpAuditEvent { event: "oauth_client_authorized".into(), client_id: entry.client_id, client_ip: client_ip.into(), ..Default::default() });
        Ok(build_redirect_url(&entry.redirect_uri, &[("code", &code), ("state", &entry.state)]))
    }

    fn resolve_granted_scopes(&self, form: &HashMap<String, String>, allowed_requested: &[String]) -> Result<Vec<String>, String> {
        let mut selected = Vec::new();
        let push_valid = |sel: &mut Vec<String>, tok: &str| {
            if allowed_requested.iter().any(|a| a == tok) && !sel.iter().any(|s| s == tok) {
                sel.push(tok.to_string());
            }
        };
        if let Some(gs) = form.get("granted_scope").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            for tok in gs.split_whitespace() { push_valid(&mut selected, tok); }
            if !selected.is_empty() { return Ok(selected); }
        }
        let has_cb = form.contains_key("scope_read") || form.contains_key("scope_exec") || form.contains_key("scope_write");
        if has_cb || form.get("scope_form").map(|s| s.as_str()) == Some("1") {
            for k in ["scope_read", "scope_exec", "scope_write"] {
                if let Some(v) = form.get(k) { push_valid(&mut selected, v.trim()); }
            }
            return if selected.is_empty() {
                Err("at least one scope must be selected (or click Deny)".into())
            } else {
                Ok(selected)
            };
        }
        Ok(allowed_requested.to_vec())
    }

    pub fn handle_token(&self, form: &HashMap<String, String>, client_ip: &str) -> Result<Value, (u16, Value)> {
        if self.is_external_oidc() {
            return Err(oauth_err(400, "unsupported_operation", "external OIDC mode does not issue local tokens"));
        }
        match get_trimmed(form, "grant_type") {
            "authorization_code" => self.handle_auth_code_grant(form, client_ip),
            "refresh_token" => self.handle_refresh_grant(form, client_ip),
            _ => Err(oauth_err(400, "unsupported_grant_type", "supported: authorization_code, refresh_token")),
        }
    }

    fn issue_token_response(&self, client_id: &str, scopes: &[String], resource: &str, refresh_token: String, event: &str, detail: &str, client_ip: &str) -> Result<Value, (u16, Value)> {
        let access_token = self.mint_access_token(client_id, scopes, resource).map_err(|e| oauth_err(500, "server_error", e.message))?;
        self.audit.register_secret(&access_token);
        self.audit.log(McpAuditEvent { event: event.into(), client_id: client_id.into(), client_ip: client_ip.into(), detail: detail.into(), ..Default::default() });
        Ok(json!({ "access_token": access_token, "token_type": "Bearer", "expires_in": DEFAULT_ACCESS_TOKEN_TTL_SECS, "refresh_token": refresh_token, "scope": scopes.join(" ") }))
    }

    fn handle_auth_code_grant(&self, form: &HashMap<String, String>, client_ip: &str) -> Result<Value, (u16, Value)> {
        let (code, client_id, redirect_uri, verifier) = (
            get_trimmed(form, "code"), get_trimmed(form, "client_id"), get_trimmed(form, "redirect_uri"), get_trimmed(form, "code_verifier"),
        );
        let pending = self.codes.take(code).ok_or_else(|| oauth_err(400, "invalid_grant", "invalid, expired, or consumed authorization code"))?;
        if pending.client_id != client_id || pending.redirect_uri != redirect_uri {
            return Err(oauth_err(400, "invalid_grant", "client_id or redirect_uri mismatch"));
        }
        if !verify_pkce_s256(verifier, &pending.code_challenge) {
            self.audit.log(McpAuditEvent { event: "oauth_pkce_failed".into(), client_id: client_id.into(), client_ip: client_ip.into(), denied_reason: "pkce verification failed".into(), ..Default::default() });
            return Err(oauth_err(400, "invalid_grant", "PKCE S256 verification failed"));
        }
        if self.store.is_revoked(client_id) { return Err(oauth_err(401, "invalid_client", "client is revoked")); }
        let refresh = format!("lsh_rt_{}", random_token_hex(32));
        self.audit.register_secret(&refresh);
        self.store.add_refresh_token(client_id, &refresh).map_err(|e| oauth_err(500, "server_error", e.message))?;
        self.issue_token_response(client_id, &pending.scopes, &pending.resource, refresh, "oauth_token_issued", "grant=authorization_code", client_ip)
    }

    fn handle_refresh_grant(&self, form: &HashMap<String, String>, client_ip: &str) -> Result<Value, (u16, Value)> {
        let (refresh_token, client_id) = (get_trimmed(form, "refresh_token"), get_trimmed(form, "client_id"));
        if refresh_token.is_empty() || client_id.is_empty() {
            return Err(oauth_err(400, "invalid_request", "client_id and refresh_token are required"));
        }
        if self.store.is_revoked(client_id) { return Err(oauth_err(401, "invalid_grant", "client has been revoked")); }
        let cli = self.store.get_client(client_id).ok_or_else(|| oauth_err(401, "invalid_grant", "unknown client"))?;
        let new_refresh = format!("lsh_rt_{}", random_token_hex(32));
        self.audit.register_secret(&new_refresh);
        let rotated = self.store.rotate_refresh_token(client_id, refresh_token, &new_refresh).map_err(|e| oauth_err(500, "server_error", e.message))?;
        if !rotated {
            self.audit.log(McpAuditEvent { event: "oauth_refresh_denied".into(), client_id: client_id.into(), client_ip: client_ip.into(), denied_reason: "invalid or already rotated refresh_token".into(), ..Default::default() });
            return Err(oauth_err(401, "invalid_grant", "invalid or revoked refresh_token"));
        }
        // Always re-filter persisted scopes against current readonly_mode!
        let scopes = self.filter_requested_scopes(&cli.scopes.join(" "));
        self.issue_token_response(client_id, &scopes, &self.resource_url(), new_refresh, "oauth_token_refreshed", "", client_ip)
    }

    pub fn mint_access_token(&self, client_id: &str, scopes: &[String], resource: &str) -> Result<String, ApiError> {
        let now = Utc::now().timestamp();
        let header = JwtHeader { alg: "HS256".into(), typ: Some("JWT".into()), kid: None };
        let claims = JwtClaims {
            iss: self.issuer(), sub: client_id.into(), aud: Value::String(resource.into()),
            exp: now + DEFAULT_ACCESS_TOKEN_TTL_SECS, iat: now, nbf: None,
            client_id: client_id.into(), scope: scopes.join(" "), scp: Vec::new(), jti: random_token_hex(12),
        };
        let h = B64_URL.encode(serde_json::to_vec(&header).map_err(|e| ApiError::internal(e.to_string()))?);
        let c = B64_URL.encode(serde_json::to_vec(&claims).map_err(|e| ApiError::internal(e.to_string()))?);
        let input = format!("{}.{}", h, c);
        let mut mac = HmacSha256::new_from_slice(self.store.signing_secret()).map_err(|e| ApiError::internal(format!("hmac init: {}", e)))?;
        mac.update(input.as_bytes());
        Ok(format!("{}.{}", input, B64_URL.encode(mac.finalize().into_bytes())))
    }

    pub fn verify_bearer_token(&self, token: &str) -> Result<AuthPrincipal, String> {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 3 { return Err("malformed JWT".into()); }
        let dec = |p: &str, lbl: &str| B64_URL.decode(p).map_err(|_| format!("invalid JWT {} encoding", lbl));
        let (hb, cb, sig) = (dec(parts[0], "header")?, dec(parts[1], "claims")?, dec(parts[2], "signature")?);
        let header: JwtHeader = serde_json::from_slice(&hb).map_err(|_| "invalid JWT header JSON".to_string())?;
        let claims: JwtClaims = serde_json::from_slice(&cb).map_err(|_| "invalid JWT claims JSON".to_string())?;
        let signing_input = format!("{}.{}", parts[0], parts[1]);

        let mut local_cid = None;
        if self.is_external_oidc() {
            self.verify_external_jwt(&header, &claims, signing_input.as_bytes(), &sig)?;
        } else {
            if header.alg != "HS256" { return Err("unsupported JWT alg".into()); }
            let mut mac = HmacSha256::new_from_slice(self.store.signing_secret()).map_err(|_| "hmac error".to_string())?;
            mac.update(signing_input.as_bytes());
            let expected = mac.finalize().into_bytes();
            if sig.len() != expected.len() || !bool::from(sig.as_slice().ct_eq(&expected[..])) {
                return Err("invalid JWT signature".into());
            }
            if claims.iss != self.issuer() { return Err("JWT issuer mismatch".into()); }
            let cid = if !claims.client_id.is_empty() { claims.client_id.clone() } else { claims.sub.clone() };
            if self.store.is_revoked(&cid) { return Err("client has been revoked".into()); }
            local_cid = Some(cid);
        }

        let now = Utc::now().timestamp();
        if claims.exp <= now { return Err("JWT expired".into()); }
        if claims.nbf.is_some_and(|nbf| nbf > now + 60) { return Err("JWT not yet valid".into()); }

        // Strict audience check: if --oidc-audience is configured, require exact match.
        let aud_ok = match &self.external_audience {
            Some(exp_aud) => aud_matches(&claims.aud, exp_aud),
            None => aud_matches(&claims.aud, &self.resource_url()) || aud_matches(&claims.aud, &self.public_url),
        };
        if !aud_ok { return Err("JWT audience mismatch".into()); }
        if !self.allowed_subs.is_empty() && !self.allowed_subs.iter().any(|s| s == &claims.sub) {
            return Err(format!("JWT subject '{}' is not in allowed_subs", claims.sub));
        }
        if let Some(cid) = local_cid { self.store.touch_client(&cid); }

        let mut scopes: Vec<String> = claims.scope.split_whitespace().map(str::to_string).collect();
        for s in claims.scp { if !scopes.contains(&s) { scopes.push(s); } }
        let client_id = if !claims.client_id.is_empty() { claims.client_id } else { claims.sub.clone() };
        Ok(AuthPrincipal { client_id, subject: claims.sub, scopes })
    }

    fn verify_external_jwt(&self, header: &JwtHeader, claims: &JwtClaims, signing_input: &[u8], sig_bytes: &[u8]) -> Result<(), String> {
        let expected_iss = self.external_issuer.as_deref().ok_or("external issuer not configured")?;
        if claims.iss.trim_end_matches('/') != expected_iss.trim_end_matches('/') { return Err("OIDC issuer mismatch".into()); }
        let mut jwks = self.fetch_jwks(false)?;
        let find_key = |doc: &JwksDoc| -> Option<JwkKey> {
            doc.keys.iter().find(|k| match (&header.kid, &k.kid) { (Some(a), Some(b)) => a == b, (None, _) => true, _ => false }).cloned()
        };
        let key = match find_key(&jwks) {
            Some(k) => k,
            None => {
                // Key rotation recovery: force refresh once on unknown kid!
                jwks = self.fetch_jwks(true)?;
                find_key(&jwks).ok_or("matching JWK not found")?
            }
        };
        let dec = |opt: &Option<String>, lbl: &str| B64_URL.decode(opt.as_deref().unwrap_or("")).map_err(|_| format!("invalid JWK {}", lbl));
        match header.alg.as_str() {
            "RS256" => {
                use rsa::{pkcs1v15::{Signature, VerifyingKey}, signature::Verifier, BigUint, RsaPublicKey};
                let pub_key = RsaPublicKey::new(BigUint::from_bytes_be(&dec(&key.n, "n")?), BigUint::from_bytes_be(&dec(&key.e, "e")?)).map_err(|e| format!("invalid RSA key: {}", e))?;
                let sig = Signature::try_from(sig_bytes).map_err(|_| "invalid RSA sig".to_string())?;
                VerifyingKey::<Sha256>::new(pub_key).verify(signing_input, &sig).map_err(|_| "RS256 signature verification failed".into())
            }
            "ES256" => {
                use p256::{ecdsa::{signature::Verifier, Signature, VerifyingKey}, EncodedPoint};
                let (x, y) = (dec(&key.x, "x")?, dec(&key.y, "y")?);
                let mut uncomp = Vec::with_capacity(1 + x.len() + y.len());
                uncomp.push(0x04); uncomp.extend_from_slice(&x); uncomp.extend_from_slice(&y);
                let pt = EncodedPoint::from_bytes(&uncomp).map_err(|_| "invalid P-256 point".to_string())?;
                let vk = VerifyingKey::from_encoded_point(&pt).map_err(|_| "invalid P-256 verifying key".to_string())?;
                let sig = Signature::from_slice(sig_bytes).map_err(|_| "invalid ES256 signature".to_string())?;
                vk.verify(signing_input, &sig).map_err(|_| "ES256 signature verification failed".into())
            }
            "EdDSA" => {
                use ed25519_dalek::{Signature, Verifier, VerifyingKey};
                let pk: [u8; 32] = dec(&key.x, "x")?.try_into().map_err(|_| "invalid Ed25519 key length".to_string())?;
                let vk = VerifyingKey::from_bytes(&pk).map_err(|_| "invalid Ed25519 verifying key".to_string())?;
                let sig = Signature::from_slice(sig_bytes).map_err(|_| "invalid EdDSA signature".to_string())?;
                vk.verify(signing_input, &sig).map_err(|_| "EdDSA signature verification failed".into())
            }
            other => Err(format!("unsupported external JWT alg '{}'", other)),
        }
    }

    fn fetch_jwks(&self, force: bool) -> Result<Arc<JwksDoc>, String> {
        let url = self.effective_jwks_url().ok_or("JWKS URL not configured")?;
        if !force {
            if let Ok(guard) = self.jwks_cache.lock() {
                if let Some((ts, doc)) = guard.as_ref() {
                    if ts.elapsed() < Duration::from_secs(300) { return Ok(doc.clone()); }
                }
            }
        }
        let doc: JwksDoc = ureq::get(&url).timeout(Duration::from_secs(10)).call()
            .map_err(|e| format!("fetch JWKS failed: {}", e))?
            .into_json().map_err(|e| format!("parse JWKS failed: {}", e))?;
        let arc = Arc::new(doc);
        if let Ok(mut guard) = self.jwks_cache.lock() { *guard = Some((Instant::now(), arc.clone())); }
        Ok(arc)
    }

    fn filter_requested_scopes(&self, requested: &str) -> Vec<String> {
        let allowed = self.allowed_scopes();
        let mut out = Vec::new();
        for tok in requested.split_whitespace() {
            if allowed.contains(&tok) && !out.iter().any(|s| s == tok) {
                out.push(tok.to_string());
            }
        }
        if out.is_empty() { out.push(SCOPE_READ.to_string()); }
        out
    }
}

pub fn verify_pkce_s256(verifier: &str, challenge: &str) -> bool {
    let valid_chars = verifier.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
    if !(43..=128).contains(&verifier.len()) || !valid_chars { return false; }
    let computed = compute_pkce_s256(verifier);
    computed.len() == challenge.len() && bool::from(computed.as_bytes().ct_eq(challenge.as_bytes()))
}

pub fn compute_pkce_s256(verifier: &str) -> String {
    let mut h = Sha256::new();
    h.update(verifier.as_bytes());
    B64_URL.encode(h.finalize())
}

/// Extract host strictly from an `http(s)://` URL authority; rejects userinfo (`@`) and fragments (`#`).
pub fn extract_url_host(uri: &str) -> Option<(&str, &str)> {
    if uri.contains('#') || uri.chars().any(char::is_whitespace) { return None; }
    let (scheme, rest) = if let Some(r) = uri.strip_prefix("https://") { ("https", r) }
        else if let Some(r) = uri.strip_prefix("http://") { ("http", r) }
        else { return None };
    let authority = rest.split(&['/', '?', '#'][..]).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') { return None; } // Reject `http://localhost:@evil.com`!
    let host = if let Some(h) = authority.strip_prefix('[') {
        h.split_once(']')?.0
    } else {
        authority.split(':').next().unwrap_or("")
    };
    (!host.is_empty()).then_some((scheme, host))
}

pub fn is_valid_redirect_uri(uri: &str) -> bool {
    let lower = uri.trim().to_ascii_lowercase();
    let Some((scheme, host)) = extract_url_host(&lower) else { return false };
    scheme == "https" || matches!(host, "localhost" | "127.0.0.1" | "::1")
}

fn aud_matches(aud: &Value, expected: &str) -> bool {
    let exp = expected.trim_end_matches('/');
    match aud {
        Value::String(s) => s.trim_end_matches('/') == exp,
        Value::Array(arr) => arr.iter().any(|v| v.as_str().is_some_and(|s| s.trim_end_matches('/') == exp)),
        _ => false,
    }
}

fn random_token_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

fn build_redirect_url(base: &str, params: &[(&str, &str)]) -> String {
    let sep = if base.contains('?') { '&' } else { '?' };
    let query: Vec<String> = params.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{}={}", k, url_encode_component(v))).collect();
    if query.is_empty() { base.to_string() } else { format!("{}{}{}", base, sep, query.join("&")) }
}

fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') { out.push(b as char); }
        else { out.push_str(&format!("%{:02X}", b)); }
    }
    out
}
