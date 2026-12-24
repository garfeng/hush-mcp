use chrono::Utc;
use regex_lite::Regex;
use serde::Serialize;
use std::collections::HashSet;
use std::io::{self, Write};
use std::sync::{Mutex, OnceLock};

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

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

pub struct McpAuditLogger {
    inner: Mutex<AuditInner>,
}

struct AuditInner {
    writer: Box<dyn Write + Send>,
    secrets: HashSet<String>,
}

impl McpAuditLogger {
    pub fn stderr() -> Self {
        Self::new(Box::new(io::stderr()))
    }

    pub fn new(writer: Box<dyn Write + Send>) -> Self {
        Self {
            inner: Mutex::new(AuditInner {
                writer,
                secrets: HashSet::new(),
            }),
        }
    }

    pub fn register_secret(&self, secret: &str) {
        let s = secret.trim();
        if s.len() < 6 {
            return;
        }
        if let Ok(mut guard) = self.inner.lock() {
            if guard.secrets.len() > 512 {
                guard.secrets.clear();
            }
            guard.secrets.insert(s.to_string());
        }
    }

    pub fn sanitize_with_secrets(s: &str, secrets: &HashSet<String>) -> String {
        if s.is_empty() {
            return String::new();
        }
        static RE_BEARER: OnceLock<Regex> = OnceLock::new();
        static RE_KV: OnceLock<Regex> = OnceLock::new();
        static RE_KEY: OnceLock<Regex> = OnceLock::new();

        let re_bearer = RE_BEARER
            .get_or_init(|| Regex::new(r"(?i)(bearer\s+)[A-Za-z0-9._\-~+/]+=*").unwrap());
        let re_kv = RE_KV.get_or_init(|| {
            Regex::new(r#"(?i)\b(access_token|refresh_token|handshake_key|client_secret|code_verifier|authorization|csrf_token)\s*[:=]\s*[^\s&,"']+"#).unwrap()
        });
        let re_key = RE_KEY
            .get_or_init(|| Regex::new(r"\b[A-Z0-9]{4}-[A-Z0-9]{4}-[A-Z0-9]{4}\b").unwrap());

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
            while !out.is_char_boundary(end) {
                end -= 1;
            }
            out.truncate(end);
            out.push_str("...[truncated]");
        }
        out
    }

    pub fn log(&self, mut ev: McpAuditEvent) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if ev.timestamp.is_empty() {
            ev.timestamp = Utc::now().to_rfc3339();
        }
        let secrets = guard.secrets.clone();
        ev.event = Self::sanitize_with_secrets(&ev.event, &secrets);
        ev.client_id = Self::sanitize_with_secrets(&ev.client_id, &secrets);
        ev.client_ip = Self::sanitize_with_secrets(&ev.client_ip, &secrets);
        ev.tool = Self::sanitize_with_secrets(&ev.tool, &secrets);
        ev.cmd = Self::sanitize_with_secrets(&ev.cmd, &secrets);
        ev.denied_reason = Self::sanitize_with_secrets(&ev.denied_reason, &secrets);
        ev.detail = Self::sanitize_with_secrets(&ev.detail, &secrets);

        if let Ok(line) = serde_json::to_string(&ev) {
            let _ = writeln!(guard.writer, "{}", line);
            let _ = guard.writer.flush();
        }
    }
}
