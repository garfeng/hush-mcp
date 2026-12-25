use crate::error::ApiError;
use crate::sandbox::validate_unified_diff_paths;
use crate::types::ExecContext;
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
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
        Self { patch: String::new(), dry_run: false, reverse: false, three_way: false, strip: 1, cwd: None }
    }
}

/// Apply a unified diff atomically using `git apply --check` followed by `git apply`.
pub fn apply_patch(ctx: &ExecContext, opts: &PatchOptions) -> Result<(String, Value), ApiError> {
    if !opts.dry_run { ctx.check_readonly("patch")?; }
    if opts.patch.trim().is_empty() { return Err(ApiError::usage("patch content is empty")); }

    let target_cwd = match &opts.cwd {
        Some(c) if !c.trim().is_empty() => ctx.resolve_path(c)?,
        _ => ctx.resolve_cwd()?,
    };
    if let Some(root) = &ctx.sandbox_root {
        validate_unified_diff_paths(root, &target_cwd, &opts.patch, opts.strip)?;
    }

    let check_out = run_git_apply(&target_cwd, &opts.patch, opts, true)?;
    if !check_out.status.success() {
        let stderr = String::from_utf8_lossy(&check_out.stderr).trim().to_string();
        return Err(ApiError::conflict(format!("patch check failed (no files modified): {}", stderr)));
    }
    let summary = summarize_patch_native(&opts.patch, opts.reverse);
    if opts.dry_run {
        let msg = format!("patch check OK (dry-run, no files modified)\n{}", summary);
        return Ok((msg, json!({ "ok": true, "dry_run": true, "applied": false, "cwd": target_cwd.display().to_string(), "summary": summary.trim() })));
    }

    let apply_out = run_git_apply(&target_cwd, &opts.patch, opts, false)?;
    if !apply_out.status.success() {
        let stderr = String::from_utf8_lossy(&apply_out.stderr).trim().to_string();
        return Err(ApiError::internal(format!("git apply failed: {}", stderr)));
    }
    let val = json!({ "ok": true, "dry_run": false, "applied": true, "cwd": target_cwd.display().to_string(), "summary": summary.trim() });
    Ok((summary, val))
}

fn run_git_apply(cwd: &Path, patch: &str, opts: &PatchOptions, check_only: bool) -> Result<std::process::Output, ApiError> {
    let mut cmd = Command::new("git");
    cmd.arg("apply").arg("--unidiff-zero").arg(format!("-p{}", opts.strip))
        .current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if check_only { cmd.arg("--check"); }
    if opts.reverse { cmd.arg("-R"); }
    if opts.three_way { cmd.arg("--3way"); }

    let mut child = cmd.spawn().map_err(|e| ApiError::internal(format!("failed to invoke git apply: {}", e)))?;
    // Write stdin on a scoped thread to avoid OS pipe buffer deadlocks on large patches.
    let mut stdin = child.stdin.take();
    let patch_bytes = patch.as_bytes();
    std::thread::scope(|s| {
        if let Some(mut w) = stdin.take() {
            s.spawn(move || { let _ = w.write_all(patch_bytes); });
        }
        child.wait_with_output().map_err(|e| ApiError::internal(format!("git apply wait failed: {}", e)))
    })
}

/// Instant native patch stat summary (eliminates a 3rd `git apply --stat` subprocess).
fn summarize_patch_native(patch: &str, reverse: bool) -> String {
    let (mut files, mut cur, mut ins, mut del) = (Vec::<(String, usize, usize)>::new(), String::new(), 0usize, 0usize);
    for raw in patch.lines() {
        let l = raw.trim_end_matches('\r');
        if let Some(p) = l.strip_prefix("+++ ") {
            if !cur.is_empty() { files.push((std::mem::take(&mut cur), ins, del)); ins = 0; del = 0; }
            let name = p.split('\t').next().unwrap_or("").trim().trim_matches('"');
            cur = name.strip_prefix("b/").unwrap_or(name).to_string();
        } else if l.starts_with('+') && !l.starts_with("+++") {
            if reverse { del += 1; } else { ins += 1; }
        } else if l.starts_with('-') && !l.starts_with("---") {
            if reverse { ins += 1; } else { del += 1; }
        }
    }
    if !cur.is_empty() { files.push((cur, ins, del)); }
    if files.is_empty() { return "patch applied cleanly\n".into(); }
    let mut out = String::new();
    let (mut ti, mut td) = (0, 0);
    for (f, i, d) in &files {
        ti += i; td += d;
        out.push_str(&format!(" {} | +{} -{}\n", f, i, d));
    }
    out.push_str(&format!(" {} file(s) changed, {} insertions(+), {} deletions(-)\n", files.len(), ti, td));
    out
}
