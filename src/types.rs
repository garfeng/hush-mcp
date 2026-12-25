use crate::error::ApiError;
use crate::sandbox::McpExecPolicy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub use crate::version::{APP_NAME as CLI_NAME, CLI_VERSION};
pub const CLIENT_INLINE_CHARS: usize = 16384;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ViewOptions {
    pub mode: String, // "", "tail", "head", "grep", "fuzzy"
    pub pattern: String,
    pub lines: usize,
    pub context: usize,
    pub limit: usize,
    pub ignore_case: bool,
    pub is_regex: bool,
    pub fixed: bool,
    pub line_numbers: bool,
}

impl ViewOptions {
    pub fn active(&self) -> bool {
        !self.mode.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct GlobalOptions {
    pub cwd: String,
    pub full_output: bool,
    pub readonly: bool,
    pub max_chars: usize,
    pub raw_output: bool,
    pub json_mode: bool,
    pub shell: String,
    pub filter_mode: String,
    pub env: HashMap<String, String>,
    pub job_timeout: i64, // -1 means unset
    pub history_dir: String,
    pub sync: bool,
    pub view: ViewOptions,
}

impl Default for GlobalOptions {
    fn default() -> Self {
        let readonly = std::env::var("LSH_READONLY")
            .map(|v| {
                let s = v.trim().to_ascii_lowercase();
                s == "1" || s == "true" || s == "yes"
            })
            .unwrap_or(false);
        Self {
            cwd: String::new(),
            full_output: false,
            readonly,
            max_chars: 0,
            raw_output: false,
            json_mode: false,
            shell: String::new(),
            filter_mode: "auto".to_string(),
            env: HashMap::new(),
            job_timeout: -1,
            history_dir: String::new(),
            sync: false,
            view: ViewOptions::default(),
        }
    }
}

#[derive(Clone)]
pub struct ExecContext {
    pub opts: GlobalOptions,
    pub sandbox_root: Option<PathBuf>,
    pub extra_clean_env: bool,
    pub exec_policy: Option<Arc<McpExecPolicy>>,
    pub local_jobs: Arc<Mutex<HashMap<String, Value>>>,
    pub last_request_id: Arc<Mutex<String>>,
}

impl ExecContext {
    pub fn new(opts: GlobalOptions) -> Self {
        Self {
            opts,
            sandbox_root: None,
            extra_clean_env: false,
            exec_policy: None,
            local_jobs: Arc::new(Mutex::new(HashMap::new())),
            last_request_id: Arc::new(Mutex::new(String::new())),
        }
    }

    pub fn effective_cwd(&self) -> PathBuf {
        if !self.opts.cwd.trim().is_empty() {
            let p = PathBuf::from(self.opts.cwd.trim());
            if p.is_absolute() {
                return p;
            }
            if let Some(root) = &self.sandbox_root {
                return root.join(p);
            }
            if let Ok(cur) = std::env::current_dir() {
                return cur.join(p);
            }
            return p;
        }
        if let Some(root) = &self.sandbox_root {
            return root.clone();
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }

    pub fn resolve_path(&self, raw: &str) -> Result<PathBuf, ApiError> {
        let trimmed = raw.trim();
        let candidate = if trimmed.is_empty() || trimmed == "." {
            self.effective_cwd()
        } else {
            let p = Path::new(trimmed);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                self.effective_cwd().join(p)
            }
        };
        if let Some(root) = &self.sandbox_root {
            crate::sandbox::validate_sandbox_path(root, &candidate)
        } else {
            Ok(crate::sandbox::clean_path(&candidate))
        }
    }

    pub fn check_readonly(&self, op: &str) -> Result<(), ApiError> {
        if self.opts.readonly {
            return Err(ApiError::readonly(format!(
                "operation '{}' is disabled in --readonly mode",
                op
            )));
        }
        Ok(())
    }

    pub fn check_exec_policy(&self, command: &str) -> Result<(), ApiError> {
        if let Some(pol) = &self.exec_policy {
            pol.check_command(command)?;
        }
        Ok(())
    }

    pub fn emit_json(&self, val: &Value) {
        if let Ok(s) = serde_json::to_string_pretty(val) {
            println!("{}", s);
        }
    }

    pub fn fail_error(&self, err: &ApiError) -> i32 {
        if self.opts.json_mode {
            if let Ok(s) = serde_json::to_string_pretty(&err.to_json_value()) {
                eprintln!("{}", s);
            }
        } else {
            eprintln!("error: {}", err);
        }
        err.exit_code()
    }
}

pub fn home_dir() -> Option<PathBuf> {
    if let Ok(h) = std::env::var("HOME") {
        if !h.trim().is_empty() {
            return Some(PathBuf::from(h));
        }
    }
    if let Ok(h) = std::env::var("USERPROFILE") {
        if !h.trim().is_empty() {
            return Some(PathBuf::from(h));
        }
    }
    None
}
