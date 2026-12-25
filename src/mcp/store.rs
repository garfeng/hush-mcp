use crate::error::ApiError;
use crate::types::home_dir;
use base64::engine::general_purpose::STANDARD as B64_STD;
use base64::Engine;
use chrono::Utc;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthorizedClient {
    pub client_id: String,
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub authorized: bool,
    /// Only SHA-256 hex hashes of refresh tokens are persisted on disk.
    #[serde(default)]
    pub refresh_token_hashes: Vec<String>,
    pub created_at: String,
    #[serde(default)]
    pub authorized_at: String,
    #[serde(default)]
    pub last_used_at: String,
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

pub struct McpClientStore {
    path: PathBuf,
    signing_secret: Vec<u8>,
    data: Mutex<PersistedStore>,
}

pub fn default_mcp_store_path() -> Result<PathBuf, ApiError> {
    let home = home_dir().ok_or_else(|| ApiError::internal("cannot determine home directory"))?;
    Ok(home.join(".lsh").join("mcp_authorized_clients.json"))
}

pub fn hash_refresh_token(raw: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw.as_bytes());
    hex::encode(h.finalize())
}

impl McpClientStore {
    pub fn load_or_create(path: &Path) -> Result<Self, ApiError> {
        if path.exists() {
            let raw = fs::read_to_string(path)?;
            let parsed: PersistedStore = serde_json::from_str(&raw)
                .map_err(|e| ApiError::internal(format!("parse mcp client store: {}", e)))?;
            let secret = B64_STD
                .decode(&parsed.signing_secret_b64)
                .map_err(|e| ApiError::internal(format!("decode signing secret: {}", e)))?;
            return Ok(Self {
                path: path.to_path_buf(),
                signing_secret: secret,
                data: Mutex::new(parsed),
            });
        }

        let mut secret = vec![0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        let store_data = PersistedStore {
            version: 1,
            signing_secret_b64: B64_STD.encode(&secret),
            clients: HashMap::new(),
            revoked_clients: HashMap::new(),
        };
        let store = Self {
            path: path.to_path_buf(),
            signing_secret: secret,
            data: Mutex::new(store_data),
        };
        store.persist()?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn signing_secret(&self) -> &[u8] {
        &self.signing_secret
    }

    fn persist_locked(&self, st: &PersistedStore) -> Result<(), ApiError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(st)
            .map_err(|e| ApiError::internal(format!("serialize store: {}", e)))?;
        let nonce: u64 = rand::thread_rng().next_u64();
        let tmp = PathBuf::from(format!(
            "{}.tmp.{}.{:016x}",
            self.path.display(),
            std::process::id(),
            nonce
        ));
        fs::write(&tmp, json.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        if fs::rename(&tmp, &self.path).is_err() {
            let res = fs::write(&self.path, json.as_bytes());
            let _ = fs::remove_file(&tmp);
            res?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    pub fn persist(&self) -> Result<(), ApiError> {
        let guard = self
            .data
            .lock()
            .map_err(|_| ApiError::internal("store lock poisoned"))?;
        self.persist_locked(&guard)
    }

    pub fn register_client(
        &self,
        name: &str,
        redirect_uris: Vec<String>,
    ) -> Result<AuthorizedClient, ApiError> {
        let mut id_bytes = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut id_bytes);
        let client_id = format!("lsh_cli_{}", hex::encode(id_bytes));
        let clean_name = if name.trim().is_empty() {
            "MCP Client".to_string()
        } else {
            name.trim().to_string()
        };
        let client = AuthorizedClient {
            client_id: client_id.clone(),
            client_name: clean_name,
            redirect_uris,
            scopes: Vec::new(),
            authorized: false,
            refresh_token_hashes: Vec::new(),
            created_at: Utc::now().to_rfc3339(),
            authorized_at: String::new(),
            last_used_at: String::new(),
        };
        let mut guard = self
            .data
            .lock()
            .map_err(|_| ApiError::internal("store lock poisoned"))?;
        guard.clients.insert(client_id, client.clone());
        self.persist_locked(&guard)?;
        Ok(client)
    }

    pub fn authorize_client(&self, client_id: &str, scopes: Vec<String>) -> Result<(), ApiError> {
        let mut guard = self
            .data
            .lock()
            .map_err(|_| ApiError::internal("store lock poisoned"))?;
        let Some(cli) = guard.clients.get_mut(client_id) else {
            return Err(ApiError::not_found(format!(
                "unknown client_id '{}'",
                client_id
            )));
        };
        cli.authorized = true;
        cli.scopes = scopes;
        cli.authorized_at = Utc::now().to_rfc3339();
        guard.revoked_clients.remove(client_id);
        self.persist_locked(&guard)
    }

    pub fn get_client(&self, client_id: &str) -> Option<AuthorizedClient> {
        let guard = self.data.lock().ok()?;
        guard.clients.get(client_id).cloned()
    }

    pub fn list_clients(&self) -> Vec<AuthorizedClient> {
        let Ok(guard) = self.data.lock() else {
            return Vec::new();
        };
        let mut list: Vec<AuthorizedClient> = guard
            .clients
            .values()
            .filter(|c| c.authorized)
            .cloned()
            .collect();
        list.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        list
    }

    pub fn add_refresh_token(&self, client_id: &str, raw_token: &str) -> Result<(), ApiError> {
        let mut guard = self
            .data
            .lock()
            .map_err(|_| ApiError::internal("store lock poisoned"))?;
        let Some(cli) = guard.clients.get_mut(client_id) else {
            return Err(ApiError::not_found("client not found"));
        };
        let h = hash_refresh_token(raw_token);
        if !cli.refresh_token_hashes.contains(&h) {
            cli.refresh_token_hashes.push(h);
        }
        // Keep last 8 refresh tokens per client
        if cli.refresh_token_hashes.len() > 8 {
            let excess = cli.refresh_token_hashes.len() - 8;
            cli.refresh_token_hashes.drain(0..excess);
        }
        cli.last_used_at = Utc::now().to_rfc3339();
        self.persist_locked(&guard)
    }

    pub fn rotate_refresh_token(
        &self,
        client_id: &str,
        old_raw: &str,
        new_raw: &str,
    ) -> Result<bool, ApiError> {
        let mut guard = self
            .data
            .lock()
            .map_err(|_| ApiError::internal("store lock poisoned"))?;
        if guard.revoked_clients.contains_key(client_id) {
            return Ok(false);
        }
        let Some(cli) = guard.clients.get_mut(client_id) else {
            return Ok(false);
        };
        if !cli.authorized {
            return Ok(false);
        }
        let old_h = hash_refresh_token(old_raw);
        let Some(pos) = cli.refresh_token_hashes.iter().position(|h| h == &old_h) else {
            return Ok(false);
        };
        cli.refresh_token_hashes.remove(pos);
        cli.refresh_token_hashes.push(hash_refresh_token(new_raw));
        cli.last_used_at = Utc::now().to_rfc3339();
        self.persist_locked(&guard)?;
        Ok(true)
    }

    pub fn revoke_client(&self, client_id: &str) -> Result<bool, ApiError> {
        let mut guard = self
            .data
            .lock()
            .map_err(|_| ApiError::internal("store lock poisoned"))?;
        let removed = guard.clients.remove(client_id).is_some();
        if removed {
            guard
                .revoked_clients
                .insert(client_id.to_string(), Utc::now().to_rfc3339());
            self.persist_locked(&guard)?;
        }
        Ok(removed)
    }

    pub fn revoke_all(&self) -> Result<usize, ApiError> {
        let mut guard = self
            .data
            .lock()
            .map_err(|_| ApiError::internal("store lock poisoned"))?;
        let now = Utc::now().to_rfc3339();
        let ids: Vec<String> = guard.clients.keys().cloned().collect();
        let count = ids.len();
        for id in ids {
            guard.revoked_clients.insert(id, now.clone());
        }
        guard.clients.clear();
        self.persist_locked(&guard)?;
        Ok(count)
    }

    pub fn is_revoked(&self, client_id: &str) -> bool {
        let Ok(guard) = self.data.lock() else {
            return true;
        };
        if guard.revoked_clients.contains_key(client_id) {
            return true;
        }
        match guard.clients.get(client_id) {
            Some(c) => !c.authorized,
            None => true,
        }
    }

    pub fn touch_client(&self, client_id: &str) {
        if let Ok(mut guard) = self.data.lock() {
            if let Some(cli) = guard.clients.get_mut(client_id) {
                cli.last_used_at = Utc::now().to_rfc3339();
            }
        }
    }
}
