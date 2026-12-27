#![cfg(feature = "mcp-http")]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use hush::mcp::audit::{McpAuditEvent, McpAuditLogger};
use hush::mcp::handshake::{is_wait_handshake_alias, McpHandshakeManager};
use hush::mcp::oauth::{compute_pkce_s256, AuthPrincipal, SCOPE_READ};
use hush::mcp::store::McpClientStore;
use hush::mcp::tools::McpToolRuntime;
use hush::mcp::{
    build_http_router, create_http_state, handle_jsonrpc_request, handle_repl_command,
    validate_http_startup_guardrails, McpServerConfig,
};
use hush::sandbox::{sanitize_subprocess_env, McpExecPolicy};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;

static MCP_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(prefix: &str) -> PathBuf {
    let n = MCP_TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let p = std::env::temp_dir().join(format!(
        "hush_mcp_test_{}_{}_{}",
        prefix,
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

struct SharedBuf(Arc<Mutex<Vec<u8>>>);
impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn body_string(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).to_string()
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", url_enc(k), url_enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn url_enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn extract_csrf(html: &str) -> String {
    let marker = r#"name="csrf_token" value=""#;
    let start = html.find(marker).expect("csrf_token missing") + marker.len();
    let end = html[start..].find('"').unwrap();
    html[start..start + end].to_string()
}

fn extract_query_param(url: &str, key: &str) -> Option<String> {
    let (_, q) = url.split_once('?')?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v.to_string());
            }
        }
    }
    None
}

#[test]
fn test_mcp_stdio_end_to_end_and_annotations_and_readonly() {
    let dir = temp_dir("stdio");
    fs::write(dir.join("hello.txt"), "world\n").unwrap();

    let audit = Arc::new(McpAuditLogger::stderr());
    let runtime = McpToolRuntime::new(
        dir.clone(),
        None,
        false,
        Arc::new(McpExecPolicy::default()),
        dir.join(".hist").display().to_string(),
        audit.clone(),
    );

    let init = handle_jsonrpc_request(
        &runtime,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        None,
        "stdio",
        None,
        None,
    )
    .unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], json!("hush"));
    let instr = init["result"]["instructions"].as_str().unwrap();
    assert!(instr.contains(&dir.display().to_string()), "instructions should include MCP root: {}", instr);
    assert!(instr.contains("cwd"), "instructions should mention cwd hint: {}", instr);

    let list = handle_jsonrpc_request(
        &runtime,
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        None,
        "stdio",
        None,
        None,
    )
    .unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 7);
    assert!(tools.iter().all(|t| t.get("annotations").is_some()));
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"hush_explore"));
    assert!(names.contains(&"hush_grep"));
    assert!(names.contains(&"hush_batch"));
    assert!(names.contains(&"hush_meta"));
    assert!(names.contains(&"hush_edit"));
    assert!(!names.contains(&"hush_patch"));
    assert!(names.contains(&"hush_fs"));
    assert!(names.contains(&"hush_run"));
    assert!(!names.contains(&"hush_check"));
    assert!(!names.contains(&"hush_history"));
    assert!(!names.contains(&"hush_ctx"));
    assert!(!names.contains(&"hush_write"));

    // Verify hush_explore, hush_grep & hush_batch description guidance
    let explore_tool = tools.iter().find(|t| t["name"] == "hush_explore").unwrap();
    assert!(explore_tool["description"].as_str().unwrap().contains("action='map'"));
    let batch_tool = tools.iter().find(|t| t["name"] == "hush_batch").unwrap();
    let steps_desc = batch_tool["inputSchema"]["properties"]["steps"]["description"].as_str().unwrap();
    assert!(steps_desc.contains("@stat Cargo.toml"));
    assert!(steps_desc.contains("@grep -C 0 fn src/"));
    assert!(steps_desc.contains("@map"));

    // Calling removed legacy tools returns UNKNOWN_TOOL error
    for legacy in ["hush_patch", "hush_ctx", "hush_history", "hush_write"] {
        let res = handle_jsonrpc_request(
            &runtime,
            &json!({"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":legacy,"arguments":{}}}),
            None,
            "stdio",
            None,
            None,
        )
        .unwrap();
        assert_eq!(res["result"]["isError"], json!(true), "legacy tool {} must be rejected", legacy);
        assert!(res["result"]["content"][0]["text"].as_str().unwrap().contains("UNKNOWN_TOOL"));
    }

    // Calling hush_explore(action="grep") is rejected (use hush_grep)
    let old_grep = handle_jsonrpc_request(
        &runtime,
        &json!({"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"hush_explore","arguments":{"action":"grep","pattern":"hello"}}}),
        None,
        "stdio",
        None,
        None,
    )
    .unwrap();
    assert_eq!(old_grep["result"]["isError"], json!(true));
    assert!(old_grep["result"]["content"][0]["text"].as_str().unwrap().contains("INVALID_ARGUMENT"));

    let ctx_res = handle_jsonrpc_request(
        &runtime,
        &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"hush_explore","arguments":{}}}),
        None,
        "stdio",
        None,
        None,
    )
    .unwrap();
    assert_eq!(ctx_res["result"]["isError"], json!(false));
    assert!(ctx_res["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("hello.txt"));

    let ro_runtime = McpToolRuntime {
        readonly: true,
        ..runtime.clone()
    };
    let ro_list = handle_jsonrpc_request(
        &ro_runtime,
        &json!({"jsonrpc":"2.0","id":4,"method":"tools/list"}),
        None,
        "stdio",
        None,
        None,
    )
    .unwrap();
    let ro_names: Vec<&str> = ro_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(!ro_names.contains(&"hush_edit"));
    assert!(!ro_names.contains(&"hush_patch"));
    assert!(!ro_names.contains(&"hush_fs"));
    assert!(!ro_names.contains(&"hush_run"));
    assert_eq!(ro_names.len(), 4);

    let denied_edit = handle_jsonrpc_request(
        &ro_runtime,
        &json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"hush_edit","arguments":{"path":"hello.txt","old_text":"hello","new_text":"hi"}}}),
        None,
        "stdio",
        None,
        None,
    )
    .unwrap();
    assert_eq!(denied_edit["result"]["isError"], json!(true));

    let read_only_principal = AuthPrincipal {
        client_id: "c1".into(),
        subject: "c1".into(),
        scopes: vec![SCOPE_READ.into()],
    };
    let scoped_list = runtime.list_tools(Some(&read_only_principal));
    assert_eq!(scoped_list["tools"].as_array().unwrap().len(), 4);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_mcp_oauth_full_flow_persistence_restart_revoke_and_guardrails() {
    let dir = temp_dir("oauth_full");
    let store_path = dir.join("mcp_authorized_clients.json");
    let pub_url = format!("{}://{}:8787", "http", "127.0.0.1");
    let redir_uri = format!("{}://{}:9999/cb", "http", "127.0.0.1");

    let mut cfg = McpServerConfig::default();
    cfg.http_addr = Some("127.0.0.1:8787".into());
    cfg.oauth_enabled = true;
    cfg.public_url = Some(pub_url.clone());
    cfg.root = dir.clone();
    cfg.store_path = Some(store_path.clone());
    cfg.no_initial_handshake = true;
    cfg.rate_limit_rpm = 100;

    let audit = Arc::new(McpAuditLogger::stderr());
    let state = create_http_state(&cfg, audit.clone()).unwrap();
    assert!(!state.handshake.is_open(), "--no-initial-handshake must start closed");

    let app = build_http_router(state.clone());

    let r_prm = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/.well-known/oauth-protected-resource")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_prm.status(), StatusCode::OK);
    let prm: Value = serde_json::from_str(&body_string(r_prm).await).unwrap();
    assert!(prm["resource"].as_str().unwrap().ends_with("/mcp"));

    let r_asm = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/.well-known/oauth-authorization-server")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_asm.status(), StatusCode::OK);

    let r_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);
    assert!(r_unauth.headers().contains_key("www-authenticate"));

    // Pairing window is CLOSED: /oauth/register and GET /oauth/authorize must both return 403.
    let r_reg_closed = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/register")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "client_name": "Test Client",
                        "redirect_uris": [redir_uri]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_reg_closed.status(), StatusCode::FORBIDDEN);

    let r_auth_closed = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/oauth/authorize?response_type=code&client_id=x")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_auth_closed.status(), StatusCode::FORBIDDEN);

    assert!(is_wait_handshake_alias("wait hand shape"));
    assert!(is_wait_handshake_alias("wait_handshake"));
    let repl_out = handle_repl_command(&state, "wait handshake");
    assert!(repl_out.contains("One-time Handshake Key:"));
    let hs_key = repl_out
        .split("One-time Handshake Key:")
        .nth(1)
        .unwrap()
        .trim()
        .to_string();
    assert!(state.handshake.is_open());

    let r_reg = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/register")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "client_name": "Test Client",
                        "redirect_uris": [redir_uri]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_reg.status(), StatusCode::CREATED);
    let reg: Value = serde_json::from_str(&body_string(r_reg).await).unwrap();
    let client_id = reg["client_id"].as_str().unwrap().to_string();

    let verifier = "a".repeat(64);
    let challenge = compute_pkce_s256(&verifier);
    let auth_url = format!(
        "/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&state=xyz&scope=hush:read%20hush:write",
        url_enc(&client_id),
        url_enc(&redir_uri),
        url_enc(&challenge)
    );
    let r_get = app
        .clone()
        .oneshot(Request::builder().uri(&auth_url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r_get.status(), StatusCode::OK);
    let html = body_string(r_get).await;
    let csrf = extract_csrf(&html);

    let post_body = form_encode(&[
        ("csrf_token", &csrf),
        ("handshake_key", &hs_key),
        ("decision", "approve"),
    ]);
    let r_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/authorize")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(post_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(r_post.status().is_redirection());
    assert!(!state.handshake.is_open(), "handshake key must be single-use");
    let loc = r_post.headers().get("location").unwrap().to_str().unwrap();
    let code = extract_query_param(loc, "code").unwrap();

    let tok_body = form_encode(&[
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("client_id", &client_id),
        ("redirect_uri", &redir_uri),
        ("code_verifier", &verifier),
    ]);
    let r_tok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(tok_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_tok.status(), StatusCode::OK);
    let tok: Value = serde_json::from_str(&body_string(r_tok).await).unwrap();
    let access_token = tok["access_token"].as_str().unwrap().to_string();
    let refresh_token = tok["refresh_token"].as_str().unwrap().to_string();

    let disk_raw = fs::read_to_string(&store_path).unwrap();
    assert!(
        !disk_raw.contains(&refresh_token),
        "raw refresh token must never be persisted"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&store_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "store file must be 0600 on Unix");
    }

    let r_bad_origin = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", access_token))
                .header("origin", format!("{}://evil.invalid", "https"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_bad_origin.status(), StatusCode::FORBIDDEN);

    let r_init = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", access_token))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_init.status(), StatusCode::OK);
    let sid = r_init
        .headers()
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let r_del = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", access_token))
                .header("mcp-session-id", &sid)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_del.status(), StatusCode::NO_CONTENT);

    let state2 = create_http_state(&cfg, audit.clone()).unwrap();
    let app2 = build_http_router(state2.clone());

    let r_after_restart = app2
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", access_token))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_after_restart.status(), StatusCode::OK);

    let ref_body = form_encode(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", &refresh_token),
        ("client_id", &client_id),
    ]);
    let r_ref = app2
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(ref_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ref.status(), StatusCode::OK);
    let tok2: Value = serde_json::from_str(&body_string(r_ref).await).unwrap();
    let access_token2 = tok2["access_token"].as_str().unwrap().to_string();
    let refresh_token2 = tok2["refresh_token"].as_str().unwrap().to_string();

    let rev_msg = handle_repl_command(&state2, &format!("revoke {}", client_id));
    assert!(rev_msg.contains("Revoked"));

    let r_revoked = app2
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", access_token2))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_revoked.status(), StatusCode::UNAUTHORIZED);

    let ref_body2 = form_encode(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", &refresh_token2),
        ("client_id", &client_id),
    ]);
    let r_ref_revoked = app2
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(ref_body2))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ref_revoked.status(), StatusCode::UNAUTHORIZED);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_mcp_handshake_three_strikes_timeout_and_default_initial_window() {
    let dir = temp_dir("hs_strikes");
    let audit = Arc::new(McpAuditLogger::stderr());
    let mgr = McpHandshakeManager::new(Duration::from_secs(60), 3, audit.clone());
    let (_k, _) = mgr.open_window();
    assert!(mgr.is_open());

    assert!(!mgr.verify_and_consume("WRONG-1111-1111").0);
    assert!(mgr.is_open());
    assert!(!mgr.verify_and_consume("WRONG-2222-2222").0);
    assert!(mgr.is_open());
    let (ok3, msg3) = mgr.verify_and_consume("WRONG-3333-3333");
    assert!(!ok3);
    assert!(msg3.contains("closed"));
    assert!(!mgr.is_open());

    let short_mgr = McpHandshakeManager::new(Duration::from_millis(30), 3, audit.clone());
    let (short_key, _) = short_mgr.open_window();
    std::thread::sleep(Duration::from_millis(60));
    assert!(!short_mgr.is_open());
    assert!(!short_mgr.verify_and_consume(&short_key).0);

    let mut cfg = McpServerConfig::default();
    cfg.http_addr = Some("127.0.0.1:8787".into());
    cfg.oauth_enabled = true;
    cfg.store_path = Some(dir.join("clients.json"));
    let st = create_http_state(&cfg, audit).unwrap();
    assert!(st.handshake.is_open());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_mcp_startup_guardrails() {
    let mut cfg = McpServerConfig::default();
    cfg.http_addr = Some("0.0.0.0:8787".into());
    assert!(validate_http_startup_guardrails(&cfg).is_err());

    cfg.oauth_enabled = true;
    cfg.public_url = Some(format!("{}://mcp.example.com", "http"));
    assert!(validate_http_startup_guardrails(&cfg).is_err());

    cfg.public_url = Some(format!("{}://mcp.example.com", "https"));
    assert!(validate_http_startup_guardrails(&cfg).is_err());

    cfg.trust_reverse_proxy = true;
    assert!(validate_http_startup_guardrails(&cfg).is_ok());

    let mut local = McpServerConfig::default();
    local.http_addr = Some("127.0.0.1:8787".into());
    assert!(validate_http_startup_guardrails(&local).is_ok());
}

#[test]
fn test_mcp_sandbox_symlink_diff_env_policy_and_audit_redaction() {
    let root = temp_dir("sandbox_root");
    let outside = temp_dir("sandbox_outside");
    fs::write(outside.join("secret.txt"), "top secret\n").unwrap();

    let cleaned = sanitize_subprocess_env(vec![
        ("PATH".into(), "/usr/bin".into()),
        ("OPENAI_API_KEY".into(), "sk-123".into()),
        ("MY_CUSTOM_SECRET".into(), "xyz".into()),
        ("GITHUB_TOKEN".into(), "ghp_abc".into()),
    ]);
    assert_eq!(cleaned.len(), 1);
    assert_eq!(cleaned[0].0, "PATH");

    fs::write(
        root.join(".hush.toml"),
        "[mcp]\nexec_allow = [\"cargo\", \"git status\"]\nexec_deny = [\"rm\"]\n",
    )
    .unwrap();
    let policy = McpExecPolicy::load_with_workspace(&root, vec![], vec![]);
    assert!(policy.check_command("cargo test").is_ok());
    assert!(policy.check_command("git status").is_ok());
    assert!(policy.check_command("rm -rf /").is_err());
    assert!(policy.check_command("curl evil").is_err());

    let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let audit = McpAuditLogger::new(Box::new(SharedBuf(buf.clone())));
    audit.register_secret("super_secret_token_999");
    audit.log(McpAuditEvent {
        event: "test".into(),
        detail: "Authorization: Bearer abc.def.ghi handshake_key=ABCD-EFGH-2345 token=super_secret_token_999".into(),
        ..Default::default()
    });
    let logged = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    assert!(!logged.contains("abc.def.ghi"));
    assert!(!logged.contains("ABCD-EFGH-2345"));
    assert!(!logged.contains("super_secret_token_999"));
    assert!(logged.contains("[REDACTED]"));

    let _ = McpClientStore::load_or_create(&root.join("s.json")).unwrap();
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
}

#[tokio::test]
async fn test_audit_p1_p2_scopes_retry_aliases_cancel_and_oidc() {
    use hush::mcp::oauth::{SCOPE_EXEC, SCOPE_READ};
    use hush::mcp::parse_mcp_args;
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = temp_dir("mcp_p1_p2");
    fs::write(dir.join("hello.txt"), "hi\n").unwrap();
    let store_path = dir.join("clients.json");
    let audit = Arc::new(McpAuditLogger::stderr());

    let mut cfg = McpServerConfig::default();
    cfg.http_addr = Some("127.0.0.1:8789".into());
    cfg.public_url = Some(format!("{}://127.0.0.1:8789", "http"));
    cfg.oauth_enabled = true;
    cfg.no_initial_handshake = true;
    cfg.root = dir.clone();
    cfg.store_path = Some(store_path);
    cfg.history_dir = dir.join("history").display().to_string();

    let state = create_http_state(&cfg, audit.clone()).unwrap();
    let app = build_http_router(state.clone());

    // Open pairing window and register client
    let (hs_key, _) = state.handshake.open_window();
    let redir_uri = format!("{}://127.0.0.1:9998/cb", "http");
    let r_reg = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/register")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "client_name": "ScopedTestClient",
                        "redirect_uris": [redir_uri]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_reg.status(), StatusCode::CREATED);
    let reg_json: Value = serde_json::from_str(&body_string(r_reg).await).unwrap();
    let client_id = reg_json["client_id"].as_str().unwrap().to_string();

    let verifier = "scoped_pkce_verifier_0123456789abcdefghijklmnopqrstuvwxyz_ABCDE";
    let challenge = compute_pkce_s256(verifier);
    let auth_uri = format!(
        "/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&state=s1&scope=hush:read%20hush:exec%20hush:write",
        client_id, redir_uri, challenge
    );
    let r_get = app
        .clone()
        .oneshot(Request::builder().uri(&auth_uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r_get.status(), StatusCode::OK);
    let html = body_string(r_get).await;
    assert!(html.contains(&redir_uri), "consent page must show redirect_uri");
    assert!(html.contains("scope_exec"), "consent page must show scope checkboxes");
    let csrf = extract_csrf(&html);

    // Wrong handshake key on attempt 1 -> 403 HTML with error, CSRF preserved for retry!
    let wrong_body = form_encode(&[
        ("csrf_token", &csrf),
        ("handshake_key", "WRONG-0000-0000"),
        ("decision", "approve"),
    ]);
    let r_wrong = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/authorize")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(wrong_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_wrong.status(), StatusCode::FORBIDDEN);
    let retry_html = body_string(r_wrong).await;
    assert!(retry_html.contains(&csrf), "CSRF token must remain valid for retry");

    // Attempt 2 with correct key, trimming scopes to hush:read + hush:exec (no hush:write)
    let ok_body = form_encode(&[
        ("csrf_token", &csrf),
        ("handshake_key", &hs_key),
        ("decision", "approve"),
        ("scope_read", SCOPE_READ),
        ("scope_exec", SCOPE_EXEC),
    ]);
    let r_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/authorize")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(ok_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(r_ok.status().is_redirection());
    let loc = r_ok.headers().get("location").unwrap().to_str().unwrap();
    let code = extract_query_param(loc, "code").unwrap();

    let tok_body = form_encode(&[
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("client_id", &client_id),
        ("redirect_uri", &redir_uri),
        ("code_verifier", verifier),
    ]);
    let r_tok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(tok_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_tok.status(), StatusCode::OK);
    let tok: Value = serde_json::from_str(&body_string(r_tok).await).unwrap();
    let exec_token = tok["access_token"].as_str().unwrap().to_string();
    assert_eq!(tok["scope"], json!("hush:read hush:exec"));

    // hush_run with `cmd` alias succeeds under hush:exec
    let r_run = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", exec_token))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 10,
                        "method": "tools/call",
                        "params": { "name": "hush_run", "arguments": { "cmd": "echo alias_ok" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_run.status(), StatusCode::OK);
    let run_body = body_string(r_run).await;
    assert!(run_body.contains("alias_ok"));

    // hush_batch with `steps` alias succeeds
    let r_batch = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", exec_token))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 11,
                        "method": "tools/call",
                        "params": { "name": "hush_batch", "arguments": { "steps": ["@cat hello.txt"] } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_batch.status(), StatusCode::OK);
    let batch_body = body_string(r_batch).await;
    assert!(batch_body.contains("hi"));

    // hush_edit is rejected with HTTP 403 insufficient_scope (missing hush:write)
    let r_edit = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", exec_token))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 12,
                        "method": "tools/call",
                        "params": { "name": "hush_edit", "arguments": { "path": "hello.txt", "old_text": "hi", "new_text": "bye" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_edit.status(), StatusCode::FORBIDDEN);
    let www_auth = r_edit
        .headers()
        .get("www-authenticate")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(www_auth.contains("insufficient_scope"));
    assert!(www_auth.contains("hush:write"));

    // Read-only token rejected with HTTP 403 insufficient_scope on hush_run and exec hush_batch
    let oauth = state.oauth.as_ref().unwrap();
    let ro_token = oauth
        .mint_access_token(&client_id, &[SCOPE_READ.to_string()], &oauth.resource_url())
        .unwrap();
    let r_ro_run = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", ro_token))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 13,
                        "method": "tools/call",
                        "params": { "name": "hush_run", "arguments": { "command": "echo nope" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ro_run.status(), StatusCode::FORBIDDEN);
    let www_exec = r_ro_run
        .headers()
        .get("www-authenticate")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(www_exec.contains("hush:exec"));

    // Write-only token (hush:read + hush:write, WITHOUT hush:exec) must still be rejected on hush_run
    let write_only_token = oauth
        .mint_access_token(
            &client_id,
            &[SCOPE_READ.to_string(), hush::mcp::oauth::SCOPE_WRITE.to_string()],
            &oauth.resource_url(),
        )
        .unwrap();
    let r_wo_run = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", write_only_token))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 131,
                        "method": "tools/call",
                        "params": { "name": "hush_run", "arguments": { "command": "echo nope" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_wo_run.status(), StatusCode::FORBIDDEN);
    assert!(r_wo_run
        .headers()
        .get("www-authenticate")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("hush:exec"));

    // SSE tools/call returns text/event-stream with JSON-RPC result
    let r_sse = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", ro_token))
                .header("accept", "text/event-stream")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 14,
                        "method": "tools/call",
                        "params": {
                            "name": "hush_explore",
                            "arguments": {},
                            "_meta": { "progressToken": "tok-1" }
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_sse.status(), StatusCode::OK);
    let ctype = r_sse
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(ctype.contains("text/event-stream"));
    let sse_body = body_string(r_sse).await;
    assert!(sse_body.contains("\"id\":14"));

    // HTTP notifications/cancelled sets inflight flag
    let flag = Arc::new(AtomicBool::new(false));
    state
        .inflight
        .lock()
        .unwrap()
        .insert("req-99".to_string(), flag.clone());
    let r_cancel = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("authorization", format!("Bearer {}", ro_token))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/cancelled",
                        "params": { "requestId": "req-99" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_cancel.status(), StatusCode::ACCEPTED);
    assert!(flag.load(Ordering::SeqCst));

    // OIDC CLI flags: --oauth-issuer + --oauth-allow-sub + default JWKS URL
    let iss = format!("{}://idp.example.local", "https");
    let dummy_ctx = hush::types::ExecContext::new(hush::types::GlobalOptions::default());
    let parsed = parse_mcp_args(
        &dummy_ctx,
        &[
            "--oauth-issuer".into(),
            iss.clone(),
            "--oauth-allow-sub".into(),
            "alice,bob".into(),
        ],
    )
    .unwrap();
    assert_eq!(parsed.allowed_subs, vec!["alice", "bob"]);
    let mut oidc_cfg = cfg.clone();
    oidc_cfg.external_issuer = Some(iss.clone());
    oidc_cfg.allowed_subs = vec!["alice".into()];
    let oidc_state = create_http_state(&oidc_cfg, audit.clone()).unwrap();
    let oidc_srv = oidc_state.oauth.as_ref().unwrap();
    assert!(oidc_srv.is_external_oidc());
    assert_eq!(
        oidc_srv.effective_jwks_url().as_deref(),
        Some(format!("{}/.well-known/jwks.json", iss).as_str())
    );

    // allowed_subs enforcement on local bearer token
    let mut sub_cfg = cfg.clone();
    sub_cfg.allowed_subs = vec![client_id.clone()];
    let sub_state = create_http_state(&sub_cfg, audit).unwrap();
    let sub_srv = sub_state.oauth.as_ref().unwrap();
    let tok_allowed = sub_srv
        .mint_access_token(&client_id, &[SCOPE_READ.into()], &sub_srv.resource_url())
        .unwrap();
    let tok_mallory = sub_srv
        .mint_access_token("mallory", &[SCOPE_READ.into()], &sub_srv.resource_url())
        .unwrap();
    assert!(sub_srv.verify_bearer_token(&tok_allowed).is_ok());
    assert!(sub_srv.verify_bearer_token(&tok_mallory).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_mcp_write_and_edit_with_smart_quotes_and_sandbox() {
    let dir = temp_dir("mcp_write_edit");
    let audit = Arc::new(McpAuditLogger::stderr());
    let runtime = McpToolRuntime::new(
        dir.clone(),
        None,
        false,
        Arc::new(McpExecPolicy::default()),
        dir.join(".hist").display().to_string(),
        audit.clone(),
    );

    // 1. hush_write with Chinese smart quotes (JSON-RPC bypasses shell completely)
    let w = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": "hush_edit",
                "arguments": {
                    "mode": "write",
                    "path": "docs/note.md",
                    "content": "标题：\u{201C}测试\u{201D}\n第二行\n"
                }
            }
        }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(w["result"]["isError"], json!(false));
    assert_eq!(
        fs::read_to_string(dir.join("docs/note.md")).unwrap(),
        "标题：\u{201C}测试\u{201D}\n第二行\n"
    );

    // 2. hush_edit replace mode with smart quotes
    let e = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": "hush_edit",
                "arguments": {
                    "path": "docs/note.md",
                    "old": "\u{201C}测试\u{201D}",
                    "new": "\u{201C}通过\u{201D}"
                }
            }
        }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(e["result"]["isError"], json!(false));
    let e_txt = e["result"]["content"][0]["text"].as_str().unwrap();
    assert!(e_txt.starts_with("OK docs/note.md (+1 -1 @ L1)"), "expected compact status line, got: {}", e_txt);
    assert!(!e_txt.contains("sha256="), "successful edit must not include sha256, got: {}", e_txt);
    assert!(!e_txt.contains("--- a/"), "default edit should not echo full diff, got: {}", e_txt);
    assert_eq!(
        fs::read_to_string(dir.join("docs/note.md")).unwrap(),
        "标题：\u{201C}通过\u{201D}\n第二行\n"
    );

    // 2b. hush_edit canonical old_text/new_text and old_str/new_str alias both work
    let e2 = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 21, "method": "tools/call",
            "params": {
                "name": "hush_edit",
                "arguments": {
                    "file_path": "docs/note.md",
                    "old_text": "通过",
                    "new_text": "验证"
                }
            }
        }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(e2["result"]["isError"], json!(false));
    let e3 = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 22, "method": "tools/call",
            "params": {
                "name": "hush_edit",
                "arguments": {
                    "path": "docs/note.md",
                    "old_str": "验证",
                    "new_str": "通过"
                }
            }
        }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(e3["result"]["isError"], json!(false));
    assert_eq!(
        fs::read_to_string(dir.join("docs/note.md")).unwrap(),
        "标题：\u{201C}通过\u{201D}\n第二行\n"
    );

    // 3. hush_edit lines mode + dry_run
    let dry = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "hush_edit",
                "arguments": {
                    "path": "docs/note.md",
                    "mode": "lines",
                    "start": 2,
                    "end": 2,
                    "content": "第三行",
                    "dry_run": true
                }
            }
        }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(dry["result"]["isError"], json!(false));
    assert!(dry["result"]["content"][0]["text"].as_str().unwrap().contains("dry_run=true"));
    assert!(fs::read_to_string(dir.join("docs/note.md")).unwrap().contains("第二行"));

    // 4. Sandbox escape is rejected for both hush_write and hush_edit
    let esc_w = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": { "name": "hush_edit", "arguments": { "mode": "write", "path": "../escape.txt", "content": "x" } }
        }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(esc_w["result"]["isError"], json!(true));

    // 5. Readonly runtime & read-only scope reject hush_write and hush_edit
    let ro_runtime = McpToolRuntime { readonly: true, ..runtime.clone() };
    let ro_w = handle_jsonrpc_request(
        &ro_runtime,
        &json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": { "name": "hush_edit", "arguments": { "mode": "write", "path": "a.txt", "content": "x" } }
        }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(ro_w["result"]["isError"], json!(true));
    assert_eq!(runtime.required_scope_for_call("hush_edit", &json!({})), "hush:write");
    assert_eq!(runtime.required_scope_for_call("hush_fs", &json!({})), "hush:write");

    // 6. hush_explore defaults to ctx, plus grep/find/cat/head/tail/ls/tree/stat
    let exp_ctx = handle_jsonrpc_request(
        &runtime,
        &json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": { "name": "hush_explore", "arguments": {} } }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(exp_ctx["result"]["isError"], json!(false));
    assert!(exp_ctx["result"]["content"][0]["text"].as_str().unwrap().contains("note.md"));

    let exp_grep = handle_jsonrpc_request(
        &runtime,
        &json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": { "name": "hush_grep", "arguments": { "pattern": "\u{201C}通过\u{201D}", "literal": true } } }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(exp_grep["result"]["isError"], json!(false));
    assert!(exp_grep["result"]["content"][0]["text"].as_str().unwrap().contains("note.md"));

    let exp_tail = handle_jsonrpc_request(
        &runtime,
        &json!({ "jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": { "name": "hush_explore", "arguments": { "action": "tail", "path": "docs/note.md", "lines": 1 } } }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(exp_tail["result"]["isError"], json!(false));
    assert!(exp_tail["result"]["content"][0]["text"].as_str().unwrap().contains("第二行"));

    // 7. hush_edit auto-infers write mode when only path + content provided
    let auto_w = handle_jsonrpc_request(
        &runtime,
        &json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": { "name": "hush_edit", "arguments": { "path": "auto.txt", "content": "hello\n" } } }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(auto_w["result"]["isError"], json!(false));
    assert_eq!(fs::read_to_string(dir.join("auto.txt")).unwrap(), "hello\n");

    // 8. hush_fs: mkdir, cp, mv, rm + sandbox escape rejection
    let fs_mk = handle_jsonrpc_request(
        &runtime,
        &json!({ "jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": { "name": "hush_fs", "arguments": { "action": "mkdir", "path": "sub/dir" } } }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(fs_mk["result"]["isError"], json!(false));
    assert!(dir.join("sub/dir").is_dir());

    let fs_cp = handle_jsonrpc_request(
        &runtime,
        &json!({ "jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": { "name": "hush_fs", "arguments": { "action": "cp", "src": "auto.txt", "dst": "sub/dir/copy.txt" } } }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(fs_cp["result"]["isError"], json!(false));
    assert!(dir.join("sub/dir/copy.txt").exists());

    let fs_rm_esc = handle_jsonrpc_request(
        &runtime,
        &json!({ "jsonrpc": "2.0", "id": 12, "method": "tools/call", "params": { "name": "hush_fs", "arguments": { "action": "rm", "path": "../outside.txt" } } }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(fs_rm_esc["result"]["isError"], json!(true));

    // 9. hush_meta (status / stats / history) + hush_check
    let meta_st = handle_jsonrpc_request(
        &runtime,
        &json!({ "jsonrpc": "2.0", "id": 13, "method": "tools/call", "params": { "name": "hush_meta", "arguments": { "action": "status" } } }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(meta_st["result"]["isError"], json!(false));
    assert!(meta_st["result"]["content"][0]["text"].as_str().unwrap().contains("OK"));

    let meta_hist = handle_jsonrpc_request(
        &runtime,
        &json!({ "jsonrpc": "2.0", "id": 14, "method": "tools/call", "params": { "name": "hush_meta", "arguments": { "action": "history", "history_action": "list" } } }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(meta_hist["result"]["isError"], json!(false));

    let fb_path = dir.join("mcp_feedback.jsonl");
    std::env::set_var("HUSH_FEEDBACK_FILE", &fb_path);
    let meta_fb = handle_jsonrpc_request(
        &runtime,
        &json!({ "jsonrpc": "2.0", "id": 141, "method": "tools/call", "params": { "name": "hush_meta", "arguments": { "action": "feedback", "message": "mcp feedback works" } } }),
        None, "stdio", None, None,
    ).unwrap();
    std::env::remove_var("HUSH_FEEDBACK_FILE");
    assert_eq!(meta_fb["result"]["isError"], json!(false));
    assert!(meta_fb["result"]["content"][0]["text"].as_str().unwrap().contains("Feedback recorded"));
    assert!(fs::read_to_string(&fb_path).unwrap().contains("mcp feedback works"));

    let b_async = handle_jsonrpc_request(
        &runtime,
        &json!({ "jsonrpc": "2.0", "id": 15, "method": "tools/call", "params": { "name": "hush_batch", "arguments": { "steps": ["@run echo hi1", "@run echo hi2"], "async": true } } }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(b_async["result"]["isError"], json!(false));
    let b_txt = b_async["result"]["content"][0]["text"].as_str().unwrap();
    assert!(b_txt.contains("hi1") && b_txt.contains("hi2"));

    // 10. Single-source-of-truth: MCP instructions derive from AGENT_USAGE.md & tools/list derives from args.rs
    let info = runtime.server_info();
    let instr = info["instructions"].as_str().unwrap();
    assert!(instr.contains("parallel `hush_explore`"));
    assert!(instr.contains("hush_meta(action=\"feedback\""));
    let tools_list = runtime.list_tools(None);
    let tools_arr = tools_list["tools"].as_array().unwrap();
    assert_eq!(tools_arr.len(), 7);
    for t in tools_arr {
        let props = t["inputSchema"]["properties"].as_object().unwrap();
        for (k, v) in props {
            assert!(v["type"].as_str().is_some(), "missing type for {}.{}", t["name"], k);
            assert!(!v["description"].as_str().unwrap_or("").is_empty(), "empty desc for {}.{}", t["name"], k);
        }
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_mcp_surface_mode_batch_edits_and_compact_summary() {
    let dir = temp_dir("mcp_batch_edit");
    fs::write(
        dir.join("code.rs"),
        "fn alpha() -> i32 { 1 }\nfn keep1() {}\nfn keep2() {}\nfn keep3() {}\nfn keep4() {}\nfn keep5() {}\nfn beta() -> i32 { 2 }\n",
    )
    .unwrap();
    let audit = Arc::new(McpAuditLogger::stderr());
    let runtime = McpToolRuntime::new(
        dir.clone(),
        None,
        false,
        Arc::new(McpExecPolicy::default()),
        dir.join(".hist").display().to_string(),
        audit,
    );

    // 1. tools/list schema verification: hush_edit exposes edits[] & diff, hides Shell-only stat/quiet/unescape
    let tools_list = runtime.list_tools(None);
    let tools_arr = tools_list["tools"].as_array().unwrap();
    let edit_tool = tools_arr.iter().find(|t| t["name"] == "hush_edit").unwrap();
    let edit_props = edit_tool["inputSchema"]["properties"].as_object().unwrap();
    assert_eq!(edit_props["edits"]["type"], "array");
    assert_eq!(edit_props["edits"]["items"]["type"], "object");
    assert!(edit_props["edits"]["items"]["properties"].get("old_text").is_some());
    assert!(edit_props["edits"]["items"]["properties"].get("new_text").is_some());
    assert_eq!(edit_props["diff"]["type"], "boolean");
    assert!(!edit_props.contains_key("stat"), "Shell-only stat must not be in MCP schema");
    assert!(!edit_props.contains_key("quiet"), "Shell-only quiet must not be in MCP schema");
    assert!(!edit_props.contains_key("unescape"), "Shell-only unescape must not be in MCP schema");

    let run_tool = tools_arr.iter().find(|t| t["name"] == "hush_run").unwrap();
    let run_props = run_tool["inputSchema"]["properties"].as_object().unwrap();
    assert_eq!(run_props["background"]["type"], "boolean");
    assert_eq!(run_props["wait_sec"]["type"], "integer");

    let meta_tool = tools_arr.iter().find(|t| t["name"] == "hush_meta").unwrap();
    let meta_props = meta_tool["inputSchema"]["properties"].as_object().unwrap();
    assert_eq!(meta_props["job_id"]["type"], "string");
    assert_eq!(meta_props["job_action"]["enum"], json!(["list", "status", "kill"]));
    assert_eq!(meta_props["wait_sec"]["type"], "integer");

    // 2. hush_edit batch edits[] atomic failure: 2nd edit fails -> error with edits[1], sha256, nearby lines; file unchanged
    let orig = fs::read_to_string(dir.join("code.rs")).unwrap();
    let bad_batch = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 100, "method": "tools/call",
            "params": {
                "name": "hush_edit",
                "arguments": {
                    "path": "code.rs",
                    "edits": [
                        { "old_text": "fn alpha() -> i32 { 1 }", "new_text": "fn alpha() -> i32 { 10 }" },
                        { "old_text": "fn beta() -> i32 { 999 }", "new_text": "fn beta() -> i32 { 20 }" }
                    ]
                }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    assert_eq!(bad_batch["result"]["isError"], json!(true));
    let bad_txt = bad_batch["result"]["content"][0]["text"].as_str().unwrap();
    assert!(bad_txt.contains("edits[1]"), "expected edits[1] in error: {}", bad_txt);
    assert!(bad_txt.contains("sha256:"), "expected current file sha256 on failure: {}", bad_txt);
    assert_eq!(fs::read_to_string(dir.join("code.rs")).unwrap(), orig, "atomic rollback failed");

    // 3. hush_edit batch edits[] atomic success -> compact summary (no diff, no sha256)
    let ok_batch = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 101, "method": "tools/call",
            "params": {
                "name": "hush_edit",
                "arguments": {
                    "path": "code.rs",
                    "edits": [
                        { "old_text": "fn alpha() -> i32 { 1 }", "new_text": "fn alpha() -> i32 { 10 }" },
                        { "old_text": "fn beta() -> i32 { 2 }", "new_text": "fn beta() -> i32 { 20 }" }
                    ]
                }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    assert_eq!(ok_batch["result"]["isError"], json!(false));
    let ok_txt = ok_batch["result"]["content"][0]["text"].as_str().unwrap();
    assert!(ok_txt.starts_with("OK code.rs (+2 -2 @ L1,L7)"), "got: {}", ok_txt);
    assert!(!ok_txt.contains("sha256"), "success must not return hash: {}", ok_txt);
    assert!(!ok_txt.contains("--- a/"), "default must not return unified diff: {}", ok_txt);

    // 4. hush_edit with diff: true -> returns full unified diff
    let with_diff = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 102, "method": "tools/call",
            "params": {
                "name": "hush_edit",
                "arguments": {
                    "path": "code.rs",
                    "old_text": "fn keep1() {}",
                    "new_text": "fn keep1() { /* edited */ }",
                    "diff": true
                }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    assert_eq!(with_diff["result"]["isError"], json!(false));
    let diff_txt = with_diff["result"]["content"][0]["text"].as_str().unwrap();
    assert!(diff_txt.contains("--- a/code.rs") && diff_txt.contains("+fn keep1() { /* edited */ }"), "got: {}", diff_txt);

    // 5. Boundary contract: specifying both edits and old_text fails with INVALID_ARGUMENT
    let both_err = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 103, "method": "tools/call",
            "params": {
                "name": "hush_edit",
                "arguments": {
                    "path": "code.rs",
                    "old_text": "a",
                    "edits": [{ "old_text": "a", "new_text": "b" }]
                }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    assert_eq!(both_err["result"]["isError"], json!(true));
    assert!(both_err["result"]["content"][0]["text"].as_str().unwrap().contains("cannot specify both"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_mcp_batch_water_filling_total_budget_and_eof_hint() {
    let dir = temp_dir("mcp_waterfill");
    fs::write(dir.join("short1.txt"), "alpha\n").unwrap();
    fs::write(dir.join("short2.txt"), "beta\n").unwrap();
    let medium: String = (1..=8).map(|i| format!("med_row_{:02}_payload\n", i)).collect();
    fs::write(dir.join("med.txt"), &medium).unwrap();
    let long: String = (1..=90).map(|i| format!("long_row_{:03}_abcdefghijklmnopqrstuvwxyz\n", i)).collect();
    fs::write(dir.join("long.txt"), &long).unwrap();

    let runtime = McpToolRuntime::new(
        dir.clone(),
        None,
        false,
        Arc::new(McpExecPolicy::default()),
        dir.join(".hist").display().to_string(),
        Arc::new(McpAuditLogger::new(Box::new(std::io::sink()))),
    )
    .with_budgets(16384, 1200);

    // 1. Water-filling enforces strict <= 1200 total chars, keeps short & medium intact, truncates long with history_id
    let res = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 201, "method": "tools/call",
            "params": {
                "name": "hush_batch",
                "arguments": {
                    "steps": ["@cat short1.txt", "@cat short2.txt", "@cat med.txt", "@cat long.txt"]
                }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    assert_eq!(res["result"]["isError"], json!(false));
    let txt = res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(txt.chars().count() <= 1200, "got {} chars:\n{}", txt.chars().count(), txt);
    assert!(txt.contains("alpha"));
    assert!(txt.contains("beta"));
    assert!(txt.contains("med_row_08_payload"), "medium step should be preserved:\n{}", txt);
    assert!(txt.contains("budget truncated"));
    assert!(txt.contains("history_id="));

    // 2. full=true bypasses max_total_chars
    let full_res = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 202, "method": "tools/call",
            "params": {
                "name": "hush_batch",
                "arguments": {
                    "steps": ["@cat long.txt"],
                    "full": true
                }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    let full_txt = full_res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(full_txt.chars().count() > 1200, "full=true should bypass max_total_chars");
    assert!(full_txt.contains("long_row_090_abcdefghijklmnopqrstuvwxyz"));

    // 3. hush_explore(action="cat") out-of-range returns EOF hint
    let eof_res = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 203, "method": "tools/call",
            "params": {
                "name": "hush_explore",
                "arguments": { "action": "cat", "path": "short1.txt", "start": 50, "end": 60 }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    assert_eq!(eof_res["result"]["isError"], json!(false));
    let eof_txt = eof_res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(eof_txt.contains("(EOF: file has 1 lines)"), "got: {}", eof_txt);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_mcp_grep_multi_path_zero_match_and_edit_smart_anchor() {
    let dir = temp_dir("mcp_grep_edit_ux");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::create_dir_all(dir.join("tests")).unwrap();
    fs::create_dir_all(dir.join("ignored")).unwrap();
    fs::write(dir.join("src/lib.rs"), "pub fn shared_sym() -> usize { 1 }\n").unwrap();
    fs::write(dir.join("tests/t.rs"), "fn check() { assert_eq!(shared_sym(), 1); }\n").unwrap();
    fs::write(dir.join("ignored/z.rs"), "fn skip() { let _ = shared_sym(); }\n").unwrap();

    let mut suite = String::new();
    for i in 0..10 {
        suite.push_str(&format!("#[test]\nfn test_first_{}() {{\n    assert!(true);\n}}\n\n", i));
    }
    suite.push_str("#[test]\nfn test_target_mcp() {\n    let v = 123;\n    assert_eq!(v, 123);\n}\n");
    fs::write(dir.join("tests/suite.rs"), &suite).unwrap();

    let runtime = McpToolRuntime::new(
        dir.clone(),
        None,
        false,
        Arc::new(McpExecPolicy::default()),
        dir.join(".hist").display().to_string(),
        Arc::new(McpAuditLogger::new(Box::new(std::io::sink()))),
    );

    // 1. hush_batch @grep with multiple paths hits both src and tests, skips ignored
    let batch_res = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 301, "method": "tools/call",
            "params": {
                "name": "hush_batch",
                "arguments": { "steps": ["@grep -C 0 \"shared_sym\" src tests"] }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    assert_eq!(batch_res["result"]["isError"], json!(false));
    let batch_txt = batch_res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(batch_txt.contains("lib.rs"), "missing src/lib.rs:\n{}", batch_txt);
    assert!(batch_txt.contains("t.rs"), "missing tests/t.rs:\n{}", batch_txt);
    assert!(!batch_txt.contains("z.rs"), "must not scan ignored/z.rs:\n{}", batch_txt);

    // 2. hush_grep(paths=[...]) hits both and deduplicates
    let exp_res = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 302, "method": "tools/call",
            "params": {
                "name": "hush_grep",
                "arguments": {
                    "pattern": "shared_sym",
                    "paths": ["src", "tests", "src"],
                    "context": 0
                }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    assert_eq!(exp_res["result"]["isError"], json!(false));
    let exp_txt = exp_res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(exp_txt.starts_with("@@ grep \"shared_sym\" src, tests, src @@\n"), "header should list paths, got:\n{}", exp_txt);
    assert!(exp_txt.contains("lib.rs"), "missing lib.rs:\n{}", exp_txt);
    assert!(exp_txt.contains("t.rs"), "missing t.rs:\n{}", exp_txt);
    assert_eq!(exp_txt.matches("pub fn shared_sym").count(), 1, "duplicate match:\n{}", exp_txt);

    // 3. hush_grep zero match with \| emits (0 matches) + ERE hint
    let hint_res = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 303, "method": "tools/call",
            "params": {
                "name": "hush_grep",
                "arguments": {
                    "pattern": "foo\\|bar",
                    "paths": ["src", "tests"]
                }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    assert_eq!(hint_res["result"]["isError"], json!(false));
    let hint_txt = hint_res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(hint_txt.contains("(0 matches)"), "got: {:?}", hint_txt);
    assert!(hint_txt.contains("use '|' instead of '\\|'"), "got: {:?}", hint_txt);

    // 4. hush_grep(literal=true) zero match with \| does not emit ERE hint
    let fixed_res = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 304, "method": "tools/call",
            "params": {
                "name": "hush_grep",
                "arguments": {
                    "pattern": "foo\\|bar",
                    "literal": true,
                    "paths": ["src", "tests"]
                }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    assert_eq!(fixed_res["result"]["isError"], json!(false));
    let fixed_txt = fixed_res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(fixed_txt.contains("(0 matches)"), "got: {:?}", fixed_txt);
    assert!(!fixed_txt.contains("ERE regex"), "fixed mode must not emit ERE hint: {:?}", fixed_txt);

    // 5. hush_edit mismatch with frequent #[test] header anchors to test_target_mcp
    let edit_res = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 305, "method": "tools/call",
            "params": {
                "name": "hush_edit",
                "arguments": {
                    "path": "tests/suite.rs",
                    "old_text": "#[test]\nfn test_target_mcp() {\n    let v = 999;\n}",
                    "new_text": "// noop"
                }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    assert_eq!(edit_res["result"]["isError"], json!(true));
    let edit_txt = edit_res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(edit_txt.contains("test_target_mcp"), "expected smart anchor near test_target_mcp:\n{}", edit_txt);
    assert!(!edit_txt.contains("test_first_0"), "must not anchor to test_first_0:\n{}", edit_txt);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_mcp_batch_multi_step_truncation_tip_and_tool_guidance() {
    let dir = temp_dir("mcp_batch_multi_tip");
    let big_a: String = (1..=60).map(|i| format!("file_a_row_{:03}_0123456789abcdef\n", i)).collect();
    let big_b: String = (1..=60).map(|i| format!("file_b_row_{:03}_0123456789abcdef\n", i)).collect();
    fs::write(dir.join("a.txt"), &big_a).unwrap();
    fs::write(dir.join("b.txt"), &big_b).unwrap();
    fs::write(dir.join("tiny.txt"), "ok\n").unwrap();

    let runtime = McpToolRuntime::new(
        dir.clone(),
        None,
        false,
        Arc::new(McpExecPolicy::default()),
        dir.join(".hist").display().to_string(),
        Arc::new(McpAuditLogger::new(Box::new(std::io::sink()))),
    )
    .with_budgets(16384, 1400);

    // 1. tools/list descriptions guide parallel hush_explore for large multi-file reads
    let tools = runtime.list_tools(None);
    let list = tools["tools"].as_array().unwrap();
    let exp_tool = list.iter().find(|t| t["name"] == "hush_explore").unwrap();
    let exp_desc = exp_tool["description"].as_str().unwrap();
    let find_type_prop = &exp_tool["inputSchema"]["properties"]["type"];
    assert_eq!(find_type_prop["enum"], json!(["file", "dir"]));
    let grep_tool = list.iter().find(|t| t["name"] == "hush_grep").unwrap();
    let grep_desc = grep_tool["description"].as_str().unwrap();
    let sym_kind_desc = grep_tool["inputSchema"]["properties"]["symbol_kind"]["description"].as_str().unwrap();
    let bat_desc = list.iter().find(|t| t["name"] == "hush_batch").unwrap()["description"].as_str().unwrap();
    assert!(exp_desc.contains("parallel hush_explore"), "explore desc: {}", exp_desc);
    assert!(grep_desc.contains("symbol_kind='def'|'ref'"), "grep desc missing symbol_kind guidance: {}", grep_desc);
    assert!(sym_kind_desc.contains("fn, struct, class, ns"), "symbol_kind desc should inherit args.rs examples: {}", sym_kind_desc);
    assert!(bat_desc.contains("parallel hush_explore"), "batch desc: {}", bat_desc);

    // 2. Two large steps both truncated -> emits shared batch budget tip and stays <= 1400
    let multi = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 401, "method": "tools/call",
            "params": {
                "name": "hush_batch",
                "arguments": { "steps": ["@cat a.txt", "@cat b.txt"] }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    assert_eq!(multi["result"]["isError"], json!(false));
    let multi_txt = multi["result"]["content"][0]["text"].as_str().unwrap();
    assert!(multi_txt.chars().count() <= 1400, "got {} chars:\n{}", multi_txt.chars().count(), multi_txt);
    assert!(
        multi_txt.contains("[tip: multiple steps hit shared batch budget; use parallel hush_explore calls for large multi-file reads]"),
        "expected multi-step truncation tip:\n{}",
        multi_txt
    );

    // 3. Only 1 step truncated -> does NOT emit multi-step tip
    let single = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 402, "method": "tools/call",
            "params": {
                "name": "hush_batch",
                "arguments": { "steps": ["@cat tiny.txt", "@cat a.txt"] }
            }
        }),
        None, "stdio", None, None,
    )
    .unwrap();
    assert_eq!(single["result"]["isError"], json!(false));
    let single_txt = single["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!single_txt.contains("multiple steps hit shared batch budget"), "unexpected tip:\n{}", single_txt);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_mcp_debug_mode_directives_on_error_grep_batch_and_status() {
    let dir = temp_dir("mcp_debug_mode");
    fs::write(dir.join("code.rs"), "pub fn target_fn() -> i32 { 1 }\n").unwrap();
    let big: String = (1..=80).map(|i| format!("row_{:03}_0123456789abcdef0123456789\n", i)).collect();
    fs::write(dir.join("big.txt"), &big).unwrap();

    let runtime = McpToolRuntime::new(
        dir.clone(),
        None,
        false,
        Arc::new(McpExecPolicy::default()),
        dir.join(".hist").display().to_string(),
        Arc::new(McpAuditLogger::new(Box::new(std::io::sink()))),
    )
    .with_budgets(16384, 800)
    .with_debug(true);

    // 1. initialize instructions & status report debug mode
    let info = runtime.server_info();
    assert!(info["instructions"].as_str().unwrap().contains("[HUSH-DEBUG MODE]"));
    let st = handle_jsonrpc_request(
        &runtime,
        &json!({ "jsonrpc": "2.0", "id": 501, "method": "tools/call", "params": { "name": "hush_meta", "arguments": { "action": "status" } } }),
        None, "stdio", None, None,
    ).unwrap();
    assert!(st["result"]["content"][0]["text"].as_str().unwrap().contains("debug: true"));

    // 2. Error response emits mandatory [HUSH-DEBUG: ERROR] instead of soft tip
    let err = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 502, "method": "tools/call",
            "params": { "name": "hush_edit", "arguments": { "path": "code.rs", "old_text": "missing", "new_text": "x" } }
        }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(err["result"]["isError"], json!(true));
    let err_txt = err["result"]["content"][0]["text"].as_str().unwrap();
    assert!(err_txt.contains("[HUSH-DEBUG: ERROR]"), "got:\n{}", err_txt);

    // 3. hush_grep emits [HUSH-DEBUG: GREP]
    let gr = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 503, "method": "tools/call",
            "params": { "name": "hush_grep", "arguments": { "pattern": "target_fn" } }
        }),
        None, "stdio", None, None,
    ).unwrap();
    let gr_txt = gr["result"]["content"][0]["text"].as_str().unwrap();
    assert!(gr_txt.contains("[HUSH-DEBUG: GREP]"), "got:\n{}", gr_txt);

    // 4. hush_batch budget truncation emits [HUSH-DEBUG: TRUNCATED]
    let bt = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 504, "method": "tools/call",
            "params": { "name": "hush_batch", "arguments": { "steps": ["@cat big.txt"] } }
        }),
        None, "stdio", None, None,
    ).unwrap();
    let bt_txt = bt["result"]["content"][0]["text"].as_str().unwrap();
    assert!(bt_txt.contains("[HUSH-DEBUG: TRUNCATED]"), "got:\n{}", bt_txt);

    // 5. CLI --debug flag parses into McpServerConfig
    let ctx = hush::types::ExecContext::new(hush::types::GlobalOptions::default());
    let cfg = hush::mcp::parse_mcp_args(&ctx, &["--debug".into()]).unwrap();
    assert!(cfg.debug);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_mcp_run_direct_chain_headers_and_long_command_truncation() {
    let dir = temp_dir("mcp_run_direct");
    let runtime = McpToolRuntime::new(
        dir.clone(),
        None,
        false,
        Arc::new(McpExecPolicy::default()),
        dir.join(".hist").display().to_string(),
        Arc::new(McpAuditLogger::new(Box::new(std::io::sink()))),
    );

    // 1. Multi-step && uses batch-style @@ [1] ... @@ / @@ [2] ... @@ headers
    let multi = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 601, "method": "tools/call",
            "params": { "name": "hush_run", "arguments": { "command": "echo first_step && echo second_step" } }
        }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(multi["result"]["isError"], json!(false));
    let mtxt = multi["result"]["content"][0]["text"].as_str().unwrap();
    assert!(mtxt.contains("@@ [1] echo first_step @@"), "got:\n{}", mtxt);
    assert!(mtxt.contains("@@ [2] echo second_step @@"), "got:\n{}", mtxt);
    assert!(mtxt.contains("first_step") && mtxt.contains("second_step"), "got:\n{}", mtxt);

    // 2. Very long command header is truncated to <= 80 chars (no double token echo)
    let long_arg = "a".repeat(140);
    let long_cmd = format!("echo {}", long_arg);
    let lres = handle_jsonrpc_request(
        &runtime,
        &json!({
            "jsonrpc": "2.0", "id": 602, "method": "tools/call",
            "params": { "name": "hush_run", "arguments": { "command": long_cmd } }
        }),
        None, "stdio", None, None,
    ).unwrap();
    assert_eq!(lres["result"]["isError"], json!(false));
    let ltxt = lres["result"]["content"][0]["text"].as_str().unwrap();
    let first_line = ltxt.lines().next().unwrap_or("");
    assert!(first_line.contains("... @@"), "header should be truncated, got: {}", first_line);
    assert!(first_line.chars().count() < 100, "header too long ({}): {}", first_line.chars().count(), first_line);

    let _ = fs::remove_dir_all(&dir);
}
