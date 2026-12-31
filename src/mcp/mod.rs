pub mod audit;
#[cfg(feature = "mcp-http")]
pub mod handshake;
#[cfg(feature = "mcp-http")]
pub mod oauth;
#[cfg(feature = "mcp-http")]
pub mod store;
pub mod tools;

use crate::error::{parse_num_flag, ApiError};
use crate::mcp::audit::McpAuditLogger;
use crate::mcp::tools::{AuthPrincipal, McpToolRuntime};
use crate::sandbox::{resolve_real_path, McpExecPolicy};
use crate::types::{ExecContext, CLIENT_INLINE_CHARS};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const DEFAULT_HANDSHAKE_TTL_SECS: u64 = 120;

#[derive(Debug, Clone)]
pub struct McpServerConfig {
    pub http_addr: Option<String>,
    pub public_url: Option<String>,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    pub trust_reverse_proxy: bool,
    pub oauth_enabled: bool,
    pub external_issuer: Option<String>,
    pub external_jwks_url: Option<String>,
    pub external_audience: Option<String>,
    pub allowed_subs: Vec<String>,
    pub no_initial_handshake: bool,
    pub handshake_ttl_secs: u64,
    pub root: PathBuf,
    pub readonly: bool,
    pub debug: bool,
    pub exec_allow: Vec<String>,
    pub exec_deny: Vec<String>,
    pub allowed_origins: Vec<String>,
    pub rate_limit_rpm: u32,
    pub max_concurrent: usize,
    pub store_path: Option<PathBuf>,
    pub default_cwd: Option<PathBuf>,
    pub history_dir: String,
    pub no_repl: bool,
    pub max_chars: usize,
    pub max_total_chars: usize,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            http_addr: None, public_url: None, tls_cert: None, tls_key: None,
            trust_reverse_proxy: false, oauth_enabled: false,
            external_issuer: None, external_jwks_url: None, external_audience: None,
            allowed_subs: Vec::new(), no_initial_handshake: false,
            handshake_ttl_secs: DEFAULT_HANDSHAKE_TTL_SECS,
            root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            default_cwd: None,
            readonly: false, debug: false, exec_allow: Vec::new(), exec_deny: Vec::new(),
            allowed_origins: Vec::new(), rate_limit_rpm: 120, max_concurrent: 16,
            store_path: None, history_dir: String::new(), no_repl: false,
            max_chars: CLIENT_INLINE_CHARS, max_total_chars: 0,
        }
    }
}

pub fn validate_http_startup_guardrails(cfg: &McpServerConfig) -> Result<(), ApiError> {
    let Some(addr_str) = &cfg.http_addr else { return Ok(()) };
    if !is_loopback_bind_addr(addr_str) {
        if !cfg.oauth_enabled {
            return Err(ApiError::usage("non-loopback --http bind requires OAuth (--oauth or --public-url)"));
        }
        if !cfg.public_url.as_deref().unwrap_or("").trim().to_ascii_lowercase().starts_with("https://") {
            return Err(ApiError::usage("non-loopback --http bind requires an https:// --public-url"));
        }
        if !(cfg.tls_cert.is_some() && cfg.tls_key.is_some()) && !cfg.trust_reverse_proxy {
            return Err(ApiError::usage("non-loopback --http bind requires --tls-cert + --tls-key or --trust-reverse-proxy"));
        }
    }
    if cfg.tls_cert.is_some() ^ cfg.tls_key.is_some() {
        return Err(ApiError::usage("--tls-cert and --tls-key must be provided together"));
    }
    Ok(())
}

pub fn is_loopback_bind_addr(addr: &str) -> bool {
    let t = addr.trim();
    if let Ok(sock) = t.parse::<SocketAddr>() { return sock.ip().is_loopback(); }
    let host = t.strip_prefix('[').and_then(|r| r.split(']').next())
        .unwrap_or_else(|| t.rsplit_once(':').map(|(h, _)| h).unwrap_or(t));
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub fn run_mcp_cli(ctx: &ExecContext, args: &[String]) -> i32 {
    if args.first().map(|s| s.as_str()) == Some("clients") { return run_mcp_clients_cli(&args[1..]); }
    if args.first().is_some_and(|s| matches!(s.as_str(), "-h" | "--help" | "help")) {
        print!("{}", crate::args::format_command_help(&crate::args::CMD_MCP));
        return 0;
    }
    if std::env::var("HUSH_IN_MCP").is_ok_and(|v| v.trim() == "1") {
        eprintln!("error: [POLICY_DENIED] refusing to start nested 'hush mcp' inside an active MCP session (HUSH_IN_MCP=1)");
        return 3;
    }
    let cfg = match parse_mcp_args(ctx, args) {
        Ok(c) => c,
        Err(e) => { eprintln!("error: {}", e); return e.exit_code(); }
    };
    let res = if cfg.http_addr.is_some() {
        #[cfg(feature = "mcp-http")]
        {
            validate_http_startup_guardrails(&cfg).and_then(|()| {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .thread_stack_size(8 * 1024 * 1024)
                    .enable_all()
                    .build()
                    .map_err(|e| ApiError::internal(format!("tokio runtime init failed: {}", e)))?;
                rt.block_on(run_http_server(cfg))
            })
        }
        #[cfg(not(feature = "mcp-http"))]
        {
            Err(ApiError::usage("Streamable HTTP MCP (--http) requires the full HTTP edition (built with --features mcp-http); stdio mode (`hush mcp`) is available in this stdio edition"))
        }
    } else {
        run_stdio_server(cfg)
    };
    match res { Ok(()) => 0, Err(e) => { eprintln!("error: {}", e); e.exit_code() } }
}

pub fn parse_mcp_args(ctx: &ExecContext, args: &[String]) -> Result<McpServerConfig, ApiError> {
    let mut cfg = McpServerConfig {
        root: resolve_real_path(&ctx.effective_cwd()),
        readonly: ctx.opts.readonly,
        history_dir: ctx.opts.history_dir.clone(),
        ..Default::default()
    };
    let mut i = 0;
    let push_csv = |dst: &mut Vec<String>, val: &str| {
        dst.extend(val.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));
    };
    while i < args.len() {
        let a = args[i].as_str();
        let next = |idx: &mut usize, msg: &str| -> Result<String, ApiError> {
            let v = args.get(*idx + 1).ok_or_else(|| ApiError::usage(msg))?.clone();
            *idx += 2;
            Ok(v)
        };
        match a {
            "--http" => cfg.http_addr = Some(next(&mut i, "--http requires an address")?),
            "--public-url" => { cfg.public_url = Some(next(&mut i, "--public-url requires a URL")?); cfg.oauth_enabled = true; }
            "--oauth" => { cfg.oauth_enabled = true; i += 1; }
            "--tls-cert" => cfg.tls_cert = Some(next(&mut i, "--tls-cert requires a file path")?),
            "--tls-key" => cfg.tls_key = Some(next(&mut i, "--tls-key requires a file path")?),
            "--trust-reverse-proxy" => { cfg.trust_reverse_proxy = true; i += 1; }
            "--oidc-issuer" | "--external-issuer" | "--oauth-issuer" => { cfg.external_issuer = Some(next(&mut i, "--oidc-issuer requires a URL")?); cfg.oauth_enabled = true; }
            "--oidc-jwks-url" | "--external-jwks-url" | "--oauth-jwks-url" => cfg.external_jwks_url = Some(next(&mut i, "--oidc-jwks-url requires a URL")?),
            "--oidc-audience" | "--external-audience" | "--oauth-audience" => cfg.external_audience = Some(next(&mut i, "--oidc-audience requires a value")?),
            "--oauth-allow-sub" | "--oidc-allow-sub" => { let v = next(&mut i, "--oauth-allow-sub requires subjects")?; push_csv(&mut cfg.allowed_subs, &v); cfg.oauth_enabled = true; }
            "--no-initial-handshake" => { cfg.no_initial_handshake = true; i += 1; }
            "--handshake-ttl" => { let v = next(&mut i, "--handshake-ttl requires seconds")?; cfg.handshake_ttl_secs = parse_num_flag("--handshake-ttl", &v)?; }
            "--root" => { let v = next(&mut i, "--root requires a directory path")?; cfg.root = resolve_real_path(std::path::Path::new(&v)); }
            "--default-cwd" | "--cwd" => {
                let v = next(&mut i, "--default-cwd requires a directory path")?;
                cfg.default_cwd = Some(PathBuf::from(v));
            }
            "--readonly" => { cfg.readonly = true; i += 1; }
            "--debug" => { cfg.debug = true; i += 1; }
            "--max-chars" => { let v = next(&mut i, "--max-chars requires N")?; cfg.max_chars = parse_num_flag("--max-chars", &v)?; }
            "--max-total-chars" => { let v = next(&mut i, "--max-total-chars requires N")?; cfg.max_total_chars = parse_num_flag("--max-total-chars", &v)?; }
            "--exec-allow" => { let v = next(&mut i, "--exec-allow requires a rule")?; push_csv(&mut cfg.exec_allow, &v); }
            "--exec-deny" => { let v = next(&mut i, "--exec-deny requires a rule")?; push_csv(&mut cfg.exec_deny, &v); }
            "--allow-origin" => cfg.allowed_origins.push(next(&mut i, "--allow-origin requires an origin")?),
            "--rate-limit" => { let v = next(&mut i, "--rate-limit requires rpm")?; cfg.rate_limit_rpm = parse_num_flag("--rate-limit", &v)?; }
            "--max-concurrent" => { let v = next(&mut i, "--max-concurrent requires N")?; cfg.max_concurrent = parse_num_flag("--max-concurrent", &v)?; }
            "--store" => cfg.store_path = Some(PathBuf::from(next(&mut i, "--store requires a file path")?)),
            "--no-repl" => { cfg.no_repl = true; i += 1; }
            other => return Err(ApiError::usage(format!("unknown mcp option '{}'", other))),
        }
    }
    if let Some(raw_dcwd) = cfg.default_cwd.take() {
        let cand = if raw_dcwd.is_absolute() { raw_dcwd } else { cfg.root.join(&raw_dcwd) };
        let user_cfg = crate::sandbox::load_user_sandbox_config();
        let policy = crate::sandbox::SandboxPolicy::from_root(cfg.root.clone(), &user_cfg);
        let validated = policy.validate(&cand)?;
        if !validated.is_dir() {
            return Err(ApiError::not_found(format!("--default-cwd directory not found: {}", validated.display())));
        }
        cfg.default_cwd = Some(validated);
    }
    Ok(cfg)
}

#[cfg(not(feature = "mcp-http"))]
fn run_mcp_clients_cli(_args: &[String]) -> i32 {
    eprintln!("error: [USAGE_ERROR] `hush mcp clients` requires the full HTTP edition (built with --features mcp-http)");
    2
}

#[cfg(feature = "mcp-http")]
fn run_mcp_clients_cli(args: &[String]) -> i32 {
    use crate::mcp::store::{default_mcp_store_path, McpClientStore};
    let (mut store_path, mut pos, mut i) = (None, Vec::new(), 0);
    while i < args.len() {
        if args[i] == "--store" { if let Some(p) = args.get(i + 1) { store_path = Some(PathBuf::from(p)); i += 2; continue; } }
        pos.push(args[i].as_str());
        i += 1;
    }
    let store = match store_path.map(Ok).unwrap_or_else(default_mcp_store_path).and_then(|p| McpClientStore::load_or_create(&p)) {
        Ok(s) => s,
        Err(e) => { eprintln!("error: {}", e); return 1; }
    };
    match pos.first().copied().unwrap_or("list") {
        "list" => { println!("{}", http_impl::format_client_list(&store, true)); 0 }
        "revoke" | "delete" => match pos.get(1).copied() {
            None => { eprintln!("usage: hush mcp clients revoke <client_id|all>"); 2 }
            Some(target) => match http_impl::revoke_client_target(&store, target) {
                Ok(m) => { println!("{}", m); 0 }
                Err(m) => { eprintln!("{}", m); 1 }
            },
        },
        other => { eprintln!("unknown subcommand '{}' (expected list, revoke <id|all>)", other); 2 }
    }
}

fn build_tool_runtime(cfg: &McpServerConfig, audit: Arc<McpAuditLogger>) -> Arc<McpToolRuntime> {
    Arc::new(
        McpToolRuntime::new(
            cfg.root.clone(),
            cfg.default_cwd.clone(),
            cfg.readonly,
            Arc::new(McpExecPolicy::load_with_workspace(&cfg.root, cfg.exec_allow.clone(), cfg.exec_deny.clone())),
            cfg.history_dir.clone(),
            audit,
        )
        .with_budgets(cfg.max_chars, cfg.max_total_chars)
        .with_debug(cfg.debug),
    )
}

const ROOTS_SYNC_ID: &str = "hush-roots-sync";

fn rpc_ok(id: Value, result: Value) -> Value { json!({ "jsonrpc": "2.0", "id": id, "result": result }) }
fn rpc_err(id: Value, code: i32, msg: impl Into<String>) -> Value { json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg.into() } }) }
fn rpc_progress(tok: &Value, step: u64) -> Value { json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": { "progressToken": tok, "progress": step, "message": "running" } }) }
fn id_key(v: &Value) -> String { match v { Value::String(s) => s.clone(), Value::Number(n) => n.to_string(), o => o.to_string() } }
fn scoped_inflight_key(principal: Option<&AuthPrincipal>, session_id: Option<&str>, req_id: &str) -> String {
    let sid = session_id.filter(|s| !s.is_empty() && *s != "stdio");
    match (principal, sid) {
        (Some(p), Some(s)) => format!("{}:{}:{}", p.client_id, s, req_id),
        (Some(p), None) => format!("{}:{}", p.client_id, req_id),
        (None, Some(s)) => format!("s:{}:{}", s, req_id),
        (None, None) => req_id.to_string(),
    }
}

// ============================================================================
// Stdio JSON-RPC Transport
// ============================================================================

pub fn run_stdio_server(cfg: McpServerConfig) -> Result<(), ApiError> {
    let runtime = build_tool_runtime(&cfg, Arc::new(McpAuditLogger::stderr()));
    let (stdin, stdout) = (io::stdin(), Arc::new(Mutex::new(io::stdout())));
    let inflight: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut client_supports_roots = false;

    let pool_size = cfg.max_concurrent.clamp(1, 16);
    let (tx, rx) = std::sync::mpsc::channel::<Value>();
    let rx = Arc::new(Mutex::new(rx));
    let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::with_capacity(pool_size);
    for idx in 0..pool_size {
        let (rt, inf, out, rx_c) = (runtime.clone(), inflight.clone(), stdout.clone(), rx.clone());
        let handle = std::thread::Builder::new()
            .name(format!("hush-stdio-{}", idx))
            .stack_size(8 * 1024 * 1024)
            .spawn(move || loop {
                let next_req = rx_c.lock().unwrap_or_else(|e| e.into_inner()).recv();
                let Ok(req) = next_req else { break };
                if let Some(resp) = handle_jsonrpc_request_with_session(&rt, &req, None, "stdio", Some("stdio"), Some(&inf), Some(&out)) {
                    write_jsonrpc_line(&out, &resp);
                }
            })
            .map_err(|e| ApiError::internal(format!("failed to spawn stdio worker: {}", e)))?;
        workers.push(handle);
    }

    for line_res in BufReader::new(stdin.lock()).lines() {
        let Ok(line) = line_res else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() { continue; }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => { write_jsonrpc_line(&stdout, &rpc_err(Value::Null, -32700, format!("parse error: {}", e))); continue; }
        };
        // Handle client response to our `roots/list` request (standard MCP roots protocol).
        if req.get("method").is_none() && req.get("id").and_then(|v| v.as_str()) == Some(ROOTS_SYNC_ID) {
            if let Some(uri) = req.pointer("/result/roots/0/uri").and_then(|v| v.as_str()) {
                let _ = runtime.set_session_cwd_from_file_uri("stdio", uri);
            }
            continue;
        }
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        if method == "initialize" {
            client_supports_roots = req.pointer("/params/capabilities/roots").is_some_and(|v| !v.is_null() && *v != Value::Bool(false));
        } else if matches!(method, "notifications/initialized" | "notifications/roots/list_changed") && client_supports_roots {
            write_jsonrpc_line(&stdout, &json!({ "jsonrpc": "2.0", "id": ROOTS_SYNC_ID, "method": "roots/list" }));
            continue;
        }
        if method == "notifications/cancelled" {
            if let Some(k) = req.get("params").and_then(|p| p.get("requestId")).map(id_key) {
                if let Some(f) = inflight.lock().unwrap_or_else(|e| e.into_inner()).get(&k) { f.store(true, Ordering::SeqCst); }
            }
            continue;
        }
        // Pre-register inflight cancel flag BEFORE dispatching to worker so rapid cancel notifications never race!
        if method == "tools/call" {
            if let Some(id) = req.get("id") {
                inflight.lock().unwrap_or_else(|e| e.into_inner()).insert(id_key(id), Arc::new(AtomicBool::new(false)));
            }
        }
        if tx.send(req).is_err() { break; }
    }
    drop(tx);
    for h in workers { let _ = h.join(); }
    Ok(())
}

fn write_jsonrpc_line(stdout: &Arc<Mutex<io::Stdout>>, val: &Value) {
    if let (Ok(mut out), Ok(s)) = (stdout.lock(), serde_json::to_string(val)) {
        let _ = writeln!(out, "{}", s);
        let _ = out.flush();
    }
}

pub fn handle_jsonrpc_request(
    runtime: &McpToolRuntime, req: &Value, principal: Option<&AuthPrincipal>, client_ip: &str,
    inflight: Option<&Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>>, stdio_out: Option<&Arc<Mutex<io::Stdout>>>,
) -> Option<Value> {
    handle_jsonrpc_request_with_session(runtime, req, principal, client_ip, None, inflight, stdio_out)
}

pub fn handle_jsonrpc_request_with_session(
    runtime: &McpToolRuntime, req: &Value, principal: Option<&AuthPrincipal>, client_ip: &str, session_id: Option<&str>,
    inflight: Option<&Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>>, stdio_out: Option<&Arc<Mutex<io::Stdout>>>,
) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = req.get("params");

    match method {
        "initialize" => {
            if session_id.is_none() {
                runtime.rotate_stdio_session();
            }
            id.map(|r| rpc_ok(r, runtime.server_info()))
        }
        "notifications/initialized" | "notifications/cancelled" | "notifications/roots/list_changed" => None,
        "ping" => id.map(|r| rpc_ok(r, json!({}))),
        "tools/list" => id.map(|r| rpc_ok(r, runtime.list_tools(principal))),
        "tools/call" => {
            let req_id = id?;
            let tool_name = params.and_then(|p| p.get("name")).and_then(|v| v.as_str()).unwrap_or("");
            let empty_obj = json!({});
            let tool_args = params.and_then(|p| p.get("arguments")).unwrap_or(&empty_obj);
            let key = scoped_inflight_key(principal, session_id, &id_key(&req_id));
            let cancel = inflight.map(|m| {
                m.lock().unwrap_or_else(|e| e.into_inner()).entry(key.clone()).or_insert_with(|| Arc::new(AtomicBool::new(false))).clone()
            }).unwrap_or_else(|| Arc::new(AtomicBool::new(false)));

            let stop_hb = Arc::new((Mutex::new(false), Condvar::new()));
            let hb_handle = params.and_then(|p| p.get("_meta")).and_then(|m| m.get("progressToken")).cloned().zip(stdio_out).map(|(tok, out_arc)| {
                let (sp, out_c) = (stop_hb.clone(), out_arc.clone());
                std::thread::spawn(move || {
                    let (lock, cvar) = &*sp;
                    let (mut step, mut stopped) = (1u64, lock.lock().unwrap_or_else(|e| e.into_inner()));
                    while !*stopped {
                        stopped = cvar.wait_timeout(stopped, Duration::from_secs(5)).unwrap_or_else(|e| e.into_inner()).0;
                        if *stopped { break; }
                        write_jsonrpc_line(&out_c, &rpc_progress(&tok, step));
                        step += 1;
                    }
                })
            });

            let result = runtime.call_tool_with_session(tool_name, tool_args, principal, client_ip, session_id, Some(cancel));
            { let (l, c) = &*stop_hb; *l.lock().unwrap_or_else(|e| e.into_inner()) = true; c.notify_all(); }
            if let Some(h) = hb_handle { let _ = h.join(); }
            if let Some(m) = inflight { m.lock().unwrap_or_else(|e| e.into_inner()).remove(&key); }
            Some(rpc_ok(req_id, result))
        }
        other => id.map(|r| rpc_err(r, -32601, format!("method not found: {}", other))),
    }
}

// ============================================================================
// Streamable HTTP Transport + OAuth 2.1 + Rate Limit + REPL
// ============================================================================

#[cfg(feature = "mcp-http")]
pub use http_impl::*;

#[cfg(feature = "mcp-http")]
mod http_impl {
    use super::*;
    use crate::mcp::audit::McpAuditEvent;
    use crate::mcp::handshake::{is_wait_handshake_alias, McpHandshakeManager, DEFAULT_HANDSHAKE_MAX_FAILURES};
    use crate::mcp::oauth::{extract_url_host, McpOAuthServer, SCOPE_EXEC, SCOPE_WRITE};
    use crate::mcp::store::{default_mcp_store_path, McpClientStore};
    use axum::extract::{ConnectInfo, Form, Query, State};
    use axum::http::{Extensions, HeaderMap, HeaderName, HeaderValue, StatusCode};
    use axum::response::{Html, IntoResponse, Redirect, Response};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::fs::File;
    use std::net::ToSocketAddrs;
    use std::time::Instant;
    use tokio::sync::Semaphore;

pub struct RateLimiter { rpm: u32, buckets: Mutex<HashMap<String, (Instant, u32)>> }

impl RateLimiter {
    fn new(rpm: u32) -> Self { Self { rpm, buckets: Mutex::new(HashMap::new()) } }
    fn allow(&self, ip: &str) -> bool {
        if self.rpm == 0 { return true; }
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if map.len() > 256 { map.retain(|_, (ts, _)| now.duration_since(*ts) < Duration::from_secs(60)); }
        let entry = map.entry(ip.to_string()).or_insert((now, 0));
        if now.duration_since(entry.0) >= Duration::from_secs(60) { *entry = (now, 1); return true; }
        if entry.1 >= self.rpm { return false; }
        entry.1 += 1;
        true
    }
}

pub struct HttpAppState {
    pub runtime: Arc<McpToolRuntime>,
    pub oauth: Option<Arc<McpOAuthServer>>,
    pub handshake: Arc<McpHandshakeManager>,
    pub store: Arc<McpClientStore>,
    pub audit: Arc<McpAuditLogger>,
    pub sessions: Mutex<HashMap<String, Option<String>>>, // session_id -> owner client_id
    pub inflight: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    pub allowed_origins: Vec<String>,
    pub trust_reverse_proxy: bool,
    pub rate_limiter: RateLimiter,
    pub concurrency: Arc<Semaphore>,
}

pub fn build_http_router(state: Arc<HttpAppState>) -> Router {
    Router::new()
        .route("/.well-known/oauth-protected-resource", get(well_known_prm))
        .route("/.well-known/oauth-authorization-server", get(well_known_asm))
        .route("/oauth/register", post(oauth_register))
        .route("/oauth/authorize", get(oauth_authorize_get).post(oauth_authorize_post))
        .route("/oauth/token", post(oauth_token))
        .route("/mcp", post(mcp_post).get(mcp_get).delete(mcp_delete))
        .route("/healthz", get(|| async { Json(json!({"ok": true})) }))
        .with_state(state)
}

pub fn create_http_state(cfg: &McpServerConfig, audit: Arc<McpAuditLogger>) -> Result<Arc<HttpAppState>, ApiError> {
    let store_path = cfg.store_path.clone().map(Ok).unwrap_or_else(default_mcp_store_path)?;
    let store = Arc::new(McpClientStore::load_or_create(&store_path)?);
    let handshake = Arc::new(McpHandshakeManager::new(Duration::from_secs(cfg.handshake_ttl_secs), DEFAULT_HANDSHAKE_MAX_FAILURES, audit.clone()));
    let runtime = build_tool_runtime(cfg, audit.clone());
    let oauth = cfg.oauth_enabled.then(|| {
        let pub_url = cfg.public_url.clone().unwrap_or_else(|| {
            format!("{}://{}", if cfg.tls_cert.is_some() { "https" } else { "http" }, cfg.http_addr.as_deref().unwrap_or("127.0.0.1:8787"))
        });
        Arc::new(McpOAuthServer::new(
            pub_url, cfg.root.display().to_string(), store.clone(), handshake.clone(), audit.clone(),
            cfg.external_issuer.clone(), cfg.external_jwks_url.clone(), cfg.external_audience.clone(),
            cfg.allowed_subs.clone(), cfg.readonly,
        ))
    });
    if cfg.oauth_enabled && !cfg.no_initial_handshake {
        let (key, ttl) = handshake.open_window();
        eprintln!("[hush mcp] Pairing window OPEN ({}s). One-time Handshake Key: {}", ttl.as_secs(), key);
    }
    Ok(Arc::new(HttpAppState {
        runtime, oauth, handshake, store, audit,
        sessions: Mutex::new(HashMap::new()),
        inflight: Arc::new(Mutex::new(HashMap::new())),
        allowed_origins: cfg.allowed_origins.clone(),
        trust_reverse_proxy: cfg.trust_reverse_proxy,
        rate_limiter: RateLimiter::new(cfg.rate_limit_rpm),
        concurrency: Arc::new(Semaphore::new(cfg.max_concurrent.max(1))),
    }))
}

pub async fn run_http_server(cfg: McpServerConfig) -> Result<(), ApiError> {
    let state = create_http_state(&cfg, Arc::new(McpAuditLogger::stderr()))?;
    let app = build_http_router(state.clone());
    if !cfg.no_repl {
        let s = state.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(io::stdin().lock()).lines().map_while(Result::ok) {
                let out = handle_repl_command(&s, &line);
                if !out.is_empty() { eprintln!("{}", out); }
            }
        });
    }
    let addr_str = cfg.http_addr.as_deref().unwrap_or("127.0.0.1:8787");
    let sock_addr: SocketAddr = addr_str.parse().ok()
        .or_else(|| addr_str.to_socket_addrs().ok().and_then(|mut it| it.next()))
        .ok_or_else(|| ApiError::usage(format!("invalid --http address '{}'", addr_str)))?;
    eprintln!("[hush mcp] Streamable HTTP listening on {}", sock_addr);
    if let (Some(cert), Some(key)) = (&cfg.tls_cert, &cfg.tls_key) {
        serve_tls(sock_addr, cert, key, app).await
    } else {
        let listener = tokio::net::TcpListener::bind(sock_addr).await.map_err(|e| ApiError::internal(format!("bind {}: {}", sock_addr, e)))?;
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.map_err(|e| ApiError::internal(format!("http server error: {}", e)))
    }
}

async fn serve_tls(addr: SocketAddr, cert_path: &str, key_path: &str, app: Router) -> Result<(), ApiError> {
    use hyper_util::{rt::{TokioExecutor, TokioIo}, server::conn::auto::Builder as AutoBuilder};
    use tokio_rustls::TlsAcceptor;
    use tower::ServiceExt;

    let certs: Vec<_> = rustls_pemfile::certs(&mut BufReader::new(File::open(cert_path).map_err(|e| ApiError::internal(format!("open tls cert: {}", e)))?))
        .collect::<Result<_, _>>().map_err(|e| ApiError::internal(format!("parse tls cert: {}", e)))?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(File::open(key_path).map_err(|e| ApiError::internal(format!("open tls key: {}", e)))?))
        .map_err(|e| ApiError::internal(format!("parse tls key: {}", e)))?
        .ok_or_else(|| ApiError::internal("no private key found in --tls-key"))?;
    #[allow(deprecated)]
    let tls_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions().map_err(|e| ApiError::internal(e.to_string()))?
        .with_no_client_auth().with_single_cert(certs, key).map_err(|e| ApiError::internal(e.to_string()))?;
    let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));
    let listener = tokio::net::TcpListener::bind(addr).await.map_err(|e| ApiError::internal(format!("bind {}: {}", addr, e)))?;
    loop {
        let (stream, peer) = listener.accept().await.map_err(|e| ApiError::internal(format!("accept: {}", e)))?;
        let (acc, app) = (acceptor.clone(), app.clone());
        tokio::spawn(async move {
            if let Ok(tls_stream) = acc.accept(stream).await {
                let svc = hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
                    req.extensions_mut().insert(ConnectInfo(peer));
                    let app = app.clone();
                    async move { app.oneshot(req).await }
                });
                let _ = AutoBuilder::new(TokioExecutor::new()).serve_connection(TokioIo::new(tls_stream), svc).await;
            }
        });
    }
}

pub fn handle_repl_command(state: &HttpAppState, line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() { return String::new(); }
    if is_wait_handshake_alias(trimmed) {
        let (key, ttl) = state.handshake.open_window();
        return format!("Pairing window OPEN ({}s). One-time Handshake Key: {}", ttl.as_secs(), key);
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    match parts[0].to_ascii_lowercase().as_str() {
        "cancel" => if state.handshake.cancel() { "Pairing window canceled." } else { "Pairing window was already closed." }.into(),
        "status" => {
            let (st, count) = (state.handshake.status(), state.store.list_clients().len());
            if st.open { format!("Pairing window: OPEN ({}s remaining, failures={}/{}); authorized clients: {}", st.remaining_secs, st.failures, st.max_failures, count) }
            else { format!("Pairing window: CLOSED; authorized clients: {}", count) }
        }
        "clients" | "list" => format_client_list(&state.store, false),
        "revoke" | "delete" => match parts.get(1).copied() {
            Some(target) => revoke_client_target(&state.store, target).unwrap_or_else(|e| e),
            None => "usage: revoke <client_id|all>".into(),
        },
        "help" => "Commands: wait handshake | cancel | status | clients | revoke <id|all> | help".into(),
        other => format!("Unknown command '{}'. Type 'help' for commands.", other),
    }
}

// ============================================================================
// Axum Guards & Handlers
// ============================================================================

fn extract_client_ip(headers: &HeaderMap, extensions: &Extensions, trust_reverse_proxy: bool) -> String {
    if trust_reverse_proxy {
        // Rightmost X-Forwarded-For entry is appended by the trusted proxy (prevents client spoofing!).
        if let Some(ip) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
            .and_then(|xff| xff.rsplit(',').map(str::trim).find(|s| !s.is_empty()))
        {
            return ip.to_string();
        }
    }
    extensions.get::<ConnectInfo<SocketAddr>>().map(|ConnectInfo(a)| a.ip().to_string()).unwrap_or_else(|| "127.0.0.1".into())
}

fn check_origin(state: &HttpAppState, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) else { return true };
    let lower = origin.trim().to_ascii_lowercase();
    if let Some((_, host)) = extract_url_host(&lower) {
        if matches!(host, "localhost" | "127.0.0.1" | "::1") { return true; }
    }
    state.oauth.as_ref().is_some_and(|o| lower == o.public_url.to_ascii_lowercase())
        || state.allowed_origins.iter().any(|o| o.trim().eq_ignore_ascii_case(&lower))
}

pub(super) fn format_client_list(store: &McpClientStore, tab_style: bool) -> String {
    let clients = store.list_clients();
    if clients.is_empty() { return if tab_style { "No authorized MCP clients." } else { "No authorized clients." }.into(); }
    clients.iter().map(|c| {
        if tab_style { format!("{}\t{}\tscopes=[{}]\tauthorized_at={}", c.client_id, c.client_name, c.scopes.join(","), c.authorized_at) }
        else { format!("{} ({}) scopes=[{}]", c.client_id, c.client_name, c.scopes.join(",")) }
    }).collect::<Vec<_>>().join("\n")
}

pub(super) fn revoke_client_target(store: &McpClientStore, target: &str) -> Result<String, String> {
    if target == "all" {
        store.revoke_all().map(|n| format!("Revoked {} client(s).", n)).map_err(|e| format!("error: {}", e))
    } else {
        match store.revoke_client(target) {
            Ok(true) => Ok(format!("Revoked client {}.", target)),
            Ok(false) => Err(format!("Client '{}' not found.", target)),
            Err(e) => Err(format!("error: {}", e)),
        }
    }
}

fn guard_preflight(state: &HttpAppState, headers: &HeaderMap, ext: &Extensions, json_err: bool, log_origin: bool) -> Result<String, Response> {
    let ip = extract_client_ip(headers, ext, state.trust_reverse_proxy);
    if !check_origin(state, headers) {
        if log_origin {
            state.audit.log(McpAuditEvent { event: "origin_rejected".into(), client_ip: ip, denied_reason: "disallowed Origin header".into(), ..Default::default() });
        }
        return Err(if json_err { (StatusCode::FORBIDDEN, Json(json!({"error":"invalid_origin"}))).into_response() } else { (StatusCode::FORBIDDEN, "disallowed Origin").into_response() });
    }
    if !state.rate_limiter.allow(&ip) {
        return Err(if json_err { (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error":"rate_limited"}))).into_response() } else { (StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded").into_response() });
    }
    Ok(ip)
}

fn require_oauth(state: &HttpAppState) -> Result<&Arc<McpOAuthServer>, Response> {
    state.oauth.as_ref().ok_or_else(|| (StatusCode::NOT_FOUND, "OAuth not enabled").into_response())
}

fn with_www_auth(mut resp: Response, header_val: &str) -> Response {
    if let Ok(v) = HeaderValue::from_str(header_val) { resp.headers_mut().insert(HeaderName::from_static("www-authenticate"), v); }
    resp
}

fn with_session_header(mut resp: Response, sid: Option<String>) -> Response {
    if let Some(Ok(v)) = sid.map(|s| HeaderValue::from_str(&s)) {
        resp.headers_mut().insert(HeaderName::from_static("mcp-session-id"), v);
    }
    resp
}

fn authenticate_request(state: &HttpAppState, headers: &HeaderMap) -> Result<Option<AuthPrincipal>, Response> {
    let Some(oauth) = &state.oauth else { return Ok(None) };
    let auth_hdr = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
    let make_unauth = |code: &str, desc: &str| {
        let r = (StatusCode::UNAUTHORIZED, Json(json!({"error": code, "error_description": desc}))).into_response();
        with_www_auth(r, &oauth.www_authenticate_header(Some("invalid_token"), Some(desc)))
    };
    let Some(token) = auth_hdr.strip_prefix("Bearer ").or_else(|| auth_hdr.strip_prefix("bearer ")) else {
        return Err(make_unauth("unauthorized", "missing Bearer token"));
    };
    oauth.verify_bearer_token(token.trim()).map(Some).map_err(|reason| make_unauth("invalid_token", &reason))
}

async fn well_known_prm(State(s): State<Arc<HttpAppState>>) -> Response {
    require_oauth(&s).map(|o| Json(o.protected_resource_metadata()).into_response()).unwrap_or_else(|r| r)
}
async fn well_known_asm(State(s): State<Arc<HttpAppState>>) -> Response {
    require_oauth(&s).map(|o| Json(o.authorization_server_metadata()).into_response()).unwrap_or_else(|r| r)
}

async fn oauth_register(State(s): State<Arc<HttpAppState>>, h: HeaderMap, ext: Extensions, Json(body): Json<Value>) -> Response {
    if let Err(r) = guard_preflight(&s, &h, &ext, true, false) { return r; }
    let oauth = match require_oauth(&s) { Ok(o) => o, Err(r) => return r };
    match oauth.register_client(&body) {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err((c, e)) => (StatusCode::from_u16(c).unwrap_or(StatusCode::BAD_REQUEST), Json(e)).into_response(),
    }
}

async fn oauth_authorize_get(State(s): State<Arc<HttpAppState>>, h: HeaderMap, ext: Extensions, Query(params): Query<HashMap<String, String>>) -> Response {
    if let Err(r) = guard_preflight(&s, &h, &ext, false, false) { return r; }
    let oauth = match require_oauth(&s) { Ok(o) => o, Err(r) => return r };
    match oauth.render_authorize_page(&params) {
        Ok(html) => Html(html).into_response(),
        Err((c, m)) => (StatusCode::from_u16(c).unwrap_or(StatusCode::BAD_REQUEST), m).into_response(),
    }
}

async fn oauth_authorize_post(State(s): State<Arc<HttpAppState>>, h: HeaderMap, ext: Extensions, Form(form): Form<HashMap<String, String>>) -> Response {
    let ip = match guard_preflight(&s, &h, &ext, false, false) { Ok(ip) => ip, Err(r) => return r };
    let oauth = match require_oauth(&s) { Ok(o) => o, Err(r) => return r };
    match oauth.handle_authorize_post(&form, &ip) {
        Ok(redir) => Redirect::to(&redir).into_response(),
        Err((c, msg, is_html)) => {
            let st = StatusCode::from_u16(c).unwrap_or(StatusCode::FORBIDDEN);
            if is_html { (st, Html(msg)).into_response() } else { (st, msg).into_response() }
        }
    }
}

async fn oauth_token(State(s): State<Arc<HttpAppState>>, h: HeaderMap, ext: Extensions, Form(form): Form<HashMap<String, String>>) -> Response {
    let ip = match guard_preflight(&s, &h, &ext, true, false) { Ok(ip) => ip, Err(r) => return r };
    let oauth = match require_oauth(&s) { Ok(o) => o, Err(r) => return r };
    match oauth.handle_token(&form, &ip) {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err((c, e)) => (StatusCode::from_u16(c).unwrap_or(StatusCode::BAD_REQUEST), Json(e)).into_response(),
    }
}

struct CancelOnDrop { key: String, flag: Arc<AtomicBool>, inflight: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>, completed: bool }
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if !self.completed { self.flag.store(true, Ordering::SeqCst); }
        self.inflight.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
    }
}

async fn mcp_post(State(state): State<Arc<HttpAppState>>, headers: HeaderMap, extensions: Extensions, Json(req): Json<Value>) -> Response {
    let ip = match guard_preflight(&state, &headers, &extensions, false, true) { Ok(ip) => ip, Err(r) => return r };
    let principal = match authenticate_request(&state, &headers) { Ok(p) => p, Err(r) => return r };
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let owner_cid = principal.as_ref().map(|p| p.client_id.clone());
    let mut session_id = headers.get("mcp-session-id").and_then(|v| v.to_str().ok()).map(str::to_string);

    if method == "initialize" {
        let mut raw = [0u8; 16];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut raw);
        let sid = hex::encode(raw);
        let mut sess = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if sess.len() >= 4096 { sess.clear(); }
        sess.insert(sid.clone(), owner_cid);
        if let Some(init_cwd) = headers.get("x-hush-cwd").and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()) {
            let _ = state.runtime.set_session_cwd(&sid, init_cwd);
        }
        session_id = Some(sid);
    } else if let Some(sid) = &session_id {
        let sess = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        match sess.get(sid) {
            Some(stored_owner) if stored_owner.is_none() || *stored_owner == owner_cid => {}
            _ => return (StatusCode::NOT_FOUND, "unknown Mcp-Session-Id").into_response(),
        }
    }

    if method == "notifications/cancelled" {
        if let Some(raw_id) = req.get("params").and_then(|p| p.get("requestId")).map(id_key) {
            let scoped = scoped_inflight_key(principal.as_ref(), session_id.as_deref(), &raw_id);
            let map = state.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(flag) = map.get(&scoped).or_else(|| map.get(&raw_id)) {
                flag.store(true, Ordering::SeqCst);
            }
        }
        return StatusCode::ACCEPTED.into_response();
    }

    // Fast-path lightweight JSON-RPC methods without consuming concurrency permit or blocking thread!
    if matches!(method, "initialize" | "ping" | "tools/list" | "notifications/initialized" | "notifications/roots/list_changed") {
        let resp = match handle_jsonrpc_request_with_session(&state.runtime, &req, principal.as_ref(), &ip, session_id.as_deref(), None, None) {
            Some(v) => (StatusCode::OK, Json(v)).into_response(),
            None => StatusCode::ACCEPTED.into_response(),
        };
        return with_session_header(resp, session_id);
    }

    if method == "tools/call" {
        if let (Some(oauth), Some(p)) = (&state.oauth, &principal) {
            let params = req.get("params");
            let tool_name = params.and_then(|x| x.get("name")).and_then(|v| v.as_str()).unwrap_or("");
            let empty_obj = json!({});
            let tool_args = params.and_then(|x| x.get("arguments")).unwrap_or(&empty_obj);
            let required = state.runtime.required_scope_for_call(tool_name, tool_args);
            let allowed = match required { SCOPE_WRITE => p.can_write(), SCOPE_EXEC => p.can_exec(), _ => p.can_read() };
            if !allowed {
                let desc = format!("tool '{}' requires scope '{}'", tool_name, required);
                state.audit.log(McpAuditEvent { event: "mcp_scope_denied".into(), client_id: p.client_id.clone(), client_ip: ip, tool: tool_name.into(), denied_reason: desc.clone(), ..Default::default() });
                let resp = (StatusCode::FORBIDDEN, Json(json!({ "error": "insufficient_scope", "required_scope": required, "error_description": desc }))).into_response();
                return with_www_auth(resp, &oauth.www_authenticate_insufficient_scope(required, &desc));
            }
        }
    }

    let Ok(permit) = state.concurrency.clone().try_acquire_owned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "too many concurrent requests").into_response();
    };
    let wants_sse = headers.get("accept").and_then(|v| v.to_str().ok()).is_some_and(|s| s.to_ascii_lowercase().contains("text/event-stream"));

    if method == "tools/call" && wants_sse {
        if let Some(req_id) = req.get("id").cloned() {
            use axum::response::sse::{Event, KeepAlive, Sse};
            use futures_util::stream;
            use std::convert::Infallible;

            let params = req.get("params");
            let tool_name = params.and_then(|p| p.get("name")).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let tool_args = params.and_then(|p| p.get("arguments")).cloned().unwrap_or_else(|| json!({}));
            let progress_token = params.and_then(|p| p.get("_meta")).and_then(|m| m.get("progressToken")).cloned();
            let key = scoped_inflight_key(principal.as_ref(), session_id.as_deref(), &id_key(&req_id));
            let cancel = Arc::new(AtomicBool::new(false));
            state.inflight.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone(), cancel.clone());
            let guard = CancelOnDrop { key, flag: cancel.clone(), inflight: state.inflight.clone(), completed: false };

            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(16);
            let (runtime, p_clone, ip_clone, sid_clone) = (state.runtime.clone(), principal.clone(), ip.clone(), session_id.clone());
            tokio::spawn(async move {
                let _permit = permit;
                let tx_hb = tx.clone();
                let hb = progress_token.map(|tok| tokio::spawn(async move {
                    let mut iv = tokio::time::interval(Duration::from_secs(5));
                    iv.tick().await;
                    let mut step = 1u64;
                    loop {
                        iv.tick().await;
                        if tx_hb.send(Ok(Event::default().event("message").data(rpc_progress(&tok, step).to_string()))).await.is_err() { break; }
                        step += 1;
                    }
                }));
                let res = tokio::task::spawn_blocking(move || runtime.call_tool_with_session(&tool_name, &tool_args, p_clone.as_ref(), &ip_clone, sid_clone.as_deref(), Some(cancel))).await;
                if let Some(h) = hb { h.abort(); }
                if let Ok(res_val) = res {
                    let _ = tx.send(Ok(Event::default().event("message").data(rpc_ok(req_id, res_val).to_string()))).await;
                }
            });
            let sse_stream = stream::unfold((rx, Some(guard)), |(mut rx, mut g)| async move {
                match rx.recv().await {
                    Some(ev) => Some((ev, (rx, g))),
                    None => { if let Some(ref mut guard) = g { guard.completed = true; } None }
                }
            });
            return with_session_header(Sse::new(sse_stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))).into_response(), session_id);
        }
    }

    let mut cancel_guard = (method == "tools/call").then(|| req.get("id").map(|req_id| {
        let key = scoped_inflight_key(principal.as_ref(), session_id.as_deref(), &id_key(req_id));
        let cancel = Arc::new(AtomicBool::new(false));
        state.inflight.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone(), cancel.clone());
        CancelOnDrop { key, flag: cancel, inflight: state.inflight.clone(), completed: false }
    })).flatten();

    let (runtime, inflight, sid_clone) = (state.runtime.clone(), state.inflight.clone(), session_id.clone());
    let resp_opt = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        handle_jsonrpc_request_with_session(&runtime, &req, principal.as_ref(), &ip, sid_clone.as_deref(), Some(&inflight), None)
    }).await.ok().flatten();
    if let Some(ref mut g) = cancel_guard { g.completed = true; }
    let resp = match resp_opt { Some(v) => (StatusCode::OK, Json(v)).into_response(), None => StatusCode::ACCEPTED.into_response() };
    with_session_header(resp, session_id)
}

async fn mcp_get(State(s): State<Arc<HttpAppState>>, h: HeaderMap, ext: Extensions) -> Response {
    if let Err(r) = guard_preflight(&s, &h, &ext, false, false) { return r; }
    if let Err(r) = authenticate_request(&s, &h) { return r; }
    use axum::response::sse::{Event, KeepAlive, Sse};
    use futures_util::{stream, StreamExt};
    let s_init = stream::once(async { Ok::<Event, std::convert::Infallible>(Event::default().comment("connected")) });
    Sse::new(s_init.chain(stream::pending())).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))).into_response()
}

async fn mcp_delete(State(s): State<Arc<HttpAppState>>, h: HeaderMap, ext: Extensions) -> Response {
    if let Err(r) = guard_preflight(&s, &h, &ext, false, false) { return r; }
    let principal = match authenticate_request(&s, &h) { Ok(p) => p, Err(r) => return r };
    let owner_cid = principal.as_ref().map(|p| p.client_id.clone());
    if let Some(sid) = h.get("mcp-session-id").and_then(|v| v.to_str().ok()) {
        let mut sess = s.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if sess.get(sid).is_some_and(|o| o.is_none() || *o == owner_cid) {
            sess.remove(sid);
            s.runtime.clear_session(sid);
        }
    }
    StatusCode::NO_CONTENT.into_response()
}
}
