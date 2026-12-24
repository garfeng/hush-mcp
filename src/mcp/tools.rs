use crate::batch::execute_batch;
use crate::ctx::build_workspace_ctx;
use crate::denoise::denoise_with_history;
use crate::history::{apply_client_output_policy, combine_client_output, run_history_command};
use crate::mcp::audit::{McpAuditEvent, McpAuditLogger};
use crate::mcp::oauth::AuthPrincipal;
use crate::patch::{apply_patch, PatchOptions};
use crate::sandbox::McpExecPolicy;
use crate::shell::{exec_shell_raw, resolve_shell, ShellExecRequest};
use crate::stats::record_stat_ext;
use crate::types::{ExecContext, GlobalOptions, ViewOptions, CLI_NAME, CLI_VERSION};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

#[derive(Clone)]
pub struct McpToolRuntime {
    pub workspace_root: PathBuf,
    pub readonly: bool,
    pub exec_policy: Arc<McpExecPolicy>,
    pub history_dir: String,
    pub audit: Arc<McpAuditLogger>,
}

impl McpToolRuntime {
    pub fn build_exec_context(
        &self,
        readonly_override: bool,
        cwd_opt: Option<&str>,
        max_chars: usize,
        full_output: bool,
        filter_mode: Option<&str>,
    ) -> ExecContext {
        let mut opts = GlobalOptions::default();
        opts.readonly = self.readonly || readonly_override;
        opts.full_output = full_output;
        opts.max_chars = max_chars;
        opts.history_dir = self.history_dir.clone();
        if let Some(fm) = filter_mode {
            if !fm.trim().is_empty() {
                opts.filter_mode = fm.trim().to_string();
            }
        }
        if let Some(c) = cwd_opt {
            if !c.trim().is_empty() {
                opts.cwd = c.trim().to_string();
            }
        }
        let mut ctx = ExecContext::new(opts);
        ctx.sandbox_root = Some(self.workspace_root.clone());
        ctx.extra_clean_env = true;
        ctx.exec_policy = Some(self.exec_policy.clone());
        ctx
    }

    pub fn can_write(&self, principal: Option<&AuthPrincipal>) -> bool {
        if self.readonly {
            return false;
        }
        match principal {
            Some(p) => p.can_write(),
            None => true,
        }
    }

    pub fn server_info(&self) -> Value {
        json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {
                "tools": {
                    "listChanged": false
                }
            },
            "serverInfo": {
                "name": CLI_NAME,
                "version": CLI_VERSION,
            }
        })
    }

    /// Return the 5 orthogonal MCP tools (hiding `lsh_patch` and `lsh_run` when write is disallowed).
    pub fn list_tools(&self, principal: Option<&AuthPrincipal>) -> Value {
        let writable = self.can_write(principal);
        let mut tools = vec![
            json!({
                "name": "lsh_ctx",
                "description": "Inspect workspace structure, detected project type, key files, tree, and optional code symbol map.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Subdirectory relative to workspace root (default '.')" },
                        "depth": { "type": "integer", "description": "Directory tree depth (default 2)" },
                        "max_entries": { "type": "integer", "description": "Maximum tree entries (default 120)" },
                        "include_map": { "type": "boolean", "description": "Include code symbol skeleton map" }
                    }
                },
                "annotations": {
                    "title": "Workspace Context Snapshot",
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                }
            }),
            json!({
                "name": "lsh_history",
                "description": "Query archived command outputs by history_id using tail, head, grep, cat, full, or list.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["tail", "head", "grep", "cat", "full", "list"], "description": "History view action" },
                        "history_id": { "type": "string", "description": "22-char base62 history ID (optional for list)" },
                        "pattern": { "type": "string", "description": "Search pattern for grep" },
                        "lines": { "type": "integer", "description": "Number of lines for tail/head" },
                        "start": { "type": "integer", "description": "1-based start line for cat" },
                        "end": { "type": "integer", "description": "1-based inclusive end line for cat" },
                        "ignore_case": { "type": "boolean" },
                        "is_regex": { "type": "boolean" },
                        "context": { "type": "integer" },
                        "limit": { "type": "integer" }
                    },
                    "required": ["action"]
                },
                "annotations": {
                    "title": "Query Command History",
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                }
            }),
            json!({
                "name": "lsh_batch",
                "description": "Execute a multi-step batch DSL (@ctx, @map, @tree, @ls, @find, @grep, @cat, @stat, @which, @sysinfo, @history, @build, @test, @run) with automatic 16K budget allocation.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "script": { "type": "string", "description": "Multi-line @directive batch DSL or JSON step array" },
                        "cwd": { "type": "string", "description": "Working directory within workspace root" },
                        "full": { "type": "boolean", "description": "Disable inline truncation" },
                        "max_chars": { "type": "integer", "description": "Override inline character budget" }
                    },
                    "required": ["script"]
                },
                "annotations": {
                    "title": "Run Batch DSL",
                    "readOnlyHint": !writable,
                    "destructiveHint": writable,
                    "idempotentHint": false,
                    "openWorldHint": false
                }
            }),
        ];

        if writable {
            tools.push(json!({
                "name": "lsh_run",
                "description": "Run a shell command inside the workspace sandbox with 3-layer denoising, QuickJS filters, and offline history archiving.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Command line to execute" },
                        "cwd": { "type": "string", "description": "Working directory within workspace root" },
                        "shell": { "type": "string", "description": "Shell override (auto/pwsh/powershell/cmd/bash/sh)" },
                        "timeout_sec": { "type": "integer", "description": "Command timeout in seconds" },
                        "filter": { "type": "string", "enum": ["auto", "raw", "strict"], "description": "Denoise filter mode" },
                        "full": { "type": "boolean", "description": "Disable inline truncation" },
                        "max_chars": { "type": "integer", "description": "Override inline character budget" },
                        "tail": { "type": "integer", "description": "First-call tail N lines" },
                        "head": { "type": "integer", "description": "First-call head N lines" },
                        "grep": { "type": "string", "description": "First-call grep filter" }
                    },
                    "required": ["command"]
                },
                "annotations": {
                    "title": "Run Shell Command",
                    "readOnlyHint": false,
                    "destructiveHint": true,
                    "idempotentHint": false,
                    "openWorldHint": true
                }
            }));

            tools.push(json!({
                "name": "lsh_patch",
                "description": "Atomically verify (`git apply --check`) and apply a unified diff inside the workspace sandbox.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "patch": { "type": "string", "description": "Unified diff content" },
                        "cwd": { "type": "string", "description": "Working directory within workspace root" },
                        "dry_run": { "type": "boolean", "description": "Validate only without modifying files" },
                        "reverse": { "type": "boolean", "description": "Apply patch in reverse (-R)" },
                        "three_way": { "type": "boolean", "description": "Enable 3-way merge (--3way)" },
                        "strip": { "type": "integer", "description": "Strip leading path components (-pN, default 1)" }
                    },
                    "required": ["patch"]
                },
                "annotations": {
                    "title": "Apply Unified Diff Patch",
                    "readOnlyHint": false,
                    "destructiveHint": true,
                    "idempotentHint": false,
                    "openWorldHint": false
                }
            }));
        }

        json!({ "tools": tools })
    }

    pub fn call_tool(
        &self,
        tool_name: &str,
        args: &Value,
        principal: Option<&AuthPrincipal>,
        client_ip: &str,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Value {
        let start = Instant::now();
        let client_id = principal
            .map(|p| p.client_id.clone())
            .unwrap_or_else(|| "stdio".to_string());
        let writable = self.can_write(principal);

        let result = match tool_name {
            "lsh_ctx" => self.exec_ctx(args, !writable),
            "lsh_history" => self.exec_history(args, !writable),
            "lsh_batch" => self.exec_batch(args, !writable, cancel),
            "lsh_run" => {
                if !writable {
                    Err(("WRITE_DENIED", "lsh_run requires write permission (readonly mode or missing lsh:write scope)".to_string()))
                } else {
                    self.exec_run(args, cancel)
                }
            }
            "lsh_patch" => {
                if !writable {
                    Err(("WRITE_DENIED", "lsh_patch requires write permission (readonly mode or missing lsh:write scope)".to_string()))
                } else {
                    self.exec_patch(args)
                }
            }
            other => Err(("UNKNOWN_TOOL", format!("unknown tool '{}'", other))),
        };

        let duration_ms = start.elapsed().as_millis() as i64;
        let cmd_for_audit = args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        match result {
            Ok((text, exit_code)) => {
                self.audit.log(McpAuditEvent {
                    event: "mcp_tool_call".to_string(),
                    client_id,
                    client_ip: client_ip.to_string(),
                    tool: tool_name.to_string(),
                    cmd: cmd_for_audit,
                    exit_code,
                    duration_ms,
                    ..Default::default()
                });
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                })
            }
            Err((code, msg)) => {
                self.audit.log(McpAuditEvent {
                    event: "mcp_tool_denied_or_error".to_string(),
                    client_id,
                    client_ip: client_ip.to_string(),
                    tool: tool_name.to_string(),
                    cmd: cmd_for_audit,
                    duration_ms,
                    denied_reason: format!("{}: {}", code, msg),
                    ..Default::default()
                });
                json!({
                    "content": [{ "type": "text", "text": format!("error [{}]: {}", code, msg) }],
                    "isError": true
                })
            }
        }
    }

    fn exec_ctx(&self, args: &Value, readonly_override: bool) -> Result<(String, Option<i32>), (&'static str, String)> {
        let ctx = self.build_exec_context(readonly_override, None, 0, false, None);
        let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let depth = args.get("depth").and_then(|v| v.as_u64()).unwrap_or(2) as usize;
        let max_entries = args
            .get("max_entries")
            .and_then(|v| v.as_u64())
            .unwrap_or(120) as usize;
        let include_map = args
            .get("include_map")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let (text, _) = build_workspace_ctx(&ctx, path, depth, max_entries, include_map)
            .map_err(|e| (leak_err_code(&e.code), e.message))?;
        Ok((text, Some(0)))
    }

    fn exec_history(
        &self,
        args: &Value,
        readonly_override: bool,
    ) -> Result<(String, Option<i32>), (&'static str, String)> {
        let ctx = self.build_exec_context(readonly_override, None, 0, false, None);
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list");
        let mut cli_args = vec![action.to_string()];
        if let Some(id) = args.get("history_id").and_then(|v| v.as_str()) {
            if !id.is_empty() {
                cli_args.push(id.to_string());
            }
        }
        if let Some(pat) = args.get("pattern").and_then(|v| v.as_str()) {
            if !pat.is_empty() {
                cli_args.push(pat.to_string());
            }
        }
        if let Some(lines) = args.get("lines").and_then(|v| v.as_u64()) {
            cli_args.push("-n".to_string());
            cli_args.push(lines.to_string());
        }
        if let Some(start) = args.get("start").and_then(|v| v.as_u64()) {
            cli_args.push("--start".to_string());
            cli_args.push(start.to_string());
        }
        if let Some(end) = args.get("end").and_then(|v| v.as_u64()) {
            cli_args.push("--end".to_string());
            cli_args.push(end.to_string());
        }
        if args.get("ignore_case").and_then(|v| v.as_bool()).unwrap_or(false) {
            cli_args.push("-i".to_string());
        }
        if args.get("is_regex").and_then(|v| v.as_bool()).unwrap_or(false) {
            cli_args.push("-E".to_string());
        }
        if let Some(c) = args.get("context").and_then(|v| v.as_u64()) {
            cli_args.push("-C".to_string());
            cli_args.push(c.to_string());
        }
        if let Some(l) = args.get("limit").and_then(|v| v.as_u64()) {
            cli_args.push("--limit".to_string());
            cli_args.push(l.to_string());
        }

        let (text, _) = run_history_command(&ctx.opts, &cli_args)
            .map_err(|e| (leak_err_code(&e.code), e.message))?;
        Ok((text, Some(0)))
    }

    fn exec_batch(
        &self,
        args: &Value,
        readonly_override: bool,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<(String, Option<i32>), (&'static str, String)> {
        let script = args
            .get("script")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if script.trim().is_empty() {
            return Err(("INVALID_ARGUMENT", "script is required".to_string()));
        }
        let cwd = args.get("cwd").and_then(|v| v.as_str());
        let full = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
        let max_chars = args.get("max_chars").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let ctx = self.build_exec_context(readonly_override, cwd, max_chars, full, None);

        let (formatted, _, all_ok) =
            execute_batch(&ctx, script, cancel).map_err(|e| (leak_err_code(&e.code), e.message))?;
        Ok((formatted, Some(if all_ok { 0 } else { 1 })))
    }

    fn exec_run(
        &self,
        args: &Value,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<(String, Option<i32>), (&'static str, String)> {
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if command.is_empty() {
            return Err(("INVALID_ARGUMENT", "command is required".to_string()));
        }
        let cwd = args.get("cwd").and_then(|v| v.as_str());
        let shell = args.get("shell").and_then(|v| v.as_str()).map(|s| s.to_string());
        let timeout_sec = args.get("timeout_sec").and_then(|v| v.as_i64());
        let filter = args.get("filter").and_then(|v| v.as_str());
        let full = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
        let max_chars = args.get("max_chars").and_then(|v| v.as_u64()).unwrap_or(0) as usize;

        let mut ctx = self.build_exec_context(false, cwd, max_chars, full, filter);
        if let Some(t) = args.get("tail").and_then(|v| v.as_u64()) {
            ctx.opts.view = ViewOptions {
                mode: "tail".to_string(),
                lines: t as usize,
                ..Default::default()
            };
        } else if let Some(h) = args.get("head").and_then(|v| v.as_u64()) {
            ctx.opts.view = ViewOptions {
                mode: "head".to_string(),
                lines: h as usize,
                ..Default::default()
            };
        } else if let Some(g) = args.get("grep").and_then(|v| v.as_str()) {
            if !g.is_empty() {
                ctx.opts.view = ViewOptions {
                    mode: "grep".to_string(),
                    pattern: g.to_string(),
                    ..Default::default()
                };
            }
        }

        let eff_cwd = ctx.effective_cwd();
        let req = ShellExecRequest {
            command: command.to_string(),
            shell: Some(resolve_shell(shell.as_deref().unwrap_or("auto"))),
            cwd: cwd.map(|s| s.to_string()),
            env: HashMap::new(),
            timeout_sec,
        };
        let mut raw_map =
            exec_shell_raw(&ctx, &req, cancel).map_err(|e| (leak_err_code(&e.code), e.message))?;
        let stdout = raw_map
            .get("stdout")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let stderr = raw_map
            .get("stderr")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let exit_code = raw_map
            .get("exit_code")
            .and_then(|v| v.as_i64())
            .unwrap_or(0) as i32;
        let duration_ms = raw_map
            .get("duration_ms")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        let combined = combine_client_output(&stdout, &stderr);
        let max_inline = if ctx.opts.max_chars > 0 {
            ctx.opts.max_chars
        } else {
            crate::types::CLIENT_INLINE_CHARS
        };

        let display = if ctx.opts.view.active() || ctx.opts.filter_mode == "raw" {
            let _ = apply_client_output_policy(&ctx.opts, &mut raw_map);
            let out_s = raw_map.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
            let err_s = raw_map.get("stderr").and_then(|v| v.as_str()).unwrap_or("");
            combine_client_output(out_s, err_s)
        } else {
            let (denoised, _history_id) = denoise_with_history(
                command,
                &stdout,
                &stderr,
                &eff_cwd.display().to_string(),
                exit_code,
                duration_ms,
                &ctx.opts,
                "mcp",
                max_inline,
            );
            record_stat_ext(
                command,
                combined.len(),
                denoised.text.len(),
                &denoised.filter_name,
                exit_code,
                "mcp",
                0,
            );
            denoised.text
        };

        let mut out = display;
        if exit_code != 0 {
            if !out.ends_with('\n') && !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("[exit_code={}]\n", exit_code));
        }
        Ok((out, Some(exit_code)))
    }

    fn exec_patch(&self, args: &Value) -> Result<(String, Option<i32>), (&'static str, String)> {
        let patch = args
            .get("patch")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if patch.trim().is_empty() {
            return Err(("INVALID_ARGUMENT", "patch is required".to_string()));
        }
        let cwd = args.get("cwd").and_then(|v| v.as_str()).map(|s| s.to_string());
        let dry_run = args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false);
        let reverse = args.get("reverse").and_then(|v| v.as_bool()).unwrap_or(false);
        let three_way = args.get("three_way").and_then(|v| v.as_bool()).unwrap_or(false);
        let strip = args.get("strip").and_then(|v| v.as_u64()).unwrap_or(1) as usize;

        let ctx = self.build_exec_context(false, cwd.as_deref(), 0, false, None);
        let opts = PatchOptions {
            patch,
            dry_run,
            reverse,
            three_way,
            strip,
            cwd,
        };
        let (text, _) =
            apply_patch(&ctx, &opts).map_err(|e| (leak_err_code(&e.code), e.message))?;
        Ok((text, Some(0)))
    }
}

fn leak_err_code(code: &str) -> &'static str {
    match code {
        "SANDBOX_VIOLATION" => "SANDBOX_VIOLATION",
        "POLICY_DENIED" => "POLICY_DENIED",
        "READONLY_MODE" => "READONLY_MODE",
        "NOT_FOUND" => "NOT_FOUND",
        "CONFLICT" => "CONFLICT",
        "USAGE_ERROR" => "USAGE_ERROR",
        "TIMEOUT" => "TIMEOUT",
        "CANCELED" => "CANCELED",
        _ => "ERROR",
    }
}
