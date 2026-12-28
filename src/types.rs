use crate::error::{format_edit_nearby_context, ApiError};
use crate::sandbox::{clean_path, is_resolved_within_canon_root, resolve_real_path, validate_sandbox_path, McpExecPolicy, SandboxPolicy};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use crate::version::{APP_NAME as CLI_NAME, CLI_VERSION};
pub const CLIENT_INLINE_CHARS: usize = 16384;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ViewOptions {
    pub mode: String, pub pattern: String, pub lines: usize, pub context: usize,
    pub limit: usize, pub ignore_case: bool, pub is_regex: bool, pub fixed: bool, pub line_numbers: bool,
    pub raw: bool,
}
impl ViewOptions { pub fn active(&self) -> bool { !self.mode.is_empty() } }

#[derive(Debug, Clone)]
pub struct GlobalOptions {
    pub cwd: String, pub full_output: bool, pub readonly: bool, pub debug: bool, pub max_chars: usize,
    pub json_mode: bool, pub unescape: bool, pub from_json: bool, pub mcp_mode: bool, pub shell: String, pub env: HashMap<String, String>,
    pub job_timeout: i64, pub history_dir: String, pub view: ViewOptions,
}

impl Default for GlobalOptions {
    fn default() -> Self {
        let readonly = std::env::var("HUSH_READONLY").is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
        Self { cwd: String::new(), full_output: false, readonly, debug: false, max_chars: 0, json_mode: false, unescape: false, from_json: false, mcp_mode: false, shell: String::new(), env: HashMap::new(), job_timeout: -1, history_dir: String::new(), view: ViewOptions::default() }
    }
}

#[derive(Clone)]
pub struct ExecContext {
    pub opts: GlobalOptions,
    pub sandbox_root: Option<PathBuf>,
    pub sandbox_policy: Option<SandboxPolicy>,
    pub extra_clean_env: bool,
    pub exec_policy: Option<Arc<McpExecPolicy>>,
    pub stdin_override: Option<String>,
}

impl ExecContext {
    pub fn new(opts: GlobalOptions) -> Self {
        let user_cfg = crate::sandbox::load_user_sandbox_config();
        let policy = if user_cfg.deny_dirs.is_empty() {
            None
        } else {
            Some(SandboxPolicy::from_user_only(&user_cfg))
        };
        Self { opts, sandbox_root: None, sandbox_policy: policy, extra_clean_env: false, exec_policy: None, stdin_override: None }
    }

    pub fn validate_path(&self, target: &Path) -> Result<PathBuf, ApiError> {
        if let Some(pol) = &self.sandbox_policy {
            return pol.validate(target);
        }
        match &self.sandbox_root {
            Some(r) => validate_sandbox_path(r, target),
            None => Ok(clean_path(target)),
        }
    }

    pub fn allows_entry(&self, path: &Path, is_symlink: bool) -> bool {
        if let Some(pol) = &self.sandbox_policy {
            return pol.allows_entry(path, is_symlink);
        }
        let Some(root) = &self.sandbox_root else { return true };
        let canon_sb = resolve_real_path(root);
        if is_symlink {
            is_resolved_within_canon_root(&canon_sb, &resolve_real_path(path))
        } else {
            is_resolved_within_canon_root(&canon_sb, path)
        }
    }

    fn raw_cwd(&self) -> PathBuf {
        let t = self.opts.cwd.trim();
        if !t.is_empty() {
            let p = PathBuf::from(t);
            if p.is_absolute() { return p; }
            if let Some(root) = &self.sandbox_root { return root.join(p); }
            return std::env::current_dir().map(|c| c.join(&p)).unwrap_or(p);
        }
        self.sandbox_root.clone().unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    pub fn resolve_cwd(&self) -> Result<PathBuf, ApiError> {
        let cand = self.raw_cwd();
        self.validate_path(&cand)
    }

    pub fn effective_cwd(&self) -> PathBuf {
        self.validate_path(&self.raw_cwd()).unwrap_or_else(|_| {
            self.sandbox_root.clone().unwrap_or_else(|| clean_path(&self.raw_cwd()))
        })
    }

    fn candidate_path(&self, raw: &str) -> Result<PathBuf, ApiError> {
        let (t, base) = (raw.trim(), self.resolve_cwd()?);
        if t.is_empty() || t == "." { Ok(base) } else { let p = Path::new(t); Ok(if p.is_absolute() { p.to_path_buf() } else { base.join(p) }) }
    }

    pub fn resolve_path(&self, raw: &str) -> Result<PathBuf, ApiError> {
        let cand = self.candidate_path(raw)?;
        self.validate_path(&cand)
    }

    pub fn resolve_path_nofollow(&self, raw: &str) -> Result<PathBuf, ApiError> {
        let cleaned = clean_path(&self.candidate_path(raw)?);
        if self.sandbox_policy.is_none() && self.sandbox_root.is_none() {
            return Ok(cleaned);
        }
        if std::fs::symlink_metadata(&cleaned).is_ok_and(|m| m.file_type().is_symlink()) {
            if let (Some(parent), Some(name)) = (cleaned.parent(), cleaned.file_name()) {
                return Ok(self.validate_path(parent)?.join(name));
            }
        }
        self.validate_path(&cleaned)
    }

    pub fn resolve_existing(&self, raw: &str) -> Result<PathBuf, ApiError> {
        let p = self.resolve_path(raw)?;
        if !p.exists() { return Err(ApiError::not_found(format!("path not found: {}", p.display()))); }
        Ok(p)
    }

    pub fn check_readonly(&self, op: &str) -> Result<(), ApiError> {
        if self.opts.readonly { Err(ApiError::readonly(format!("operation '{}' is disabled in --readonly mode", op))) } else { Ok(()) }
    }
    pub fn check_exec_policy(&self, command: &str) -> Result<(), ApiError> {
        if let Some(pol) = &self.exec_policy { pol.check_command(command)?; }
        Ok(())
    }
    pub fn emit_json(&self, val: &Value) { if let Ok(s) = serde_json::to_string_pretty(val) { println!("{}", s); } }
    pub fn fail_error(&self, err: &ApiError) -> i32 {
        if self.opts.json_mode { if let Ok(s) = serde_json::to_string_pretty(&err.to_json_value()) { eprintln!("{}", s); } }
        else {
            eprintln!("error: {}", err);
            let nb = format_edit_nearby_context(err);
            if !nb.is_empty() { eprintln!("{}", nb); }
            eprintln!("tip: if this error is caused by hush itself, record feedback via: hush feedback \"<note>\"");
        }
        err.exit_code()
    }
}

pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)] let keys = ["USERPROFILE", "HOME"];
    #[cfg(not(windows))] let keys = ["HOME", "USERPROFILE"];
    keys.iter().find_map(|k| std::env::var(k).ok().filter(|h| !h.trim().is_empty()).map(PathBuf::from))
}
