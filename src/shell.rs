use crate::error::ApiError;
use crate::fs_ops::which_cmd;
use crate::sandbox::sanitize_subprocess_env;
use crate::types::ExecContext;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const MAX_CAPTURE_BYTES: usize = 32 * 1024 * 1024;
const ALLOWED_SHELLS: &[&str] = &["pwsh", "powershell", "cmd", "bash", "sh", "zsh"];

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
    if !req.is_empty() && req != "auto" {
        return req;
    }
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

pub fn build_command_string(args: &[String], shell: &str) -> String {
    if args.len() == 1 {
        return args[0].clone();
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

/// Single source of truth for validating & spawning a shell subprocess (used by both sync `exec_shell_raw` and async `JobManager`).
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

    let mut cmd = match shell.as_str() {
        "pwsh" | "powershell" => {
            let wrapped = format!(
                "$utf8NoBom = [System.Text.UTF8Encoding]::new($false)\ntry {{ [Console]::OutputEncoding = $utf8NoBom }} catch {{}}\n$OutputEncoding = $utf8NoBom\n$global:LASTEXITCODE = 0\n{}\n\nif ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }} elseif (-not $?) {{ exit 1 }}",
                req.command
            );
            let mut c = Command::new(shell.as_str());
            c.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &wrapped]);
            c
        }
        "cmd" => {
            let mut c = Command::new("cmd");
            c.args(["/D", "/S", "/C", &req.command]);
            c
        }
        other => {
            let mut c = Command::new(other);
            c.args(["-c", &req.command]);
            c
        }
    };

    cmd.current_dir(&cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());

    if ctx.extra_clean_env || !ctx.opts.env.is_empty() || !req.env.is_empty() {
        let mut base: Vec<(String, String)> = std::env::vars().collect();
        if ctx.extra_clean_env {
            base = sanitize_subprocess_env(base);
        }
        cmd.env_clear();
        for (k, v) in base { cmd.env(k, v); }
        for (k, v) in &ctx.opts.env { cmd.env(k, v); }
        for (k, v) in &req.env { cmd.env(k, v); }
    }

    let child = cmd
        .spawn()
        .map_err(|e| ApiError::internal(format!("failed to spawn shell '{}': {}", shell, e)))?;
    Ok(SpawnedShell { child, shell, cwd })
}

pub fn exec_shell_raw(
    ctx: &ExecContext,
    req: &ShellExecRequest,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<Map<String, Value>, ApiError> {
    let SpawnedShell { mut child, shell, cwd } = spawn_shell_child(ctx, req)?;

    let timeout_sec = req
        .timeout_sec
        .filter(|&t| t >= 0)
        .or_else(|| (ctx.opts.job_timeout >= 0).then_some(ctx.opts.job_timeout))
        .unwrap_or(120);

    let start = Instant::now();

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
