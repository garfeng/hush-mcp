use crate::error::ApiError;
use crate::sandbox::validate_unified_diff_paths;
use crate::types::ExecContext;
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

#[derive(Debug, Clone)]
pub struct PatchOptions {
    pub patch: String,
    pub dry_run: bool,
    pub reverse: bool,
    pub three_way: bool,
    pub strip: usize,
    pub cwd: Option<String>,
}

impl Default for PatchOptions {
    fn default() -> Self {
        Self {
            patch: String::new(),
            dry_run: false,
            reverse: false,
            three_way: false,
            strip: 1,
            cwd: None,
        }
    }
}

/// Apply a unified diff atomically using `git apply --check` followed by `git apply`.
pub fn apply_patch(ctx: &ExecContext, opts: &PatchOptions) -> Result<(String, Value), ApiError> {
    if !opts.dry_run {
        ctx.check_readonly("patch")?;
    }
    if opts.patch.trim().is_empty() {
        return Err(ApiError::usage("patch content is empty"));
    }

    let target_cwd = match &opts.cwd {
        Some(c) if !c.trim().is_empty() => ctx.resolve_path(c)?,
        _ => ctx.effective_cwd(),
    };

    if let Some(root) = &ctx.sandbox_root {
        validate_unified_diff_paths(root, &target_cwd, &opts.patch, opts.strip)?;
    }

    // Step 1: atomic dry-run verification via `git apply --check`
    let check_out = run_git_apply(&target_cwd, &opts.patch, opts, true)?;
    if !check_out.status.success() {
        let stderr = String::from_utf8_lossy(&check_out.stderr).trim().to_string();
        return Err(ApiError::conflict(format!(
            "patch check failed (no files modified): {}",
            stderr
        )));
    }

    if opts.dry_run {
        let msg = "patch check OK (dry-run, no files modified)\n".to_string();
        return Ok((
            msg,
            json!({
                "ok": true,
                "dry_run": true,
                "applied": false,
                "cwd": target_cwd.display().to_string(),
            }),
        ));
    }

    // Step 2: real apply
    let apply_out = run_git_apply(&target_cwd, &opts.patch, opts, false)?;
    if !apply_out.status.success() {
        let stderr = String::from_utf8_lossy(&apply_out.stderr).trim().to_string();
        return Err(ApiError::internal(format!("git apply failed: {}", stderr)));
    }

    let stat_out = run_git_apply_stat(&target_cwd, &opts.patch, opts)
        .unwrap_or_else(|_| "patch applied cleanly\n".to_string());
    Ok((
        stat_out.clone(),
        json!({
            "ok": true,
            "dry_run": false,
            "applied": true,
            "cwd": target_cwd.display().to_string(),
            "summary": stat_out.trim(),
        }),
    ))
}

fn run_git_apply(
    cwd: &std::path::Path,
    patch: &str,
    opts: &PatchOptions,
    check_only: bool,
) -> Result<std::process::Output, ApiError> {
    let mut cmd = Command::new("git");
    cmd.arg("apply")
        .arg("--unidiff-zero")
        .arg(format!("-p{}", opts.strip))
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if check_only {
        cmd.arg("--check");
    }
    if opts.reverse {
        cmd.arg("-R");
    }
    if opts.three_way {
        cmd.arg("--3way");
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::internal(format!("failed to invoke git apply: {}", e)))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(patch.as_bytes());
    }
    child
        .wait_with_output()
        .map_err(|e| ApiError::internal(format!("git apply wait failed: {}", e)))
}

fn run_git_apply_stat(
    cwd: &std::path::Path,
    patch: &str,
    opts: &PatchOptions,
) -> Result<String, ApiError> {
    let mut cmd = Command::new("git");
    cmd.arg("apply")
        .arg("--stat")
        .arg(format!("-p{}", opts.strip))
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(patch.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    if s.trim().is_empty() {
        Ok("patch applied cleanly\n".to_string())
    } else {
        Ok(s)
    }
}
