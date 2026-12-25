pub mod audit;
pub mod handshake;
pub mod oauth;
pub mod store;
pub mod tools;

use crate::error::ApiError;
use crate::mcp::audit::{McpAuditEvent, McpAuditLogger};
use crate::mcp::handshake::{
    is_wait_handshake_alias, McpHandshakeManager, DEFAULT_HANDSHAKE_MAX_FAILURES,
    DEFAULT_HANDSHAKE_TTL,
};
use crate::mcp::oauth::{AuthPrincipal, McpOAuthServer};
use crate::mcp::store::{default_mcp_store_path, McpClientStore};
use crate::mcp::tools::McpToolRuntime;
use crate::sandbox::{resolve_real_path, McpExecPolicy};
use crate::types::ExecContext;
use axum::extract::{ConnectInfo, Form, Query, State};
use axum::http::{Extensions, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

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
    pub exec_allow: Vec<String>,
    pub exec_deny: Vec<String>,
    pub allowed_origins: Vec<String>,
    pub rate_limit_rpm: u32,
    pub max_concurrent: usize,
    pub store_path: Option<PathBuf>,
    pub history_dir: String,
    pub no_repl: bool,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            http_addr: None,
            public_url: None,
            tls_cert: None,
            tls_key: None,
            trust_reverse_proxy: false,
            oauth_enabled: false,
            external_issuer: None,
            external_jwks_url: None,
            external_audience: None,
            allowed_subs: Vec::new(),
            no_initial_handshake: false,
            handshake_ttl_secs: DEFAULT_HANDSHAKE_TTL.as_secs(),
            root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            readonly: false,
            exec_allow: Vec::new(),
            exec_deny: Vec::new(),
            allowed_origins: Vec::new(),
            rate_limit_rpm: 120,
            max_concurrent: 16,
            store_path: None,
            history_dir: String::new(),
            no_repl: false,
        }
    }
}

/// Validate startup security guardrails before binding an HTTP listener.
pub fn validate_http_startup_guardrails(cfg: &McpServerConfig) -> Result<(), ApiError> {
    let Some(addr_str) = &cfg.http_addr else {
        return Ok(());
    };
    let is_loopback = is_loopback_bind_addr(addr_str);
    if !is_loopback {
        if !cfg.oauth_enabled {
            return Err(ApiError::usage(
                "non-loopback --http bind requires OAuth (--oauth or --public-url)",
            ));
        }
        let pub_url = cfg.public_url.as_deref().unwrap_or("").trim();
        if !pub_url.to_ascii_lowercase().starts_with("https://") {
            return Err(ApiError::usage(
                "non-loopback --http bind requires an https:// --public-url",
            ));
        }
        let has_tls = cfg.tls_cert.is_some() && cfg.tls_key.is_some();
        if !has_tls && !cfg.trust_reverse_proxy {
            return Err(ApiError::usage(
                "non-loopback --http bind requires --tls-cert + --tls-key or --trust-reverse-proxy",
            ));
        }
    }
    if cfg.tls_cert.is_some() ^ cfg.tls_key.is_some() {
        return Err(ApiError::usage(
            "--tls-cert and --tls-key must be provided together",
        ));
    }
    Ok(())
}

pub fn is_loopback_bind_addr(addr: &str) -> bool {
    let trimmed = addr.trim();
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return sock.ip().is_loopback();
    }
    let host = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        trimmed.rsplit_once(':').map(|(h, _)| h).unwrap_or(trimmed)
    };
    if host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1" {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    false
}

pub fn run_mcp_cli(ctx: &ExecContext, args: &[String]) -> i32 {
    if args.first().map(|s| s.as_str()) == Some("clients") {
        return run_mcp_clients_cli(&args[1..]);
    }
    if args
        .first()
        .map(|s| matches!(s.as_str(), "-h" | "--help" | "help"))
        .unwrap_or(false)
    {
        print_mcp_help();
        return 0;
    }

    let cfg = match parse_mcp_args(ctx, args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {}", e);
            return e.exit_code();
        }
    };

    if cfg.http_addr.is_some() {
        if let Err(e) = validate_http_startup_guardrails(&cfg) {
            eprintln!("error: {}", e);
            return e.exit_code();
        }
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                eprintln!("error: tokio runtime init failed: {}", e);
                return 1;
            }
        };
        match rt.block_on(run_http_server(cfg)) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("error: {}", e);
                e.exit_code()
            }
        }
    } else {
        match run_stdio_server(cfg) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("error: {}", e);
                e.exit_code()
            }
        }
    }
}

pub fn parse_mcp_args(ctx: &ExecContext, args: &[String]) -> Result<McpServerConfig, ApiError> {
    let mut cfg = McpServerConfig::default();
    cfg.root = resolve_real_path(&ctx.effective_cwd());
    cfg.readonly = ctx.opts.readonly;
    cfg.history_dir = ctx.opts.history_dir.clone();

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--http" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--http requires an address (e.g. 127.0.0.1:8787)"))?;
                cfg.http_addr = Some(val.clone());
                i += 2;
            }
            "--public-url" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--public-url requires a URL"))?;
                cfg.public_url = Some(val.clone());
                cfg.oauth_enabled = true;
                i += 2;
            }
            "--oauth" => {
                cfg.oauth_enabled = true;
                i += 1;
            }
            "--tls-cert" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--tls-cert requires a file path"))?;
                cfg.tls_cert = Some(val.clone());
                i += 2;
            }
            "--tls-key" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--tls-key requires a file path"))?;
                cfg.tls_key = Some(val.clone());
                i += 2;
            }
            "--trust-reverse-proxy" => {
                cfg.trust_reverse_proxy = true;
                i += 1;
            }
            "--oidc-issuer" | "--external-issuer" | "--oauth-issuer" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--oidc-issuer requires a URL"))?;
                cfg.external_issuer = Some(val.clone());
                cfg.oauth_enabled = true;
                i += 2;
            }
            "--oidc-jwks-url" | "--external-jwks-url" | "--oauth-jwks-url" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--oidc-jwks-url requires a URL"))?;
                cfg.external_jwks_url = Some(val.clone());
                i += 2;
            }
            "--oidc-audience" | "--external-audience" | "--oauth-audience" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--oidc-audience requires a value"))?;
                cfg.external_audience = Some(val.clone());
                i += 2;
            }
            "--oauth-allow-sub" | "--oidc-allow-sub" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--oauth-allow-sub requires a subject or comma-separated list"))?;
                for item in val.split(',') {
                    if !item.trim().is_empty() {
                        cfg.allowed_subs.push(item.trim().to_string());
                    }
                }
                cfg.oauth_enabled = true;
                i += 2;
            }
            "--no-initial-handshake" => {
                cfg.no_initial_handshake = true;
                i += 1;
            }
            "--handshake-ttl" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--handshake-ttl requires seconds"))?;
                cfg.handshake_ttl_secs = val
                    .parse::<u64>()
                    .map_err(|_| ApiError::usage("invalid --handshake-ttl"))?;
                i += 2;
            }
            "--root" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--root requires a directory path"))?;
                cfg.root = resolve_real_path(std::path::Path::new(val));
                i += 2;
            }
            "--readonly" => {
                cfg.readonly = true;
                i += 1;
            }
            "--exec-allow" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--exec-allow requires a rule"))?;
                for item in val.split(',') {
                    if !item.trim().is_empty() {
                        cfg.exec_allow.push(item.trim().to_string());
                    }
                }
                i += 2;
            }
            "--exec-deny" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--exec-deny requires a rule"))?;
                for item in val.split(',') {
                    if !item.trim().is_empty() {
                        cfg.exec_deny.push(item.trim().to_string());
                    }
                }
                i += 2;
            }
            "--allow-origin" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--allow-origin requires an origin"))?;
                cfg.allowed_origins.push(val.clone());
                i += 2;
            }
            "--rate-limit" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--rate-limit requires requests per minute"))?;
                cfg.rate_limit_rpm = val
                    .parse::<u32>()
                    .map_err(|_| ApiError::usage("invalid --rate-limit"))?;
                i += 2;
            }
            "--max-concurrent" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--max-concurrent requires a positive integer"))?;
                cfg.max_concurrent = val
                    .parse::<usize>()
                    .map_err(|_| ApiError::usage("invalid --max-concurrent"))?;
                i += 2;
            }
            "--store" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| ApiError::usage("--store requires a file path"))?;
                cfg.store_path = Some(PathBuf::from(val));
                i += 2;
            }
            "--no-repl" => {
                cfg.no_repl = true;
                i += 1;
            }
            other => {
                return Err(ApiError::usage(format!("unknown mcp option '{}'", other)));
            }
        }
    }
    Ok(cfg)
}

fn run_mcp_clients_cli(args: &[String]) -> i32 {
    let mut store_path: Option<PathBuf> = None;
    let mut positional: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--store" {
            if let Some(p) = args.get(i + 1) {
                store_path = Some(PathBuf::from(p));
                i += 2;
                continue;
            }
        }
        positional.push(args[i].as_str());
        i += 1;
    }

    let path = match store_path {
        Some(p) => p,
        None => match default_mcp_store_path() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("error: {}", e);
                return 1;
            }
        },
    };
    let store = match McpClientStore::load_or_create(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {}", e);
            return 1;
        }
    };

    match positional.first().copied().unwrap_or("list") {
        "list" => {
            let clients = store.list_clients();
            if clients.is_empty() {
                println!("No authorized MCP clients.");
            } else {
                for c in clients {
                    println!(
                        "{}\t{}\tscopes=[{}]\tauthorized_at={}",
                        c.client_id,
                        c.client_name,
                        c.scopes.join(","),
                        c.authorized_at
                    );
                }
            }
            0
        }
        "revoke" | "delete" => {
            let Some(target) = positional.get(1).copied() else {
                eprintln!("usage: lsh mcp clients revoke <client_id|all>");
                return 2;
            };
            if target == "all" {
                match store.revoke_all() {
                    Ok(n) => {
                        println!("Revoked {} client(s).", n);
                        0
                    }
                    Err(e) => {
                        eprintln!("error: {}", e);
                        1
                    }
                }
            } else {
                match store.revoke_client(target) {
                    Ok(true) => {
                        println!("Revoked client {}.", target);
                        0
                    }
                    Ok(false) => {
                        eprintln!("client '{}' not found", target);
                        1
                    }
                    Err(e) => {
                        eprintln!("error: {}", e);
                        1
                    }
                }
            }
        }
        other => {
            eprintln!(
                "unknown subcommand '{}' (expected list, revoke <id|all>, delete <id>)",
                other
            );
            2
        }
    }
}

fn print_mcp_help() {
    println!(
        r#"lsh mcp - Model Context Protocol Server

Usage:
  lsh mcp [options]              Start stdio MCP server (default)
  lsh mcp --http <addr> [opts]   Start Streamable HTTP MCP server
  lsh mcp clients list           List persisted authorized clients
  lsh mcp clients revoke <id|all> Revoke authorized client(s)

Options:
  --root <dir>                   Hard workspace sandbox root (default: cwd)
  --readonly                     Hide & reject lsh_patch and lsh_run
  --exec-allow <rules>           Comma-separated allowed command prefixes/regexes
  --exec-deny <rules>            Comma-separated denied command prefixes/regexes
  --http <addr>                  Bind Streamable HTTP on <addr>
  --oauth                        Enable OAuth 2.1 Authorization Server (scopes: lsh:read, lsh:exec, lsh:write)
  --public-url <url>             Public base URL (https:// required for non-loopback)
  --tls-cert <file>              TLS certificate PEM
  --tls-key <file>               TLS private key PEM
  --trust-reverse-proxy          Allow HTTP behind TLS-terminating reverse proxy
  --oidc-issuer <url>            External OIDC issuer URL (alias: --oauth-issuer)
  --oidc-jwks-url <url>          External OIDC JWKS URL (default: <issuer>/.well-known/jwks.json)
  --oidc-audience <aud>          Expected JWT audience (alias: --oauth-audience)
  --oauth-allow-sub <subs>       Comma-separated allowed JWT subjects
  --no-initial-handshake         Start with pairing window closed
  --handshake-ttl <secs>         Pairing window TTL in seconds (default: 120)
  --allow-origin <origin>        Additional allowed Origin header
  --rate-limit <rpm>             Max requests per minute per client IP (default: 120)
  --max-concurrent <n>           Max concurrent tool executions (default: 16)
  --store <path>                 Custom authorized clients store path
  --no-repl                      Disable interactive stdin REPL in HTTP mode"#
    );
}

// ============================================================================
// Stdio JSON-RPC Transport (logs strictly to stderr, stdout is pure JSON-RPC)
// ============================================================================

pub fn run_stdio_server(cfg: McpServerConfig) -> Result<(), ApiError> {
    let audit = Arc::new(McpAuditLogger::stderr());
    let policy = Arc::new(McpExecPolicy::load_with_workspace(
        &cfg.root,
        cfg.exec_allow.clone(),
        cfg.exec_deny.clone(),
    ));
    let runtime = Arc::new(McpToolRuntime {
        workspace_root: cfg.root.clone(),
        readonly: cfg.readonly,
        exec_policy: policy,
        history_dir: cfg.history_dir.clone(),
        audit: audit.clone(),
    });

    let stdin = io::stdin();
    let stdout = Arc::new(Mutex::new(io::stdout()));
    let reader = BufReader::new(stdin.lock());
    let inflight: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();

    for line_res in reader.lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {}", e) }
                });
                write_jsonrpc_line(&stdout, &err_resp);
                continue;
            }
        };

        if req.get("method").and_then(|m| m.as_str()) == Some("notifications/cancelled") {
            if let Some(req_id) = req
                .get("params")
                .and_then(|p| p.get("requestId"))
                .map(id_key)
            {
                if let Some(flag) = inflight.lock().unwrap_or_else(|e| e.into_inner()).get(&req_id) {
                    flag.store(true, Ordering::SeqCst);
                }
            }
            continue;
        }

        // Reap completed worker threads periodically.
        workers.retain(|h| !h.is_finished());

        let rt = runtime.clone();
        let inf = inflight.clone();
        let out = stdout.clone();
        workers.push(std::thread::spawn(move || {
            let resp_opt =
                handle_jsonrpc_request(&rt, &req, None, "stdio", Some(&inf), Some(&out));
            if let Some(resp) = resp_opt {
                write_jsonrpc_line(&out, &resp);
            }
        }));
    }

    for h in workers {
        let _ = h.join();
    }
    Ok(())
}

fn write_jsonrpc_line(stdout: &Arc<Mutex<io::Stdout>>, val: &Value) {
    if let Ok(mut out) = stdout.lock() {
        if let Ok(s) = serde_json::to_string(val) {
            let _ = writeln!(out, "{}", s);
            let _ = out.flush();
        }
    }
}

fn id_key(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

pub fn handle_jsonrpc_request(
    runtime: &McpToolRuntime,
    req: &Value,
    principal: Option<&AuthPrincipal>,
    client_ip: &str,
    inflight: Option<&Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>>,
    stdio_out: Option<&Arc<Mutex<io::Stdout>>>,
) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => id.map(|req_id| {
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": runtime.server_info()
            })
        }),
        "notifications/initialized" | "notifications/cancelled" => None,
        "ping" => id.map(|req_id| {
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {}
            })
        }),
        "tools/list" => id.map(|req_id| {
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": runtime.list_tools(principal)
            })
        }),
        "tools/call" => {
            let req_id = id?;
            let tool_name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let tool_args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            let key = id_key(&req_id);
            let cancel = if let Some(map) = inflight {
                map.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(AtomicBool::new(false)))
                    .clone()
            } else {
                Arc::new(AtomicBool::new(false))
            };

            let progress_token = params
                .get("_meta")
                .and_then(|m| m.get("progressToken"))
                .cloned();
            let stop_hb = Arc::new((Mutex::new(false), Condvar::new()));
            let hb_handle = if let (Some(tok), Some(out_arc)) = (progress_token, stdio_out) {
                let stop_pair = stop_hb.clone();
                let out_clone = out_arc.clone();
                Some(std::thread::spawn(move || {
                    let (lock, cvar) = &*stop_pair;
                    let mut step = 1u64;
                    let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !*stopped {
                        let (guard, _) = cvar
                            .wait_timeout(stopped, Duration::from_secs(5))
                            .unwrap_or_else(|e| e.into_inner());
                        stopped = guard;
                        if *stopped {
                            break;
                        }
                        let notif = json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/progress",
                            "params": {
                                "progressToken": tok,
                                "progress": step,
                                "message": "running"
                            }
                        });
                        write_jsonrpc_line(&out_clone, &notif);
                        step += 1;
                    }
                }))
            } else {
                None
            };

            let result =
                runtime.call_tool(tool_name, &tool_args, principal, client_ip, Some(cancel));

            {
                let (lock, cvar) = &*stop_hb;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                *stopped = true;
                cvar.notify_all();
            }
            if let Some(h) = hb_handle {
                let _ = h.join();
            }
            if let Some(map) = inflight {
                map.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
            }

            Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": result
            }))
        }
        other => id.map(|req_id| {
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32601,
                    "message": format!("method not found: {}", other)
                }
            })
        }),
    }
}

// ============================================================================
// Streamable HTTP Transport + OAuth 2.1 + Rate Limit + REPL
// ============================================================================

pub struct RateLimiter {
    rpm: u32,
    buckets: Mutex<HashMap<String, (Instant, u32)>>,
}

impl RateLimiter {
    fn new(rpm: u32) -> Self {
        Self {
            rpm,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    fn allow(&self, ip: &str) -> bool {
        if self.rpm == 0 {
            return true;
        }
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if map.len() > 256 {
            map.retain(|_, (ts, _)| now.duration_since(*ts) < Duration::from_secs(60));
        }
        let entry = map.entry(ip.to_string()).or_insert((now, 0));
        if now.duration_since(entry.0) >= Duration::from_secs(60) {
            entry.0 = now;
            entry.1 = 1;
            return true;
        }
        if entry.1 >= self.rpm {
            return false;
        }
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
    pub sessions: Mutex<HashSet<String>>,
    pub inflight: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    pub allowed_origins: Vec<String>,
    pub trust_reverse_proxy: bool,
    pub rate_limiter: RateLimiter,
    pub concurrency: Arc<Semaphore>,
}

pub fn build_http_router(state: Arc<HttpAppState>) -> Router {
    Router::new()
        .route("/.well-known/oauth-protected-resource", get(well_known_prm))
        .route(
            "/.well-known/oauth-authorization-server",
            get(well_known_asm),
        )
        .route("/oauth/register", post(oauth_register))
        .route(
            "/oauth/authorize",
            get(oauth_authorize_get).post(oauth_authorize_post),
        )
        .route("/oauth/token", post(oauth_token))
        .route("/mcp", post(mcp_post).get(mcp_get).delete(mcp_delete))
        .route("/healthz", get(|| async { Json(json!({"ok": true})) }))
        .with_state(state)
}

pub fn create_http_state(
    cfg: &McpServerConfig,
    audit: Arc<McpAuditLogger>,
) -> Result<Arc<HttpAppState>, ApiError> {
    let store_path = match &cfg.store_path {
        Some(p) => p.clone(),
        None => default_mcp_store_path()?,
    };
    let store = Arc::new(McpClientStore::load_or_create(&store_path)?);
    let handshake = Arc::new(McpHandshakeManager::new(
        Duration::from_secs(cfg.handshake_ttl_secs),
        DEFAULT_HANDSHAKE_MAX_FAILURES,
        audit.clone(),
    ));
    let policy = Arc::new(McpExecPolicy::load_with_workspace(
        &cfg.root,
        cfg.exec_allow.clone(),
        cfg.exec_deny.clone(),
    ));
    let runtime = Arc::new(McpToolRuntime {
        workspace_root: cfg.root.clone(),
        readonly: cfg.readonly,
        exec_policy: policy,
        history_dir: cfg.history_dir.clone(),
        audit: audit.clone(),
    });

    let oauth = if cfg.oauth_enabled {
        let pub_url = cfg.public_url.clone().unwrap_or_else(|| {
            let addr = cfg
                .http_addr
                .clone()
                .unwrap_or_else(|| "127.0.0.1:8787".to_string());
            let scheme = if cfg.tls_cert.is_some() { "https" } else { "http" };
            format!("{}://{}", scheme, addr)
        });
        Some(Arc::new(McpOAuthServer::new(
            pub_url,
            cfg.root.display().to_string(),
            store.clone(),
            handshake.clone(),
            audit.clone(),
            cfg.external_issuer.clone(),
            cfg.external_jwks_url.clone(),
            cfg.external_audience.clone(),
            cfg.allowed_subs.clone(),
            cfg.readonly,
        )))
    } else {
        None
    };

    if cfg.oauth_enabled && !cfg.no_initial_handshake {
        let (key, ttl) = handshake.open_window();
        eprintln!(
            "[lsh mcp] Pairing window OPEN ({}s). One-time Handshake Key: {}",
            ttl.as_secs(),
            key
        );
    }

    Ok(Arc::new(HttpAppState {
        runtime,
        oauth,
        handshake,
        store,
        audit,
        sessions: Mutex::new(HashSet::new()),
        inflight: Arc::new(Mutex::new(HashMap::new())),
        allowed_origins: cfg.allowed_origins.clone(),
        trust_reverse_proxy: cfg.trust_reverse_proxy,
        rate_limiter: RateLimiter::new(cfg.rate_limit_rpm),
        concurrency: Arc::new(Semaphore::new(cfg.max_concurrent.max(1))),
    }))
}

pub async fn run_http_server(cfg: McpServerConfig) -> Result<(), ApiError> {
    let audit = Arc::new(McpAuditLogger::stderr());
    let state = create_http_state(&cfg, audit)?;
    let app = build_http_router(state.clone());

    if !cfg.no_repl {
        let repl_state = state.clone();
        std::thread::spawn(move || {
            run_repl_loop(repl_state);
        });
    }

    let addr_str = cfg.http_addr.as_deref().unwrap_or("127.0.0.1:8787");
    let sock_addr: SocketAddr = addr_str
        .parse()
        .map_err(|e| ApiError::usage(format!("invalid --http address '{}': {}", addr_str, e)))?;

    eprintln!("[lsh mcp] Streamable HTTP listening on {}", sock_addr);

    if let (Some(cert_path), Some(key_path)) = (&cfg.tls_cert, &cfg.tls_key) {
        serve_tls(sock_addr, cert_path, key_path, app).await
    } else {
        let listener = tokio::net::TcpListener::bind(sock_addr)
            .await
            .map_err(|e| ApiError::internal(format!("bind {}: {}", sock_addr, e)))?;
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .map_err(|e| ApiError::internal(format!("http server error: {}", e)))
    }
}

async fn serve_tls(
    addr: SocketAddr,
    cert_path: &str,
    key_path: &str,
    app: Router,
) -> Result<(), ApiError> {
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto::Builder as AutoBuilder;
    use tokio_rustls::TlsAcceptor;
    use tower::ServiceExt;

    let cert_file = File::open(cert_path)
        .map_err(|e| ApiError::internal(format!("open tls cert: {}", e)))?;
    let mut cert_reader = BufReader::new(cert_file);
    let certs: Vec<_> = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<_, _>>()
        .map_err(|e| ApiError::internal(format!("parse tls cert: {}", e)))?;

    let key_file =
        File::open(key_path).map_err(|e| ApiError::internal(format!("open tls key: {}", e)))?;
    let mut key_reader = BufReader::new(key_file);
    let key = rustls_pemfile::private_key(&mut key_reader)
        .map_err(|e| ApiError::internal(format!("parse tls key: {}", e)))?
        .ok_or_else(|| ApiError::internal("no private key found in --tls-key"))?;

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls_cfg = rustls::ServerConfig::builder_with_provider(provider)
    .with_safe_default_protocol_versions()
    .map_err(|e| ApiError::internal(format!("tls protocol versions: {}", e)))?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(|e| ApiError::internal(format!("tls config: {}", e)))?;
    let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| ApiError::internal(format!("bind {}: {}", addr, e)))?;

    loop {
        let (stream, peer) = listener
            .accept()
            .await
            .map_err(|e| ApiError::internal(format!("accept: {}", e)))?;
        let acceptor = acceptor.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let Ok(tls_stream) = acceptor.accept(stream).await else {
                return;
            };
            let io = TokioIo::new(tls_stream);
            let svc = hyper::service::service_fn(
                move |mut req: hyper::Request<hyper::body::Incoming>| {
                    req.extensions_mut().insert(ConnectInfo(peer));
                    let app = app.clone();
                    async move { app.oneshot(req).await }
                },
            );
            let _ = AutoBuilder::new(TokioExecutor::new())
                .serve_connection(io, svc)
                .await;
        });
    }
}

/// Interactive REPL command processor (also exposed for unit tests).
pub fn handle_repl_command(state: &HttpAppState, line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if is_wait_handshake_alias(trimmed) {
        let (key, ttl) = state.handshake.open_window();
        return format!(
            "Pairing window OPEN ({}s). One-time Handshake Key: {}",
            ttl.as_secs(),
            key
        );
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    match parts[0].to_ascii_lowercase().as_str() {
        "cancel" => {
            if state.handshake.cancel() {
                "Pairing window canceled.".to_string()
            } else {
                "Pairing window was already closed.".to_string()
            }
        }
        "status" => {
            let st = state.handshake.status();
            let count = state.store.list_clients().len();
            if st.open {
                format!(
                    "Pairing window: OPEN ({}s remaining, failures={}/{}); authorized clients: {}",
                    st.remaining_secs, st.failures, st.max_failures, count
                )
            } else {
                format!("Pairing window: CLOSED; authorized clients: {}", count)
            }
        }
        "clients" | "list" => {
            let clients = state.store.list_clients();
            if clients.is_empty() {
                "No authorized clients.".to_string()
            } else {
                clients
                    .iter()
                    .map(|c| {
                        format!(
                            "{} ({}) scopes=[{}]",
                            c.client_id,
                            c.client_name,
                            c.scopes.join(",")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        "revoke" | "delete" => {
            let Some(target) = parts.get(1).copied() else {
                return "usage: revoke <client_id|all>".to_string();
            };
            if target == "all" {
                match state.store.revoke_all() {
                    Ok(n) => format!("Revoked {} client(s).", n),
                    Err(e) => format!("error: {}", e),
                }
            } else {
                match state.store.revoke_client(target) {
                    Ok(true) => format!("Revoked client {}.", target),
                    Ok(false) => format!("Client '{}' not found.", target),
                    Err(e) => format!("error: {}", e),
                }
            }
        }
        "help" => {
            "Commands: wait handshake | cancel | status | clients | revoke <id|all> | help"
                .to_string()
        }
        other => format!("Unknown command '{}'. Type 'help' for commands.", other),
    }
}

fn run_repl_loop(state: Arc<HttpAppState>) {
    let stdin = io::stdin();
    let reader = BufReader::new(stdin.lock());
    for line_res in reader.lines() {
        let Ok(line) = line_res else {
            break;
        };
        let out = handle_repl_command(&state, &line);
        if !out.is_empty() {
            eprintln!("{}", out);
        }
    }
}

// ============================================================================
// Axum Handlers
// ============================================================================

fn extract_client_ip(headers: &HeaderMap, extensions: &Extensions, trust_reverse_proxy: bool) -> String {
    if trust_reverse_proxy {
        if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            if let Some(first) = xff.split(',').next() {
                let t = first.trim();
                if !t.is_empty() {
                    return t.to_string();
                }
            }
        }
    }
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(a)| a.ip().to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

fn check_origin(state: &HttpAppState, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let lower = origin.trim().to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    {
        let authority = rest.split('/').next().unwrap_or("");
        let host = if let Some(h) = authority.strip_prefix('[') {
            h.split(']').next().unwrap_or("")
        } else {
            authority.split(':').next().unwrap_or("")
        };
        if matches!(host, "localhost" | "127.0.0.1" | "::1") {
            return true;
        }
    }
    if let Some(oauth) = &state.oauth {
        if lower == oauth.public_url.to_ascii_lowercase() {
            return true;
        }
    }
    state
        .allowed_origins
        .iter()
        .any(|o| o.trim().eq_ignore_ascii_case(&lower))
}

fn authenticate_request(
    state: &HttpAppState,
    headers: &HeaderMap,
) -> Result<Option<AuthPrincipal>, Response> {
    let Some(oauth) = &state.oauth else {
        return Ok(None);
    };
    let auth_hdr = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(token) = auth_hdr
        .strip_prefix("Bearer ")
        .or_else(|| auth_hdr.strip_prefix("bearer "))
    else {
        let mut resp = (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized", "error_description": "missing Bearer token"})),
        )
            .into_response();
        if let Ok(val) = HeaderValue::from_str(
            &oauth.www_authenticate_header(Some("invalid_token"), Some("missing Bearer token")),
        ) {
            resp.headers_mut()
                .insert(HeaderName::from_static("www-authenticate"), val);
        }
        return Err(resp);
    };
    match oauth.verify_bearer_token(token.trim()) {
        Ok(p) => Ok(Some(p)),
        Err(reason) => {
            let mut resp = (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "invalid_token", "error_description": reason})),
            )
                .into_response();
            if let Ok(val) = HeaderValue::from_str(
                &oauth.www_authenticate_header(Some("invalid_token"), Some(&reason)),
            ) {
                resp.headers_mut()
                    .insert(HeaderName::from_static("www-authenticate"), val);
            }
            Err(resp)
        }
    }
}

async fn well_known_prm(State(state): State<Arc<HttpAppState>>) -> Response {
    let Some(oauth) = &state.oauth else {
        return (StatusCode::NOT_FOUND, "OAuth not enabled").into_response();
    };
    Json(oauth.protected_resource_metadata()).into_response()
}

async fn well_known_asm(State(state): State<Arc<HttpAppState>>) -> Response {
    let Some(oauth) = &state.oauth else {
        return (StatusCode::NOT_FOUND, "OAuth not enabled").into_response();
    };
    Json(oauth.authorization_server_metadata()).into_response()
}

async fn oauth_register(
    State(state): State<Arc<HttpAppState>>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(body): Json<Value>,
) -> Response {
    if !check_origin(&state, &headers) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "invalid_origin"}))).into_response();
    }
    let ip = extract_client_ip(&headers, &extensions, state.trust_reverse_proxy);
    if !state.rate_limiter.allow(&ip) {
        return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": "rate_limited"}))).into_response();
    }
    let Some(oauth) = &state.oauth else {
        return (StatusCode::NOT_FOUND, "OAuth not enabled").into_response();
    };
    match oauth.register_client(&body) {
        Ok(val) => (StatusCode::CREATED, Json(val)).into_response(),
        Err((code, err)) => (
            StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST),
            Json(err),
        )
            .into_response(),
    }
}

async fn oauth_authorize_get(
    State(state): State<Arc<HttpAppState>>,
    headers: HeaderMap,
    extensions: Extensions,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !check_origin(&state, &headers) {
        return (StatusCode::FORBIDDEN, "disallowed Origin header").into_response();
    }
    let ip = extract_client_ip(&headers, &extensions, state.trust_reverse_proxy);
    if !state.rate_limiter.allow(&ip) {
        return (StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded").into_response();
    }
    let Some(oauth) = &state.oauth else {
        return (StatusCode::NOT_FOUND, "OAuth not enabled").into_response();
    };
    match oauth.render_authorize_page(&params) {
        Ok(html) => Html(html).into_response(),
        Err((code, msg)) => (
            StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST),
            msg,
        )
            .into_response(),
    }
}

async fn oauth_authorize_post(
    State(state): State<Arc<HttpAppState>>,
    headers: HeaderMap,
    extensions: Extensions,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if !check_origin(&state, &headers) {
        return (StatusCode::FORBIDDEN, "disallowed Origin header").into_response();
    }
    let Some(oauth) = &state.oauth else {
        return (StatusCode::NOT_FOUND, "OAuth not enabled").into_response();
    };
    let ip = extract_client_ip(&headers, &extensions, state.trust_reverse_proxy);
    if !state.rate_limiter.allow(&ip) {
        return (StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded").into_response();
    }
    match oauth.handle_authorize_post(&form, &ip) {
        Ok(redir) => Redirect::to(&redir).into_response(),
        Err((code, msg, is_html)) => {
            let status = StatusCode::from_u16(code).unwrap_or(StatusCode::FORBIDDEN);
            if is_html {
                (status, Html(msg)).into_response()
            } else {
                (status, msg).into_response()
            }
        }
    }
}

struct CancelOnDrop {
    key: String,
    flag: Arc<AtomicBool>,
    inflight: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    completed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if !self.completed {
            self.flag.store(true, Ordering::SeqCst);
        }
        if let Ok(mut map) = self.inflight.lock() {
            map.remove(&self.key);
        }
    }
}

async fn oauth_token(
    State(state): State<Arc<HttpAppState>>,
    headers: HeaderMap,
    extensions: Extensions,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if !check_origin(&state, &headers) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "invalid_origin"}))).into_response();
    }
    let Some(oauth) = &state.oauth else {
        return (StatusCode::NOT_FOUND, "OAuth not enabled").into_response();
    };
    let ip = extract_client_ip(&headers, &extensions, state.trust_reverse_proxy);
    if !state.rate_limiter.allow(&ip) {
        return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": "rate_limited"}))).into_response();
    }
    match oauth.handle_token(&form, &ip) {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err((code, err)) => (
            StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST),
            Json(err),
        )
            .into_response(),
    }
}

async fn mcp_post(
    State(state): State<Arc<HttpAppState>>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(req): Json<Value>,
) -> Response {
    let ip = extract_client_ip(&headers, &extensions, state.trust_reverse_proxy);
    if !check_origin(&state, &headers) {
        state.audit.log(McpAuditEvent {
            event: "origin_rejected".to_string(),
            client_ip: ip,
            denied_reason: "disallowed Origin header".to_string(),
            ..Default::default()
        });
        return (StatusCode::FORBIDDEN, "disallowed Origin").into_response();
    }
    if !state.rate_limiter.allow(&ip) {
        return (StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded").into_response();
    }
    let principal = match authenticate_request(&state, &headers) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let mut session_id = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    if method == "initialize" {
        let mut raw = [0u8; 16];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut raw);
        let sid = hex::encode(raw);
        state.sessions.lock().unwrap().insert(sid.clone());
        session_id = Some(sid);
    } else if let Some(sid) = &session_id {
        if !state.sessions.lock().unwrap().contains(sid) {
            return (StatusCode::NOT_FOUND, "unknown Mcp-Session-Id").into_response();
        }
    }

    // Immediate cancellation propagation without consuming a concurrency slot.
    if method == "notifications/cancelled" {
        if let Some(req_id) = req
            .get("params")
            .and_then(|p| p.get("requestId"))
            .map(id_key)
        {
            if let Some(flag) = state.inflight.lock().unwrap().get(&req_id) {
                flag.store(true, Ordering::SeqCst);
            }
        }
        return StatusCode::ACCEPTED.into_response();
    }

    // RFC 6750 / OAuth 2.1 insufficient_scope enforcement for tools/call.
    if method == "tools/call" {
        if let (Some(oauth), Some(p)) = (&state.oauth, &principal) {
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
            let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let tool_args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let required = state.runtime.required_scope_for_call(tool_name, &tool_args);
            let allowed = match required {
                crate::mcp::oauth::SCOPE_WRITE => p.can_write(),
                crate::mcp::oauth::SCOPE_EXEC => p.can_exec(),
                _ => p.can_read(),
            };
            if !allowed {
                let desc = format!("tool '{}' requires scope '{}'", tool_name, required);
                state.audit.log(McpAuditEvent {
                    event: "mcp_scope_denied".to_string(),
                    client_id: p.client_id.clone(),
                    client_ip: ip,
                    tool: tool_name.to_string(),
                    denied_reason: desc.clone(),
                    ..Default::default()
                });
                let www = oauth.www_authenticate_insufficient_scope(required, &desc);
                let mut resp = (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": "insufficient_scope",
                        "required_scope": required,
                        "error_description": desc,
                    })),
                )
                    .into_response();
                if let Ok(v) = HeaderValue::from_str(&www) {
                    resp.headers_mut()
                        .insert(HeaderName::from_static("www-authenticate"), v);
                }
                return resp;
            }
        }
    }

    let Ok(permit) = state.concurrency.clone().try_acquire_owned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "too many concurrent requests").into_response();
    };

    let wants_sse = headers
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase().contains("text/event-stream"))
        .unwrap_or(false);

    if method == "tools/call" && wants_sse {
        if let Some(req_id) = req.get("id").cloned() {
            use axum::response::sse::{Event, KeepAlive, Sse};
            use futures_util::stream;
            use std::convert::Infallible;

            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
            let tool_name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let tool_args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let progress_token = params
                .get("_meta")
                .and_then(|m| m.get("progressToken"))
                .cloned();

            let key = id_key(&req_id);
            let cancel = Arc::new(AtomicBool::new(false));
            state
                .inflight
                .lock()
                .unwrap()
                .insert(key.clone(), cancel.clone());
            let guard = CancelOnDrop {
                key,
                flag: cancel.clone(),
                inflight: state.inflight.clone(),
                completed: false,
            };

            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(16);
            let runtime = state.runtime.clone();
            let principal_clone = principal.clone();
            let ip_clone = ip.clone();

            tokio::spawn(async move {
                let _permit = permit;
                let tx_hb = tx.clone();
                let hb_task = progress_token.map(|tok| {
                    tokio::spawn(async move {
                        let mut interval = tokio::time::interval(Duration::from_secs(5));
                        interval.tick().await; // skip immediate tick
                        let mut step = 1u64;
                        loop {
                            interval.tick().await;
                            let notif = json!({
                                "jsonrpc": "2.0",
                                "method": "notifications/progress",
                                "params": {
                                    "progressToken": tok,
                                    "progress": step,
                                    "message": "running"
                                }
                            });
                            if tx_hb
                                .send(Ok(Event::default().event("message").data(notif.to_string())))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            step += 1;
                        }
                    })
                });

                let result = tokio::task::spawn_blocking(move || {
                    runtime.call_tool(
                        &tool_name,
                        &tool_args,
                        principal_clone.as_ref(),
                        &ip_clone,
                        Some(cancel),
                    )
                })
                .await;

                if let Some(hb) = hb_task {
                    hb.abort();
                }

                if let Ok(res_val) = result {
                    let final_msg = json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": res_val
                    });
                    let _ = tx
                        .send(Ok(Event::default()
                            .event("message")
                            .data(final_msg.to_string())))
                        .await;
                }
            });

            let sse_stream = stream::unfold((rx, Some(guard)), |(mut rx, mut guard)| async move {
                match rx.recv().await {
                    Some(ev) => Some((ev, (rx, guard))),
                    None => {
                        if let Some(ref mut g) = guard {
                            g.completed = true;
                        }
                        None
                    }
                }
            });

            let mut response = Sse::new(sse_stream)
                .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
                .into_response();
            if let Some(sid) = session_id {
                if let Ok(v) = HeaderValue::from_str(&sid) {
                    response
                        .headers_mut()
                        .insert(HeaderName::from_static("mcp-session-id"), v);
                }
            }
            return response;
        }
    }

    let mut cancel_guard = if method == "tools/call" {
        req.get("id").map(|req_id| {
            let key = id_key(req_id);
            let cancel = Arc::new(AtomicBool::new(false));
            state
                .inflight
                .lock()
                .unwrap()
                .insert(key.clone(), cancel.clone());
            CancelOnDrop {
                key,
                flag: cancel,
                inflight: state.inflight.clone(),
                completed: false,
            }
        })
    } else {
        None
    };

    let runtime = state.runtime.clone();
    let inflight = state.inflight.clone();
    let resp_opt = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        handle_jsonrpc_request(
            &runtime,
            &req,
            principal.as_ref(),
            &ip,
            Some(&inflight),
            None,
        )
    })
    .await
    .ok()
    .flatten();

    if let Some(ref mut g) = cancel_guard {
        g.completed = true;
    }

    let mut response = match resp_opt {
        Some(val) => (StatusCode::OK, Json(val)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    };
    if let Some(sid) = session_id {
        if let Ok(v) = HeaderValue::from_str(&sid) {
            response
                .headers_mut()
                .insert(HeaderName::from_static("mcp-session-id"), v);
        }
    }
    response
}

async fn mcp_get(
    State(state): State<Arc<HttpAppState>>,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    let ip = extract_client_ip(&headers, &extensions, state.trust_reverse_proxy);
    if !check_origin(&state, &headers) {
        return (StatusCode::FORBIDDEN, "disallowed Origin").into_response();
    }
    if !state.rate_limiter.allow(&ip) {
        return (StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded").into_response();
    }
    if let Err(resp) = authenticate_request(&state, &headers) {
        return resp;
    }
    use axum::response::sse::{Event, KeepAlive, Sse};
    use futures_util::stream;
    let stream = stream::once(async {
        Ok::<Event, std::convert::Infallible>(Event::default().comment("connected"))
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

async fn mcp_delete(
    State(state): State<Arc<HttpAppState>>,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    let ip = extract_client_ip(&headers, &extensions, state.trust_reverse_proxy);
    if !check_origin(&state, &headers) {
        return (StatusCode::FORBIDDEN, "disallowed Origin").into_response();
    }
    if !state.rate_limiter.allow(&ip) {
        return (StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded").into_response();
    }
    if let Err(resp) = authenticate_request(&state, &headers) {
        return resp;
    }
    if let Some(sid) = headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) {
        state.sessions.lock().unwrap().remove(sid);
    }
    StatusCode::NO_CONTENT.into_response()
}
