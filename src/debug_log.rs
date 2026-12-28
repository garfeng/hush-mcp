use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DenoiseTrace {
    pub cmd: String,
    pub filter_name: String,
    pub history_id: String,
    pub truncated: bool,
    pub raw_text: String,
    pub filtered_text: String,
    pub final_text: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DebugEvent {
    pub seq: u64,
    pub ts: String,
    pub mode: String,
    pub pid: u32,
    pub session_id: String,
    pub cwd: String,
    pub tool: String,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub argv: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub cmd: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub path: String,
    pub exit_code: Option<i32>,
    pub duration_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub filter_name: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub history_id: String,
    pub truncated: bool,
    pub raw_chars: usize,
    pub filtered_chars: usize,
    pub final_chars: usize,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub raw_text: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub filtered_text: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub final_text: String,
}

thread_local! {
    static TRACE_BUF: RefCell<Vec<DenoiseTrace>> = const { RefCell::new(Vec::new()) };
}

pub fn clear_traces() {
    TRACE_BUF.with(|b| b.borrow_mut().clear());
}

pub fn push_trace(t: DenoiseTrace) {
    TRACE_BUF.with(|b| b.borrow_mut().push(t));
}

pub fn take_traces() -> Vec<DenoiseTrace> {
    TRACE_BUF.with(|b| std::mem::take(&mut *b.borrow_mut()))
}

fn debug_dir() -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os("HUSH_DEBUG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(custom));
    }
    #[cfg(windows)]
    if let Some(p) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p).join(".hush").join("debug"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".hush").join("debug"))
}

fn sanitize_id(raw: &str) -> String {
    let s: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(24)
        .collect();
    if s.is_empty() { "default".into() } else { s }
}

static STDIO_GEN: AtomicU64 = AtomicU64::new(0);

pub fn new_stdio_session_id() -> String {
    let n = STDIO_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    format!("s{}_{}", std::process::id(), n)
}

struct SessionSlot {
    path: PathBuf,
    seq: u64,
}

pub struct DebugLogger {
    enabled: bool,
    dir_override: Option<PathBuf>,
    sessions: Mutex<HashMap<String, SessionSlot>>,
}

impl DebugLogger {
    pub fn new(enabled: bool) -> Self {
        Self::with_dir(enabled, None)
    }

    pub fn with_dir(enabled: bool, dir_override: Option<PathBuf>) -> Self {
        Self {
            enabled,
            dir_override,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn record(&self, mut ev: DebugEvent) {
        if !self.enabled {
            return;
        }
        let Some(dir) = self.dir_override.clone().or_else(debug_dir) else { return };
        let _ = fs::create_dir_all(&dir);
        let key = format!("{}:{}", ev.mode, ev.session_id);
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.entry(key).or_insert_with(|| {
            let stamp = Utc::now().format("%Y%m%d-%H%M%S");
            let fname = format!(
                "{}_{}_{}_{}.jsonl",
                stamp,
                sanitize_id(&ev.mode),
                std::process::id(),
                sanitize_id(&ev.session_id)
            );
            SessionSlot {
                path: dir.join(fname),
                seq: 0,
            }
        });
        slot.seq += 1;
        ev.seq = slot.seq;
        ev.pid = std::process::id();
        if ev.ts.is_empty() {
            ev.ts = Utc::now().to_rfc3339();
        }
        let path = slot.path.clone();
        drop(map);

        if let Ok(line) = serde_json::to_string(&ev) {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
                let _ = writeln!(f, "{}", line);
            }
        }
    }
}
