use crate::batch::execute_batch_with_budget;
use crate::chunks::clamp_chars_head_tail;
use crate::ctx::build_workspace_ctx;
use crate::denoise::{process_output, OutputRequest};
use crate::error::{format_edit_nearby_context, ApiError};
use crate::fs_ops::{
    copy_path, delete_path, edit_file_batch_replace, edit_file_lines, edit_file_replace,
    find_files, format_edit_compact_summary, format_write_summary, grep_search, list_dir,
    mkdir_path, move_path, normalize_write_eol, read_file_lines, read_text_file_bounded,
    stat_path, sysinfo, tree_dir_opts, write_file_atomic, GrepOptions, ReplaceEdit,
    DEFAULT_WALK_DEPTH,
};
use crate::history::run_history_command;
use crate::jobs::{JobManager, JobSnapshot};
use crate::map::build_repo_map;
use crate::mcp::audit::{McpAuditEvent, McpAuditLogger};
use crate::sandbox::{validate_sandbox_path, McpExecPolicy};
use crate::shell::{compact_cmd_label, exec_direct_chain, exec_shell_raw, format_direct_chain_output, resolve_shell, ShellExecRequest};
use crate::stats::{record_stat_ext, record_stat_full, run_stats};
use crate::types::{ExecContext, GlobalOptions, ViewOptions, CLIENT_INLINE_CHARS, CLI_NAME, CLI_VERSION};
use crate::view::apply_view;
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
    pub default_cwd: Option<PathBuf>,
    pub session_cwds: Arc<Mutex<HashMap<String, PathBuf>>>,
    pub jobs: Arc<JobManager>,
    pub readonly: bool,
    pub debug: bool,
    pub exec_policy: Arc<McpExecPolicy>,
    pub history_dir: String,
    pub audit: Arc<McpAuditLogger>,
    pub default_max_chars: usize,
    pub max_total_chars: usize,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ExploreArgs {
    action: Option<String>,
    #[serde(alias = "file_path", alias = "file", alias = "dir")]
    path: Option<String>,
    cwd: Option<String>,
    #[serde(alias = "pattern")]
    name: Option<String>,
    #[serde(alias = "query")]
    fuzzy: Option<String>,
    #[serde(rename = "type", alias = "entry_type", alias = "kind")]
    entry_type: Option<String>,
    #[serde(alias = "max_depth")]
    depth: Option<usize>,
    limit: Option<usize>,
    include_map: Option<bool>,
    show_hidden: bool,
    dirs_only: bool,
    #[serde(alias = "start")]
    start_line: Option<usize>,
    #[serde(alias = "end")]
    end_line: Option<usize>,
    #[serde(alias = "n", alias = "count")]
    lines: Option<usize>,
    line_numbers: bool,
    max_files: Option<usize>,
    max_symbols: Option<usize>,
    full: bool,
    max_chars: usize,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GrepArgs {
    pattern: String,
    paths: Option<Vec<String>>,
    #[serde(alias = "file_path", alias = "file", alias = "dir")]
    path: Option<String>,
    cwd: Option<String>,
    glob: Option<String>,
    #[serde(alias = "kind")]
    symbol_kind: Option<String>,
    ignore_case: bool,
    #[serde(alias = "fixed", alias = "fixed_strings")]
    literal: bool,
    files_only: bool,
    count_only: bool,
    context: Option<usize>,
    before_context: Option<usize>,
    after_context: Option<usize>,
    #[serde(alias = "max_depth")]
    depth: Option<usize>,
    limit: Option<usize>,
    full: bool,
    max_chars: usize,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MetaArgs {
    action: Option<String>,
    #[serde(alias = "path", alias = "dir")]
    cwd: Option<String>,
    days: Option<i64>,
    #[serde(alias = "note", alias = "text")]
    message: Option<String>,
    history_action: Option<String>,
    #[serde(alias = "id")]
    history_id: Option<String>,
    pattern: Option<String>,
    lines: Option<u64>,
    #[serde(alias = "start")]
    start_line: Option<u64>,
    #[serde(alias = "end")]
    end_line: Option<u64>,
    ignore_case: bool,
    #[serde(alias = "fixed", alias = "fixed_strings")]
    literal: bool,
    context: Option<u64>,
    limit: Option<u64>,
    job_id: Option<String>,
    job_action: Option<String>,
    wait_sec: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BatchArgs {
    cwd: Option<String>,
    full: bool,
    max_chars: usize,
    #[serde(alias = "async")]
    parallel: bool,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RunArgs {
    #[serde(alias = "cmd")]
    command: String,
    cwd: Option<String>, shell: Option<String>,
    #[serde(alias = "timeout", alias = "job_timeout")]
    timeout_sec: Option<i64>,
    background: bool,
    wait_sec: Option<u64>,
    full: bool, max_chars: usize, tail: Option<usize>, head: Option<usize>, grep: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct FsArgs {
    action: String,
    #[serde(alias = "file_path", alias = "file")]
    path: Option<String>,
    paths: Vec<String>,
    #[serde(alias = "source", alias = "from")]
    src: Option<String>,
    #[serde(alias = "dest", alias = "destination", alias = "target", alias = "to")]
    dst: Option<String>,
    cwd: Option<String>,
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
    mode: Option<String>,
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
    eol: Option<String>,
    cwd: Option<String>,
    sha256: Option<String>,
    dry_run: bool,
    diff: bool,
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
        Self {
            workspace_root,
            default_cwd,
            session_cwds: Arc::new(Mutex::new(HashMap::new())),
            jobs: Arc::new(JobManager::new()),
            readonly,
            debug: false,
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
        self
    }

    pub fn effective_session_cwd(&self, session_id: Option<&str>) -> PathBuf {
        if let Some(sid) = session_id {
            if let Some(p) = self.session_cwds.lock().unwrap_or_else(|e| e.into_inner()).get(sid).cloned() {
                return p;
            }
        }
        self.default_cwd.clone().unwrap_or_else(|| self.workspace_root.clone())
    }

    /// Single source of truth for updating a session's default cwd (used by `hush_meta(action="cd")`,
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
        let validated = validate_sandbox_path(&self.workspace_root, &candidate)?;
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
        opts.history_dir = if !self.history_dir.is_empty() {
            self.history_dir.clone()
        } else {
            self.workspace_root.join(".hush").join("history").display().to_string()
        };
        let base = self.effective_session_cwd(session_id);
        let eff = match cwd_opt.map(str::trim).filter(|s| !s.is_empty()) {
            Some(c) => {
                let p = Path::new(c);
                if p.is_absolute() { p.to_path_buf() } else { base.join(p) }
            }
            None => base,
        };
        opts.cwd = eff.display().to_string();
        let mut ctx = ExecContext::new(opts);
        ctx.sandbox_root = Some(self.workspace_root.clone());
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
            "hush_edit" | "hush_fs" => SCOPE_WRITE,
            "hush_run" => SCOPE_EXEC,
            "hush_batch" => {
                if let Some(script) = extract_batch_script(args) {
                    if let Ok(steps) = crate::batch_dsl::parse_batch_input(&script) {
                        if steps.iter().any(|s| matches!(s.op.to_ascii_lowercase().as_str(), "run" | "exec" | "shell" | "build" | "test")) {
                            return SCOPE_EXEC;
                        }
                    }
                }
                SCOPE_READ
            }
            "hush_meta" => {
                let is_jobs_kill = args.get("action").and_then(|v| v.as_str()).is_some_and(|a| a.eq_ignore_ascii_case("jobs"))
                    && args.get("job_action").and_then(|v| v.as_str()).is_some_and(|a| a.eq_ignore_ascii_case("kill"));
                if is_jobs_kill { SCOPE_EXEC } else { SCOPE_READ }
            }
            _ => SCOPE_READ,
        }
    }

    pub fn server_info(&self) -> Value {
        let root_str = self.workspace_root.display().to_string();
        let mut instructions = format!(
            "MCP root: {}. Pass `cwd` on tool calls or call `hush_meta(action=\"cd\", cwd=\"...\")` to set the session working directory.\n{}",
            root_str,
            crate::init::mcp_rules_from_agent_usage()
        );
        if self.debug {
            instructions.push_str(
                "\n[HUSH-DEBUG MODE] Diagnostic mode is enabled. Whenever ANY hush tool error, JS filter, budget truncation, grep miss/extra cat, or batch cutoff increases your turns, you MUST: (1) call hush_meta(action=\"feedback\", message=\"<cause & fix>\"), (2) analyze a concrete hush fix in your reasoning, and (3) include a dedicated HUSH Debug Friction Report in your final reply to the user."
            );
        }
        json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": CLI_NAME, "version": CLI_VERSION },
            "instructions": instructions
        })
    }

    pub fn list_tools(&self, principal: Option<&AuthPrincipal>) -> Value {
        use crate::args::{
            mcp_array_prop_from_flag as pfa, mcp_prop_from_flag as pf, CMD_BATCH, CMD_CAT,
            CMD_CTX, CMD_EDIT, CMD_FEEDBACK, CMD_FIND, CMD_GREP, CMD_HEAD, CMD_HISTORY, CMD_JOBS,
            CMD_MAP, CMD_RUN, CMD_STATS, CMD_TREE, CMD_WRITE, GLOBAL_FLAGS,
        };
        let (executable, writable) = (self.can_exec(principal), self.can_write(principal));
        let root_str = self.workspace_root.display().to_string();
        let cwd_desc = format!("Working directory (absolute or relative to MCP root {})", root_str);
        let explore_desc = format!(
            "Single-step read-only explorer (MCP root: {}; pass 'cwd' for subprojects; use parallel hush_explore calls for multi-file cat/large reads so each gets an independent budget; use hush_batch for 2+ small read/check steps; prefer action='map' for symbol/function line ranges; use hush_grep for content search). Default 'ctx': {}; also find, cat, head, tail, ls, tree, map, stat.",
            root_str, CMD_CTX.summary
        );
        let grep_desc = format!(
            "{} (MCP root: {}; pass 'cwd' for subprojects; use symbol_kind='def'|'ref'|'fn'|'struct'|'class'|'ns' to filter definitions vs references; >2 matches auto-compact by file).",
            CMD_GREP.summary, root_str
        );
        let batch_ops = if executable {
            "@ctx, @map, @tree, @ls, @find, @grep, @cat, @head, @tail, @stat, @which, @sysinfo, @history, @run"
        } else {
            "@ctx, @map, @tree, @ls, @find, @grep, @cat, @head, @tail, @stat, @which, @sysinfo, @history"
        };
        let step_budget_label = if self.default_max_chars % 1024 == 0 {
            format!("{}K", self.default_max_chars / 1024)
        } else {
            self.default_max_chars.to_string()
        };
        let budget_note = if self.max_total_chars > 0 {
            format!(
                "{} per-step / {} shared total budget — for reading multiple large file slices, prefer parallel hush_explore calls",
                step_budget_label, self.max_total_chars
            )
        } else {
            format!("{} per-step budget", step_budget_label)
        };
        let batch_desc = format!(
            "Preferred for 2+ small read/check steps or serial shell steps: {} ({}; {}; MCP root: {}; pass 'cwd' for subprojects).",
            CMD_BATCH.summary, batch_ops, budget_note, root_str
        );
        let mut tools = vec![
            tool_def("hush_explore", &explore_desc, json!({
                "action": { "type": "string", "enum": ["ctx", "find", "cat", "head", "tail", "ls", "tree", "map", "stat"], "description": "Explore action (default 'ctx')" },
                "path": { "type": "string", "description": "File or directory path within workspace root (default '.')" },
                "cwd": { "type": "string", "description": &cwd_desc },
                "name": pf(CMD_FIND.flags, "--name", Some("find")),
                "fuzzy": pf(CMD_FIND.flags, "--fuzzy", Some("find")),
                "type": pf(CMD_FIND.flags, "--type", Some("find")),
                "depth": pf(CMD_FIND.flags, "--depth", Some("ctx/tree/ls/find")),
                "limit": pf(CMD_FIND.flags, "--limit", Some("find/tree/ls/ctx")),
                "include_map": { "type": "boolean", "description": "Include code symbol skeleton map in ctx (default true)" },
                "show_hidden": pf(CMD_TREE.flags, "--all", Some("tree/ls")),
                "dirs_only": pf(CMD_TREE.flags, "--dirs-only", Some("tree")),
                "start_line": pf(CMD_CAT.flags, "--start-line", Some("cat")),
                "end_line": pf(CMD_CAT.flags, "--end-line", Some("cat")),
                "lines": pf(CMD_HEAD.flags, "--lines", Some("head/tail")),
                "line_numbers": pf(CMD_CAT.flags, "--line-numbers", Some("cat/head/tail")),
                "max_files": pf(CMD_MAP.flags, "--max-files", Some("map")),
                "max_symbols": pf(CMD_MAP.flags, "--max-symbols", Some("map")),
                "full": pf(GLOBAL_FLAGS, "--full", None),
                "max_chars": pf(GLOBAL_FLAGS, "--max-chars", None)
            }), &[], "Explore Workspace", true, false, true, false),
            tool_def("hush_grep", &grep_desc, json!({
                "pattern": { "type": "string", "description": "ERE regex or literal search pattern (use literal=true to disable regex)" },
                "paths": { "type": "array", "items": { "type": "string" }, "description": "File or directory paths to search within workspace root (default ['.'])" },
                "cwd": { "type": "string", "description": &cwd_desc },
                "glob": pf(CMD_GREP.flags, "--glob", None),
                "symbol_kind": pf(CMD_GREP.flags, "--symbol-kind", None),
                "ignore_case": pf(CMD_GREP.flags, "--ignore-case", None),
                "literal": pf(CMD_GREP.flags, "--literal", None),
                "files_only": pf(CMD_GREP.flags, "--files-with-matches", None),
                "count_only": pf(CMD_GREP.flags, "--count", None),
                "context": pf(CMD_GREP.flags, "--context", None),
                "before_context": pf(CMD_GREP.flags, "--before-context", None),
                "after_context": pf(CMD_GREP.flags, "--after-context", None),
                "depth": pf(CMD_GREP.flags, "--depth", None),
                "limit": pf(CMD_GREP.flags, "--limit", None),
                "full": pf(GLOBAL_FLAGS, "--full", None),
                "max_chars": pf(GLOBAL_FLAGS, "--max-chars", None)
            }), &["pattern"], "Search File Contents", true, false, true, false),
            tool_def("hush_batch", &batch_desc, json!({
                "steps": { "type": "array", "items": { "type": "string" }, "description": "Array of @directive strings (e.g. ['@map src/lib.rs', '@grep -C 0 fn src/', '@stat Cargo.toml']; prefer '@map' for file structure/function line ranges; bare lines run in system shell)" },
                "cwd": { "type": "string", "description": &cwd_desc },
                "parallel": pf(CMD_BATCH.flags, "--parallel", None),
                "full": pf(CMD_BATCH.flags, "--full", None),
                "max_chars": pf(CMD_BATCH.flags, "--max-chars", None)
            }), &["steps"], "Run Batch DSL", !executable, executable, false, executable),
            tool_def("hush_meta", "Inspect hush status, set session cwd ('cd'), manage background jobs ('jobs'), view stats/archived history, or record feedback.", json!({
                "action": { "type": "string", "enum": ["status", "cd", "jobs", "stats", "history", "feedback"], "description": "Meta action (default 'status'; use 'cd' for session cwd, 'jobs' for background jobs)" },
                "cwd": { "type": "string", "description": &cwd_desc },
                "job_id": pf(CMD_JOBS.flags, "--job-id", None),
                "job_action": pf(CMD_JOBS.flags, "--job-action", None),
                "wait_sec": pf(CMD_JOBS.flags, "--wait-sec", None),
                "days": pf(CMD_STATS.flags, "--days", Some("stats")),
                "message": { "type": "string", "description": CMD_FEEDBACK.summary },
                "history_action": { "type": "string", "enum": ["tail", "head", "grep", "cat", "full", "list"], "description": "History view action (when action='history', default 'list')" },
                "history_id": { "type": "string", "description": "22-char base62 history ID" },
                "pattern": { "type": "string", "description": "ERE regex or literal search pattern for history grep" },
                "lines": pf(CMD_HISTORY.flags, "--lines", Some("history")),
                "start_line": pf(CMD_HISTORY.flags, "--start-line", Some("history")),
                "end_line": pf(CMD_HISTORY.flags, "--end-line", Some("history")),
                "ignore_case": pf(CMD_HISTORY.flags, "--ignore-case", Some("history")),
                "literal": pf(CMD_HISTORY.flags, "--literal", Some("history")),
                "context": pf(CMD_HISTORY.flags, "--context", Some("history")),
                "limit": pf(CMD_HISTORY.flags, "--limit", Some("history"))
            }), &[], "Meta & History Info", true, false, true, false),
        ];
        if writable {
            let edit_desc = format!("{} Or create/overwrite via mode='write' (mode auto-inferred from args).", CMD_EDIT.summary);
            tools.push(tool_def("hush_edit", &edit_desc, json!({
                "path": { "type": "string", "description": "Target file path within workspace root" },
                "mode": { "type": "string", "enum": ["replace", "lines", "write"], "description": "Edit mode (auto-inferred: old_text/edits->replace, start_line->lines, content->write)" },
                "old_text": pf(CMD_EDIT.flags, "--old-text", None),
                "new_text": pf(CMD_EDIT.flags, "--new-text", None),
                "replace_all": pf(CMD_EDIT.flags, "--replace-all", None),
                "edits": pfa(CMD_EDIT.flags, "--edits", None, json!({
                    "type": "object",
                    "properties": {
                        "old_text": pf(CMD_EDIT.flags, "--old-text", None),
                        "new_text": pf(CMD_EDIT.flags, "--new-text", None),
                        "replace_all": pf(CMD_EDIT.flags, "--replace-all", None)
                    },
                    "required": ["old_text", "new_text"]
                })),
                "start_line": pf(CMD_EDIT.flags, "--start-line", None),
                "end_line": pf(CMD_EDIT.flags, "--end-line", None),
                "content": pf(CMD_EDIT.flags, "--content", Some("write/lines")),
                "eol": pf(CMD_WRITE.flags, "--eol", Some("write")),
                "cwd": { "type": "string", "description": &cwd_desc },
                "sha256": pf(CMD_EDIT.flags, "--sha256", None),
                "dry_run": pf(CMD_EDIT.flags, "--dry-run", None),
                "diff": pf(CMD_EDIT.flags, "--diff", None),
                "backup": pf(CMD_EDIT.flags, "--backup", None)
            }), &["path"], "Edit or Write Single File", false, true, false, false));
            tools.push(tool_def("hush_fs", "Manage files and directories inside the workspace sandbox: mkdir, cp, mv, rm.", json!({
                "action": { "type": "string", "enum": ["mkdir", "cp", "mv", "rm"], "description": "Filesystem action" },
                "paths": { "type": "array", "items": { "type": "string" }, "description": "Target paths (mkdir/rm)" },
                "src": { "type": "string", "description": "Source path (cp/mv)" },
                "dst": { "type": "string", "description": "Destination path (cp/mv)" },
                "cwd": { "type": "string", "description": &cwd_desc }
            }), &["action"], "Manage Files & Directories", false, true, false, false));
        }
        if executable {
            let run_desc = format!(
                "{} Do not invoke 'hush ...' via hush_run; use hush_explore / hush_grep / hush_batch / hush_edit / hush_fs / hush_meta directly.",
                CMD_RUN.summary
            );
            tools.push(tool_def("hush_run", &run_desc, json!({
                "command": { "type": "string", "description": "Command line to execute" },
                "cwd": { "type": "string", "description": &cwd_desc },
                "shell": pf(GLOBAL_FLAGS, "--shell", None),
                "timeout_sec": pf(GLOBAL_FLAGS, "--timeout-sec", None),
                "background": pf(CMD_RUN.flags, "--background", None),
                "wait_sec": pf(CMD_RUN.flags, "--wait-sec", None),
                "full": pf(GLOBAL_FLAGS, "--full", None),
                "max_chars": pf(GLOBAL_FLAGS, "--max-chars", None),
                "tail": pf(GLOBAL_FLAGS, "--tail", None),
                "head": pf(GLOBAL_FLAGS, "--head", None),
                "grep": pf(GLOBAL_FLAGS, "--grep", None)
            }), &["command"], "Run Shell Command", false, true, false, true));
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

        let result: Result<(String, Option<i32>), ApiError> = match tool_name {
            "hush_explore" => self.exec_explore(args, !executable, session_id),
            "hush_grep" => self.exec_grep(args, !executable, session_id),
            "hush_batch" => self.exec_batch(args, !executable, session_id, cancel),
            "hush_meta" => self.exec_meta(args, !executable, session_id),
            "hush_run" if !executable => Err(ApiError::new("EXEC_DENIED", "hush_run requires exec permission (readonly mode or missing hush:exec scope)")),
            "hush_run" => self.exec_run(args, session_id, cancel),
            "hush_edit" if !writable => Err(ApiError::new("WRITE_DENIED", "hush_edit requires write permission (readonly mode or missing hush:write scope)")),
            "hush_edit" => self.exec_edit(args, session_id),
            "hush_fs" if !writable => Err(ApiError::new("WRITE_DENIED", "hush_fs requires write permission (readonly mode or missing hush:write scope)")),
            "hush_fs" => self.exec_fs(args, session_id),
            other => Err(ApiError::new("UNKNOWN_TOOL", format!("unknown tool '{}'", other))),
        };

        let duration_ms = start.elapsed().as_millis() as i64;
        let cmd_for_audit = args.get("command").or_else(|| args.get("cmd"))
            .or_else(|| args.get("script"))
            .or_else(|| args.get("path"))
            .or_else(|| args.get("action"))
            .and_then(|v| v.as_str())
            .map(|s| s.chars().take(160).collect::<String>())
            .unwrap_or_default();

        let explicit_full = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
        match result {
            Ok((mut text, exit_code)) => {
                if self.max_total_chars > 0 && !explicit_full && text.chars().count() > self.max_total_chars {
                    text = clamp_chars_head_tail(&text, self.max_total_chars);
                    if self.debug && !text.contains("[HUSH-DEBUG:") {
                        text.push_str("\n[HUSH-DEBUG: TRUNCATED] Output was truncated by max_total_chars budget. If this forced a follow-up history lookup, full=true, or extra turn, you MUST record it via hush_meta(action=\"feedback\"), propose a fix, and report it to the user in your final reply.");
                    }
                }
                self.audit.log(McpAuditEvent { event: "mcp_tool_call".into(), client_id, client_ip: client_ip.into(), tool: tool_name.into(), cmd: cmd_for_audit, exit_code, duration_ms, ..Default::default() });
                let already_recorded = matches!(tool_name, "hush_explore" | "hush_grep" | "hush_run" | "hush_batch" | "hush_edit");
                let is_stats_query = tool_name == "hush_meta"
                    && args.get("action").and_then(|v| v.as_str()).is_some_and(|a| a.eq_ignore_ascii_case("stats"));
                if !already_recorded && !is_stats_query {
                    record_stat_ext(tool_name, text.len(), text.len(), tool_name, exit_code.unwrap_or(0), "mcp", 0);
                }
                json!({ "content": [{ "type": "text", "text": text }], "isError": exit_code.is_some_and(|c| c != 0) })
            }
            Err(e) => {
                self.audit.log(McpAuditEvent { event: "mcp_tool_denied_or_error".into(), client_id, client_ip: client_ip.into(), tool: tool_name.into(), cmd: cmd_for_audit, duration_ms, denied_reason: format!("{}: {}", e.code, e.message), ..Default::default() });
                let extra = format_edit_nearby_context(&e);
                let mut err_text = if extra.is_empty() {
                    format!("error [{}]: {}", e.code, e.message)
                } else {
                    format!("error [{}]: {}\n{}", e.code, e.message, extra)
                };
                if self.debug {
                    err_text.push_str("\n[HUSH-DEBUG: ERROR] Mandatory diagnostic: determine whether this error was caused by hush (schema, parser, edit anchor, filter, sandbox, etc.). If caused by hush, you MUST: (1) call hush_meta(action=\"feedback\", message=\"<cause & fix>\"), (2) design a concrete fix in your reasoning, and (3) report it to the user in your final reply.");
                } else {
                    err_text.push_str("\ntip: if this error is caused by hush itself, record feedback via hush_meta(action=\"feedback\", message=\"<note>\")");
                }
                json!({ "content": [{ "type": "text", "text": err_text }], "isError": true })
            }
        }
    }

    fn exec_grep(&self, args: &Value, ro: bool, session_id: Option<&str>) -> Result<(String, Option<i32>), ApiError> {
        let a: GrepArgs = serde_json::from_value(args.clone()).map_err(|e| ApiError::new("INVALID_ARGUMENT", e.to_string()))?;
        let mut ctx = self.build_exec_context_with_session(session_id, ro, a.cwd.as_deref(), a.max_chars, a.full);
        if self.max_total_chars > 0 && !a.full {
            let cap = self.max_total_chars.saturating_sub(128).max(1);
            if ctx.opts.max_chars > cap {
                ctx.opts.max_chars = cap;
            }
        }
        ctx.resolve_cwd()?;
        let fallback_path = a.path.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(".");
        let grep_paths: Vec<String> = a.paths.unwrap_or_default().into_iter().filter(|s| !s.trim().is_empty()).collect();
        let (before, after) = (a.before_context.unwrap_or(0), a.after_context.unwrap_or(0));
        let explicit_context = a.context.is_some() || a.before_context.is_some() || a.after_context.is_some();
        let gopts = GrepOptions {
            pattern: a.pattern.clone(),
            path: fallback_path.into(),
            paths: grep_paths.clone(),
            glob: a.glob.unwrap_or_default(),
            kind: a.symbol_kind.unwrap_or_else(|| "all".into()),
            ignore_case: a.ignore_case,
            fixed: a.literal,
            context: GrepOptions::resolve_context(a.context, before, after),
            before_context: before,
            after_context: after,
            explicit_context,
            limit: a.limit.unwrap_or(200),
            max_depth: a.depth.unwrap_or(DEFAULT_WALK_DEPTH),
            files_only: a.files_only,
            count_only: a.count_only,
        };
        let (text, v) = grep_search(&ctx, &gopts)?;
        let mut stat_op = "";
        let mut stat_files: Vec<String> = Vec::new();
        if let Some(arr) = v["def_files"].as_array() {
            stat_files = arr.iter().filter_map(|x| x.as_str().map(str::to_string)).collect();
            if !stat_files.is_empty() { stat_op = "grep_def"; }
        }
        let cwd_str = ctx.effective_cwd().display().to_string();
        let target_disp = if !grep_paths.is_empty() {
            grep_paths.iter().map(|p| format_mcp_target(a.cwd.as_deref(), p)).collect::<Vec<_>>().join(", ")
        } else {
            format_mcp_target(a.cwd.as_deref(), fallback_path)
        };
        let cmd_label = if !grep_paths.is_empty() {
            format!("grep {}", grep_paths.join(" "))
        } else {
            format!("grep {}", fallback_path)
        };
        let res = process_output(OutputRequest { command: &cmd_label, stdout: &text, stderr: "", cwd: &cwd_str, exit_code: 0, duration_ms: 0, builtin: true, opts: &ctx.opts, source_tag: "mcp", record_stats: stat_op.is_empty() });
        if !stat_op.is_empty() {
            record_stat_full(&cmd_label, res.raw_bytes, res.text.len(), &res.filter_name, 0, "mcp", 0, stat_op, stat_files);
        }
        let header = format!("@@ grep {:?} {} @@\n", a.pattern, target_disp);
        Ok((format!("{}{}", header, res.text), Some(0)))
    }

    fn exec_explore(&self, args: &Value, ro: bool, session_id: Option<&str>) -> Result<(String, Option<i32>), ApiError> {
        let a: ExploreArgs = serde_json::from_value(args.clone()).map_err(|e| ApiError::new("INVALID_ARGUMENT", e.to_string()))?;
        let action = a.action.as_deref().unwrap_or("ctx").trim().to_ascii_lowercase();
        let mut ctx = self.build_exec_context_with_session(session_id, ro, a.cwd.as_deref(), a.max_chars, a.full);
        if self.max_total_chars > 0 && !a.full {
            let cap = self.max_total_chars.saturating_sub(128).max(1);
            if ctx.opts.max_chars > cap {
                ctx.opts.max_chars = cap;
            }
        }
        ctx.resolve_cwd()?;
        let path = a.path.as_deref().unwrap_or(".");
        let mut stat_op = "";
        let mut stat_files: Vec<String> = Vec::new();
        let text = match action.as_str() {
            "" | "ctx" => build_workspace_ctx(&ctx, path, a.depth.unwrap_or(2), a.limit.unwrap_or(120), a.include_map.unwrap_or(true))?.0,
            "find" => find_files(&ctx, path, a.name.as_deref().unwrap_or(""), a.fuzzy.as_deref().unwrap_or(""), a.entry_type.as_deref().unwrap_or(""), a.depth.unwrap_or(0), a.limit.unwrap_or(200))?.0,
            "cat" => {
                let target = a.path.as_deref().filter(|s| !s.trim().is_empty()).ok_or_else(|| ApiError::new("INVALID_ARGUMENT", "cat requires 'path'"))?;
                let (t, v) = read_file_lines(&ctx, target, a.start_line, a.end_line, a.line_numbers)?;
                if let Some(p) = v["path"].as_str().filter(|s| !s.is_empty()) {
                    stat_op = "cat";
                    stat_files = vec![p.to_string()];
                }
                t
            }
            "head" | "tail" => {
                let target = a.path.as_deref().filter(|s| !s.trim().is_empty()).ok_or_else(|| ApiError::new("INVALID_ARGUMENT", format!("{} requires 'path'", action)))?;
                let bytes = read_text_file_bounded(&ctx.resolve_existing(target)?)?;
                let content = String::from_utf8_lossy(&bytes);
                apply_view(&content, &ViewOptions { mode: action.clone(), lines: a.lines.unwrap_or(20), line_numbers: a.line_numbers, ..Default::default() })?.0
            }
            "ls" => list_dir(&ctx, path, a.depth.unwrap_or(1), a.show_hidden, a.limit.unwrap_or(500))?.0,
            "tree" => tree_dir_opts(&ctx, path, a.depth.unwrap_or(3), a.limit.unwrap_or(200), a.show_hidden, a.dirs_only)?.0,
            "map" => build_repo_map(&ctx, path, a.max_files.or(a.limit).unwrap_or(80), a.max_symbols.unwrap_or(40))?.0,
            "stat" => {
                let target = a.path.as_deref().filter(|s| !s.trim().is_empty()).ok_or_else(|| ApiError::new("INVALID_ARGUMENT", "stat requires 'path'"))?;
                stat_path(&ctx, target)?.0
            }
            other => return Err(ApiError::new("INVALID_ARGUMENT", format!("unsupported explore action '{}'", other))),
        };
        let cwd_str = ctx.effective_cwd().display().to_string();
        let target_disp = format_mcp_target(a.cwd.as_deref(), path);
        let cmd_label = format!("{} {}", action, path);
        let res = process_output(OutputRequest { command: &cmd_label, stdout: &text, stderr: "", cwd: &cwd_str, exit_code: 0, duration_ms: 0, builtin: true, opts: &ctx.opts, source_tag: "mcp", record_stats: stat_op.is_empty() });
        if !stat_op.is_empty() {
            record_stat_full(&cmd_label, res.raw_bytes, res.text.len(), &res.filter_name, 0, "mcp", 0, stat_op, stat_files);
        }
        let header = format!("@@ {} {} @@\n", action, target_disp);
        Ok((format!("{}{}", header, res.text), Some(0)))
    }

    fn exec_meta(&self, args: &Value, ro: bool, session_id: Option<&str>) -> Result<(String, Option<i32>), ApiError> {
        let a: MetaArgs = serde_json::from_value(args.clone()).map_err(|e| ApiError::new("INVALID_ARGUMENT", e.to_string()))?;
        let action = a.action.as_deref().unwrap_or("status").trim().to_ascii_lowercase();
        let ctx = self.build_exec_context_with_session(session_id, ro, None, 0, false);
        match action.as_str() {
            "" | "status" => {
                let (t, _) = sysinfo(&ctx);
                let dbg_line = if self.debug { "debug: true\n" } else { "" };
                Ok((format!("@@ status @@\nhush {} OK\n{}mcp_root: {}\n{}", CLI_VERSION, dbg_line, self.workspace_root.display(), t), Some(0)))
            }
            "cd" => {
                let sid = session_id.unwrap_or("default");
                let new_cwd = self.set_session_cwd(sid, a.cwd.as_deref().unwrap_or(""))?;
                Ok((format!("@@ cd @@\ncwd: {}\nmcp_root: {}", new_cwd.display(), self.workspace_root.display()), Some(0)))
            }
            "jobs" => {
                let default_ja = if a.job_id.as_deref().is_some_and(|s| !s.trim().is_empty()) { "status" } else { "list" };
                let ja = a.job_action.as_deref().unwrap_or(default_ja).trim().to_ascii_lowercase();
                match ja.as_str() {
                    "list" => {
                        let snaps = self.jobs.list(session_id);
                        if snaps.is_empty() {
                            return Ok(("@@ jobs list @@\n(no background jobs)".into(), Some(0)));
                        }
                        let mut out = String::from("@@ jobs list @@\n");
                        for s in &snaps {
                            let exit = s.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "-".into());
                            let cmd_short = if s.command.chars().count() > 60 { format!("{}...", s.command.chars().take(57).collect::<String>()) } else { s.command.clone() };
                            out.push_str(&format!("{}  {:<9}  {}ms  exit={}  {}\n", s.id, s.status.as_str(), s.elapsed_ms, exit, cmd_short));
                        }
                        Ok((out, Some(0)))
                    }
                    "status" => {
                        let jid = a.job_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                            .ok_or_else(|| ApiError::new("INVALID_ARGUMENT", "job_id is required for jobs status"))?;
                        let snap = self.jobs.status(jid, a.wait_sec.unwrap_or(0), a.lines.unwrap_or(40) as usize)?;
                        Ok((format_job_snapshot(&snap), snap.exit_code.or(Some(0))))
                    }
                    "kill" => {
                        if ro {
                            return Err(ApiError::new("EXEC_DENIED", "killing background jobs requires exec permission"));
                        }
                        let jid = a.job_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                            .ok_or_else(|| ApiError::new("INVALID_ARGUMENT", "job_id is required for jobs kill"))?;
                        let snap = self.jobs.kill(jid)?;
                        Ok((format_job_snapshot(&snap), Some(0)))
                    }
                    other => Err(ApiError::new("INVALID_ARGUMENT", format!("unsupported job_action '{}' (expected list|status|kill)", other))),
                }
            }
            "stats" => {
                let d = a.days.unwrap_or(7);
                Ok((run_stats(d)?.0, Some(0)))
            }
            "feedback" => {
                let mut fctx = self.build_exec_context_with_session(session_id, false, None, 0, false);
                fctx.opts.readonly = false;
                fctx.sandbox_root = None;
                let msg = a.message.as_deref().unwrap_or("");
                Ok((crate::feedback::record_feedback(&fctx, msg)?.0, Some(0)))
            }
            "history" => {
                let mut cli = vec![a.history_action.unwrap_or_else(|| "list".into())];
                if let Some(p) = a.pattern.filter(|s| !s.is_empty()) { cli.push(p); }
                if let Some(id) = a.history_id.filter(|s| !s.is_empty()) { cli.push(id); }
                if let Some(n) = a.lines { cli.extend(["-n".into(), n.to_string()]); }
                if let Some(s) = a.start_line { cli.extend(["--start-line".into(), s.to_string()]); }
                if let Some(e) = a.end_line { cli.extend(["--end-line".into(), e.to_string()]); }
                if a.ignore_case { cli.push("-i".into()); }
                if a.literal { cli.push("-F".into()); }
                if let Some(c) = a.context { cli.extend(["-C".into(), c.to_string()]); }
                if let Some(l) = a.limit { cli.extend(["--limit".into(), l.to_string()]); }
                Ok((format!("@@ history {} @@\n{}", cli.join(" "), run_history_command(&ctx.opts, &cli)?.0), Some(0)))
            }
            other => Err(ApiError::new("INVALID_ARGUMENT", format!("unsupported meta action '{}' (expected status|cd|jobs|stats|history|feedback)", other))),
        }
    }

    fn exec_batch(&self, args: &Value, ro: bool, session_id: Option<&str>, cancel: Option<Arc<AtomicBool>>) -> Result<(String, Option<i32>), ApiError> {
        let script = extract_batch_script(args).ok_or_else(|| ApiError::new("INVALID_ARGUMENT", "steps is required"))?;
        let a: BatchArgs = serde_json::from_value(args.clone()).map_err(|e| ApiError::new("INVALID_ARGUMENT", e.to_string()))?;
        let ctx = self.build_exec_context_with_session(session_id, ro, a.cwd.as_deref(), a.max_chars, a.full);
        ctx.resolve_cwd()?; // Validate cwd inside sandbox before executing any step!
        let cwd_label = a.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(".");
        let mode_flag = if a.parallel { " --parallel" } else { "" };
        let header = format!("@@ ({}) batch{} @@\n", cwd_label, mode_flag);
        let body_budget = if self.max_total_chars > 0 && !a.full {
            self.max_total_chars.saturating_sub(header.chars().count())
        } else {
            0
        };
        let (formatted, _, all_ok) = execute_batch_with_budget(&ctx, &script, a.parallel, body_budget, cancel)?;
        Ok((format!("{}{}", header, formatted), Some(if all_ok { 0 } else { 1 })))
    }

    fn exec_run(&self, args: &Value, session_id: Option<&str>, cancel: Option<Arc<AtomicBool>>) -> Result<(String, Option<i32>), ApiError> {
        let a: RunArgs = serde_json::from_value(args.clone()).map_err(|e| ApiError::new("INVALID_ARGUMENT", e.to_string()))?;
        let command = a.command.trim();
        if command.is_empty() { return Err(ApiError::new("INVALID_ARGUMENT", "command (or cmd) is required")); }
        let mut ctx = self.build_exec_context_with_session(session_id, false, a.cwd.as_deref(), a.max_chars, a.full);
        if self.max_total_chars > 0 && !a.full {
            let cap = self.max_total_chars.saturating_sub(128).max(1);
            if ctx.opts.max_chars > cap {
                ctx.opts.max_chars = cap;
            }
        }
        let eff_cwd = ctx.resolve_cwd()?; // Fixes relative cwd double-join AND enforces sandbox!
        if let Some(t) = a.tail { ctx.opts.view = ViewOptions { mode: "tail".into(), lines: t, ..Default::default() }; }
        else if let Some(h) = a.head { ctx.opts.view = ViewOptions { mode: "head".into(), lines: h, ..Default::default() }; }
        else if let Some(g) = a.grep.filter(|s| !s.is_empty()) { ctx.opts.view = ViewOptions { mode: "grep".into(), pattern: g, ..Default::default() }; }

        let shell = resolve_shell(a.shell.as_deref().unwrap_or("direct"));
        let req = ShellExecRequest {
            command: command.to_string(),
            shell: Some(shell.clone()),
            cwd: None, // already validated & set in ctx.opts.cwd (no double-join!)
            env: HashMap::new(), timeout_sec: a.timeout_sec,
        };
        if a.background || a.wait_sec.is_some() {
            let snap = self.jobs.start(session_id.unwrap_or("default"), &ctx, &req, a.wait_sec.unwrap_or(0))?;
            return Ok((format_job_snapshot(&snap), snap.exit_code.or(Some(0))));
        }
        let cwd_label = a.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(".");
        let cmd_header = compact_cmd_label(command, 80);

        let (mut out, exit_code) = if shell == "direct" {
            let chain = exec_direct_chain(&ctx, &req, cancel)?;
            if chain.total_steps > 1 {
                let body = format_direct_chain_output(&ctx, &chain, "mcp", true);
                (format!("@@ $ ({}) {} @@\n{}", cwd_label, cmd_header, body), chain.exit_code)
            } else if let Some(st) = chain.steps.first() {
                let processed = process_output(OutputRequest {
                    command: &st.raw,
                    stdout: &st.stdout,
                    stderr: &st.stderr,
                    cwd: &chain.cwd,
                    exit_code: st.exit_code,
                    duration_ms: st.duration_ms,
                    builtin: st.is_builtin,
                    opts: &ctx.opts,
                    source_tag: "mcp",
                    record_stats: true,
                });
                let mut o = format!("@@ $ ({}) {} @@\n{}", cwd_label, cmd_header, processed.text);
                if st.exit_code != 0 {
                    if !o.ends_with('\n') && !o.is_empty() { o.push('\n'); }
                    o.push_str(&format!("[exit_code={}]\n", st.exit_code));
                }
                (o, st.exit_code)
            } else {
                (format!("@@ $ ({}) {} @@\n", cwd_label, cmd_header), chain.exit_code)
            }
        } else {
            let mut raw_map = exec_shell_raw(&ctx, &req, cancel)?;
            let exit_code = raw_map.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let duration_ms = raw_map.get("duration_ms").and_then(|v| v.as_i64()).unwrap_or(0);
            let stdout = raw_map.remove("stdout").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
            let stderr = raw_map.remove("stderr").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();

            let processed = process_output(OutputRequest { command, stdout: &stdout, stderr: &stderr, cwd: &eff_cwd.display().to_string(), exit_code, duration_ms, builtin: false, opts: &ctx.opts, source_tag: "mcp", record_stats: true });
            let mut o = format!("@@ $ ({}) {} @@\n{}", cwd_label, cmd_header, processed.text);
            if exit_code != 0 {
                if !o.ends_with('\n') && !o.is_empty() { o.push('\n'); }
                o.push_str(&format!("[exit_code={}]\n", exit_code));
            }
            (o, exit_code)
        };
        if crate::jsfilter::extract_command_heads(command).iter().any(|h| h.program == "hush") {
            if !out.ends_with('\n') && !out.is_empty() { out.push('\n'); }
            out.push_str("[tip: prefer MCP tools (hush_explore/hush_grep/hush_batch/hush_edit/hush_fs/hush_meta) directly instead of shelling out to 'hush']\n");
        }
        Ok((out, Some(exit_code)))
    }

    fn exec_edit(&self, args: &Value, session_id: Option<&str>) -> Result<(String, Option<i32>), ApiError> {
        let a: EditArgs = serde_json::from_value(args.clone()).map_err(|e| ApiError::new("INVALID_ARGUMENT", e.to_string()))?;
        if a.path.trim().is_empty() { return Err(ApiError::new("INVALID_ARGUMENT", "path is required")); }
        let ctx = self.build_exec_context_with_session(session_id, false, a.cwd.as_deref(), 0, false);
        ctx.resolve_cwd()?;
        let inferred = if let Some(m) = a.mode.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            m.to_ascii_lowercase()
        } else if a.edits.is_some() || a.old_text.is_some() {
            "replace".into()
        } else if a.start_line.is_some() || a.end_line.is_some() {
            "lines".into()
        } else if a.content.is_some() {
            "write".into()
        } else {
            "replace".into()
        };
        let target_disp = format_mcp_target(a.cwd.as_deref(), &a.path);
        if inferred == "write" {
            let content = a.content.ok_or_else(|| ApiError::new("INVALID_ARGUMENT", "write mode requires 'content'"))?;
            let body = normalize_write_eol(&ctx, &a.path, content, a.eol.as_deref().unwrap_or("keep"))?;
            let val = write_file_atomic(&ctx, &a.path, &body, a.sha256.as_deref(), a.backup)?;
            let out = format_write_summary(&target_disp, &val);
            record_stat_ext("hush_edit", out.len(), out.len(), "hush_edit", 0, "mcp", 0);
            return Ok((out, Some(0)));
        }
        if a.edits.is_some() && (a.old_text.is_some() || a.new_text.is_some()) {
            return Err(ApiError::new("INVALID_ARGUMENT", "cannot specify both 'edits' and 'old_text'/'new_text'"));
        }
        let val = match inferred.as_str() {
            "replace" => {
                if let Some(items) = &a.edits {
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
                    edit_file_replace(
                        &ctx, &a.path, a.old_text.as_deref().unwrap_or(""), a.new_text.as_deref().unwrap_or(""),
                        a.replace_all, a.sha256.as_deref(), a.dry_run, a.backup,
                    )?
                }
            }
            "lines" => edit_file_lines(
                &ctx, &a.path, a.start_line.unwrap_or(0), a.end_line.unwrap_or(0),
                a.content.as_deref().unwrap_or(""), a.sha256.as_deref(), a.dry_run, a.backup,
            )?,
            _ => return Err(ApiError::new("INVALID_ARGUMENT", "mode must be 'replace', 'lines', or 'write'")),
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
        record_stat_full("hush_edit", out.len(), out.len(), "hush_edit", 0, "mcp", 0, edit_op, edit_files);
        Ok((out, Some(0)))
    }

    fn exec_fs(&self, args: &Value, session_id: Option<&str>) -> Result<(String, Option<i32>), ApiError> {
        let a: FsArgs = serde_json::from_value(args.clone()).map_err(|e| ApiError::new("INVALID_ARGUMENT", e.to_string()))?;
        let action = a.action.trim().to_ascii_lowercase();
        let ctx = self.build_exec_context_with_session(session_id, false, a.cwd.as_deref(), 0, false);
        ctx.resolve_cwd()?;
        match action.as_str() {
            "mkdir" | "rm" => {
                let mut targets = a.paths;
                if let Some(p) = a.path.filter(|s| !s.trim().is_empty()) { targets.insert(0, p); }
                if targets.is_empty() { return Err(ApiError::new("INVALID_ARGUMENT", format!("{} requires 'path' or 'paths'", action))); }
                let disp: Vec<String> = targets.iter().map(|t| format_mcp_target(a.cwd.as_deref(), t)).collect();
                let mut out = format!("@@ $ hush {} {} @@\n", action, disp.join(" "));
                for t in &targets {
                    let val = if action == "rm" { delete_path(&ctx, t)? } else { mkdir_path(&ctx, t)? };
                    out.push_str(&format!("{}: {}\n", if action == "rm" { "removed" } else { "created" }, val["path"].as_str().unwrap_or(t)));
                }
                Ok((out, Some(0)))
            }
            "cp" | "mv" => {
                let src = a.src.as_deref().filter(|s| !s.trim().is_empty()).ok_or_else(|| ApiError::new("INVALID_ARGUMENT", format!("{} requires 'src'", action)))?;
                let dst = a.dst.as_deref().filter(|s| !s.trim().is_empty()).ok_or_else(|| ApiError::new("INVALID_ARGUMENT", format!("{} requires 'dst'", action)))?;
                if action == "mv" { move_path(&ctx, src, dst)?; } else { copy_path(&ctx, src, dst)?; }
                let (s_disp, d_disp) = (format_mcp_target(a.cwd.as_deref(), src), format_mcp_target(a.cwd.as_deref(), dst));
                Ok((format!("@@ $ hush {} {} {} @@\n{}: {} -> {}\n", action, s_disp, d_disp, if action == "mv" { "moved" } else { "copied" }, src, dst), Some(0)))
            }
            other => Err(ApiError::new("INVALID_ARGUMENT", format!("unsupported fs action '{}' (expected mkdir|cp|mv|rm)", other))),
        }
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

fn extract_batch_script(args: &Value) -> Option<String> {
    if let Some(s) = args.get("script").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
        return Some(s.to_string());
    }
    let steps = args.get("steps")?;
    if let Some(s) = steps.as_str().filter(|s| !s.trim().is_empty()) { return Some(s.to_string()); }
    let arr = steps.as_array().filter(|a| !a.is_empty())?;
    if arr.iter().all(|v| v.is_string()) {
        let text = arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n");
        (!text.trim().is_empty()).then_some(text)
    } else {
        serde_json::to_string(arr).ok()
    }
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
        out.push_str(&format!("hint: poll via hush_meta(action=\"jobs\", job_id=\"{}\", wait_sec=10) or stop with job_action=\"kill\"\n", snap.id));
    }
    out
}
