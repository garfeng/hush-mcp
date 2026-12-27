use crate::args::{
    find_command, format_command_help, format_global_help, format_mcp_help, CMD_CAT, CMD_CD,
    CMD_CTX, CMD_FIND, CMD_GREP, CMD_HEAD, CMD_LS, CMD_MAP, CMD_STAT, CMD_STATS, CMD_TAIL,
    CMD_TOUCH, CMD_TREE,
};
use crate::denoise::{process_output, OutputRequest};
use crate::error::ApiError;
use crate::feedback::record_feedback;
use crate::fs_ops::{
    copy_path, delete_path, find_files, grep_search, list_dir, merge_split_path_slices,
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

pub fn compact_cmd_label(cmd: &str, max_chars: usize) -> String {
    let mut single = String::with_capacity(cmd.len().min(max_chars + 16));
    let mut prev_ws = false;
    for ch in cmd.trim().chars() {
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
    if max_chars >= 4 && single.chars().count() > max_chars {
        format!("{}...", single.chars().take(max_chars - 3).collect::<String>())
    } else {
        single
    }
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

pub fn parse_command_chain(cmd: &str) -> Result<Vec<PipelineSegment>, ApiError> {
    let chars: Vec<char> = cmd.chars().collect();
    let n = chars.len();
    let mut i = 0usize;

    let mut segments: Vec<PipelineSegment> = Vec::new();
    let mut cur_op = ChainOp::None;
    let mut seg_start = 0usize;
    let mut cur_stages: Vec<StageSpec> = Vec::new();
    let mut cur_tokens: Vec<String> = Vec::new();
    let mut cur_tok = String::new();
    let mut in_tok = false;

    let flush_tok = |cur_tok: &mut String, in_tok: &mut bool, cur_tokens: &mut Vec<String>| {
        if *in_tok {
            cur_tokens.push(std::mem::take(cur_tok));
            *in_tok = false;
        }
    };
    let flush_stage = |cur_tokens: &mut Vec<String>, cur_stages: &mut Vec<StageSpec>| -> Result<(), ApiError> {
        if !cur_tokens.is_empty() {
            cur_stages.push(build_stage_spec(std::mem::take(cur_tokens))?);
        }
        Ok(())
    };
    let flush_seg = |seg_end: usize,
                     seg_start: &mut usize,
                     cur_op: &mut ChainOp,
                     next_op: ChainOp,
                     cur_stages: &mut Vec<StageSpec>,
                     segments: &mut Vec<PipelineSegment>| {
        if !cur_stages.is_empty() {
            let raw: String = chars[*seg_start..seg_end].iter().collect::<String>().trim().to_string();
            segments.push(PipelineSegment {
                op: *cur_op,
                raw,
                stages: std::mem::take(cur_stages),
            });
        }
        *cur_op = next_op;
    };

    while i < n {
        let ch = chars[i];
        match ch {
            '\'' => {
                in_tok = true;
                i += 1;
                let mut closed = false;
                while i < n {
                    if chars[i] == '\'' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    cur_tok.push(chars[i]);
                    i += 1;
                }
                if !closed {
                    return Err(ApiError::usage("unclosed single quote in command"));
                }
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
                    if chars[i] == '"' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    cur_tok.push(chars[i]);
                    i += 1;
                }
                if !closed {
                    return Err(ApiError::usage("unclosed double quote in command"));
                }
            }
            '\\' if i + 1 < n && (chars[i + 1].is_whitespace() || matches!(chars[i + 1], '"' | '\'' | '&' | '|' | ';' | '>')) => {
                in_tok = true;
                cur_tok.push(chars[i + 1]);
                i += 2;
            }
            c if c.is_whitespace() => {
                flush_tok(&mut cur_tok, &mut in_tok, &mut cur_tokens);
                i += 1;
            }
            '2' if !in_tok && i + 3 < n && chars[i + 1] == '>' && chars[i + 2] == '&' && chars[i + 3] == '1' => {
                cur_tokens.push("2>&1".into());
                i += 4;
            }
            '2' if !in_tok && i + 1 < n && chars[i + 1] == '>' => {
                cur_tokens.push("2>".into());
                i += 2;
            }
            '>' => {
                flush_tok(&mut cur_tok, &mut in_tok, &mut cur_tokens);
                if i + 1 < n && chars[i + 1] == '>' {
                    cur_tokens.push(">>".into());
                    i += 2;
                } else {
                    cur_tokens.push(">".into());
                    i += 1;
                }
            }
            '&' if i + 1 < n && chars[i + 1] == '&' => {
                flush_tok(&mut cur_tok, &mut in_tok, &mut cur_tokens);
                flush_stage(&mut cur_tokens, &mut cur_stages)?;
                flush_seg(i, &mut seg_start, &mut cur_op, ChainOp::And, &mut cur_stages, &mut segments);
                i += 2;
                seg_start = i;
            }
            '|' if i + 1 < n && chars[i + 1] == '|' => {
                flush_tok(&mut cur_tok, &mut in_tok, &mut cur_tokens);
                flush_stage(&mut cur_tokens, &mut cur_stages)?;
                flush_seg(i, &mut seg_start, &mut cur_op, ChainOp::Or, &mut cur_stages, &mut segments);
                i += 2;
                seg_start = i;
            }
            '|' => {
                flush_tok(&mut cur_tok, &mut in_tok, &mut cur_tokens);
                flush_stage(&mut cur_tokens, &mut cur_stages)?;
                i += 1;
            }
            ';' => {
                flush_tok(&mut cur_tok, &mut in_tok, &mut cur_tokens);
                flush_stage(&mut cur_tokens, &mut cur_stages)?;
                flush_seg(i, &mut seg_start, &mut cur_op, ChainOp::Seq, &mut cur_stages, &mut segments);
                i += 1;
                seg_start = i;
            }
            _ => {
                in_tok = true;
                cur_tok.push(ch);
                i += 1;
            }
        }
    }
    flush_tok(&mut cur_tok, &mut in_tok, &mut cur_tokens);
    flush_stage(&mut cur_tokens, &mut cur_stages)?;
    flush_seg(n, &mut seg_start, &mut cur_op, ChainOp::None, &mut cur_stages, &mut segments);
    Ok(segments)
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
    if argv.is_empty() {
        return Err(ApiError::usage("empty argv"));
    }
    if raw {
        return Ok(vec![PipelineSegment {
            op: ChainOp::None,
            raw: format_argv_display(argv),
            stages: vec![StageSpec {
                argv: argv.to_vec(),
                ..Default::default()
            }],
        }]);
    }
    let mut segments: Vec<PipelineSegment> = Vec::new();
    let mut cur_op = ChainOp::None;
    let mut cur_stages: Vec<StageSpec> = Vec::new();
    let mut cur_tokens: Vec<String> = Vec::new();
    let mut seg_tokens: Vec<String> = Vec::new();

    let flush_stage = |cur_tokens: &mut Vec<String>, cur_stages: &mut Vec<StageSpec>| -> Result<(), ApiError> {
        if !cur_tokens.is_empty() {
            cur_stages.push(build_stage_spec(std::mem::take(cur_tokens))?);
        }
        Ok(())
    };
    let flush_seg = |cur_op: &mut ChainOp,
                     next_op: ChainOp,
                     cur_stages: &mut Vec<StageSpec>,
                     seg_tokens: &mut Vec<String>,
                     segments: &mut Vec<PipelineSegment>| {
        if !cur_stages.is_empty() {
            let display = format_argv_display(seg_tokens);
            segments.push(PipelineSegment {
                op: *cur_op,
                raw: display,
                stages: std::mem::take(cur_stages),
            });
        }
        seg_tokens.clear();
        *cur_op = next_op;
    };

    for tok in argv {
        match tok.as_str() {
            "&&" => {
                flush_stage(&mut cur_tokens, &mut cur_stages)?;
                flush_seg(&mut cur_op, ChainOp::And, &mut cur_stages, &mut seg_tokens, &mut segments);
            }
            "||" => {
                flush_stage(&mut cur_tokens, &mut cur_stages)?;
                flush_seg(&mut cur_op, ChainOp::Or, &mut cur_stages, &mut seg_tokens, &mut segments);
            }
            ";" => {
                flush_stage(&mut cur_tokens, &mut cur_stages)?;
                flush_seg(&mut cur_op, ChainOp::Seq, &mut cur_stages, &mut seg_tokens, &mut segments);
            }
            "|" => {
                flush_stage(&mut cur_tokens, &mut cur_stages)?;
                seg_tokens.push(tok.clone());
            }
            _ => {
                cur_tokens.push(tok.clone());
                seg_tokens.push(tok.clone());
            }
        }
    }
    flush_stage(&mut cur_tokens, &mut cur_stages)?;
    flush_seg(&mut cur_op, ChainOp::None, &mut cur_stages, &mut seg_tokens, &mut segments);
    if segments.is_empty() {
        return Err(ApiError::usage("empty command"));
    }
    Ok(segments)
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
            | "pwd" | "wc" | "sort" | "uniq" | "map" | "ctx" | "help" | "cd" | "status"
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
        return args.iter().map(|a| quote_direct_arg(a)).collect::<Vec<_>>().join(" ");
    }
    let is_ps = matches!(shell, "pwsh" | "powershell");
    args.iter().map(|a| quote_arg(a, is_ps)).collect::<Vec<_>>().join(" ")
}

fn quote_direct_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    let needs_quote = arg.chars().any(|c| {
        c.is_whitespace() || matches!(c, '"' | '\'' | '&' | '|' | ';')
    });
    if !needs_quote {
        return arg.to_string();
    }
    format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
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

fn try_run_posix_builtin(
    ctx: &ExecContext,
    cwd: &Path,
    prog: &str,
    args: &[String],
    stdin_bytes: &[u8],
    piped_out: bool,
) -> Option<Result<(Vec<u8>, Vec<u8>, i32), ApiError>> {
    let lower = prog.to_ascii_lowercase();
    if !is_posix_builtin(&lower) || lower == "cd" {
        return None;
    }
    if lower != "help" {
        if let Some(spec) = find_command(&lower) {
            if spec.wants_help(args) {
                return Some(Ok((format_command_help(spec).into_bytes(), Vec::new(), 0)));
            }
        }
    }
    let mut bctx = ctx.clone();
    bctx.opts.cwd = cwd.display().to_string();
    let res: Result<String, ApiError> = match lower.as_str() {
        "help" => {
            if let Some(target) = args.iter().find(|a| !a.starts_with('-')) {
                if let Some(spec) = find_command(target) {
                    Ok(format_command_help(spec))
                } else {
                    Err(ApiError::usage(format!("unknown builtin command '{}'; run `help` to list all builtins", target)))
                }
            } else if bctx.opts.mcp_mode {
                Ok(format_mcp_help())
            } else {
                Ok(format_global_help())
            }
        }
        "status" | "health" => {
            let (t, _) = sysinfo(&bctx);
            let mut s = format!("hush {} OK\n{}", CLI_VERSION, t);
            if bctx.opts.debug {
                s.push_str("debug: true\n");
            }
            Ok(s)
        }
        "sysinfo" => Ok(sysinfo(&bctx).0),
        "ctx" => (|| {
            let p = CMD_CTX.parse(args)?;
            Ok(build_workspace_ctx(
                &bctx,
                p.pos().last().map(|s| s.as_str()).unwrap_or(""),
                p.num_or("-d", 2)?,
                p.num_or("-n", 120)?,
                !p.has("--no-map"),
            )?.0)
        })(),
        "map" => (|| {
            let p = CMD_MAP.parse(args)?;
            Ok(build_repo_map(
                &bctx,
                p.pos().last().map(|s| s.as_str()).unwrap_or(""),
                p.num_or("--max-files", 80)?,
                p.num_or("--max-symbols", 40)?,
            )?.0)
        })(),
        "history" => run_history_command(&bctx.opts, args).map(|(t, _)| t),
        "stats" => (|| {
            let p = CMD_STATS.parse(args)?;
            Ok(run_stats(p.num_or("-d", 7i64)?)?.0)
        })(),
        "feedback" => {
            let msg = if !args.is_empty() {
                args.join(" ")
            } else {
                String::from_utf8_lossy(stdin_bytes).into_owned()
            };
            record_feedback(&bctx, &msg).map(|(t, _)| t)
        }
        "pwd" => Ok(format!("{}\n", cwd.display())),
        "echo" => {
            let (no_nl, rest) = if args.first().map(String::as_str) == Some("-n") {
                (true, &args[1..])
            } else {
                (false, args)
            };
            let mut s = rest.join(" ");
            if !no_nl { s.push('\n'); }
            Ok(s)
        }
        "ls" => (|| {
            let p = CMD_LS.parse(args)?;
            let path = p.pos().first().map(|s| s.as_str()).unwrap_or(".");
            Ok(list_dir(&bctx, path, p.num_or("-d", 1)?, p.has("-a"), p.num_or("-n", 500)?)?.0)
        })(),
        "tree" => (|| {
            let p = CMD_TREE.parse(args)?;
            let path = p.pos().first().map(|s| s.as_str()).unwrap_or(".");
            Ok(tree_dir_opts(&bctx, path, p.num_or("-d", 3)?, p.num_or("-n", 200)?, p.has("-a"), p.has("-D"))?.0)
        })(),
        "cat" => (|| {
            let p = CMD_CAT.parse(args)?;
            if p.pos().is_empty() {
                if !stdin_bytes.is_empty() {
                    return Ok(String::from_utf8_lossy(stdin_bytes).into_owned());
                }
                return Err(ApiError::usage("cat requires at least one file path"));
            }
            let (start, end, ln) = (p.num_opt("-s")?, p.num_opt("-e")?, p.last_toggle("-n", "--plain", false));
            let paths = merge_split_path_slices(p.pos());
            let mut out = String::new();
            for path in &paths {
                if piped_out {
                    let bytes = read_text_file_bounded(&bctx.resolve_existing(path)?)?;
                    let raw = String::from_utf8_lossy(&bytes);
                    if start.is_none() && end.is_none() && !ln {
                        out.push_str(&raw);
                    } else {
                        let s = start.unwrap_or(1).max(1);
                        let e = end.unwrap_or(usize::MAX);
                        for (idx, line) in raw.lines().enumerate() {
                            let n = idx + 1;
                            if n >= s && n <= e {
                                if ln {
                                    out.push_str(&format!("{}:{}\n", n, line));
                                } else {
                                    out.push_str(line);
                                    out.push('\n');
                                }
                            }
                        }
                    }
                } else {
                    let (t, _) = read_file_lines(&bctx, path, start, end, ln)?;
                    if paths.len() > 1 { out.push_str(&format!("=== {} ===\n", path)); }
                    out.push_str(&t);
                }
            }
            Ok(out)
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
            let n = p.num_or("-n", 20)?;
            let ln = p.last_toggle("--line-numbers", "--plain", false);
            if p.pos().is_empty() {
                if !stdin_bytes.is_empty() {
                    let content = String::from_utf8_lossy(stdin_bytes);
                    return Ok(apply_view(&content, &ViewOptions { mode: lower.clone(), lines: n, line_numbers: ln, ..Default::default() })?.0);
                }
                return Err(ApiError::usage(format!("{} requires at least one file path", lower)));
            }
            let mut out = String::new();
            for path in p.pos() {
                let bytes = read_text_file_bounded(&bctx.resolve_existing(path)?)?;
                let content = String::from_utf8_lossy(&bytes);
                let (t, _) = apply_view(&content, &ViewOptions { mode: lower.clone(), lines: n, line_numbers: ln, ..Default::default() })?;
                if p.pos().len() > 1 { out.push_str(&format!("=== {} ===\n", path)); }
                out.push_str(&t);
            }
            Ok(out)
        })(),
        "grep" => (|| {
            let p = CMD_GREP.parse(args)?;
            let pos = p.pos();
            if pos.is_empty() { return Err(ApiError::usage("grep requires a pattern")); }
            if pos.len() == 1 && !stdin_bytes.is_empty() {
                let content = String::from_utf8_lossy(stdin_bytes);
                let vo = ViewOptions {
                    mode: "grep".into(),
                    pattern: pos[0].clone(),
                    ignore_case: p.has("-i"),
                    fixed: p.has("-F"),
                    context: p.num_opt("-C")?.unwrap_or(0),
                    limit: p.num_or("-m", 200)?,
                    ..Default::default()
                };
                return Ok(apply_view(&content, &vo)?.0);
            }
            let (explicit_c, explicit_b, explicit_a) = (p.num_opt("-C")?, p.num_opt("-B")?, p.num_opt("-A")?);
            let (before, after) = (explicit_b.unwrap_or(0), explicit_a.unwrap_or(0));
            let explicit_context = explicit_c.is_some() || explicit_b.is_some() || explicit_a.is_some();
            let paths = if pos.len() > 1 { pos[1..].to_vec() } else { Vec::new() };
            let gopts = GrepOptions {
                pattern: pos[0].clone(),
                path: pos.get(1).cloned().unwrap_or_else(|| ".".into()),
                paths,
                glob: p.str_or("-g", "").into(),
                kind: p.str_or("--symbol-kind", "all").into(),
                ignore_case: p.has("-i"),
                fixed: p.has("-F"),
                files_only: p.has("-l"),
                count_only: p.has("-c"),
                context: GrepOptions::resolve_context(explicit_c, before, after),
                before_context: before,
                after_context: after,
                explicit_context,
                limit: p.num_or("-m", 200)?,
                max_depth: p.num_or("-d", DEFAULT_WALK_DEPTH)?,
            };
            Ok(grep_search(&bctx, &gopts)?.0)
        })(),
        "find" => (|| {
            let p = CMD_FIND.parse(args)?;
            let (mut pattern, fuzzy, kind) = (p.str_or("--name", "").to_string(), p.str_or("-q", "").to_string(), p.str_or("-t", "").to_string());
            let mut path = ".".to_string();
            let pos = p.pos();
            if pos.len() == 1 {
                if pattern.is_empty() && fuzzy.is_empty() { pattern = pos[0].clone(); } else { path = pos[0].clone(); }
            } else if pos.len() >= 2 {
                if pattern.is_empty() && fuzzy.is_empty() { pattern = pos[0].clone(); path = pos[1].clone(); } else { path = pos[0].clone(); }
            }
            Ok(find_files(&bctx, &path, &pattern, &fuzzy, &kind, p.num_or("-d", 0)?, p.num_or("-n", 200)?)?.0)
        })(),
        "stat" => (|| {
            let p = CMD_STAT.parse(args)?;
            let target = p.pos().first().ok_or_else(|| ApiError::usage("stat requires <path>"))?;
            Ok(stat_path_opts(&bctx, target, p.has("--sha256"))?.0)
        })(),
        "which" => (|| {
            if args.is_empty() { return Err(ApiError::usage("which requires at least one command name")); }
            Ok(which_cmds(args).0)
        })(),
        "rm" => (|| {
            let targets: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
            if targets.is_empty() { return Err(ApiError::usage("rm requires at least one path")); }
            let mut out = String::new();
            for t in targets {
                let v = delete_path(&bctx, t)?;
                out.push_str(&format!("removed: {}\n", v["path"].as_str().unwrap_or(t)));
            }
            Ok(out)
        })(),
        "mkdir" => (|| {
            let targets: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
            if targets.is_empty() { return Err(ApiError::usage("mkdir requires at least one path")); }
            let mut out = String::new();
            for t in targets {
                let v = mkdir_path(&bctx, t)?;
                out.push_str(&format!("created: {}\n", v["path"].as_str().unwrap_or(t)));
            }
            Ok(out)
        })(),
        "cp" => (|| {
            let targets: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
            if targets.len() < 2 { return Err(ApiError::usage("cp requires <src> <dst>")); }
            copy_path(&bctx, targets[0], targets[1])?;
            Ok(format!("copied: {} -> {}\n", targets[0], targets[1]))
        })(),
        "mv" => (|| {
            let targets: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
            if targets.len() < 2 { return Err(ApiError::usage("mv requires <src> <dst>")); }
            move_path(&bctx, targets[0], targets[1])?;
            Ok(format!("moved: {} -> {}\n", targets[0], targets[1]))
        })(),
        "touch" => (|| {
            bctx.check_readonly("write")?;
            let p = CMD_TOUCH.parse(args)?;
            let no_create = p.has("-c");
            if p.pos().is_empty() { return Err(ApiError::usage("touch requires at least one path")); }
            for t in p.pos() {
                let path = bctx.resolve_path(t)?;
                if path.exists() {
                    if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&path) {
                        let _ = f.set_modified(std::time::SystemTime::now());
                    }
                } else if !no_create {
                    std::fs::OpenOptions::new().create(true).write(true).open(&path)?;
                }
            }
            Ok(String::new())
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
                if let Some(name) = label {
                    format!("{} {}\n", parts.join(" "), name)
                } else {
                    format!("{}\n", parts.join(" "))
                }
            };
            if files.is_empty() {
                Ok(fmt_counts(stdin_bytes, None))
            } else {
                let mut out = String::new();
                for f in files {
                    let bytes = read_text_file_bounded(&bctx.resolve_existing(f)?)?;
                    out.push_str(&fmt_counts(&bytes, Some(f)));
                }
                Ok(out)
            }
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
                    let bytes = read_text_file_bounded(&bctx.resolve_existing(f)?)?;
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
            if lines.is_empty() { Ok(String::new()) } else { Ok(format!("{}\n", lines.join("\n"))) }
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
                let bytes = read_text_file_bounded(&bctx.resolve_existing(files[0])?)?;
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
            Ok(out)
        })(),
        _ => unreachable!(),
    };
    Some(res.map(|s| (s.into_bytes(), Vec::new(), 0)))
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
            stdout: String::from_utf8_lossy(&cur_stdin).into_owned(),
            stderr: String::from_utf8_lossy(&combined_err).into_owned(),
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
            record_stats,
        });
        out.push_str(&format!("@@ [{}] {} @@\n", st.index, compact_cmd_label(&st.raw, 80)));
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

pub fn exec_shell_raw(
    ctx: &ExecContext,
    req: &ShellExecRequest,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<Map<String, Value>, ApiError> {
    let shell = resolve_shell(req.shell.as_deref().filter(|s| !s.is_empty()).unwrap_or(&ctx.opts.shell));
    if shell == "direct" {
        let chain = exec_direct_chain(ctx, req, cancel)?;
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
        return Ok(map);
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
    map.insert("stdout".into(), json!(String::from_utf8_lossy(&stdout_bytes).into_owned()));
    map.insert("stderr".into(), json!(String::from_utf8_lossy(&stderr_bytes).into_owned()));
    map.insert("timed_out".into(), json!(timed_out));
    map.insert("canceled".into(), json!(canceled));
    map.insert("duration_ms".into(), json!(duration_ms));
    map.insert("shell".into(), json!(shell));
    map.insert("cwd".into(), json!(cwd.display().to_string()));
    Ok(map)
}
