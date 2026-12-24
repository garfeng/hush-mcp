use crate::error::ApiError;
use crate::project::detect_project;
use crate::shell::resolve_shell;
use crate::types::{home_dir, ExecContext, CLI_VERSION};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const FEEDBACK_REPO_SLUG: &str = "garfeng/lsh";

fn resolve_issues_target() -> String {
    if let Ok(url) = std::env::var("LSH_ISSUES_URL") {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(pkg_repo) = option_env!("CARGO_PKG_REPOSITORY") {
        let trimmed = pkg_repo.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return format!("{}/issues", trimmed);
        }
    }
    format!("GitHub Issues ({})", FEEDBACK_REPO_SLUG)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedbackRecord {
    pub timestamp: String,
    pub lsh_version: String,
    pub edition: String,
    pub os: String,
    pub arch: String,
    pub shell: String,
    pub project_type: String,
    pub message: String,
}

pub fn feedback_file_path() -> Result<PathBuf, ApiError> {
    home_dir()
        .map(|h| h.join(".lsh").join("feedback.jsonl"))
        .ok_or_else(|| ApiError::internal("cannot determine home directory"))
}

pub fn record_feedback(ctx: &ExecContext, message: &str) -> Result<(String, Value), ApiError> {
    let path = feedback_file_path()?;
    record_feedback_to_path(ctx, message, &path)
}

pub fn record_feedback_to_path(
    ctx: &ExecContext,
    message: &str,
    path: &Path,
) -> Result<(String, Value), ApiError> {
    ctx.check_readonly("feedback")?;
    let msg = message.trim();
    if msg.is_empty() {
        return Err(ApiError::usage("usage: lsh feedback \"<message>\""));
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let edition = if cfg!(feature = "mcp") {
        "mcp"
    } else {
        "nomcp"
    };
    let cwd = ctx.effective_cwd();
    let project_type = detect_project(&cwd).map(|p| p.kind).unwrap_or_default();
    let shell = resolve_shell(&ctx.opts.shell);

    let rec = FeedbackRecord {
        timestamp: Utc::now().to_rfc3339(),
        lsh_version: CLI_VERSION.to_string(),
        edition: edition.to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        shell,
        project_type,
        message: msg.to_string(),
    };

    let line = serde_json::to_string(&rec).map_err(|e| ApiError::internal(e.to_string()))?;
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{}", line)?;

    let issues_target = resolve_issues_target();
    let text = format!(
        "Feedback recorded: {}\nIf urgent or blocking, ask the user to open an issue at {}\n",
        path.display(),
        issues_target
    );
    let val = json!({
        "recorded": true,
        "path": path.display().to_string(),
        "issues_target": issues_target,
        "record": rec,
    });
    Ok((text, val))
}
