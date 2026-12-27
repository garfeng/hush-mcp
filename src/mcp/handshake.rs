use crate::mcp::audit::{McpAuditEvent, McpAuditLogger};
use rand::RngCore;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

pub const DEFAULT_HANDSHAKE_TTL: Duration = Duration::from_secs(120);
pub const DEFAULT_HANDSHAKE_MAX_FAILURES: usize = 3;
const KEY_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

#[derive(Debug, Clone)]
pub struct HandshakeStatus {
    pub open: bool,
    pub remaining_secs: u64,
    pub failures: usize,
    pub max_failures: usize,
}

#[derive(Default)]
struct HandshakeState {
    key_norm: Option<String>,
    expires_at: Option<Instant>,
    failures: usize,
}

impl HandshakeState {
    fn clear(&mut self) {
        self.key_norm = None;
        self.expires_at = None;
        self.failures = 0;
    }
}

pub struct McpHandshakeManager {
    ttl: Duration,
    max_failures: usize,
    audit: Arc<McpAuditLogger>,
    state: Mutex<HandshakeState>,
}

impl McpHandshakeManager {
    pub fn new(ttl: Duration, max_failures: usize, audit: Arc<McpAuditLogger>) -> Self {
        Self {
            ttl: if ttl.is_zero() { DEFAULT_HANDSHAKE_TTL } else { ttl },
            max_failures: if max_failures == 0 { DEFAULT_HANDSHAKE_MAX_FAILURES } else { max_failures },
            audit,
            state: Mutex::new(HandshakeState::default()),
        }
    }

    pub fn open_window(&self) -> (String, Duration) { self.open_window_with_ttl(self.ttl) }

    pub fn open_window_with_ttl(&self, ttl: Duration) -> (String, Duration) {
        let formatted = generate_handshake_key();
        let norm = normalize_handshake_key(&formatted);
        self.audit.register_secret(&formatted);
        self.audit.register_secret(&norm);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.key_norm = Some(norm);
        st.expires_at = Some(Instant::now() + ttl);
        st.failures = 0;
        drop(st);
        self.audit.log(McpAuditEvent { event: "handshake_window_opened".into(), detail: format!("ttl={}s", ttl.as_secs()), ..Default::default() });
        (formatted, ttl)
    }

    pub fn is_open(&self) -> bool { self.status().open }

    pub fn status(&self) -> HandshakeStatus {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(_), Some(exp)) = (&st.key_norm, st.expires_at) {
            let now = Instant::now();
            if now < exp {
                return HandshakeStatus { open: true, remaining_secs: (exp - now).as_secs(), failures: st.failures, max_failures: self.max_failures };
            }
            st.clear();
        }
        HandshakeStatus { open: false, remaining_secs: 0, failures: 0, max_failures: self.max_failures }
    }

    pub fn cancel(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let was_open = st.key_norm.is_some();
        st.clear();
        drop(st);
        if was_open {
            self.audit.log(McpAuditEvent { event: "handshake_window_canceled".into(), ..Default::default() });
        }
        was_open
    }

    /// Constant-time verification; destroys key immediately on success, timeout, or max failures.
    pub fn verify_and_consume(&self, candidate: &str) -> (bool, String) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (Some(expected), Some(exp)) = (st.key_norm.clone(), st.expires_at) else {
            return (false, "pairing window is closed; run 'wait handshake' in the hush mcp terminal".into());
        };
        if Instant::now() >= exp {
            st.clear();
            return (false, "pairing window expired; run 'wait handshake' to open a new window".into());
        }
        let norm = normalize_handshake_key(candidate);
        if norm.len() == expected.len() && bool::from(norm.as_bytes().ct_eq(expected.as_bytes())) {
            st.clear();
            return (true, String::new());
        }
        st.failures += 1;
        if st.failures >= self.max_failures {
            st.clear();
            return (false, format!("invalid handshake key ({}/{} failures); pairing window closed", self.max_failures, self.max_failures));
        }
        (false, format!("invalid handshake key ({} attempts remaining)", self.max_failures - st.failures))
    }
}

pub fn generate_handshake_key() -> String {
    let mut raw = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut raw);
    let chars: Vec<char> = raw.iter().map(|&b| KEY_ALPHABET[(b as usize) % KEY_ALPHABET.len()] as char).collect();
    format!("{}-{}-{}", chars[0..4].iter().collect::<String>(), chars[4..8].iter().collect::<String>(), chars[8..12].iter().collect::<String>())
}

pub fn normalize_handshake_key(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect()
}

pub fn is_wait_handshake_alias(line: &str) -> bool {
    let norm = line.trim().to_ascii_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    matches!(norm.as_str(), "wait_handshake" | "wait handshake" | "wait hand shape" | "handshake")
}
