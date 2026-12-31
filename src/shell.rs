use crate::args::{
    check_misplaced_global, find_command, find_command_for, format_command_help, format_global_help,
    format_mcp_help, unescape_unicode, CMD_CAT, CMD_CD, CMD_CP, CMD_CTX, CMD_FIND, CMD_GREP,
    CMD_HEAD, CMD_LS, CMD_MAP, CMD_MKDIR, CMD_MV, CMD_RM, CMD_STAT, CMD_STATS, CMD_TAIL,
    CMD_TOUCH, CMD_TREE,
};
use crate::denoise::{process_output, OutputRequest};
use crate::error::ApiError;
use crate::feedback::record_feedback;
use crate::fs_ops::{
    copy_path, delete_path, find_files_opts, glob_match, grep_search, list_dir, merge_split_path_slices,
    mkdir_path, move_path, read_file_lines, read_text_file_bounded, stat_path_opts, sysinfo,
    tree_dir_opts, which_cmd, which_cmds, GrepOptions, DEFAULT_WALK_DEPTH,
};
use crate::history::run_history_command;
use crate::ctx::build_workspace_ctx;
use crate::map::build_repo_map;
use crate::sandbox::sanitize_subprocess_env;
use crate::stats::run_stats;
use crate::types::{ExecContext, ViewOptions, CLI_VERSION};
use crate::view::apply_view;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const MAX_CAPTURE_BYTES: usize = 32 * 1024 * 1024;
const ALLOWED_SHELLS: &[&str] = &["direct", "pwsh", "powershell", "cmd", "bash", "sh", "zsh"];

fn normalize_label_token(tok: &str) -> String {
    let mut single = String::with_capacity(tok.len().min(64));
    let mut prev_ws = false;
    for ch in tok.trim().chars() {
        if ch == '\r' || ch == '\n' || ch == '\t' {
            if !prev_ws {
                single.push(' ');
                prev_ws = true;
            }
        } else {
            single.push(ch);
            prev_ws = ch == ' ';
        }
    }
    single
}

pub fn compact_cmd_label_argv(tokens: &[String], max_chars: usize) -> String {
    let cleaned: Vec<String> = tokens
        .iter()
        .map(|t| normalize_label_token(t))
        .filter(|t| !t.is_empty())
        .collect();
    if cleaned.is_empty() {
        return String::new();
    }
    let full = cleaned.join(" ");
    if max_chars < 4 || full.chars().count() <= max_chars {
        return full;
    }
    let first = &cleaned[0];
    let first_len = first.chars().count();
    if first_len > max_chars {
        return format!("{}...", first.chars().take(max_chars - 3).collect::<String>());
    }
    // Leave room for " ..." (4 chars) when omitting trailing tokens so total <= max_chars.
    let budget = max_chars.saturating_sub(4);
    if first_len > budget {
        return format!("{}...", first.chars().take(max_chars - 3).collect::<String>());
    }
    let mut out = first.clone();
    let mut cur_len = first_len;
    for tok in &cleaned[1..] {
        let tlen = tok.chars().count();
        if cur_len + 1 + tlen > budget {
            break;
        }
        out.push(' ');
        out.push_str(tok);
        cur_len += 1 + tlen;
    }
    out.push_str(" ...");
    out
}

pub fn compact_cmd_label(cmd: &str, max_chars: usize) -> String {
    let tokens: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
    compact_cmd_label_argv(&tokens, max_chars)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainOp {
    None,
    And,
    Or,
    Seq,
}

#[derive(Debug, Clone, Default)]
pub struct StageSpec {
    pub env: Vec<(String, String)>,
    pub argv: Vec<String>,
    pub stdout_file: Option<(String, bool)>, // (path, append)
    pub stderr_to_stdout: bool,
    pub stderr_discard: bool,
}

#[derive(Debug, Clone)]
pub struct PipelineSegment {
    pub op: ChainOp,
    pub raw: String,
    pub stages: Vec<StageSpec>,
}

fn is_env_assignment(tok: &str) -> Option<(String, String)> {
    let (k, v) = tok.split_once('=')?;
    if k.is_empty() { return None; }
    let mut chars = k.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') { return None; }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') { return None; }
    Some((k.to_string(), v.to_string()))
}

fn build_stage_spec(raw_tokens: Vec<String>) -> Result<StageSpec, ApiError> {
    let mut spec = StageSpec::default();
    let mut i = 0usize;
    while i < raw_tokens.len() {
        let tok = &raw_tokens[i];
        if tok == "2>&1" {
            spec.stderr_to_stdout = true;
            i += 1;
            continue;
        }
        if tok == "2>" {
            let target = raw_tokens.get(i + 1).ok_or_else(|| ApiError::usage("redirection '2>' requires a target path"))?;
            if target == "/dev/null" || target.eq_ignore_ascii_case("nul") {
                spec.stderr_discard = true;
            }
            i += 2;
            continue;
        }
        if tok == ">" || tok == ">>" {
            let target = raw_tokens.get(i + 1).ok_or_else(|| ApiError::usage(format!("redirection '{}' requires a target path", tok)))?;
            spec.stdout_file = Some((target.clone(), tok == ">>"));
            i += 2;
            continue;
        }
        if spec.argv.is_empty() {
            if let Some((k, v)) = is_env_assignment(tok) {
                spec.env.push((k, v));
                i += 1;
                continue;
            }
        }
        spec.argv.push(tok.clone());
        i += 1;
    }
    Ok(spec)
}

struct ChainBuilder {
    segments: Vec<PipelineSegment>,
    cur_op: ChainOp,
    cur_stages: Vec<StageSpec>,
    cur_tokens: Vec<String>,
}

impl ChainBuilder {
    fn new() -> Self {
        Self { segments: Vec::new(), cur_op: ChainOp::None, cur_stages: Vec::new(), cur_tokens: Vec::new() }
    }
    fn push_tok(&mut self, tok: String) { self.cur_tokens.push(tok); }
    fn flush_stage(&mut self) -> Result<(), ApiError> {
        if !self.cur_tokens.is_empty() {
            self.cur_stages.push(build_stage_spec(std::mem::take(&mut self.cur_tokens))?);
        }
        Ok(())
    }
    fn flush_seg(&mut self, raw: String, next_op: ChainOp) -> Result<(), ApiError> {
        self.flush_stage()?;
        if !self.cur_stages.is_empty() {
            self.segments.push(PipelineSegment {
                op: self.cur_op,
                raw,
                stages: std::mem::take(&mut self.cur_stages),
            });
        }
        self.cur_op = next_op;
        Ok(())
    }
}

pub fn parse_command_chain(cmd: &str) -> Result<Vec<PipelineSegment>, ApiError> {
    let chars: Vec<char> = cmd.chars().collect();
    let (n, mut i, mut seg_start) = (chars.len(), 0usize, 0usize);
    let (mut b, mut cur_tok, mut in_tok) = (ChainBuilder::new(), String::new(), false);
    let flush_tok = |b: &mut ChainBuilder, cur_tok: &mut String, in_tok: &mut bool| {
        if *in_tok { b.push_tok(std::mem::take(cur_tok)); *in_tok = false; }
    };

    while i < n {
        match chars[i] {
            '\'' => {
                in_tok = true;
                i += 1;
                let mut closed = false;
                while i < n {
                    if chars[i] == '\'' { closed = true; i += 1; break; }
                    cur_tok.push(chars[i]);
                    i += 1;
                }
                if !closed { return Err(ApiError::usage("unclosed single quote in command")); }
            }
            '"' => {
                in_tok = true;
                i += 1;
                let mut closed = false;
                while i < n {
                    if chars[i] == '\\' && i + 1 < n && matches!(chars[i + 1], '"' | '\\') {
                        cur_tok.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    if chars[i] == '"' { closed = true; i += 1; break; }
                    cur_tok.push(chars[i]);
                    i += 1;
                }
                if !closed { return Err(ApiError::usage("unclosed double quote in command")); }
            }
            '\\' if i + 1 < n && (chars[i + 1].is_whitespace() || matches!(chars[i + 1], '"' | '\'' | '&' | '|' | ';' | '>')) => {
                in_tok = true;
                cur_tok.push(chars[i + 1]);
                i += 2;
            }
            c if c.is_whitespace() => { flush_tok(&mut b, &mut cur_tok, &mut in_tok); i += 1; }
            '2' if !in_tok && i + 3 < n && chars[i + 1] == '>' && chars[i + 2] == '&' && chars[i + 3] == '1' => { b.push_tok("2>&1".into()); i += 4; }
            '2' if !in_tok && i + 1 < n && chars[i + 1] == '>' => { b.push_tok("2>".into()); i += 2; }
            '>' => {
                flush_tok(&mut b, &mut cur_tok, &mut in_tok);
                if i + 1 < n && chars[i + 1] == '>' { b.push_tok(">>".into()); i += 2; }
                else { b.push_tok(">".into()); i += 1; }
            }
            '&' if i + 1 < n && chars[i + 1] == '&' => {
                flush_tok(&mut b, &mut cur_tok, &mut in_tok);
                b.flush_seg(chars[seg_start..i].iter().collect::<String>().trim().to_string(), ChainOp::And)?;
                i += 2;
                seg_start = i;
            }
            '|' if i + 1 < n && chars[i + 1] == '|' => {
                flush_tok(&mut b, &mut cur_tok, &mut in_tok);
                b.flush_seg(chars[seg_start..i].iter().collect::<String>().trim().to_string(), ChainOp::Or)?;
                i += 2;
                seg_start = i;
            }
            '|' => { flush_tok(&mut b, &mut cur_tok, &mut in_tok); b.flush_stage()?; i += 1; }
            ';' => {
                flush_tok(&mut b, &mut cur_tok, &mut in_tok);
                b.flush_seg(chars[seg_start..i].iter().collect::<String>().trim().to_string(), ChainOp::Seq)?;
                i += 1;
                seg_start = i;
            }
            ch => { in_tok = true; cur_tok.push(ch); i += 1; }
        }
    }
    flush_tok(&mut b, &mut cur_tok, &mut in_tok);
    b.flush_seg(chars[seg_start..n].iter().collect::<String>().trim().to_string(), ChainOp::None)?;
    Ok(b.segments)
}

pub fn format_argv_display(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if a.is_empty() || a.chars().any(|c| c.is_whitespace() || c == '"') {
                format!("\"{}\"", a.replace('"', "\\\""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse a pre-tokenized `argv` array into pipeline segments.
/// When `raw == true`, skips all operator & inline `KEY=VAL` parsing and executes `argv` verbatim.
/// When `raw == false`, exact standalone elements `&&`, `||`, `;`, `|`, `>`, `>>`, `2>&1`, `2>`
/// act as chain/pipe/redirection operators while elements merely *containing* those characters stay literal.
pub fn parse_argv_chain(argv: &[String], raw: bool) -> Result<Vec<PipelineSegment>, ApiError> {
    if argv.is_empty() { return Err(ApiError::usage("empty argv")); }
    if raw {
        return Ok(vec![PipelineSegment {
            op: ChainOp::None,
            raw: format_argv_display(argv),
            stages: vec![StageSpec { argv: argv.to_vec(), ..Default::default() }],
        }]);
    }
    let (mut b, mut seg_tokens) = (ChainBuilder::new(), Vec::new());
    for tok in argv {
        match tok.as_str() {
            "&&" => { b.flush_seg(format_argv_display(&seg_tokens), ChainOp::And)?; seg_tokens.clear(); }
            "||" => { b.flush_seg(format_argv_display(&seg_tokens), ChainOp::Or)?; seg_tokens.clear(); }
            ";" => { b.flush_seg(format_argv_display(&seg_tokens), ChainOp::Seq)?; seg_tokens.clear(); }
            "|" => { b.flush_stage()?; seg_tokens.push(tok.clone()); }
            _ => { b.push_tok(tok.clone()); seg_tokens.push(tok.clone()); }
        }
    }
    b.flush_seg(format_argv_display(&seg_tokens), ChainOp::None)?;
    if b.segments.is_empty() { return Err(ApiError::usage("empty command")); }
    Ok(b.segments)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentAccess {
    ReadOnly,
    Write,
    Exec,
}

pub fn is_readonly_builtin(prog: &str) -> bool {
    matches!(
        prog.to_ascii_lowercase().as_str(),
        "ls" | "cat" | "head" | "tail" | "grep" | "find" | "tree" | "stat" | "which" | "echo"
            | "pwd" | "wc" | "sort" | "uniq" | "map" | "ctx" | "help" | "--help" | "-h" | "cd" | "status"
            | "health" | "sysinfo" | "history" | "stats" | "feedback"
    )
}

pub fn is_write_builtin(prog: &str) -> bool {
    matches!(
        prog.to_ascii_lowercase().as_str(),
        "rm" | "cp" | "mv" | "mkdir" | "touch"
    )
}

pub fn classify_segments_access(segments: &[PipelineSegment]) -> SegmentAccess {
    let mut level = SegmentAccess::ReadOnly;
    for seg in segments {
        for stage in &seg.stages {
            if let Some((ref target, _)) = stage.stdout_file {
                if target != "/dev/null" && !target.eq_ignore_ascii_case("nul") && level == SegmentAccess::ReadOnly {
                    level = SegmentAccess::Write;
                }
            }
            let Some(prog) = stage.argv.first() else { continue };
            let lower = prog.to_ascii_lowercase();
            if lower == "jobs" {
                if stage.argv[1..].iter().any(|a| a.eq_ignore_ascii_case("kill")) {
                    return SegmentAccess::Exec;
                }
                continue;
            }
            if is_readonly_builtin(&lower) {
                continue;
            }
            if is_write_builtin(&lower) {
                if level == SegmentAccess::ReadOnly {
                    level = SegmentAccess::Write;
                }
                continue;
            }
            return SegmentAccess::Exec;
        }
    }
    level
}

pub fn resolve_os_shell() -> String {
    static AUTO_SHELL: OnceLock<String> = OnceLock::new();
    AUTO_SHELL
        .get_or_init(|| {
            if cfg!(windows) {
                if which_cmd("pwsh").is_some() { "pwsh" }
                else if which_cmd("powershell").is_some() { "powershell" }
                else { "cmd" }
            } else if which_cmd("bash").is_some() {
                "bash"
            } else {
                "sh"
            }
            .to_string()
        })
        .clone()
}

fn read_capped<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 16384];
    let mut truncated = false;
    while let Ok(n) = reader.read(&mut chunk) {
        if n == 0 { break; }
        if buf.len() < cap {
            let take = n.min(cap - buf.len());
            buf.extend_from_slice(&chunk[..take]);
            if take < n { truncated = true; }
        } else {
            truncated = true;
        }
    }
    if truncated {
        buf.extend_from_slice(b"\n... [output exceeded 32 MB capture limit; remaining bytes discarded]\n");
    }
    buf
}

fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let buf = pipe.map(|r| read_capped(r, MAX_CAPTURE_BYTES)).unwrap_or_default();
        let _ = tx.send(buf);
    });
    rx
}

pub fn kill_process_tree(child: &mut Child) {
    let pid = child.id().to_string();
    #[cfg(windows)]
    let _ = Command::new("taskkill").args(["/PID", &pid, "/T", "/F"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    #[cfg(unix)]
    let _ = Command::new("pkill").args(["-KILL", "-P", &pid]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    let _ = child.kill();
    let _ = child.wait();
}

pub fn resolve_shell(requested: &str) -> String {
    let req = requested.trim().to_ascii_lowercase();
    if req.is_empty() || req == "auto" || req == "direct" {
        return "direct".to_string();
    }
    req
}

pub fn build_command_string(args: &[String], shell: &str) -> String {
    if args.len() == 1 {
        return args[0].clone();
    }
    if shell == "direct" {
        return format_argv_display(args);
    }
    let is_ps = matches!(shell, "pwsh" | "powershell");
    args.iter().map(|a| quote_arg(a, is_ps)).collect::<Vec<_>>().join(" ")
}

fn quote_arg(arg: &str, is_ps: bool) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    let needs_quote = arg.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '&' | '|' | '<' | '>' | ';' | '(' | ')' | '$'
                    | '`' | '\\' | '#' | '*' | '?' | '[' | ']' | '~' | '{' | '}' | '@' | ',' | '%' | '^' | '!'
            )
    });
    if !needs_quote {
        return arg.to_string();
    }
    if is_ps {
        format!("'{}'", arg.replace('\'', "''"))
    } else if cfg!(windows) {
        format!("\"{}\"", arg.replace('"', "\"\"").replace('%', "%%"))
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

#[derive(Debug, Clone)]
pub struct ShellExecRequest {
    pub command: String,
    pub shell: Option<String>,
    pub cwd: Option<String>,
    pub env: HashMap<String, String>,
    pub timeout_sec: Option<i64>,
}

pub struct SpawnedShell {
    pub child: Child,
    pub shell: String,
    pub cwd: PathBuf,
}

fn apply_env(cmd: &mut Command, ctx: &ExecContext, req_env: &HashMap<String, String>) {
    if ctx.extra_clean_env || !ctx.opts.env.is_empty() || !req_env.is_empty() {
        let mut base: Vec<(String, String)> = std::env::vars().collect();
        if ctx.extra_clean_env {
            base = sanitize_subprocess_env(base);
        }
        cmd.env_clear();
        for (k, v) in base { cmd.env(k, v); }
        for (k, v) in &ctx.opts.env { cmd.env(k, v); }
        for (k, v) in req_env { cmd.env(k, v); }
    }
}

fn build_direct_command(prog: &str, args: &[String]) -> Command {
    #[cfg(windows)]
    {
        if let Some(resolved) = which_cmd(prog) {
            let s = resolved.to_string_lossy();
            let lower = s.to_ascii_lowercase();
            if lower.ends_with(".cmd") || lower.ends_with(".bat") {
                let mut c = Command::new("cmd");
                c.args(["/D", "/C", s.as_ref()]);
                c.args(args);
                return c;
            }
        }
    }
    let mut c = Command::new(prog);
    c.args(args);
    c
}

fn is_posix_builtin(prog: &str) -> bool {
    is_readonly_builtin(prog) || is_write_builtin(prog)
}

fn one_or_many_json(mut vals: Vec<Value>) -> Value {
    if vals.len() == 1 { vals.pop().unwrap() } else { json!(vals) }
}

/// Unified single-source-of-truth dispatcher for all built-in commands (shared by CLI and direct/MCP execution).
pub fn exec_builtin_command(
    ctx: &ExecContext,
    prog: &str,
    args: &[String],
    stdin_bytes: &[u8],
    piped_out: bool,
) -> Option<Result<(String, Value), ApiError>> {
    let lower = prog.to_ascii_lowercase();
    if !is_posix_builtin(&lower) || lower == "cd" {
        return None;
    }
    if !matches!(lower.as_str(), "help" | "--help" | "-h") {
        if let Some(spec) = find_command(&lower) {
            if spec.wants_help(args) {
                let h = format_command_help(spec);
                return Some(Ok((h.clone(), json!({ "help": h }))));
            }
        }
    }
    let check_global = |pre: &[String], name: &str| -> Result<(), ApiError> {
        if ctx.opts.mcp_mode { Ok(()) } else { check_misplaced_global(pre, name) }
    };
    let res: Result<(String, Value), ApiError> = match lower.as_str() {
        "help" | "--help" | "-h" => {
            if let Some(target) = args.iter().find(|a| !a.starts_with('-')) {
                if let Some(spec) = find_command_for(target, ctx.opts.mcp_mode) {
                    let h = format_command_help(spec);
                    Ok((h.clone(), json!({ "help": h })))
                } else {
                    Err(ApiError::usage(format!("unknown command '{}' (run `hush --help` to list commands)", target)))
                }
            } else {
                let h = if ctx.opts.mcp_mode { format_mcp_help() } else { format_global_help() };
                Ok((h.clone(), json!({ "help": h })))
            }
        }
        "status" | "health" => {
            let (t, mut v) = sysinfo(ctx);
            if let Some(m) = v.as_object_mut() {
                m.insert("ok".into(), json!(true));
                m.insert("version".into(), json!(CLI_VERSION));
            }
            let mut s = format!("hush {} OK\n{}", CLI_VERSION, t);
            if ctx.opts.debug { s.push_str("debug: true\n"); }
            Ok((s, v))
        }
        "sysinfo" => Ok(sysinfo(ctx)),
        "ctx" => (|| {
            let p = CMD_CTX.parse(args)?;
            build_workspace_ctx(ctx, p.pos().last().map(|s| s.as_str()).unwrap_or(""), p.num_or("-d", 2)?, p.num_or("-n", 120)?, !p.has("--no-map"))
        })(),
        "map" => (|| {
            let p = CMD_MAP.parse(args)?;
            build_repo_map(ctx, p.pos().last().map(|s| s.as_str()).unwrap_or(""), p.num_or("--max-files", 80)?, p.num_or("--max-symbols", 40)?)
        })(),
        "history" => run_history_command(&ctx.opts, args),
        "stats" => (|| {
            let p = CMD_STATS.parse(args)?;
            run_stats(p.num_or("-d", 7i64)?)
        })(),
        "feedback" => {
            let (local_unesc, msg_args) = if args.first().is_some_and(|a| a == "--unescape") {
                (true, &args[1..])
            } else {
                (false, args)
            };
            let raw_msg = if !msg_args.is_empty() {
                let joined = msg_args.join(" ");
                if local_unesc && !ctx.opts.unescape { unescape_unicode(&joined) } else { joined }
            } else if !stdin_bytes.is_empty() {
                let s = String::from_utf8_lossy(stdin_bytes).into_owned();
                if local_unesc || ctx.opts.unescape { unescape_unicode(&s) } else { s }
            } else {
                String::new()
            };
            record_feedback(ctx, &raw_msg)
        }
        "pwd" => {
            let s = format!("{}\n", ctx.effective_cwd().display());
            Ok((s.clone(), json!({ "cwd": s.trim() })))
        }
        "echo" => {
            let (no_nl, rest) = if args.first().map(String::as_str) == Some("-n") { (true, &args[1..]) } else { (false, args) };
            let mut s = rest.join(" ");
            if !no_nl { s.push('\n'); }
            Ok((s.clone(), json!({ "output": s })))
        }
        "ls" => (|| {
            let p = CMD_LS.parse(args)?;
            let depth = p.num_opt("-d")?.unwrap_or_else(|| if p.has("-R") { DEFAULT_WALK_DEPTH } else { 1 });
            let (show_hidden, lim) = (p.has("-a"), p.num_or("-n", 500)?);
            let paths = p.pos();
            if paths.len() <= 1 {
                return list_dir(ctx, paths.first().map(|s| s.as_str()).unwrap_or(""), depth, show_hidden, lim);
            }
            let (mut out, mut vals) = (String::new(), Vec::with_capacity(paths.len()));
            for path in paths {
                let (t, v) = list_dir(ctx, path, depth, show_hidden, lim)?;
                out.push_str(&format!("=== {} ===\n{}", path, t));
                vals.push(v);
            }
            Ok((out, one_or_many_json(vals)))
        })(),
        "tree" => (|| {
            let mut norm = Vec::with_capacity(args.len());
            let mut i = 0;
            while i < args.len() {
                if args[i] == "-I" && i + 1 < args.len() { i += 2; continue; }
                norm.push(args[i].clone());
                i += 1;
            }
            let p = CMD_TREE.parse(&norm)?;
            let (depth, lim, hidden, dirs_only) = (p.num_or("-d", 3)?, p.num_or("-n", 200)?, p.has("-a"), p.has("-D"));
            let paths = p.pos();
            if paths.len() <= 1 {
                return tree_dir_opts(ctx, paths.first().map(|s| s.as_str()).unwrap_or(""), depth, lim, hidden, dirs_only);
            }
            let (mut out, mut vals) = (String::new(), Vec::with_capacity(paths.len()));
            for path in paths {
                let (t, v) = tree_dir_opts(ctx, path, depth, lim, hidden, dirs_only)?;
                out.push_str(&format!("=== {} ===\n{}", path, t));
                vals.push(v);
            }
            Ok((out, one_or_many_json(vals)))
        })(),
        "cat" => (|| {
            let p = CMD_CAT.parse(args)?;
            check_global(p.pre_sep_pos(), "cat")?;
            if p.pos().is_empty() {
                if !stdin_bytes.is_empty() {
                    let s = String::from_utf8_lossy(stdin_bytes).into_owned();
                    return Ok((s.clone(), json!({ "content": s })));
                }
                return Err(ApiError::usage("usage: hush cat <file[:start-end]> ..."));
            }
            let (start, end, ln) = (p.num_opt("-s")?, p.num_opt("-e")?, p.last_toggle("-n", "--plain", false));
            let paths = merge_split_path_slices(p.pos());
            let (mut out, mut vals) = (String::new(), Vec::with_capacity(paths.len()));
            for path in &paths {
                if piped_out {
                    let bytes = read_text_file_bounded(&ctx.resolve_existing(path)?)?;
                    let raw = String::from_utf8_lossy(&bytes);
                    if start.is_none() && end.is_none() && !ln {
                        out.push_str(&raw);
                    } else {
                        let s = start.unwrap_or(1).max(1);
                        let e = end.unwrap_or(usize::MAX);
                        for (idx, line) in raw.lines().enumerate() {
                            let n = idx + 1;
                            if n >= s && n <= e {
                                if ln { out.push_str(&format!("{}:{}\n", n, line)); }
                                else { out.push_str(line); out.push('\n'); }
                            }
                        }
                    }
                    vals.push(json!({ "path": path }));
                } else {
                    let (t, v) = read_file_lines(ctx, path, start, end, ln)?;
                    if paths.len() > 1 && !piped_out { out.push_str(&format!("=== {} ===\n", path)); }
                    out.push_str(&t);
                    vals.push(v);
                }
            }
            Ok((out, one_or_many_json(vals)))
        })(),
        "head" | "tail" => (|| {
            let spec = if lower == "head" { &CMD_HEAD } else { &CMD_TAIL };
            let mut norm = Vec::with_capacity(args.len());
            let mut after_sep = false;
            for t in args {
                if !after_sep && t == "--" { after_sep = true; norm.push(t.clone()); continue; }
                if !after_sep && t.len() > 1 && t.starts_with('-') && t[1..].chars().all(|c| c.is_ascii_digit()) {
                    norm.push("-n".into());
                    norm.push(t[1..].into());
                } else {
                    norm.push(t.clone());
                }
            }
            let p = spec.parse(&norm)?;
            check_global(p.pre_sep_pos(), spec.name)?;
            let n = p.num_or("-n", 20usize)?;
            let ln = p.last_toggle("--line-numbers", "--plain", false);
            if p.pos().is_empty() {
                if !stdin_bytes.is_empty() {
                    let content = String::from_utf8_lossy(stdin_bytes);
                    let (t, meta) = apply_view(&content, &ViewOptions { mode: lower.clone(), lines: n, line_numbers: ln, raw: piped_out, ..Default::default() })?;
                    return Ok((t, meta));
                }
                return Err(ApiError::usage(format!("usage: hush {} [-n N | -N] [--line-numbers] <file> [...]", spec.name)));
            }
            let (mut out, mut vals) = (String::new(), Vec::with_capacity(p.pos().len()));
            for path in p.pos() {
                let bytes = read_text_file_bounded(&ctx.resolve_existing(path)?)?;
                let content = String::from_utf8_lossy(&bytes);
                let (t, meta) = apply_view(&content, &ViewOptions { mode: lower.clone(), lines: n, line_numbers: ln, raw: piped_out, ..Default::default() })?;
                vals.push(json!({ "path": path, "start_line": meta["start_line"], "end_line": meta["end_line"], "total_lines": meta["total_lines"], "lines": meta["lines"], "content": t }));
                if !piped_out && p.pos().len() > 1 { out.push_str(&format!("=== {} ===\n", path)); }
                out.push_str(&t);
            }
            Ok((out, one_or_many_json(vals)))
        })(),
        "grep" => (|| {
            let mut norm = Vec::with_capacity(args.len());
            let (mut i, mut after_sep) = (0, false);
            while i < args.len() {
                let tok = args[i].as_str();
                if !after_sep && tok == "--" { after_sep = true; norm.push(args[i].clone()); i += 1; continue; }
                if !after_sep {
                    if matches!(tok, "--exclude-dir" | "--exclude") && i + 1 < args.len() { i += 2; continue; }
                    if tok.starts_with("--exclude-dir=") || tok.starts_with("--exclude=") || tok.starts_with("--color=") || tok == "--color" { i += 1; continue; }
                }
                norm.push(args[i].clone());
                i += 1;
            }
            let p = CMD_GREP.parse(&norm)?;
            check_global(p.pre_sep_pos(), "grep")?;
            let pos = p.pos();
            let (raw_pat, paths_slice): (String, &[String]) = if let Some(ep) = p.str_opt("-e") {
                (ep.to_string(), pos)
            } else {
                if pos.is_empty() { return Err(ApiError::usage("usage: hush grep [flags] <pattern> [path...]")); }
                (pos[0].clone(), &pos[1..])
            };
            let local_unesc = p.has("--unescape") && !ctx.opts.unescape;
            let mut pattern = if local_unesc { unescape_unicode(&raw_pat) } else { raw_pat };
            let mut fixed = p.has("-F");
            if p.has("-w") {
                if fixed {
                    let mut esc = String::with_capacity(pattern.len() * 2);
                    for c in pattern.chars() {
                        if matches!(c, '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$') {
                            esc.push('\\');
                        }
                        esc.push(c);
                    }
                    pattern = format!(r"\b{}\b", esc);
                    fixed = false;
                } else {
                    pattern = format!(r"\b(?:{})\b", pattern);
                }
            }
            if paths_slice.is_empty() && !stdin_bytes.is_empty() {
                let content = String::from_utf8_lossy(stdin_bytes);
                let vo = ViewOptions {
                    mode: "grep".into(),
                    pattern,
                    ignore_case: p.has("-i"),
                    fixed,
                    context: p.num_opt("-C")?.unwrap_or(0),
                    limit: p.num_or("-m", 200)?,
                    line_numbers: p.has("-n"),
                    raw: piped_out,
                    ..Default::default()
                };
                return apply_view(&content, &vo);
            }
            let (explicit_c, explicit_b, explicit_a) = (p.num_opt("-C")?, p.num_opt("-B")?, p.num_opt("-A")?);
            let (before, after) = (explicit_b.unwrap_or(0), explicit_a.unwrap_or(0));
            let explicit_context = explicit_c.is_some() || explicit_b.is_some() || explicit_a.is_some();
            let paths = paths_slice.to_vec();
            let gopts = GrepOptions {
                pattern,
                path: paths.first().cloned().unwrap_or_else(|| ".".into()),
                paths,
                glob: p.str_or("-g", "").into(),
                kind: p.str_or("--symbol-kind", "all").into(),
                ignore_case: p.has("-i"),
                fixed,
                files_only: p.has("-l"),
                count_only: p.has("-c"),
                context: GrepOptions::resolve_context(explicit_c, before, after),
                before_context: before,
                after_context: after,
                explicit_context,
                limit: p.num_or("-m", 200)?,
                max_depth: p.num_or("-d", DEFAULT_WALK_DEPTH)?,
                line_numbers: p.has("-n"),
                raw: piped_out,
                include_hidden: p.has("-a"),
            };
            grep_search(ctx, &gopts)
        })(),
        "find" => (|| {
            let mut norm = Vec::with_capacity(args.len());
            let (mut exclude_globs, mut include_path_globs) = (Vec::<String>::new(), Vec::<String>::new());
            let (mut i, mut negate) = (0, false);
            while i < args.len() {
                let tok = args[i].as_str();
                if matches!(tok, "-not" | "!") { negate = true; i += 1; continue; }
                if matches!(tok, "-and" | "-o" | "-or" | "(" | ")") { i += 1; continue; }
                if tok == "-mindepth" && i + 1 < args.len() { i += 2; continue; }
                if matches!(tok, "-path" | "-ipath" | "-wholename" | "-iwholename") && i + 1 < args.len() {
                    if negate { exclude_globs.push(args[i + 1].clone()); negate = false; }
                    else { include_path_globs.push(args[i + 1].clone()); }
                    i += 2;
                    continue;
                }
                if negate && matches!(tok, "-name" | "-iname" | "--name") && i + 1 < args.len() {
                    exclude_globs.push(args[i + 1].clone());
                    negate = false;
                    i += 2;
                    continue;
                }
                negate = false;
                norm.push(args[i].clone());
                i += 1;
            }
            let p = CMD_FIND.parse(&norm)?;
            let (mut pattern, fuzzy) = (p.str_or("--name", "").to_string(), p.str_or("-q", ""));
            let kind = match p.str_or("-t", "") { "f" | "file" => "file", "d" | "dir" | "directory" => "dir", o => o };
            let (depth, lim, include_hidden) = (p.num_or("-d", 0)?, p.num_or("-n", 200)?, p.has("-a"));
            let pos = p.pos();
            let has_explicit_pattern = !pattern.is_empty() || !fuzzy.is_empty();
            let search_paths: Vec<String> = if pos.is_empty() {
                vec![String::new()]
            } else if has_explicit_pattern || pos.iter().all(|s| ctx.resolve_path(s).is_ok_and(|rp| rp.exists())) {
                pos.to_vec()
            } else if pos.len() == 1 {
                pattern = pos[0].clone();
                vec![String::new()]
            } else {
                pattern = pos[0].clone();
                pos[1..].to_vec()
            };
            let filter_lines = |raw_text: String| -> String {
                if exclude_globs.is_empty() && include_path_globs.is_empty() { return raw_text; }
                let mut kept = String::new();
                for line in raw_text.lines() {
                    if line.starts_with("... [") { kept.push_str(line); kept.push('\n'); continue; }
                    let clean = line.trim_end_matches('/');
                    let fname = clean.rsplit('/').next().unwrap_or(clean);
                    let excluded = exclude_globs.iter().any(|g| glob_match(g, clean) || glob_match(g, fname));
                    if excluded { continue; }
                    if !include_path_globs.is_empty() && !include_path_globs.iter().any(|g| glob_match(g, clean)) { continue; }
                    kept.push_str(line);
                    kept.push('\n');
                }
                kept
            };
            if search_paths.len() == 1 {
                let (t, v) = find_files_opts(ctx, &search_paths[0], &pattern, fuzzy, kind, depth, lim, include_hidden)?;
                return Ok((filter_lines(t), v));
            }
            let (mut out, mut vals) = (String::new(), Vec::with_capacity(search_paths.len()));
            for sp in &search_paths {
                let (t, v) = find_files_opts(ctx, sp, &pattern, fuzzy, kind, depth, lim, include_hidden)?;
                let ft = filter_lines(t);
                if !ft.is_empty() {
                    out.push_str(&format!("=== {} ===\n{}", sp, ft));
                }
                vals.push(v);
            }
            Ok((out, one_or_many_json(vals)))
        })(),
        "stat" => (|| {
            let p = CMD_STAT.parse(args)?;
            let target = p.pos().first().ok_or_else(|| ApiError::usage("usage: hush stat [--sha256] <path>"))?;
            stat_path_opts(ctx, target, p.has("--sha256"))
        })(),
        "which" => (|| {
            if args.is_empty() { return Err(ApiError::usage("usage: hush which <cmd> [cmd...]")); }
            Ok(which_cmds(args))
        })(),
        "rm" | "mkdir" => (|| {
            let is_rm = lower == "rm";
            let p = if is_rm { CMD_RM.parse(args)? } else { CMD_MKDIR.parse(args)? };
            if p.pos().is_empty() { return Err(ApiError::usage(format!("usage: hush {} <path> [path...]", lower))); }
            let (mut out, mut vals) = (String::new(), Vec::with_capacity(p.pos().len()));
            for t in p.pos() {
                let v = if is_rm { delete_path(ctx, t)? } else { mkdir_path(ctx, t)? };
                out.push_str(&format!("{}: {}\n", if is_rm { "removed" } else { "created" }, v["path"].as_str().unwrap_or(t)));
                vals.push(v);
            }
            Ok((out, one_or_many_json(vals)))
        })(),
        "cp" | "mv" => (|| {
            let is_mv = lower == "mv";
            let p = if is_mv { CMD_MV.parse(args)? } else { CMD_CP.parse(args)? };
            let pos = p.pos();
            if pos.len() != 2 { return Err(ApiError::usage(format!("usage: hush {} <src> <dst>", lower))); }
            let val = if is_mv { move_path(ctx, &pos[0], &pos[1])? } else { copy_path(ctx, &pos[0], &pos[1])? };
            Ok((format!("{}: {} -> {}\n", if is_mv { "moved" } else { "copied" }, pos[0], pos[1]), val))
        })(),
        "touch" => (|| {
            ctx.check_readonly("write")?;
            let p = CMD_TOUCH.parse(args)?;
            let no_create = p.has("-c");
            if p.pos().is_empty() { return Err(ApiError::usage("touch requires at least one path")); }
            for t in p.pos() {
                let path = ctx.resolve_path(t)?;
                if path.exists() {
                    if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&path) {
                        let _ = f.set_modified(std::time::SystemTime::now());
                    }
                } else if !no_create {
                    std::fs::OpenOptions::new().create(true).write(true).open(&path)?;
                }
            }
            Ok((String::new(), json!({ "touched": p.pos() })))
        })(),
        "wc" => (|| {
            let (mut fl, mut fw, mut fc) = (false, false, false);
            let mut files = Vec::new();
            for a in args {
                if a.starts_with('-') && a.len() > 1 {
                    for ch in a[1..].chars() {
                        match ch { 'l' => fl = true, 'w' => fw = true, 'c' => fc = true, _ => {} }
                    }
                } else {
                    files.push(a.as_str());
                }
            }
            let fmt_counts = |bytes: &[u8], label: Option<&str>| -> String {
                let s = String::from_utf8_lossy(bytes);
                let l = bytes.iter().filter(|&&b| b == b'\n').count();
                let w = s.split_whitespace().count();
                let c = bytes.len();
                let mut parts = Vec::new();
                if !fl && !fw && !fc {
                    parts.push(l.to_string()); parts.push(w.to_string()); parts.push(c.to_string());
                } else {
                    if fl { parts.push(l.to_string()); }
                    if fw { parts.push(w.to_string()); }
                    if fc { parts.push(c.to_string()); }
                }
                if let Some(name) = label { format!("{} {}\n", parts.join(" "), name) } else { format!("{}\n", parts.join(" ")) }
            };
            let out = if files.is_empty() {
                fmt_counts(stdin_bytes, None)
            } else {
                let mut out = String::new();
                for f in files {
                    let bytes = read_text_file_bounded(&ctx.resolve_existing(f)?)?;
                    out.push_str(&fmt_counts(&bytes, Some(f)));
                }
                out
            };
            Ok((out.clone(), json!({ "output": out })))
        })(),
        "sort" => (|| {
            let (mut rev, mut uniq, mut ci) = (false, false, false);
            let mut files = Vec::new();
            for a in args {
                if a.starts_with('-') && a.len() > 1 {
                    for ch in a[1..].chars() {
                        match ch { 'r' => rev = true, 'u' => uniq = true, 'f' => ci = true, _ => {} }
                    }
                } else {
                    files.push(a.as_str());
                }
            }
            let raw = if files.is_empty() {
                String::from_utf8_lossy(stdin_bytes).into_owned()
            } else {
                let mut buf = String::new();
                for f in files {
                    let bytes = read_text_file_bounded(&ctx.resolve_existing(f)?)?;
                    buf.push_str(&String::from_utf8_lossy(&bytes));
                    if !buf.ends_with('\n') && !buf.is_empty() { buf.push('\n'); }
                }
                buf
            };
            let mut lines: Vec<String> = raw.lines().map(str::to_string).collect();
            lines.sort_by(|a, b| {
                let ord = if ci { a.to_lowercase().cmp(&b.to_lowercase()) } else { a.cmp(b) };
                if rev { ord.reverse() } else { ord }
            });
            if uniq {
                if ci { lines.dedup_by(|a, b| a.eq_ignore_ascii_case(b)); } else { lines.dedup(); }
            }
            let out = if lines.is_empty() { String::new() } else { format!("{}\n", lines.join("\n")) };
            Ok((out.clone(), json!({ "output": out })))
        })(),
        "uniq" => (|| {
            let (mut count, mut ci) = (false, false);
            let mut files = Vec::new();
            for a in args {
                if a.starts_with('-') && a.len() > 1 {
                    for ch in a[1..].chars() {
                        match ch { 'c' => count = true, 'i' => ci = true, _ => {} }
                    }
                } else {
                    files.push(a.as_str());
                }
            }
            let raw = if files.is_empty() {
                String::from_utf8_lossy(stdin_bytes).into_owned()
            } else {
                let bytes = read_text_file_bounded(&ctx.resolve_existing(files[0])?)?;
                String::from_utf8_lossy(&bytes).into_owned()
            };
            let mut out = String::new();
            let mut prev: Option<(String, usize)> = None;
            let emit = |out: &mut String, item: (String, usize)| {
                if count { out.push_str(&format!("{:>7} {}\n", item.1, item.0)); }
                else { out.push_str(&format!("{}\n", item.0)); }
            };
            for line in raw.lines() {
                let same = prev.as_ref().is_some_and(|(p, _)| if ci { p.eq_ignore_ascii_case(line) } else { p == line });
                if same {
                    if let Some(p) = prev.as_mut() { p.1 += 1; }
                } else {
                    if let Some(p) = prev.take() { emit(&mut out, p); }
                    prev = Some((line.to_string(), 1));
                }
            }
            if let Some(p) = prev { emit(&mut out, p); }
            Ok((out.clone(), json!({ "output": out })))
        })(),
        _ => unreachable!(),
    };
    Some(res)
}

fn try_run_posix_builtin(
    ctx: &ExecContext,
    cwd: &Path,
    prog: &str,
    args: &[String],
    stdin_bytes: &[u8],
    piped_out: bool,
) -> Option<Result<(Vec<u8>, Vec<u8>, i32), ApiError>> {
    let mut bctx = ctx.clone();
    bctx.opts.cwd = cwd.display().to_string();
    exec_builtin_command(&bctx, prog, args, stdin_bytes, piped_out)
        .map(|res| res.map(|(s, _)| (s.into_bytes(), Vec::new(), 0)))
}

/// Single source of truth for validating & spawning a shell/direct subprocess (used by both sync `exec_shell_raw` and async `JobManager`).
pub fn spawn_shell_child(ctx: &ExecContext, req: &ShellExecRequest) -> Result<SpawnedShell, ApiError> {
    ctx.check_readonly("exec")?;
    ctx.check_exec_policy(&req.command)?;

    let shell = resolve_shell(req.shell.as_deref().filter(|s| !s.is_empty()).unwrap_or(&ctx.opts.shell));
    if !ALLOWED_SHELLS.contains(&shell.as_str()) {
        return Err(ApiError::new(
            "POLICY_DENIED",
            format!("shell '{}' is not in allowed shell list {:?}", shell, ALLOWED_SHELLS),
        ));
    }

    let cwd: PathBuf = match &req.cwd {
        Some(c) if !c.trim().is_empty() => ctx.resolve_path(c)?,
        _ => ctx.resolve_cwd()?,
    };
    if !cwd.exists() {
        return Err(ApiError::not_found(format!("working directory not found: {}", cwd.display())));
    }

    let (effective_shell, mut cmd) = if shell == "direct" {
        let segs = parse_command_chain(&req.command)?;
        if segs.len() == 1
            && segs[0].stages.len() == 1
            && !segs[0].stages[0].argv.is_empty()
            && segs[0].stages[0].stdout_file.is_none()
            && !is_posix_builtin(&segs[0].stages[0].argv[0])
        {
            let stage = &segs[0].stages[0];
            let mut c = build_direct_command(&stage.argv[0], &stage.argv[1..]);
            for (k, v) in &stage.env { c.env(k, v); }
            ("direct".to_string(), c)
        } else {
            let os_sh = resolve_os_shell();
            let c = build_shell_command(&os_sh, &req.command);
            (os_sh, c)
        }
    } else {
        let c = build_shell_command(&shell, &req.command);
        (shell, c)
    };

    cmd.current_dir(&cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    apply_env(&mut cmd, ctx, &req.env);

    let child = cmd
        .spawn()
        .map_err(|e| ApiError::internal(format!("failed to spawn '{}': {}", effective_shell, e)))?;
    Ok(SpawnedShell { child, shell: effective_shell, cwd })
}

fn build_shell_command(shell: &str, command: &str) -> Command {
    match shell {
        "pwsh" | "powershell" => {
            let wrapped = format!(
                "$utf8NoBom = [System.Text.UTF8Encoding]::new($false)\ntry {{ [Console]::OutputEncoding = $utf8NoBom }} catch {{}}\n$OutputEncoding = $utf8NoBom\n$global:LASTEXITCODE = 0\n{}\n\nif ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }} elseif (-not $?) {{ exit 1 }}",
                command
            );
            let mut c = Command::new(shell);
            c.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &wrapped]);
            c
        }
        "cmd" => {
            let mut c = Command::new("cmd");
            c.args(["/D", "/S", "/C", command]);
            c
        }
        other => {
            let mut c = Command::new(other);
            c.args(["-c", command]);
            c
        }
    }
}

fn wait_child_with_limits(
    mut child: Child,
    stdin_bytes: &[u8],
    timeout_sec: i64,
    cancel: Option<Arc<AtomicBool>>,
) -> (Vec<u8>, Vec<u8>, i32, bool, bool) {
    if !stdin_bytes.is_empty() {
        if let Some(mut stdin_pipe) = child.stdin.take() {
            let payload = stdin_bytes.to_vec();
            thread::spawn(move || {
                let _ = stdin_pipe.write_all(&payload);
            });
        }
    }
    let out_rx = spawn_pipe_reader(child.stdout.take());
    let err_rx = spawn_pipe_reader(child.stderr.take());
    let deadline = (timeout_sec > 0).then(|| Instant::now() + Duration::from_secs(timeout_sec as u64));

    let (mut timed_out, mut canceled) = (false, false);
    let mut poll_ms = 1u64;
    let exit_code: i32 = loop {
        if cancel.as_ref().is_some_and(|f| f.load(Ordering::Relaxed)) {
            canceled = true;
            kill_process_tree(&mut child);
            break 130;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(1),
            Ok(None) => {
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    timed_out = true;
                    kill_process_tree(&mut child);
                    break 124;
                }
                thread::sleep(Duration::from_millis(poll_ms));
                poll_ms = (poll_ms * 2).min(15);
            }
            Err(_) => break 1,
        }
    };

    let drain_wait = Duration::from_secs(if timed_out || canceled { 2 } else { 5 });
    let stdout_bytes = out_rx.recv_timeout(drain_wait).unwrap_or_default();
    let stderr_bytes = err_rx.recv_timeout(drain_wait).unwrap_or_default();
    (stdout_bytes, stderr_bytes, exit_code, timed_out, canceled)
}

/// Decode raw stdout/stderr bytes from an external subprocess.
/// Fast-paths valid UTF-8; when mixed encodings occur, decodes line-by-line
/// (UTF-8 first per line, falling back to Win32 OEM/ACP code pages only on
/// non-UTF-8 lines) so a single legacy-codepage line never corrupts UTF-8 lines.
pub fn decode_process_output(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let mut out = String::with_capacity(bytes.len());
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        if let Ok(s) = std::str::from_utf8(line) {
            out.push_str(s);
        } else {
            out.push_str(&decode_non_utf8_segment(line));
        }
    }
    out
}

fn decode_non_utf8_segment(bytes: &[u8]) -> String {
    #[cfg(windows)]
    {
        const CP_ACP: u32 = 0;
        const CP_OEMCP: u32 = 1;
        const MB_ERR_INVALID_CHARS: u32 = 0x0000_0008;

        #[link(name = "kernel32")]
        extern "system" {
            fn MultiByteToWideChar(
                code_page: u32,
                flags: u32,
                multi_byte_str: *const u8,
                cb_multi_byte: i32,
                wide_char_str: *mut u16,
                cch_wide_char: i32,
            ) -> i32;
        }

        fn decode_with_code_page(bytes: &[u8], code_page: u32, flags: u32) -> Option<String> {
            let cb_len = i32::try_from(bytes.len()).ok()?;
            if cb_len == 0 {
                return Some(String::new());
            }
            let needed = unsafe {
                MultiByteToWideChar(code_page, flags, bytes.as_ptr(), cb_len, std::ptr::null_mut(), 0)
            };
            if needed <= 0 {
                return None;
            }
            let mut wide = vec![0u16; needed as usize];
            let written = unsafe {
                MultiByteToWideChar(code_page, flags, bytes.as_ptr(), cb_len, wide.as_mut_ptr(), needed)
            };
            if written <= 0 {
                return None;
            }
            wide.truncate(written as usize);
            Some(String::from_utf16_lossy(&wide))
        }

        if let Some(s) = decode_with_code_page(bytes, CP_OEMCP, MB_ERR_INVALID_CHARS) {
            return s;
        }
        if let Some(s) = decode_with_code_page(bytes, CP_ACP, MB_ERR_INVALID_CHARS) {
            return s;
        }
        if let Some(s) = decode_with_code_page(bytes, CP_ACP, 0) {
            return s;
        }
        String::from_utf8_lossy(bytes).into_owned()
    }
    #[cfg(not(windows))]
    {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

#[derive(Debug, Clone)]
pub struct DirectStepOutput {
    pub index: usize,
    pub raw: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: i64,
    pub is_builtin: bool,
    pub timed_out: bool,
    pub canceled: bool,
}

#[derive(Debug, Clone)]
pub struct DirectChainResult {
    pub steps: Vec<DirectStepOutput>,
    pub total_steps: usize,
    pub exit_code: i32,
    pub duration_ms: i64,
    pub cwd: String,
    pub changed_cwd: Option<PathBuf>,
}

pub fn exec_direct_chain(
    ctx: &ExecContext,
    req: &ShellExecRequest,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<DirectChainResult, ApiError> {
    let segments = parse_command_chain(&req.command)?;
    exec_direct_segments(ctx, segments, &req.command, req.cwd.as_deref(), &req.env, req.timeout_sec, cancel)
}

pub fn exec_direct_argv(
    ctx: &ExecContext,
    argv: &[String],
    raw: bool,
    cwd_override: Option<&str>,
    env: &HashMap<String, String>,
    timeout_sec: Option<i64>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<DirectChainResult, ApiError> {
    let segments = parse_argv_chain(argv, raw)?;
    let display = format_argv_display(argv);
    exec_direct_segments(ctx, segments, &display, cwd_override, env, timeout_sec, cancel)
}

pub fn exec_direct_segments(
    ctx: &ExecContext,
    segments: Vec<PipelineSegment>,
    display_cmd: &str,
    cwd_override: Option<&str>,
    extra_env: &HashMap<String, String>,
    timeout_opt: Option<i64>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<DirectChainResult, ApiError> {
    if segments.is_empty() {
        return Err(ApiError::usage("empty command"));
    }
    match classify_segments_access(&segments) {
        SegmentAccess::ReadOnly => {}
        SegmentAccess::Write => ctx.check_readonly("write")?,
        SegmentAccess::Exec => {
            ctx.check_readonly("exec")?;
            ctx.check_exec_policy(display_cmd)?;
        }
    }

    let mut cwd: PathBuf = match cwd_override {
        Some(c) if !c.trim().is_empty() => ctx.resolve_path(c)?,
        _ => ctx.resolve_cwd()?,
    };
    if !cwd.exists() {
        return Err(ApiError::not_found(format!("working directory not found: {}", cwd.display())));
    }

    let timeout_sec = timeout_opt
        .filter(|&t| t >= 0)
        .or_else(|| (ctx.opts.job_timeout >= 0).then_some(ctx.opts.job_timeout))
        .unwrap_or(120);

    let total_steps = segments.len();
    let overall_start = Instant::now();
    let mut steps = Vec::with_capacity(total_steps);
    let mut last_exit = 0i32;
    let mut changed_cwd: Option<PathBuf> = None;

    for (idx, seg) in segments.iter().enumerate() {
        match seg.op {
            ChainOp::And if last_exit != 0 => break,
            ChainOp::Or if last_exit == 0 => continue,
            _ => {}
        }
        let seg_start = Instant::now();
        let mut cur_stdin: Vec<u8> = Vec::new();
        let mut combined_err: Vec<u8> = Vec::new();
        let mut seg_exit = 0i32;
        let mut seg_timed_out = false;
        let mut seg_canceled = false;
        let mut all_builtin = true;

        for (stage_idx, stage) in seg.stages.iter().enumerate() {
            if stage.argv.is_empty() { continue; }
            let (prog, args) = (&stage.argv[0], &stage.argv[1..]);
            let piped_out = stage_idx + 1 < seg.stages.len() || stage.stdout_file.is_some();
            let (mut out_b, mut err_b, code) = if prog.eq_ignore_ascii_case("cd") {
                if CMD_CD.wants_help(args) {
                    (format_command_help(&CMD_CD).into_bytes(), Vec::new(), 0)
                } else {
                    let target = args.first().map(String::as_str).unwrap_or(".");
                    let mut rctx = ctx.clone();
                    rctx.opts.cwd = cwd.display().to_string();
                    let resolved = rctx.resolve_path(target)?;
                    if !resolved.is_dir() {
                        return Err(ApiError::not_found(format!("directory not found: {}", resolved.display())));
                    }
                    cwd = resolved.clone();
                    changed_cwd = Some(resolved);
                    (format!("cwd: {}\n", cwd.display()).into_bytes(), Vec::new(), 0)
                }
            } else if let Some(res) = try_run_posix_builtin(ctx, &cwd, prog, args, &cur_stdin, piped_out) {
                res?
            } else {
                all_builtin = false;
                let mut cmd = build_direct_command(prog, args);
                cmd.current_dir(&cwd)
                    .stdin(if cur_stdin.is_empty() { Stdio::null() } else { Stdio::piped() })
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let mut merged_env = extra_env.clone();
                for (k, v) in &stage.env {
                    merged_env.insert(k.clone(), v.clone());
                }
                apply_env(&mut cmd, ctx, &merged_env);
                let child = cmd
                    .spawn()
                    .map_err(|e| ApiError::not_found(format!("failed to spawn '{}': {}", prog, e)))?;
                let (ob, eb, c, to, can) = wait_child_with_limits(child, &cur_stdin, timeout_sec, cancel.clone());
                seg_timed_out = seg_timed_out || to;
                seg_canceled = seg_canceled || can;
                (ob, eb, c)
            };
            if stage.stderr_discard {
                err_b.clear();
            } else if stage.stderr_to_stdout {
                out_b.extend_from_slice(&err_b);
                err_b.clear();
            }
            if let Some((ref target, append)) = stage.stdout_file {
                if target == "/dev/null" || target.eq_ignore_ascii_case("nul") {
                    out_b.clear();
                } else {
                    ctx.check_readonly("write")?;
                    let mut rctx = ctx.clone();
                    rctx.opts.cwd = cwd.display().to_string();
                    let resolved = rctx.resolve_path(target)?;
                    let mut f = std::fs::OpenOptions::new()
                        .create(true)
                        .write(true)
                        .append(append)
                        .truncate(!append)
                        .open(&resolved)?;
                    f.write_all(&out_b)?;
                    out_b.clear();
                }
            }
            cur_stdin = out_b;
            combined_err.extend_from_slice(&err_b);
            seg_exit = code;
            if seg_timed_out || seg_canceled {
                break;
            }
        }

        last_exit = seg_exit;
        steps.push(DirectStepOutput {
            index: idx + 1,
            raw: seg.raw.clone(),
            exit_code: seg_exit,
            stdout: decode_process_output(&cur_stdin),
            stderr: decode_process_output(&combined_err),
            duration_ms: seg_start.elapsed().as_millis() as i64,
            is_builtin: all_builtin,
            timed_out: seg_timed_out,
            canceled: seg_canceled,
        });
        if seg_timed_out || seg_canceled {
            break;
        }
    }

    Ok(DirectChainResult {
        steps,
        total_steps,
        exit_code: last_exit,
        duration_ms: overall_start.elapsed().as_millis() as i64,
        cwd: cwd.display().to_string(),
        changed_cwd,
    })
}

pub fn format_direct_chain_output(
    ctx: &ExecContext,
    res: &DirectChainResult,
    source_tag: &str,
    record_stats: bool,
) -> String {
    let mut out = String::new();
    for st in &res.steps {
        let is_stats = st.raw.trim_start().to_ascii_lowercase().starts_with("stats");
        let processed = process_output(OutputRequest {
            command: &st.raw,
            stdout: &st.stdout,
            stderr: &st.stderr,
            cwd: &res.cwd,
            exit_code: st.exit_code,
            duration_ms: st.duration_ms,
            builtin: st.is_builtin,
            opts: &ctx.opts,
            source_tag,
            record_stats: record_stats && !is_stats,
        });
        out.push_str(&format!("[{}] {}\n", st.index, compact_cmd_label(&st.raw, 40)));
        if !processed.text.is_empty() {
            out.push_str(&processed.text);
            if !processed.text.ends_with('\n') {
                out.push('\n');
            }
        }
        if st.exit_code != 0 {
            out.push_str(&format!("[exit_code={}]\n", st.exit_code));
        }
    }
    if res.steps.len() < res.total_steps {
        out.push_str(&format!(
            "[stopped early: {}/{} steps skipped]\n",
            res.total_steps - res.steps.len(),
            res.total_steps
        ));
    }
    out
}

/// Unified single-step & multi-step direct chain renderer shared by CLI and MCP.
pub fn render_direct_chain_output(
    ctx: &ExecContext,
    res: &DirectChainResult,
    source_tag: &str,
    include_exit_footer: bool,
) -> (String, String) {
    if res.total_steps > 1 {
        return (format_direct_chain_output(ctx, res, source_tag, true), String::new());
    }
    let Some(st) = res.steps.first() else {
        return (String::new(), String::new());
    };
    let is_stats = st.raw.trim_start().to_ascii_lowercase().starts_with("stats");
    let processed = process_output(OutputRequest {
        command: &st.raw,
        stdout: &st.stdout,
        stderr: &st.stderr,
        cwd: &res.cwd,
        exit_code: st.exit_code,
        duration_ms: st.duration_ms,
        builtin: st.is_builtin,
        opts: &ctx.opts,
        source_tag,
        record_stats: !is_stats,
    });
    let mut text = processed.text;
    if include_exit_footer && st.exit_code != 0 {
        if !text.ends_with('\n') && !text.is_empty() { text.push('\n'); }
        text.push_str(&format!("[exit_code={}]\n", st.exit_code));
    }
    (text, processed.summary)
}

pub fn direct_chain_to_raw_map(chain: &DirectChainResult) -> Map<String, Value> {
    let (mut stdout, mut stderr, mut timed_out, mut canceled) = (String::new(), String::new(), false, false);
    for st in &chain.steps {
        stdout.push_str(&st.stdout);
        stderr.push_str(&st.stderr);
        timed_out = timed_out || st.timed_out;
        canceled = canceled || st.canceled;
    }
    let mut map = Map::new();
    map.insert("state".into(), json!("exited"));
    map.insert("exit_code".into(), json!(chain.exit_code));
    map.insert("stdout".into(), json!(stdout));
    map.insert("stderr".into(), json!(stderr));
    map.insert("timed_out".into(), json!(timed_out));
    map.insert("canceled".into(), json!(canceled));
    map.insert("duration_ms".into(), json!(chain.duration_ms));
    map.insert("shell".into(), json!("direct"));
    map.insert("cwd".into(), json!(chain.cwd));
    map
}

pub fn exec_shell_raw(
    ctx: &ExecContext,
    req: &ShellExecRequest,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<Map<String, Value>, ApiError> {
    let shell = resolve_shell(req.shell.as_deref().filter(|s| !s.is_empty()).unwrap_or(&ctx.opts.shell));
    if shell == "direct" {
        let chain = exec_direct_chain(ctx, req, cancel)?;
        return Ok(direct_chain_to_raw_map(&chain));
    }

    let SpawnedShell { child, shell, cwd } = spawn_shell_child(ctx, req)?;

    let timeout_sec = req
        .timeout_sec
        .filter(|&t| t >= 0)
        .or_else(|| (ctx.opts.job_timeout >= 0).then_some(ctx.opts.job_timeout))
        .unwrap_or(120);

    let start = Instant::now();
    let (stdout_bytes, stderr_bytes, exit_code, timed_out, canceled) =
        wait_child_with_limits(child, &[], timeout_sec, cancel);
    let duration_ms = start.elapsed().as_millis() as i64;

    let mut map = Map::new();
    map.insert("state".into(), json!("exited"));
    map.insert("exit_code".into(), json!(exit_code));
    map.insert("stdout".into(), json!(decode_process_output(&stdout_bytes)));
    map.insert("stderr".into(), json!(decode_process_output(&stderr_bytes)));
    map.insert("timed_out".into(), json!(timed_out));
    map.insert("canceled".into(), json!(canceled));
    map.insert("duration_ms".into(), json!(duration_ms));
    map.insert("shell".into(), json!(shell));
    map.insert("cwd".into(), json!(cwd.display().to_string()));
    Ok(map)
}
