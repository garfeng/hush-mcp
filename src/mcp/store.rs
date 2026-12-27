use crate::error::ApiError;
use crate::fs_ops::{sha256_hex, write_bytes_atomic};
use crate::types::home_dir;
use base64::engine::general_purpose::STANDARD as B64_STD;
use base64::Engine;
use chrono::Utc;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;
use subtle::ConstantTimeEq;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthorizedClient {
    pub client_id: String,
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    pub scopes: Vec<String>,
    pub authorized: bool,
    pub refresh_token_hashes: Vec<String>,
    pub created_at: String,
    pub authorized_at: String,
    pub last_used_at: String,
}

impl Default for AuthorizedClient {
    fn default() -> Self {
        Self {
            client_id: String::new(), client_name: String::new(), redirect_uris: Vec::new(),
            scopes: Vec::new(), authorized: false, refresh_token_hashes: Vec::new(),
            created_at: String::new(), authorized_at: String::new(), last_used_at: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedStore {
    version: u32,
    signing_secret_b64: String,
    #[serde(default)]
    clients: HashMap<String, AuthorizedClient>,
    #[serde(default)]
    revoked_clients: HashMap<String, String>,
}

struct StoreInner {
    data: PersistedStore,
    last_mtime: Option<SystemTime>,
}

pub struct McpClientStore {
    path: PathBuf,
    signing_secret: Vec<u8>,
    inner: Mutex<StoreInner>,
}

pub fn default_mcp_store_path() -> Result<PathBuf, ApiError> {
    Ok(home_dir().ok_or_else(|| ApiError::internal("cannot determine home directory"))?.join(".hush").join("mcp_authorized_clients.json"))
}

pub fn hash_refresh_token(raw: &str) -> String { sha256_hex(raw.as_bytes()) }

impl McpClientStore {
    pub fn load_or_create(path: &Path) -> Result<Self, ApiError> {
        if path.exists() {
            let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
            let parsed: PersistedStore = serde_json::from_str(&fs::read_to_string(path)?)
                .map_err(|e| ApiError::internal(format!("parse mcp client store: {}", e)))?;
            let secret = B64_STD.decode(&parsed.signing_secret_b64)
                .map_err(|e| ApiError::internal(format!("decode signing secret: {}", e)))?;
            return Ok(Self { path: path.to_path_buf(), signing_secret: secret, inner: Mutex::new(StoreInner { data: parsed, last_mtime: mtime }) });
        }
        let mut secret = vec![0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        let data = PersistedStore { version: 1, signing_secret_b64: B64_STD.encode(&secret), clients: HashMap::new(), revoked_clients: HashMap::new() };
        let store = Self { path: path.to_path_buf(), signing_secret: secret, inner: Mutex::new(StoreInner { data, last_mtime: None }) };
        store.persist()?;
        Ok(store)
    }

    pub fn path(&self) -> &Path { &self.path }
    pub fn signing_secret(&self) -> &[u8] { &self.signing_secret }

    /// Reload from disk if an external CLI (`hush mcp clients revoke`) updated the store file.
    fn sync_if_modified(&self, st: &mut StoreInner) {
        let Ok(meta) = fs::metadata(&self.path) else { return };
        let Ok(mtime) = meta.modified() else { return };
        if st.last_mtime.is_none_or(|prev| mtime > prev) {
            if let Ok(raw) = fs::read_to_string(&self.path) {
                if let Ok(parsed) = serde_json::from_str::<PersistedStore>(&raw) {
                    st.data = parsed;
                    st.last_mtime = Some(mtime);
                }
            }
        }
    }

    fn persist_locked(&self, st: &mut StoreInner) -> Result<(), ApiError> {
        let json = serde_json::to_string_pretty(&st.data).map_err(|e| ApiError::internal(format!("serialize store: {}", e)))?;
        write_bytes_atomic(&self.path, json.as_bytes(), true)?;
        st.last_mtime = fs::metadata(&self.path).ok().and_then(|m| m.modified().ok());
        Ok(())
    }

    fn with_mut<R, F: FnOnce(&mut PersistedStore) -> Result<R, ApiError>>(&self, persist: bool, f: F) -> Result<R, ApiError> {
        let mut guard = self.inner.lock().map_err(|_| ApiError::internal("store lock poisoned"))?;
        self.sync_if_modified(&mut guard);
        let res = f(&mut guard.data)?;
        if persist { self.persist_locked(&mut guard)?; }
        Ok(res)
    }

    pub fn persist(&self) -> Result<(), ApiError> {
        let mut guard = self.inner.lock().map_err(|_| ApiError::internal("store lock poisoned"))?;
        self.persist_locked(&mut guard)
    }

    pub fn register_client(&self, name: &str, redirect_uris: Vec<String>) -> Result<AuthorizedClient, ApiError> {
        let mut id_bytes = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut id_bytes);
        let client_id = format!("hush_cli_{}", hex::encode(id_bytes));
        let client = AuthorizedClient {
            client_id: client_id.clone(),
            client_name: if name.trim().is_empty() { "MCP Client".into() } else { name.trim().into() },
            redirect_uris,
            created_at: Utc::now().to_rfc3339(),
            ..Default::default()
        };
        self.with_mut(true, |d| {
            // Bound unregistered client spam to prevent memory/disk DoS
            if d.clients.len() > 1024 {
                d.clients.retain(|_, c| c.authorized);
            }
            d.clients.insert(client_id, client.clone());
            Ok(client)
        })
    }

    pub fn authorize_client(&self, client_id: &str, scopes: Vec<String>) -> Result<(), ApiError> {
        self.with_mut(true, |d| {
            let cli = d.clients.get_mut(client_id).ok_or_else(|| ApiError::not_found(format!("unknown client_id '{}'", client_id)))?;
            cli.authorized = true;
            cli.scopes = scopes;
            cli.authorized_at = Utc::now().to_rfc3339();
            d.revoked_clients.remove(client_id);
            Ok(())
        })
    }

    pub fn get_client(&self, client_id: &str) -> Option<AuthorizedClient> {
        self.with_mut(false, |d| Ok(d.clients.get(client_id).cloned())).ok().flatten()
    }

    pub fn list_clients(&self) -> Vec<AuthorizedClient> {
        self.with_mut(false, |d| {
            let mut list: Vec<_> = d.clients.values().filter(|c| c.authorized).cloned().collect();
            list.sort_by(|a, b| a.created_at.cmp(&b.created_at));
            Ok(list)
        }).unwrap_or_default()
    }

    pub fn add_refresh_token(&self, client_id: &str, raw_token: &str) -> Result<(), ApiError> {
        self.with_mut(true, |d| {
            let cli = d.clients.get_mut(client_id).ok_or_else(|| ApiError::not_found("client not found"))?;
            let h = hash_refresh_token(raw_token);
            if !cli.refresh_token_hashes.contains(&h) { cli.refresh_token_hashes.push(h); }
            if cli.refresh_token_hashes.len() > 8 {
                let excess = cli.refresh_token_hashes.len() - 8;
                cli.refresh_token_hashes.drain(0..excess);
            }
            cli.last_used_at = Utc::now().to_rfc3339();
            Ok(())
        })
    }

    /// Constant-time refresh token rotation with OAuth 2.1 §4.3.1 replay detection (revokes family on reuse).
    pub fn rotate_refresh_token(&self, client_id: &str, old_raw: &str, new_raw: &str) -> Result<bool, ApiError> {
        let mut guard = self.inner.lock().map_err(|_| ApiError::internal("store lock poisoned"))?;
        self.sync_if_modified(&mut guard);
        if guard.data.revoked_clients.contains_key(client_id) { return Ok(false); }
        let Some(cli) = guard.data.clients.get_mut(client_id) else { return Ok(false) };
        if !cli.authorized { return Ok(false); }
        let old_h = hash_refresh_token(old_raw);
        let pos = cli.refresh_token_hashes.iter().position(|h| h.len() == old_h.len() && bool::from(h.as_bytes().ct_eq(old_h.as_bytes())));
        let Some(pos) = pos else {
            // Possible refresh token replay: clear active refresh token family!
            if !cli.refresh_token_hashes.is_empty() {
                cli.refresh_token_hashes.clear();
                let _ = self.persist_locked(&mut guard);
            }
            return Ok(false);
        };
        cli.refresh_token_hashes.remove(pos);
        cli.refresh_token_hashes.push(hash_refresh_token(new_raw));
        cli.last_used_at = Utc::now().to_rfc3339();
        self.persist_locked(&mut guard)?;
        Ok(true)
    }

    pub fn revoke_client(&self, client_id: &str) -> Result<bool, ApiError> {
        self.with_mut(true, |d| {
            let removed = d.clients.remove(client_id).is_some();
            if removed { d.revoked_clients.insert(client_id.to_string(), Utc::now().to_rfc3339()); }
            Ok(removed)
        })
    }

    pub fn revoke_all(&self) -> Result<usize, ApiError> {
        self.with_mut(true, |d| {
            let now = Utc::now().to_rfc3339();
            let ids: Vec<String> = d.clients.keys().cloned().collect();
            let count = ids.len();
            for id in ids { d.revoked_clients.insert(id, now.clone()); }
            d.clients.clear();
            Ok(count)
        })
    }

    pub fn is_revoked(&self, client_id: &str) -> bool {
        self.with_mut(false, |d| {
            Ok(d.revoked_clients.contains_key(client_id) || !d.clients.get(client_id).is_some_and(|c| c.authorized))
        }).unwrap_or(true)
    }

    pub fn touch_client(&self, client_id: &str) {
        let _ = self.with_mut(false, |d| {
            if let Some(cli) = d.clients.get_mut(client_id) { cli.last_used_at = Utc::now().to_rfc3339(); }
            Ok(())
        });
    }
}
