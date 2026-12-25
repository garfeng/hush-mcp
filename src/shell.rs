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
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

/// Hard per-stream memory cap (32 MB) to prevent runaway commands from OOM-killing lsh.
const MAX_CAPTURE_BYTES: usize = 32 * 1024 * 1024;

fn read_capped<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 16384];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() < cap {
                    let take = n.min(cap - buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    if truncated {
        buf.extend_from_slice(b"\n... [output exceeded 32 MB capture limit; remaining bytes discarded]\n");
    }
    buf
}

fn kill_process_tree(child: &mut Child) {
    let pid = child.id();
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let _ = Command::new("pkill")
            .args(["-KILL", "-P", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub fn resolve_shell(requested: &str) -> String {
    let req = requested.trim().to_ascii_lowercase();
    if !req.is_empty() && req != "auto" {
        return req;
    }
    if cfg!(windows) {
        if which_cmd("pwsh").is_some() {
            "pwsh".to_string()
        } else if which_cmd("powershell").is_some() {
            "powershell".to_string()
        } else {
            "cmd".to_string()
        }
    } else if which_cmd("bash").is_some() {
        "bash".to_string()
    } else {
        "sh".to_string()
    }
}

pub fn build_command_string(args: &[String], shell: &str) -> String {
    if args.len() == 1 {
        return args[0].clone();
    }
    let is_ps = matches!(shell, "pwsh" | "powershell");
    args.iter()
        .map(|a| quote_arg(a, is_ps))
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote_arg(arg: &str, is_ps: bool) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    let needs_quote = arg
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '&' | '|' | '<' | '>' | ';' | '(' | ')' | '$'));
    if !needs_quote {
        return arg.to_string();
    }
    if is_ps {
        format!("'{}'", arg.replace('\'', "''"))
    } else if cfg!(windows) {
        format!("\"{}\"", arg.replace('"', "\\\""))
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

pub fn exec_shell_raw(
    ctx: &ExecContext,
    req: &ShellExecRequest,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<Map<String, Value>, ApiError> {
    ctx.check_readonly("exec")?;
    ctx.check_exec_policy(&req.command)?;

    let shell = resolve_shell(
        req.shell
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&ctx.opts.shell),
    );
    let cwd: PathBuf = match &req.cwd {
        Some(c) if !c.trim().is_empty() => ctx.resolve_path(c)?,
        _ => ctx.effective_cwd(),
    };
    if !cwd.exists() {
        return Err(ApiError::not_found(format!(
            "working directory not found: {}",
            cwd.display()
        )));
    }

    let mut cmd = match shell.as_str() {
        "pwsh" | "powershell" => {
            // Place newlines around req.command so trailing `#` comments cannot swallow the exit-code check.
            let wrapped = format!(
                "$utf8NoBom = [System.Text.UTF8Encoding]::new($false)\n[Console]::OutputEncoding = $utf8NoBom\n$OutputEncoding = $utf8NoBom\n{}\nif ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }} elseif (-not $?) {{ exit 1 }}",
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
        "bash" => {
            let mut c = Command::new("bash");
            c.args(["-c", &req.command]);
            c
        }
        "sh" => {
            let mut c = Command::new("sh");
            c.args(["-c", &req.command]);
            c
        }
        other => {
            let mut c = Command::new(other);
            c.args(["-c", &req.command]);
            c
        }
    };

    cmd.current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if ctx.extra_clean_env || !ctx.opts.env.is_empty() || !req.env.is_empty() {
        let mut base: Vec<(String, String)> = std::env::vars().collect();
        if ctx.extra_clean_env {
            base = sanitize_subprocess_env(base);
        }
        cmd.env_clear();
        for (k, v) in base {
            cmd.env(k, v);
        }
        for (k, v) in &ctx.opts.env {
            cmd.env(k, v);
        }
        for (k, v) in &req.env {
            cmd.env(k, v);
        }
    }

    let timeout_sec = req
        .timeout_sec
        .or_else(|| {
            if ctx.opts.job_timeout >= 0 {
                Some(ctx.opts.job_timeout)
            } else {
                None
            }
        })
        .unwrap_or(120);

    let start = Instant::now();
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::internal(format!("failed to spawn shell '{}': {}", shell, e)))?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();
    thread::spawn(move || {
        let buf = match stdout_pipe.take() {
            Some(r) => read_capped(r, MAX_CAPTURE_BYTES),
            None => Vec::new(),
        };
        let _ = out_tx.send(buf);
    });
    thread::spawn(move || {
        let buf = match stderr_pipe.take() {
            Some(r) => read_capped(r, MAX_CAPTURE_BYTES),
            None => Vec::new(),
        };
        let _ = err_tx.send(buf);
    });

    let deadline = if timeout_sec > 0 {
        Some(Instant::now() + Duration::from_secs(timeout_sec as u64))
    } else {
        None
    };

    let mut timed_out = false;
    let mut canceled = false;
    let exit_code: i32;

    loop {
        if let Some(flag) = &cancel {
            if flag.load(Ordering::Relaxed) {
                canceled = true;
                kill_process_tree(&mut child);
                exit_code = 130;
                break;
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code().unwrap_or(1);
                break;
            }
            Ok(None) => {
                if let Some(dl) = deadline {
                    if Instant::now() >= dl {
                        timed_out = true;
                        kill_process_tree(&mut child);
                        exit_code = 124;
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                exit_code = 1;
                break;
            }
        }
    }

    let (stdout_bytes, stderr_bytes) = if timed_out || canceled {
        // Bounded wait so an unkillable grandchild holding an inherited pipe can never hang lsh.
        let wait = Duration::from_secs(2);
        (
            out_rx.recv_timeout(wait).unwrap_or_default(),
            err_rx.recv_timeout(wait).unwrap_or_default(),
        )
    } else {
        (
            out_rx.recv().unwrap_or_default(),
            err_rx.recv().unwrap_or_default(),
        )
    };
    let duration_ms = start.elapsed().as_millis() as i64;

    let mut map = Map::new();
    map.insert("state".to_string(), json!("exited"));
    map.insert("exit_code".to_string(), json!(exit_code));
    map.insert(
        "stdout".to_string(),
        json!(String::from_utf8_lossy(&stdout_bytes).to_string()),
    );
    map.insert(
        "stderr".to_string(),
        json!(String::from_utf8_lossy(&stderr_bytes).to_string()),
    );
    map.insert("timed_out".to_string(), json!(timed_out));
    map.insert("canceled".to_string(), json!(canceled));
    map.insert("duration_ms".to_string(), json!(duration_ms));
    map.insert("shell".to_string(), json!(shell));
    map.insert("cwd".to_string(), json!(cwd.display().to_string()));
    Ok(map)
}
