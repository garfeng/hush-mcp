use crate::args::{CMD_CAT, CMD_FIND, CMD_GREP, CMD_HEAD, CMD_LS, CMD_TAIL, CMD_TREE};
use crate::denoise::{process_output, OutputRequest};
use crate::error::ApiError;
use crate::fs_ops::{
    copy_path, delete_path, find_files, grep_search, list_dir, merge_split_path_slices,
    mkdir_path, move_path, read_file_lines, read_text_file_bounded, stat_path, tree_dir_opts,
    which_cmd, which_cmds, GrepOptions, DEFAULT_WALK_DEPTH,
};
use crate::sandbox::sanitize_subprocess_env;
use crate::types::{ExecContext, ViewOptions};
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

#[derive(Debug, Clone)]
pub struct PipelineSegment {
    pub op: ChainOp,
    pub raw: String,
    pub stages: Vec<Vec<String>>,
}

pub fn parse_command_chain(cmd: &str) -> Result<Vec<PipelineSegment>, ApiError> {
    let chars: Vec<char> = cmd.chars().collect();
    let n = chars.len();
    let mut i = 0usize;

    let mut segments: Vec<PipelineSegment> = Vec::new();
    let mut cur_op = ChainOp::None;
    let mut seg_start = 0usize;
    let mut cur_stages: Vec<Vec<String>> = Vec::new();
    let mut cur_tokens: Vec<String> = Vec::new();
    let mut cur_tok = String::new();
    let mut in_tok = false;

    let flush_tok = |cur_tok: &mut String, in_tok: &mut bool, cur_tokens: &mut Vec<String>| {
        if *in_tok {
            cur_tokens.push(std::mem::take(cur_tok));
            *in_tok = false;
        }
    };
    let flush_stage = |cur_tokens: &mut Vec<String>, cur_stages: &mut Vec<Vec<String>>| {
        if !cur_tokens.is_empty() {
            cur_stages.push(std::mem::take(cur_tokens));
        }
    };
    let flush_seg = |seg_end: usize,
                     seg_start: &mut usize,
                     cur_op: &mut ChainOp,
                     next_op: ChainOp,
                     cur_stages: &mut Vec<Vec<String>>,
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
            '\\' if i + 1 < n && (chars[i + 1].is_whitespace() || matches!(chars[i + 1], '"' | '\'' | '&' | '|' | ';')) => {
                in_tok = true;
                cur_tok.push(chars[i + 1]);
                i += 2;
            }
            c if c.is_whitespace() => {
                flush_tok(&mut cur_tok, &mut in_tok, &mut cur_tokens);
                i += 1;
            }
            '&' if i + 1 < n && chars[i + 1] == '&' => {
                flush_tok(&mut cur_tok, &mut in_tok, &mut cur_tokens);
                flush_stage(&mut cur_tokens, &mut cur_stages);
                flush_seg(i, &mut seg_start, &mut cur_op, ChainOp::And, &mut cur_stages, &mut segments);
                i += 2;
                seg_start = i;
            }
            '|' if i + 1 < n && chars[i + 1] == '|' => {
                flush_tok(&mut cur_tok, &mut in_tok, &mut cur_tokens);
                flush_stage(&mut cur_tokens, &mut cur_stages);
                flush_seg(i, &mut seg_start, &mut cur_op, ChainOp::Or, &mut cur_stages, &mut segments);
                i += 2;
                seg_start = i;
            }
            '|' => {
                flush_tok(&mut cur_tok, &mut in_tok, &mut cur_tokens);
                flush_stage(&mut cur_tokens, &mut cur_stages);
                i += 1;
            }
            ';' => {
                flush_tok(&mut cur_tok, &mut in_tok, &mut cur_tokens);
                flush_stage(&mut cur_tokens, &mut cur_stages);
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
    flush_stage(&mut cur_tokens, &mut cur_stages);
    flush_seg(n, &mut seg_start, &mut cur_op, ChainOp::None, &mut cur_stages, &mut segments);
    Ok(segments)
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
    matches!(
        prog.to_ascii_lowercase().as_str(),
        "ls" | "rm" | "cp" | "mv" | "mkdir" | "cat" | "head" | "tail" | "grep" | "find"
            | "tree" | "stat" | "which" | "echo" | "pwd"
    )
}

fn try_run_posix_builtin(
    ctx: &ExecContext,
    cwd: &Path,
    prog: &str,
    args: &[String],
    stdin_bytes: &[u8],
) -> Option<Result<(Vec<u8>, Vec<u8>, i32), ApiError>> {
    let lower = prog.to_ascii_lowercase();
    if !is_posix_builtin(&lower) {
        return None;
    }
    let mut bctx = ctx.clone();
    bctx.opts.cwd = cwd.display().to_string();
    let res: Result<String, ApiError> = match lower.as_str() {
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
                let (t, _) = read_file_lines(&bctx, path, start, end, ln)?;
                if paths.len() > 1 { out.push_str(&format!("=== {} ===\n", path)); }
                out.push_str(&t);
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
            let target = args.first().ok_or_else(|| ApiError::usage("stat requires a path"))?;
            Ok(stat_path(&bctx, target)?.0)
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
        if segs.len() == 1 && segs[0].stages.len() == 1 && !segs[0].stages[0].is_empty() && !is_posix_builtin(&segs[0].stages[0][0]) {
            let stage = &segs[0].stages[0];
            ("direct".to_string(), build_direct_command(&stage[0], &stage[1..]))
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
}

pub fn exec_direct_chain(
    ctx: &ExecContext,
    req: &ShellExecRequest,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<DirectChainResult, ApiError> {
    ctx.check_readonly("exec")?;
    ctx.check_exec_policy(&req.command)?;

    let cwd: PathBuf = match &req.cwd {
        Some(c) if !c.trim().is_empty() => ctx.resolve_path(c)?,
        _ => ctx.resolve_cwd()?,
    };
    if !cwd.exists() {
        return Err(ApiError::not_found(format!("working directory not found: {}", cwd.display())));
    }

    let timeout_sec = req
        .timeout_sec
        .filter(|&t| t >= 0)
        .or_else(|| (ctx.opts.job_timeout >= 0).then_some(ctx.opts.job_timeout))
        .unwrap_or(120);

    let segments = parse_command_chain(&req.command)?;
    if segments.is_empty() {
        return Err(ApiError::usage("empty command"));
    }

    let total_steps = segments.len();
    let overall_start = Instant::now();
    let mut steps = Vec::with_capacity(total_steps);
    let mut last_exit = 0i32;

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

        for stage in &seg.stages {
            if stage.is_empty() { continue; }
            let (prog, args) = (&stage[0], &stage[1..]);
            if let Some(res) = try_run_posix_builtin(ctx, &cwd, prog, args, &cur_stdin) {
                match res {
                    Ok((out_b, err_b, code)) => {
                        cur_stdin = out_b;
                        combined_err.extend_from_slice(&err_b);
                        seg_exit = code;
                    }
                    Err(e) => {
                        return Err(e);
                    }
                }
            } else {
                all_builtin = false;
                let mut cmd = build_direct_command(prog, args);
                cmd.current_dir(&cwd)
                    .stdin(if cur_stdin.is_empty() { Stdio::null() } else { Stdio::piped() })
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                apply_env(&mut cmd, ctx, &req.env);
                let child = cmd
                    .spawn()
                    .map_err(|e| ApiError::not_found(format!("failed to spawn '{}': {}", prog, e)))?;
                let (out_b, err_b, code, to, can) = wait_child_with_limits(child, &cur_stdin, timeout_sec, cancel.clone());
                cur_stdin = out_b;
                combined_err.extend_from_slice(&err_b);
                seg_exit = code;
                seg_timed_out = seg_timed_out || to;
                seg_canceled = seg_canceled || can;
            }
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
