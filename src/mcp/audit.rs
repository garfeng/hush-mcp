use chrono::Utc;
use regex_lite::Regex;
use serde::Serialize;
use std::collections::{HashSet, VecDeque};
use std::io::{self, Write};
use std::sync::{Mutex, OnceLock};

const MAX_SECRETS: usize = 512;

#[derive(Debug, Clone, Default, Serialize)]
pub struct McpAuditEvent {
    pub timestamp: String,
    pub event: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub client_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub client_ip: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tool: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cmd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub duration_ms: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub denied_reason: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

fn is_zero_i64(v: &i64) -> bool { *v == 0 }

struct AuditInner {
    writer: Box<dyn Write + Send>,
    secrets: HashSet<String>,
    order: VecDeque<String>,
}

pub struct McpAuditLogger {
    inner: Mutex<AuditInner>,
}

impl McpAuditLogger {
    pub fn stderr() -> Self { Self::new(Box::new(io::stderr())) }
    pub fn new(writer: Box<dyn Write + Send>) -> Self {
        Self { inner: Mutex::new(AuditInner { writer, secrets: HashSet::new(), order: VecDeque::new() }) }
    }

    /// Bounded FIFO secret ring (evicts oldest secret instead of wiping all active secrets!).
    pub fn register_secret(&self, secret: &str) {
        let s = secret.trim();
        if s.len() < 6 { return; }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.secrets.insert(s.to_string()) {
            guard.order.push_back(s.to_string());
            while guard.order.len() > MAX_SECRETS {
                if let Some(old) = guard.order.pop_front() {
                    guard.secrets.remove(&old);
                }
            }
        }
    }

    pub fn sanitize_with_secrets(s: &str, secrets: &HashSet<String>) -> String {
        if s.is_empty() { return String::new(); }
        static RE_BEARER: OnceLock<Regex> = OnceLock::new();
        static RE_KV: OnceLock<Regex> = OnceLock::new();
        static RE_KEY: OnceLock<Regex> = OnceLock::new();
        let re_bearer = RE_BEARER.get_or_init(|| Regex::new(r"(?i)(bearer\s+)[A-Za-z0-9._\-~+/]+=*").unwrap());
        let re_kv = RE_KV.get_or_init(|| Regex::new(r#"(?i)\b(access_token|refresh_token|handshake_key|client_secret|code_verifier|authorization|csrf_token)\s*[:=]\s*[^\s&,"']+"#).unwrap());
        let re_key = RE_KEY.get_or_init(|| Regex::new(r"\b[A-Z0-9]{4}-[A-Z0-9]{4}-[A-Z0-9]{4}\b").unwrap());

        let mut out = re_bearer.replace_all(s, "${1}[REDACTED]").into_owned();
        out = re_kv.replace_all(&out, "${1}=[REDACTED]").into_owned();
        out = re_key.replace_all(&out, "[REDACTED_KEY]").into_owned();
        for sec in secrets {
            if out.contains(sec.as_str()) {
                out = out.replace(sec.as_str(), "[REDACTED]");
            }
        }
        if out.len() > 2048 {
            let mut end = 2048;
            while !out.is_char_boundary(end) { end -= 1; }
            out.truncate(end);
            out.push_str("...[truncated]");
        }
        out
    }

    pub fn log(&self, mut ev: McpAuditEvent) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if ev.timestamp.is_empty() { ev.timestamp = Utc::now().to_rfc3339(); }
        for field in [&mut ev.event, &mut ev.client_id, &mut ev.client_ip, &mut ev.tool, &mut ev.cmd, &mut ev.denied_reason, &mut ev.detail] {
            if !field.is_empty() {
                *field = Self::sanitize_with_secrets(field, &guard.secrets);
            }
        }
        if let Ok(mut line) = serde_json::to_string(&ev) {
            line.push('\n');
            let _ = guard.writer.write_all(line.as_bytes());
            let _ = guard.writer.flush();
        }
    }
}
