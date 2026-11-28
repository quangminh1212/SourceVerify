//! API key store: in-memory maps persisted to a JSON file (same on-disk format as the
//! Next.js `.api-keys.json`), written atomically (temp file + rename) and debounced.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::util::{hex, iso_now};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyEntry {
    pub api_key: String,
    pub google_id: String,
    pub email: String,
    pub name: String,
    pub picture: String,
    pub created_at: String,
    #[serde(default)]
    pub usage_count: u64,
    #[serde(default)]
    pub last_used: Option<String>,
}

#[derive(Default)]
struct Inner {
    by_key: HashMap<String, ApiKeyEntry>,
    by_google: HashMap<String, String>,
    dirty: bool,
}

pub struct KeyStore {
    inner: Mutex<Inner>,
    path: Option<PathBuf>,
    save_lock: tokio::sync::Mutex<()>,
}

/// Persist after this many validations (writes are otherwise debounced).
pub const SAVE_EVERY: u64 = 10;

impl KeyStore {
    pub fn new(path: Option<PathBuf>) -> Self {
        let mut inner = Inner::default();
        if let Some(p) = &path {
            load_into(p, &mut inner);
        }
        Self { inner: Mutex::new(inner), path, save_lock: tokio::sync::Mutex::new(()) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn len(&self) -> usize {
        self.lock().by_key.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the existing entry for this Google account, or creates one.
    pub fn create_or_get(&self, google_id: &str, email: &str, name: &str, picture: &str) -> Option<(ApiKeyEntry, bool)> {
        let mut g = self.lock();
        if let Some(e) = g.by_google.get(google_id).and_then(|k| g.by_key.get(k)) {
            return Some((e.clone(), false));
        }
        let entry = ApiKeyEntry {
            api_key: generate_api_key()?,
            google_id: google_id.to_owned(),
            email: email.to_owned(),
            name: name.to_owned(),
            picture: picture.to_owned(),
            created_at: iso_now(),
            usage_count: 0,
            last_used: None,
        };
        g.by_key.insert(entry.api_key.clone(), entry.clone());
        g.by_google.insert(google_id.to_owned(), entry.api_key.clone());
        g.dirty = true;
        Some((entry, true))
    }

    /// Validates a key and records the usage. Returns the new usage count.
    pub fn validate(&self, key: &str) -> Option<u64> {
        if !key.starts_with("sv_") || key.len() > 128 {
            return None;
        }
        let mut g = self.lock();
        let e = g.by_key.get_mut(key)?;
        e.usage_count += 1;
        e.last_used = Some(iso_now());
        let n = e.usage_count;
        g.dirty = true;
        Some(n)
    }

    pub fn revoke(&self, key: &str) -> bool {
        let mut g = self.lock();
        match g.by_key.remove(key) {
            Some(e) => {
                g.by_google.remove(&e.google_id);
                g.dirty = true;
                true
            }
            None => false,
        }
    }

    /// Writes the store if dirty. Errors are logged and leave the store dirty for a retry.
    pub async fn save(&self) {
        let Some(path) = self.path.clone() else { return };
        let _guard = self.save_lock.lock().await;
        let snapshot = {
            let mut g = self.lock();
            if !g.dirty {
                return;
            }
            g.dirty = false;
            serde_json::to_vec_pretty(&g.by_key)
        };
        let result = match snapshot {
            Ok(bytes) => write_atomic(&path, &bytes).await,
            Err(e) => Err(std::io::Error::other(e)),
        };
        if let Err(e) = result {
            tracing::error!("[keystore] failed to save {}: {e}", path.display());
            self.lock().dirty = true;
        }
    }
}

pub fn generate_api_key() -> Option<String> {
    let mut buf = [0u8; 24];
    if getrandom::fill(&mut buf).is_err() {
        tracing::error!("[keystore] OS RNG unavailable; refusing to issue a key");
        return None;
    }
    Some(format!("sv_{}", hex(&buf)))
}

fn load_into(path: &Path, inner: &mut Inner) {
    let raw = match std::fs::read(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::error!("[keystore] cannot read {}: {e}", path.display());
            return;
        }
    };
    match serde_json::from_slice::<HashMap<String, ApiKeyEntry>>(&raw) {
        Ok(map) => {
            for (k, v) in map {
                inner.by_google.insert(v.google_id.clone(), k.clone());
                inner.by_key.insert(k, v);
            }
        }
        Err(e) => {
            // Keep the unreadable file for forensics instead of silently overwriting it.
            let backup = path.with_extension(format!("corrupt-{}", iso_now().replace(':', "")));
            tracing::error!("[keystore] {} is not valid ({e}); moved to {}", path.display(), backup.display());
            let _ = std::fs::rename(path, backup);
        }
    }
}

async fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut f = opts.open(&tmp).await?;
    f.write_all(bytes).await?;
    f.sync_all().await?;
    drop(f);
    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_path(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("sv-keystore-{tag}-{}-{}.json", std::process::id(), iso_now().replace(':', "")));
        p
    }

    #[test]
    fn create_is_idempotent_per_google_id() {
        let s = KeyStore::new(None);
        let (a, created) = s.create_or_get("g1", "a@x.io", "A", "").unwrap();
        assert!(created);
        assert!(a.api_key.starts_with("sv_") && a.api_key.len() == 3 + 48);
        let (b, created2) = s.create_or_get("g1", "other@x.io", "B", "").unwrap();
        assert!(!created2);
        assert_eq!(a.api_key, b.api_key);
        let (c, _) = s.create_or_get("g2", "c@x.io", "C", "").unwrap();
        assert_ne!(a.api_key, c.api_key);
    }

    #[test]
    fn validate_counts_and_rejects_garbage() {
        let s = KeyStore::new(None);
        let (e, _) = s.create_or_get("g1", "a@x.io", "A", "").unwrap();
        assert_eq!(s.validate(&e.api_key), Some(1));
        assert_eq!(s.validate(&e.api_key), Some(2));
        assert_eq!(s.validate("sv_nope"), None);
        assert_eq!(s.validate("nope"), None);
        assert_eq!(s.validate(""), None);
        assert_eq!(s.validate(&format!("sv_{}", "a".repeat(500))), None);
    }

    #[test]
    fn revoke_removes_both_indexes() {
        let s = KeyStore::new(None);
        let (e, _) = s.create_or_get("g1", "a@x.io", "A", "").unwrap();
        assert!(s.revoke(&e.api_key));
        assert!(!s.revoke(&e.api_key));
        assert_eq!(s.validate(&e.api_key), None);
        let (e2, created) = s.create_or_get("g1", "a@x.io", "A", "").unwrap();
        assert!(created);
        assert_ne!(e.api_key, e2.api_key);
    }

    #[tokio::test]
    async fn persists_and_reloads() {
        let p = tmp_path("persist");
        let s = KeyStore::new(Some(p.clone()));
        let (e, _) = s.create_or_get("g1", "a@x.io", "A", "pic").unwrap();
        s.validate(&e.api_key);
        s.save().await;
        let raw = std::fs::read_to_string(&p).unwrap();
        assert!(raw.contains("\"apiKey\""), "node-compatible camelCase format");
        let s2 = KeyStore::new(Some(p.clone()));
        assert_eq!(s2.len(), 1);
        assert_eq!(s2.validate(&e.api_key), Some(2));
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn corrupt_file_is_preserved_not_overwritten() {
        let p = tmp_path("corrupt");
        std::fs::write(&p, b"{not json").unwrap();
        let s = KeyStore::new(Some(p.clone()));
        assert!(s.is_empty());
        assert!(!p.exists(), "corrupt file moved aside");
        let dir = p.parent().unwrap();
        let stem = p.file_stem().unwrap().to_string_lossy().to_string();
        let mut found = false;
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with(&stem) && n.contains("corrupt-") {
                found = true;
                let _ = std::fs::remove_file(e.path());
            }
        }
        assert!(found);
    }
}
