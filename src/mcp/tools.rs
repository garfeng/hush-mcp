use crate::args::{format_command_help, format_mcp_help, CMD_EDIT, CMD_JOBS, CMD_RUN, CMD_WRITE, GLOBAL_FLAGS};
use crate::chunks::clamp_chars_head_tail;
use crate::debug_log::{clear_traces, new_stdio_session_id, take_traces, DebugEvent, DebugLogger};
use crate::denoise::{process_output, OutputRequest};
use crate::error::{format_edit_nearby_context, ApiError};
use crate::fs_ops::{
    edit_file_batch_replace, edit_file_lines, edit_file_replace, format_edit_compact_summary,
    format_write_summary, normalize_write_eol, read_text_file_bounded, write_file_atomic,
    ReplaceEdit,
};
use crate::jobs::{JobManager, JobSnapshot};
use crate::mcp::audit::{McpAuditEvent, McpAuditLogger};
use crate::sandbox::{load_user_sandbox_config, validate_sandbox_path, McpExecPolicy, SandboxPolicy};
use crate::shell::{
    classify_segments_access, exec_direct_argv, exec_direct_chain,
    exec_shell_raw, format_argv_display, parse_argv_chain, parse_command_chain,
    render_direct_chain_output, resolve_shell, SegmentAccess, ShellExecRequest,
};
use crate::stats::record_stat_full;
use crate::types::{ExecContext, GlobalOptions, CLIENT_INLINE_CHARS, CLI_NAME, CLI_VERSION};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
pub const SCOPE_READ: &str = "hush:read";
pub const SCOPE_EXEC: &str = "hush:exec";
pub const SCOPE_WRITE: &str = "hush:write";

#[derive(Debug, Clone)]
pub struct AuthPrincipal {
    pub client_id: String,
    pub subject: String,
    pub scopes: Vec<String>,
}

impl AuthPrincipal {
    pub fn has_scope(&self, scope: &str) -> bool { self.scopes.iter().any(|s| s == scope) }
    pub fn can_read(&self) -> bool { self.has_scope(SCOPE_READ) || self.has_scope(SCOPE_EXEC) || self.has_scope(SCOPE_WRITE) }
    pub fn can_exec(&self) -> bool { self.has_scope(SCOPE_EXEC) }
    pub fn can_write(&self) -> bool { self.has_scope(SCOPE_WRITE) }
}

#[derive(Clone)]
pub struct McpToolRuntime {
    pub workspace_root: PathBuf,
    pub sandbox_policy: SandboxPolicy,
    pub default_cwd: Option<PathBuf>,
    pub session_cwds: Arc<Mutex<HashMap<String, PathBuf>>>,
    pub jobs: Arc<JobManager>,
    pub readonly: bool,
    pub debug: bool,
    pub debug_logger: Arc<DebugLogger>,
    pub stdio_session_id: Arc<Mutex<String>>,
    pub exec_policy: Arc<McpExecPolicy>,
    pub history_dir: String,
    pub audit: Arc<McpAuditLogger>,
    pub default_max_chars: usize,
    pub max_total_chars: usize,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HushArgs {
    argv: Option<Vec<String>>,
    #[serde(alias = "cmd")]
    command: Option<String>,
    raw: bool,
    cwd: Option<String>,
    env: HashMap<String, String>,
    shell: Option<String>,
    #[serde(alias = "timeout", alias = "job_timeout")]
    timeout_sec: Option<i64>,
    background: bool,
    wait_sec: Option<u64>,
    full: bool,
    max_chars: usize,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EditItem {
    #[serde(alias = "old", alias = "old_str", alias = "old_string")]
    old_text: String,
    #[serde(alias = "new", alias = "new_str", alias = "new_string")]
    new_text: String,
    #[serde(alias = "all")]
    replace_all: bool,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EditArgs {
    #[serde(alias = "file_path", alias = "file")]
    path: String,
    #[serde(alias = "old", alias = "old_str", alias = "old_string")]
    old_text: Option<String>,
    #[serde(alias = "new", alias = "new_str", alias = "new_string")]
    new_text: Option<String>,
    #[serde(alias = "all")]
    replace_all: bool,
    edits: Option<Vec<EditItem>>,
    #[serde(alias = "start")]
    start_line: Option<usize>,
    #[serde(alias = "end")]
    end_line: Option<usize>,
    #[serde(alias = "text")]
    content: Option<String>,
    cwd: Option<String>,
    #[serde(alias = "expected_hash")]
    sha256: Option<String>,
    dry_run: bool,
    diff: bool,
    backup: bool,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct WriteArgs {
    #[serde(alias = "file_path", alias = "file")]
    path: String,
    #[serde(alias = "text")]
    content: String,
    append: bool,
    eol: Option<String>,
    cwd: Option<String>,
    #[serde(alias = "expected_hash")]
    sha256: Option<String>,
    dry_run: bool,
    backup: bool,
}

fn tool_def(name: &str, desc: &str, props: Value, req: &[&str], title: &str, ro: bool, destr: bool, idem: bool, open: bool) -> Value {
    let mut schema = json!({ "type": "object", "properties": props });
    if !req.is_empty() { schema["required"] = json!(req); }
    json!({
        "name": name, "description": desc, "inputSchema": schema,
        "annotations": { "title": title, "readOnlyHint": ro, "destructiveHint": destr, "idempotentHint": idem, "openWorldHint": open }
    })
}

impl McpToolRuntime {
    pub fn new(
        workspace_root: PathBuf,
        default_cwd: Option<PathBuf>,
        readonly: bool,
        exec_policy: Arc<McpExecPolicy>,
        history_dir: String,
        audit: Arc<McpAuditLogger>,
    ) -> Self {
        let user_cfg = load_user_sandbox_config();
        let sandbox_policy = SandboxPolicy::from_root(workspace_root.clone(), &user_cfg);
        Self {
            workspace_root,
            sandbox_policy,
            default_cwd,
            session_cwds: Arc::new(Mutex::new(HashMap::new())),
            jobs: Arc::new(JobManager::new()),
            readonly,
            debug: false,
            debug_logger: Arc::new(DebugLogger::new(false)),
            stdio_session_id: Arc::new(Mutex::new(new_stdio_session_id())),
            exec_policy,
            history_dir,
            audit,
            default_max_chars: CLIENT_INLINE_CHARS,
            max_total_chars: 0,
        }
    }

    pub fn with_budgets(mut self, default_max_chars: usize, max_total_chars: usize) -> Self {
        self.default_max_chars = if default_max_chars > 0 { default_max_chars } else { CLIENT_INLINE_CHARS };
        self.max_total_chars = max_total_chars;
        self
    }

    pub fn with_debug(mut self, debug: bool) -> Self {
        self.debug = debug;
        self.debug_logger = Arc::new(DebugLogger::new(debug));
        self
    }

    pub fn with_debug_dir(mut self, dir: PathBuf) -> Self {
        self.debug = true;
        self.debug_logger = Arc::new(DebugLogger::with_dir(true, Some(dir)));
        self
    }

    pub fn rotate_stdio_session(&self) {
        *self.stdio_session_id.lock().unwrap_or_else(|e| e.into_inner()) = new_stdio_session_id();
    }

    pub fn effective_session_cwd(&self, session_id: Option<&str>) -> PathBuf {
        if let Some(sid) = session_id {
            if let Some(p) = self.session_cwds.lock().unwrap_or_else(|e| e.into_inner()).get(sid).cloned() {
                return p;
            }
        }
        self.default_cwd.clone().unwrap_or_else(|| self.workspace_root.clone())
    }

    /// Single source of truth for updating a session's default cwd (used by `exec(argv=["cd", ...])`,
    /// MCP `roots/list`, and HTTP `X-Hush-Cwd`). Empty string resets to server default / `mcp_root`.
    pub fn set_session_cwd(&self, session_id: &str, raw_cwd: &str) -> Result<PathBuf, ApiError> {
        let trimmed = raw_cwd.trim();
        if trimmed.is_empty() {
            self.session_cwds.lock().unwrap_or_else(|e| e.into_inner()).remove(session_id);
            return Ok(self.default_cwd.clone().unwrap_or_else(|| self.workspace_root.clone()));
        }
        let base = self.effective_session_cwd(Some(session_id));
        let candidate = {
            let p = Path::new(trimmed);
            if p.is_absolute() { p.to_path_buf() } else { base.join(p) }
        };
        let validated = self.sandbox_policy.validate(&candidate)?;
        if !validated.is_dir() {
            return Err(ApiError::not_found(format!("directory not found: {}", validated.display())));
        }
        let mut map = self.session_cwds.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= 4096 && !map.contains_key(session_id) { map.clear(); }
        map.insert(session_id.to_string(), validated.clone());
        Ok(validated)
    }

    /// Parse a standard MCP `file://` root URI and apply it via `set_session_cwd`.
    pub fn set_session_cwd_from_file_uri(&self, session_id: &str, uri: &str) -> Option<PathBuf> {
        let path = file_uri_to_path(uri)?;
        self.set_session_cwd(session_id, &path.display().to_string()).ok()
    }

    pub fn clear_session(&self, session_id: &str) {
        self.session_cwds.lock().unwrap_or_else(|e| e.into_inner()).remove(session_id);
        self.jobs.kill_session_jobs(session_id);
    }

    pub fn build_exec_context(&self, readonly_override: bool, cwd_opt: Option<&str>, max_chars: usize, full_output: bool) -> ExecContext {
        self.build_exec_context_with_session(None, readonly_override, cwd_opt, max_chars, full_output)
    }

    pub fn build_exec_context_with_session(
        &self,
        session_id: Option<&str>,
        readonly_override: bool,
        cwd_opt: Option<&str>,
        max_chars: usize,
        full_output: bool,
    ) -> ExecContext {
        let mut opts = GlobalOptions::default();
        opts.readonly = self.readonly || readonly_override;
        opts.debug = self.debug;
        opts.full_output = full_output;
        opts.max_chars = if max_chars > 0 {
            max_chars
        } else if self.default_max_chars > 0 {
            self.default_max_chars
        } else {
            CLIENT_INLINE_CHARS
        };
        opts.mcp_mode = true;
        opts.env.insert("HUSH_IN_MCP".into(), "1".into());
        opts.history_dir = self.history_dir.clone();
        let base = self.effective_session_cwd(session_id);
        let eff = match cwd_opt.map(str::trim).filter(|s| !s.is_empty()) {
            Some(c) => {
                let p = Path::new(c);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    let primary = base.join(p);
                    if !primary.exists() && base != self.workspace_root {
                        let root_cand = self.workspace_root.join(p);
                        if root_cand.exists() && validate_sandbox_path(&self.workspace_root, &root_cand).is_ok() {
                            root_cand
                        } else {
                            primary
                        }
                    } else {
                        primary
                    }
                }
            }
            None => base,
        };
        opts.cwd = eff.display().to_string();
        let mut ctx = ExecContext::new(opts);
        ctx.sandbox_root = Some(self.workspace_root.clone());
        ctx.sandbox_policy = Some(self.sandbox_policy.clone());
        ctx.extra_clean_env = true;
        ctx.exec_policy = Some(self.exec_policy.clone());
        ctx
    }

    pub fn can_exec(&self, principal: Option<&AuthPrincipal>) -> bool {
        !self.readonly && principal.is_none_or(|p| p.can_exec())
    }
    pub fn can_write(&self, principal: Option<&AuthPrincipal>) -> bool {
        !self.readonly && principal.is_none_or(|p| p.can_write())
    }

    pub fn required_scope_for_call(&self, tool_name: &str, args: &Value) -> &'static str {
        match tool_name {
            "edit" | "write" => SCOPE_WRITE,
            "exec" => {
                let Ok(a) = serde_json::from_value::<HushArgs>(args.clone()) else {
                    return SCOPE_READ;
                };
                let shell = resolve_shell(a.shell.as_deref().unwrap_or("direct"));
                if shell != "direct" || a.background || a.wait_sec.is_some() {
                    return SCOPE_EXEC;
                }
                let segs = if let Some(ref argv) = a.argv {
                    parse_argv_chain(argv, a.raw).ok()
                } else if let Some(ref cmd) = a.command {
                    parse_command_chain(cmd).ok()
                } else {
                    None
                };
                match segs.map(|s| classify_segments_access(&s)) {
                    Some(SegmentAccess::ReadOnly) => SCOPE_READ,
                    Some(SegmentAccess::Write) => SCOPE_WRITE,
                    Some(SegmentAccess::Exec) => SCOPE_EXEC,
                    None => SCOPE_READ,
                }
            }
            _ => SCOPE_READ,
        }
    }

    pub fn server_info(&self) -> Value {
        let root_str = self.workspace_root.display().to_string();
        let instructions = format!(
            "MCP root: {}. Pass `cwd` or run `exec(argv=[\"cd\", \"...\"])` for subprojects.\n{}",
            root_str,
            crate::init::mcp_rules_from_agent_usage()
        );
        json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": CLI_NAME, "version": CLI_VERSION },
            "instructions": instructions
        })
    }

    pub fn list_tools(&self, principal: Option<&AuthPrincipal>) -> Value {
        use crate::args::mcp_prop_from_flag as pf;
        let (executable, writable) = (self.can_exec(principal), self.can_write(principal));
        let cwd_desc = "Working dir (relative to session cwd, falling back to MCP root, or absolute)";

        let hush_desc = "Run hush shortcuts, POSIX builtins, or external commands via argv. Prefer hush shortcuts first: ctx (repo tree + symbol map); map <path> (symbol line index); grep [-i -F -n -C N -k def|ref|fn -g glob] <pat> [paths...] (symbol-aware chunks); cat [-n] <file:A-B> (line slice); find [-t f|d -d N] <pat> [path]; history (archived full output). Builtin flags differ from GNU/Linux; run [\"<cmd>\", \"--help\"] before unfamiliar flags, or [\"help\"] to list all commands.";

        let mut tools = vec![
            tool_def("exec", hush_desc, json!({
                "argv": { "type": "array", "items": { "type": "string" }, "description": "Zero-escape command array; standalone &&/||/;/|/>/>>/2>&1/KEY=VAL supported" },
                "raw": { "type": "boolean", "description": "Literal argv (disable operator & KEY=VAL parsing; default false)" },
                "cwd": { "type": "string", "description": cwd_desc },
                "env": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Extra environment variables" },
                "shell": pf(GLOBAL_FLAGS, "--shell", None),
                "timeout_sec": pf(GLOBAL_FLAGS, "--timeout-sec", None),
                "background": pf(CMD_RUN.flags, "--background", None),
                "wait_sec": pf(CMD_RUN.flags, "--wait-sec", None),
                "full": pf(GLOBAL_FLAGS, "--full", None),
                "max_chars": pf(GLOBAL_FLAGS, "--max-chars", None)
            }), &[], "Run Command / Builtin", !writable && !executable, writable || executable, false, executable),
        ];

        if writable {
            tools.push(tool_def("edit", CMD_EDIT.summary, json!({
                "path": { "type": "string", "description": "Existing file path" },
                "old_text": { "type": "string", "description": "Exact text to replace" },
                "new_text": { "type": "string", "description": "Replacement text" },
                "edits": { "type": "array", "description": "Atomic batch: [{old_text, new_text, replace_all?}]", "items": { "type": "object", "properties": { "old_text": { "type": "string" }, "new_text": { "type": "string" }, "replace_all": { "type": "boolean" } }, "required": ["old_text", "new_text"] } },
                "replace_all": pf(CMD_EDIT.flags, "--all", None),
                "start_line": pf(CMD_EDIT.flags, "--start", Some("line-range")),
                "end_line": pf(CMD_EDIT.flags, "--end", Some("line-range")),
                "content": { "type": "string", "description": "Replacement text for line-range edit" },
                "cwd": { "type": "string", "description": cwd_desc },
                "sha256": pf(CMD_EDIT.flags, "--sha256", None),
                "dry_run": pf(CMD_EDIT.flags, "--dry-run", None),
                "diff": { "type": "boolean", "description": "Return unified diff instead of summary" },
                "backup": pf(CMD_EDIT.flags, "--backup", None)
            }), &["path"], "Edit File", false, true, false, false));

            tools.push(tool_def("write", CMD_WRITE.summary, json!({
                "path": { "type": "string", "description": "File path (creates parent dirs)" },
                "content": { "type": "string", "description": "Content to write or append" },
                "append": { "type": "boolean", "description": "Append instead of overwrite (default false)" },
                "eol": pf(CMD_WRITE.flags, "--eol", None),
                "cwd": { "type": "string", "description": cwd_desc },
                "sha256": pf(CMD_WRITE.flags, "--sha256", None),
                "dry_run": { "type": "boolean", "description": "Preview without writing (default false)" },
                "backup": pf(CMD_WRITE.flags, "--backup", None)
            }), &["path", "content"], "Write File", false, true, false, false));
        }
        json!({ "tools": tools })
    }

    pub fn call_tool(&self, tool_name: &str, args: &Value, principal: Option<&AuthPrincipal>, client_ip: &str, cancel: Option<Arc<AtomicBool>>) -> Value {
        self.call_tool_with_session(tool_name, args, principal, client_ip, None, cancel)
    }

    pub fn call_tool_with_session(&self, tool_name: &str, args: &Value, principal: Option<&AuthPrincipal>, client_ip: &str, session_id: Option<&str>, cancel: Option<Arc<AtomicBool>>) -> Value {
        let start = Instant::now();
        let client_id = principal.map(|p| p.client_id.clone()).unwrap_or_else(|| "stdio".into());
        let (executable, writable) = (self.can_exec(principal), self.can_write(principal));
        if self.debug_logger.is_enabled() {
            clear_traces();
        }

        let result: Result<(String, Option<i32>), ApiError> = match tool_name {
            "exec" => {
                let needed = self.required_scope_for_call("exec", args);
                if needed == SCOPE_WRITE && !writable {
                    Err(ApiError::new("WRITE_DENIED", "this command requires write permission (readonly mode or missing hush:write scope)"))
                } else if needed == SCOPE_EXEC && !executable {
                    Err(ApiError::new("EXEC_DENIED", "external commands require exec permission (readonly mode or missing hush:exec scope)"))
                } else {
                    self.exec_hush(args, !writable, !executable, session_id, cancel)
                }
            }
            "edit" if !writable => Err(ApiError::new("WRITE_DENIED", "edit requires write permission (readonly mode or missing hush:write scope)")),
            "edit" => self.exec_edit(args, session_id),
            "write" if !writable => Err(ApiError::new("WRITE_DENIED", "write requires write permission (readonly mode or missing hush:write scope)")),
            "write" => self.exec_write(args, session_id),
            other => Err(ApiError::new("UNKNOWN_TOOL", format!("unknown tool '{}' (available: exec, edit, write)", other))),
        };

        let duration_ms = start.elapsed().as_millis() as i64;
        let cmd_for_audit = args.get("argv").and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(" "))
            .or_else(|| args.get("command").or_else(|| args.get("cmd")).or_else(|| args.get("path")).and_then(|v| v.as_str()).map(str::to_string))
            .map(|s| s.chars().take(160).collect::<String>())
            .unwrap_or_default();

        let explicit_full = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
        let log_mode = if session_id.is_some() { "mcp-http" } else { "mcp-stdio" };
        let log_sid = || {
            session_id.map(str::to_string).unwrap_or_else(|| {
                self.stdio_session_id.lock().unwrap_or_else(|e| e.into_inner()).clone()
            })
        };
        let log_cwd = || {
            args.get("cwd")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| self.effective_session_cwd(session_id).display().to_string())
        };
        let log_argv = || -> Vec<String> {
            args.get("argv")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        let log_cmd = || {
            args.get("command")
                .or_else(|| args.get("cmd"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let log_path = || {
            args.get("path")
                .or_else(|| args.get("file_path"))
                .or_else(|| args.get("file"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };

        match result {
            Ok((mut text, exit_code)) => {
                let pre_clamp = if self.debug_logger.is_enabled() { Some(text.clone()) } else { None };
                let mut budget_truncated = false;
                if self.max_total_chars > 0 && !explicit_full && text.len() > self.max_total_chars {
                    text = clamp_chars_head_tail(&text, self.max_total_chars);
                    budget_truncated = true;
                }
                if self.debug_logger.is_enabled() {
                    let traces = take_traces();
                    let (raw_text, filtered_text, filter_name, history_id, trace_truncated) = if !traces.is_empty() {
                        let raw = traces.iter().map(|t| t.raw_text.as_str()).collect::<Vec<_>>().join("\n");
                        let flt = traces.iter().map(|t| t.filtered_text.as_str()).collect::<Vec<_>>().join("\n");
                        let fname = traces.iter().filter(|t| !t.filter_name.is_empty()).map(|t| t.filter_name.as_str()).collect::<Vec<_>>().join(",");
                        let hid = traces.iter().filter(|t| !t.history_id.is_empty()).map(|t| t.history_id.as_str()).collect::<Vec<_>>().join(",");
                        let tr = traces.iter().any(|t| t.truncated);
                        (raw, flt, fname, hid, tr)
                    } else {
                        let base = pre_clamp.unwrap_or_else(|| text.clone());
                        (base.clone(), base, String::new(), String::new(), false)
                    };
                    self.debug_logger.record(DebugEvent {
                        mode: log_mode.into(),
                        session_id: log_sid(),
                        cwd: log_cwd(),
                        tool: tool_name.into(),
                        argv: log_argv(),
                        cmd: log_cmd(),
                        path: log_path(),
                        exit_code,
                        duration_ms,
                        error: None,
                        filter_name,
                        history_id,
                        truncated: trace_truncated || budget_truncated,
                        raw_chars: raw_text.chars().count(),
                        filtered_chars: filtered_text.chars().count(),
                        final_chars: text.chars().count(),
                        raw_text,
                        filtered_text,
                        final_text: text.clone(),
                        ..Default::default()
                    });
                }
                self.audit.log(McpAuditEvent { event: "mcp_tool_call".into(), client_id, client_ip: client_ip.into(), tool: tool_name.into(), cmd: cmd_for_audit, exit_code, duration_ms, ..Default::default() });
                json!({ "content": [{ "type": "text", "text": text }], "isError": false })
            }
            Err(e) => {
                self.audit.log(McpAuditEvent { event: "mcp_tool_denied_or_error".into(), client_id, client_ip: client_ip.into(), tool: tool_name.into(), cmd: cmd_for_audit, duration_ms, denied_reason: format!("{}: {}", e.code, e.message), ..Default::default() });
                let cwd_ctx = if e.code == "NOT_FOUND"
                    && (e.message.contains("working directory not found") || e.message.contains("path not found"))
                {
                    let req_cwd = args.get("cwd").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
                    let session_cwd = self.effective_session_cwd(session_id);
                    if let Some(rc) = req_cwd.filter(|rc| *rc != session_cwd.to_string_lossy()) {
                        if session_cwd != self.workspace_root {
                            format!(" (cwd={}, session_cwd={}, mcp_root={})", rc, session_cwd.display(), self.workspace_root.display())
                        } else {
                            format!(" (cwd={}, session_cwd={})", rc, session_cwd.display())
                        }
                    } else if session_cwd != self.workspace_root {
                        format!(" (session_cwd={}, mcp_root={})", session_cwd.display(), self.workspace_root.display())
                    } else {
                        format!(" (cwd={})", session_cwd.display())
                    }
                } else {
                    String::new()
                };
                let extra = format_edit_nearby_context(&e);
                let err_text = if extra.is_empty() {
                    format!("error [{}]: {}{}", e.code, e.message, cwd_ctx)
                } else {
                    format!("error [{}]: {}{}\n{}", e.code, e.message, cwd_ctx, extra)
                };
                if self.debug_logger.is_enabled() {
                    let _ = take_traces();
                    self.debug_logger.record(DebugEvent {
                        mode: log_mode.into(),
                        session_id: log_sid(),
                        cwd: log_cwd(),
                        tool: tool_name.into(),
                        argv: log_argv(),
                        cmd: log_cmd(),
                        path: log_path(),
                        exit_code: None,
                        duration_ms,
                        error: Some(format!("{}: {}", e.code, e.message)),
                        final_chars: err_text.chars().count(),
                        final_text: err_text.clone(),
                        ..Default::default()
                    });
                }
                json!({ "content": [{ "type": "text", "text": err_text }], "isError": true })
            }
        }
    }

    fn exec_hush(
        &self,
        args: &Value,
        ro_write: bool,
        ro_exec: bool,
        session_id: Option<&str>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<(String, Option<i32>), ApiError> {
        let a: HushArgs = serde_json::from_value(args.clone()).map_err(|e| ApiError::new("INVALID_ARGUMENT", e.to_string()))?;
        let has_argv = a.argv.as_ref().is_some_and(|v| !v.is_empty());
        let has_cmd = a.command.as_deref().map(str::trim).is_some_and(|s| !s.is_empty());
        if !has_argv && !has_cmd {
            return Ok((format_mcp_help(), Some(0)));
        }
        if has_argv && has_cmd {
            return Err(ApiError::usage("provide either 'argv' or 'command', not both"));
        }

        let shell = resolve_shell(a.shell.as_deref().unwrap_or("direct"));
        if has_argv && shell != "direct" {
            return Err(ApiError::usage("'argv' is only supported in direct mode (omit 'shell' or set shell='direct')"));
        }

        let mut ctx = self.build_exec_context_with_session(session_id, ro_write, a.cwd.as_deref(), a.max_chars, a.full);
        if self.max_total_chars > 0 && !a.full {
            let cap = self.max_total_chars.saturating_sub(128).max(1);
            if ctx.opts.max_chars > cap {
                ctx.opts.max_chars = cap;
            }
        }
        let is_help = is_standalone_help(a.argv.as_deref(), a.raw, a.command.as_deref());
        let eff_cwd = match ctx.resolve_cwd() {
            Ok(p) if is_help && !p.is_dir() => {
                ctx.opts.cwd = self.workspace_root.display().to_string();
                self.workspace_root.clone()
            }
            Ok(p) => p,
            Err(_) if is_help => {
                ctx.opts.cwd = self.workspace_root.display().to_string();
                self.workspace_root.clone()
            }
            Err(e) => return Err(e),
        };

        let display_cmd = if let Some(ref argv) = a.argv {
            format_argv_display(argv)
        } else {
            a.command.as_deref().unwrap_or("").trim().to_string()
        };

        // Handle `jobs` builtin directly (needs access to self.jobs).
        let maybe_first = if let Some(ref argv) = a.argv {
            (argv.first().map(|s| s.eq_ignore_ascii_case("jobs")).unwrap_or(false)).then(|| argv[1..].to_vec())
        } else if let Ok(segs) = parse_command_chain(&display_cmd) {
            if segs.len() == 1 && segs[0].stages.len() == 1 && segs[0].stages[0].argv.first().is_some_and(|s| s.eq_ignore_ascii_case("jobs")) {
                Some(segs[0].stages[0].argv[1..].to_vec())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(jargs) = maybe_first {
            return self.exec_jobs_builtin(&jargs, ro_exec, session_id);
        }

        if a.background || a.wait_sec.is_some() {
            let req = ShellExecRequest {
                command: display_cmd.clone(),
                shell: Some(shell.clone()),
                cwd: None,
                env: a.env.clone(),
                timeout_sec: a.timeout_sec,
            };
            let snap = self.jobs.start(session_id.unwrap_or("default"), &ctx, &req, a.wait_sec.unwrap_or(0))?;
            return Ok((format_job_snapshot(&snap), snap.exit_code.or(Some(0))));
        }

        let (mut out, exit_code) = if shell == "direct" {
            let chain = if let Some(ref argv) = a.argv {
                exec_direct_argv(&ctx, argv, a.raw, None, &a.env, a.timeout_sec, cancel)?
            } else {
                let req = ShellExecRequest {
                    command: display_cmd.clone(),
                    shell: Some("direct".into()),
                    cwd: None,
                    env: a.env.clone(),
                    timeout_sec: a.timeout_sec,
                };
                exec_direct_chain(&ctx, &req, cancel)?
            };
            if let (Some(new_cwd), Some(sid)) = (chain.changed_cwd.as_ref(), session_id) {
                let mut map = self.session_cwds.lock().unwrap_or_else(|e| e.into_inner());
                if map.len() >= 4096 && !map.contains_key(sid) { map.clear(); }
                map.insert(sid.to_string(), new_cwd.clone());
            }
            let (body, _) = render_direct_chain_output(&ctx, &chain, "mcp", true);
            (body, chain.exit_code)
        } else {
            let req = ShellExecRequest {
                command: display_cmd.clone(),
                shell: Some(shell),
                cwd: None,
                env: a.env,
                timeout_sec: a.timeout_sec,
            };
            let mut raw_map = exec_shell_raw(&ctx, &req, cancel)?;
            let exit_code = raw_map.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let duration_ms = raw_map.get("duration_ms").and_then(|v| v.as_i64()).unwrap_or(0);
            let stdout = raw_map.remove("stdout").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
            let stderr = raw_map.remove("stderr").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
            let processed = process_output(OutputRequest {
                command: &display_cmd,
                stdout: &stdout,
                stderr: &stderr,
                cwd: &eff_cwd.display().to_string(),
                exit_code,
                duration_ms,
                builtin: false,
                opts: &ctx.opts,
                source_tag: "mcp",
                record_stats: true,
            });
            let mut o = processed.text;
            if exit_code != 0 {
                if !o.ends_with('\n') && !o.is_empty() { o.push('\n'); }
                o.push_str(&format!("[exit_code={}]\n", exit_code));
            }
            (o, exit_code)
        };
        let heads = crate::jsfilter::extract_command_heads(&display_cmd);
        if heads.iter().any(|h| h.program == "hush") {
            if !out.ends_with('\n') && !out.is_empty() { out.push('\n'); }
            out.push_str("[tip: run builtins directly via exec(argv=[\"<cmd>\", ...]) instead of shelling out to 'hush']\n");
        } else if is_pwsh_wrapping_external_cmd(a.argv.as_deref(), &display_cmd) {
            if !out.ends_with('\n') && !out.is_empty() { out.push('\n'); }
            out.push_str("[tip: run external commands directly via exec(argv=[\"<cmd>\", ...]) instead of wrapping in pwsh — zero string escaping and dedicated output filters apply]\n");
        }
        Ok((out, Some(exit_code)))
    }

    fn exec_jobs_builtin(&self, args: &[String], ro_exec: bool, session_id: Option<&str>) -> Result<(String, Option<i32>), ApiError> {
        if CMD_JOBS.wants_help(args) {
            return Ok((format_command_help(&CMD_JOBS), Some(0)));
        }
        let sub = args.first().map(|s| s.to_ascii_lowercase()).unwrap_or_else(|| "list".into());
        match sub.as_str() {
            "list" => {
                let items = self.jobs.list(session_id);
                if items.is_empty() {
                    return Ok(("(no background jobs)\n".into(), Some(0)));
                }
                let mut out = String::new();
                for j in items {
                    out.push_str(&format!("{} [{}] ({}ms) {}\n", j.id, j.status.as_str(), j.elapsed_ms, j.command));
                }
                Ok((out, Some(0)))
            }
            "status" | "wait" => {
                let id = args.get(1).ok_or_else(|| ApiError::usage("jobs status requires <job_id>"))?;
                let wait_sec = args.windows(2)
                    .find(|w| w[0] == "--wait-sec")
                    .and_then(|w| w[1].parse::<u64>().ok())
                    .unwrap_or(0);
                let snap = self.jobs.status(id, wait_sec, 40)?;
                Ok((format_job_snapshot(&snap), Some(0)))
            }
            "kill" => {
                if ro_exec {
                    return Err(ApiError::new("EXEC_DENIED", "jobs kill requires exec permission"));
                }
                let id = args.get(1).ok_or_else(|| ApiError::usage("jobs kill requires <job_id>"))?;
                let snap = self.jobs.kill(id)?;
                Ok((format_job_snapshot(&snap), Some(0)))
            }
            other => Err(ApiError::usage(format!("unknown jobs subcommand '{}' (expected list|status|kill)", other))),
        }
    }

    fn exec_edit(&self, args: &Value, session_id: Option<&str>) -> Result<(String, Option<i32>), ApiError> {
        let a: EditArgs = serde_json::from_value(args.clone()).map_err(|e| ApiError::new("INVALID_ARGUMENT", e.to_string()))?;
        if a.path.trim().is_empty() { return Err(ApiError::new("INVALID_ARGUMENT", "path is required")); }
        if a.edits.is_some() && (a.old_text.is_some() || a.new_text.is_some()) {
            return Err(ApiError::new("INVALID_ARGUMENT", "cannot specify both 'edits' and 'old_text'/'new_text'"));
        }
        let ctx = self.build_exec_context_with_session(session_id, false, a.cwd.as_deref(), 0, false);
        ctx.resolve_cwd()?;
        let target_disp = format_mcp_target(a.cwd.as_deref(), &a.path);

        let val = if a.start_line.is_some() || a.end_line.is_some() {
            edit_file_lines(
                &ctx, &a.path, a.start_line.unwrap_or(0), a.end_line.unwrap_or(0),
                a.content.as_deref().unwrap_or(""), a.sha256.as_deref(), a.dry_run, a.backup,
            )?
        } else if let Some(items) = &a.edits {
            let batch: Vec<ReplaceEdit<'_>> = items
                .iter()
                .map(|it| ReplaceEdit {
                    old_text: it.old_text.as_str(),
                    new_text: it.new_text.as_str(),
                    replace_all: it.replace_all,
                })
                .collect();
            edit_file_batch_replace(&ctx, &a.path, &batch, a.sha256.as_deref(), a.dry_run, a.backup)?
        } else {
            let old = a.old_text.as_deref().ok_or_else(|| ApiError::new("INVALID_ARGUMENT", "old_text (or edits, or start_line/end_line) is required; use write to create or overwrite a file"))?;
            edit_file_replace(
                &ctx, &a.path, old, a.new_text.as_deref().unwrap_or(""),
                a.replace_all, a.sha256.as_deref(), a.dry_run, a.backup,
            )?
        };
        let mut out = String::new();
        if a.diff || a.dry_run {
            let diff = val["diff"].as_str().unwrap_or("");
            if !diff.is_empty() {
                out.push_str(&format!("--- a/{}\n+++ b/{}\n{}", target_disp, target_disp, diff));
            } else {
                out.push_str(&format!("{}: no changes\n", target_disp));
            }
            if val["dry_run"].as_bool() == Some(true) { out.push_str("dry_run=true (no file written)\n"); }
        } else {
            out.push_str(&format_edit_compact_summary(&target_disp, &val));
        }
        let edit_files = val["path"].as_str().filter(|s| !s.is_empty()).map(|s| vec![s.to_string()]).unwrap_or_default();
        let edit_op = if val["dry_run"].as_bool() == Some(true) { "" } else { "edit" };
        record_stat_full("edit", out.len(), out.len(), "edit", 0, "mcp", 0, edit_op, edit_files);
        Ok((out, Some(0)))
    }

    fn exec_write(&self, args: &Value, session_id: Option<&str>) -> Result<(String, Option<i32>), ApiError> {
        let a: WriteArgs = serde_json::from_value(args.clone()).map_err(|e| ApiError::new("INVALID_ARGUMENT", e.to_string()))?;
        if a.path.trim().is_empty() { return Err(ApiError::new("INVALID_ARGUMENT", "path is required")); }
        let ctx = self.build_exec_context_with_session(session_id, false, a.cwd.as_deref(), 0, false);
        ctx.resolve_cwd()?;
        let target_disp = format_mcp_target(a.cwd.as_deref(), &a.path);

        let final_content = if a.append {
            let resolved = ctx.resolve_path(&a.path)?;
            if resolved.exists() {
                let existing = read_text_file_bounded(&resolved)?;
                let mut combined = String::from_utf8_lossy(&existing).into_owned();
                combined.push_str(&a.content);
                combined
            } else {
                a.content
            }
        } else {
            a.content
        };
        let body = normalize_write_eol(&ctx, &a.path, final_content, a.eol.as_deref().unwrap_or("keep"))?;
        if a.dry_run {
            let out = format!(
                "dry_run=true: would {} {} ({} bytes)\n",
                if a.append { "append" } else { "write" },
                target_disp,
                body.len()
            );
            return Ok((out, Some(0)));
        }
        let val = write_file_atomic(&ctx, &a.path, &body, a.sha256.as_deref(), a.backup)?;
        let out = format_write_summary(&target_disp, &val);
        let write_files = val["path"].as_str().filter(|s| !s.is_empty()).map(|s| vec![s.to_string()]).unwrap_or_default();
        record_stat_full("write", out.len(), out.len(), "write", 0, "mcp", 0, "write", write_files);
        Ok((out, Some(0)))
    }
}

fn format_mcp_target(cwd: Option<&str>, path: &str) -> String {
    let c = cwd.map(str::trim).unwrap_or("").trim_end_matches(&['/', '\\'][..]);
    let p = path.trim();
    if c.is_empty() || c == "." { return if p.is_empty() { ".".into() } else { p.replace('\\', "/") }; }
    if p.is_empty() || p == "." { return c.replace('\\', "/"); }
    if std::path::Path::new(p).is_absolute() { return p.replace('\\', "/"); }
    format!("{}/{}", c.replace('\\', "/"), p.replace('\\', "/"))
}

/// Convert a standard RFC 8089 `file://` URI (used by MCP `roots/list`) to a local filesystem path.
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.trim().strip_prefix("file://")?;
    let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path_part.starts_with('/') { return None; }
    let decoded = percent_decode(path_part);
    let bytes = decoded.as_bytes();
    // Windows drive URI: `/C:/work/repo` -> `C:/work/repo`
    let normalized = if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        &decoded[1..]
    } else {
        decoded.as_str()
    };
    Some(PathBuf::from(normalized))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex_str, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_standalone_help(argv: Option<&[String]>, raw: bool, command: Option<&str>) -> bool {
    let segs = if let Some(av) = argv {
        parse_argv_chain(av, raw).ok()
    } else if let Some(cmd) = command.map(str::trim).filter(|s| !s.is_empty()) {
        parse_command_chain(cmd).ok()
    } else {
        None
    };
    let Some(segs) = segs else { return false };
    if segs.len() != 1 || segs[0].stages.len() != 1 {
        return false;
    }
    let stage = &segs[0].stages[0];
    if stage.stdout_file.is_some() {
        return false;
    }
    match stage.argv.as_slice() {
        [a] => matches!(a.to_ascii_lowercase().as_str(), "help" | "--help" | "-h"),
        [a, b] => a.eq_ignore_ascii_case("help") || matches!(b.as_str(), "--help" | "-h"),
        _ => false,
    }
}

fn is_pwsh_wrapping_external_cmd(argv: Option<&[String]>, display_cmd: &str) -> bool {
    let script_lower: String = if let Some(av) = argv {
        let Some(first) = av.first().map(|s| s.to_ascii_lowercase()) else { return false };
        if !matches!(first.as_str(), "pwsh" | "powershell" | "pwsh.exe" | "powershell.exe") {
            return false;
        }
        if av.iter().any(|t| t.eq_ignore_ascii_case("-file") || t.eq_ignore_ascii_case("-f")) {
            return false;
        }
        let Some(pos) = av.iter().position(|t| t.eq_ignore_ascii_case("-command") || t.eq_ignore_ascii_case("-c")) else {
            return false;
        };
        av[pos + 1..].join(" ").to_ascii_lowercase()
    } else {
        let lower = display_cmd.to_ascii_lowercase();
        if !(lower.starts_with("pwsh ") || lower.starts_with("powershell ")) || lower.contains(" -file ") {
            return false;
        }
        lower
    };
    if script_lower.is_empty() {
        return false;
    }
    const WRAPPED_TOOLS: &[&str] = &[
        "dotnet ", "cargo ", "git ", "npm ", "pnpm ", "yarn ", "pytest ",
        "python ", "python3 ", "node ", "go ", "mvn ", "gradle ", "cmake ",
        "msbuild ", "docker ", "kubectl ", "rustc ",
    ];
    if WRAPPED_TOOLS.iter().any(|t| script_lower.contains(t)) {
        return true;
    }
    let is_ps_batch = script_lower.contains("foreach-object")
        || script_lower.contains("[io.file]")
        || script_lower.contains("add-type")
        || script_lower.contains("[system.");
    !is_ps_batch && (script_lower.contains("get-content ") || script_lower.contains("select-string "))
}

fn format_job_snapshot(snap: &JobSnapshot) -> String {
    let mut out = format!("@@ job {} ({}) @@\n", snap.id, snap.status.as_str());
    out.push_str(&format!("job_id: {}\nstatus: {}\nelapsed_ms: {}\ncwd: {}\ncmd: {}\n",
        snap.id, snap.status.as_str(), snap.elapsed_ms, snap.cwd.display(), snap.command));
    if let Some(ec) = snap.exit_code {
        out.push_str(&format!("exit_code: {}\n", ec));
    }
    if !snap.history_id.is_empty() {
        out.push_str(&format!("history_id: {}\n", snap.history_id));
    }
    if !snap.output.is_empty() {
        out.push_str(&snap.output);
        if !out.ends_with('\n') { out.push('\n'); }
    }
    if !snap.status.is_done() {
        out.push_str(&format!("hint: poll via exec(argv=[\"jobs\", \"status\", \"{}\", \"--wait-sec\", \"10\"]) or stop with [\"jobs\", \"kill\", \"{}\"]\n", snap.id, snap.id));
    }
    out
}
