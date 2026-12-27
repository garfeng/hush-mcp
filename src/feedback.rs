use crate::error::ApiError;
use crate::shell::resolve_shell;
use crate::types::{home_dir, ExecContext, CLI_VERSION};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const FEEDBACK_HINT_MD: &str = include_str!("../feedback.md");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedbackRecord {
    pub timestamp: String,
    pub hush_version: String,
    pub edition: String,
    pub os: String,
    pub arch: String,
    pub shell: String,
    pub message: String,
}

fn resolve_feedback_path() -> Result<(PathBuf, bool), ApiError> {
    if let Ok(custom) = std::env::var("HUSH_FEEDBACK_FILE") {
        let t = custom.trim();
        if !t.is_empty() {
            return Ok((PathBuf::from(t), true));
        }
    }
    home_dir()
        .map(|h| (h.join(".hush").join("feedback.jsonl"), false))
        .ok_or_else(|| ApiError::internal("cannot determine home directory"))
}

pub fn feedback_file_path() -> Result<PathBuf, ApiError> {
    resolve_feedback_path().map(|(p, _)| p)
}

pub fn check_feedback_sandbox(sandbox_root: Option<&Path>, path: &Path, is_custom: bool) -> Result<(), ApiError> {
    if is_custom {
        if let Some(sb) = sandbox_root {
            if !crate::sandbox::is_path_within_root(sb, path) {
                return Err(ApiError::new("SANDBOX_VIOLATION", format!("feedback path escapes sandbox: {}", path.display())));
            }
        }
    }
    Ok(())
}

pub fn record_feedback(ctx: &ExecContext, message: &str) -> Result<(String, Value), ApiError> {
    let (path, is_custom) = resolve_feedback_path()?;
    check_feedback_sandbox(ctx.sandbox_root.as_deref(), &path, is_custom)?;
    record_feedback_to_path(ctx, message, &path)
}

pub fn record_feedback_to_path(ctx: &ExecContext, message: &str, path: &Path) -> Result<(String, Value), ApiError> {
    ctx.check_readonly("feedback")?;
    let msg = message.trim();
    if msg.is_empty() {
        return Err(ApiError::usage("usage: hush feedback \"<message>\""));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let rec = FeedbackRecord {
        timestamp: Utc::now().to_rfc3339(),
        hush_version: CLI_VERSION.to_string(),
        edition: if cfg!(feature = "mcp-http") { "http" } else { "stdio" }.to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        shell: resolve_shell(&ctx.opts.shell),
        message: msg.to_string(),
    };
    let mut line = serde_json::to_string(&rec).map_err(|e| ApiError::internal(e.to_string()))?;
    line.push('\n');
    OpenOptions::new().create(true).append(true).open(path)?.write_all(line.as_bytes())?;

    let hint = FEEDBACK_HINT_MD.trim();
    let text = if hint.is_empty() {
        format!("Feedback recorded: {}\n", path.display())
    } else {
        format!("Feedback recorded: {}\n{}\n", path.display(), hint)
    };
    Ok((text, json!({ "recorded": true, "path": path.display().to_string(), "hint": hint, "record": rec })))
}
