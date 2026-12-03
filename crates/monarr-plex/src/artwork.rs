use crate::client::PlexClient;
use chrono::Utc;
use monarr_core::{MonarrError, Result};
use ring::hmac;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use tokio::sync::{Notify, Semaphore};

const MAX_CACHE_ENTRY_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_TTL_SECS: i64 = 86_400;

#[derive(Clone)]
pub struct ArtworkCache {
    dir: PathBuf,
    max_bytes: u64,
    hmac_key: hmac::Key,
    fetch_sem: Arc<Semaphore>,
    in_flight: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
}

impl ArtworkCache {
    pub fn new(dir: PathBuf, max_mb: u64, hmac_secret: &[u8]) -> Result<Self> {
        std::fs::create_dir_all(&dir).map_err(|e| {
            MonarrError::Storage(format!(
                "failed to create artwork cache dir '{}': {e}",
                dir.display()
            ))
        })?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, hmac_secret);
        Ok(Self {
            dir,
            max_bytes: max_mb.max(4) * 1024 * 1024,
            hmac_key: key,
            fetch_sem: Arc::new(Semaphore::new(4)),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn sign_url(&self, item_id: &str) -> String {
        // Round expiry up to next hour boundary so browser cache hits across page reloads.
        let now = Utc::now().timestamp();
        let exp = ((now + DEFAULT_TTL_SECS) / 3600 + 1) * 3600;
        self.sign_url_with_exp(item_id, exp)
    }

    pub fn sign_url_with_exp(&self, item_id: &str, exp: i64) -> String {
        let msg = format!("{item_id}:{exp}");
        let tag = hmac::sign(&self.hmac_key, msg.as_bytes());
        let sig = hex::encode(tag.as_ref());
        let enc_id =
            percent_encoding::utf8_percent_encode(item_id, percent_encoding::NON_ALPHANUMERIC);
        format!("/api/v1/artwork/{enc_id}?exp={exp}&sig={sig}")
    }

    pub fn verify_sig(&self, item_id: &str, exp: i64, sig_hex: &str) -> bool {
        if Utc::now().timestamp() > exp {
            return false;
        }
        let Ok(sig_bytes) = hex::decode(sig_hex.trim()) else {
            return false;
        };
        let msg = format!("{item_id}:{exp}");
        hmac::verify(&self.hmac_key, msg.as_bytes(), &sig_bytes).is_ok()
    }

    fn cache_paths_for(&self, cache_key: &str) -> (PathBuf, PathBuf) {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(cache_key.as_bytes());
        let h = hex::encode(hasher.finalize());
        let data_path = self.dir.join(format!("{h}.img"));
        let meta_path = self.dir.join(format!("{h}.ct"));
        (data_path, meta_path)
    }

    pub fn read_cached(&self, cache_key: &str) -> Option<(Vec<u8>, String)> {
        let (data_path, meta_path) = self.cache_paths_for(cache_key);
        let bytes = std::fs::read(&data_path).ok()?;
        let ct = std::fs::read_to_string(&meta_path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "image/jpeg".to_string());
        Some((bytes, ct))
    }

    pub fn write_cached(&self, cache_key: &str, bytes: &[u8], content_type: &str) -> Result<()> {
        if bytes.len() > MAX_CACHE_ENTRY_BYTES {
            return Err(MonarrError::Parse("artwork exceeds cache limit".into()));
        }
        let (data_path, meta_path) = self.cache_paths_for(cache_key);
        let tmp_data = self.dir.join(format!(".tmp-{}.img", uuid::Uuid::new_v4()));
        let tmp_meta = self.dir.join(format!(".tmp-{}.ct", uuid::Uuid::new_v4()));
        std::fs::write(&tmp_data, bytes)?;
        std::fs::write(&tmp_meta, content_type.as_bytes())?;
        std::fs::rename(&tmp_data, &data_path)?;
        std::fs::rename(&tmp_meta, &meta_path)?;
        let _ = self.prune_if_over_quota();
        Ok(())
    }

    pub fn prune_if_over_quota(&self) -> Result<usize> {
        let entries = std::fs::read_dir(&self.dir)?;
        let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total_bytes: u64 = 0;

        for ent in entries.flatten() {
            let path = ent.path();
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if ext != "img" {
                continue;
            }
            if let Ok(meta) = ent.metadata() {
                let sz = meta.len();
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                total_bytes = total_bytes.saturating_add(sz);
                files.push((path, sz, mtime));
            }
        }

        if total_bytes <= self.max_bytes {
            return Ok(0);
        }

        // Oldest mtime first (LRU approximation without extra index DB).
        files.sort_by_key(|(_, _, mtime)| *mtime);
        let mut removed = 0usize;
        for (img_path, sz, _) in files {
            if total_bytes <= self.max_bytes {
                break;
            }
            let ct_path = img_path.with_extension("ct");
            let _ = std::fs::remove_file(&img_path);
            let _ = std::fs::remove_file(&ct_path);
            total_bytes = total_bytes.saturating_sub(sz);
            removed += 1;
        }
        Ok(removed)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Fetch from cache or Plex transcoder with single-flight request coalescing.
    pub async fn get_or_fetch_plex_thumb(
        &self,
        client: &PlexClient,
        cache_key: &str,
        thumb_path: &str,
    ) -> Result<(Vec<u8>, String)> {
        if let Some(hit) = self.read_cached(cache_key) {
            return Ok(hit);
        }

        loop {
            let (notify, is_leader) = {
                let mut guard = self.in_flight.lock().expect("artwork inflight lock");
                if let Some(existing) = guard.get(cache_key) {
                    (existing.clone(), false)
                } else {
                    let n = Arc::new(Notify::new());
                    guard.insert(cache_key.to_string(), n.clone());
                    (n, true)
                }
            };

            if !is_leader {
                notify.notified().await;
                if let Some(hit) = self.read_cached(cache_key) {
                    return Ok(hit);
                }
                continue;
            }

            let res = async {
                let _permit = self
                    .fetch_sem
                    .acquire()
                    .await
                    .map_err(|_| MonarrError::Internal("artwork semaphore closed".into()))?;
                let (bytes, ct) = client.fetch_transcoded_artwork(thumb_path, 342, 513).await?;
                let _ = self.write_cached(cache_key, &bytes, &ct);
                Ok((bytes, ct))
            }
            .await;

            {
                let mut guard = self.in_flight.lock().expect("artwork inflight lock");
                guard.remove(cache_key);
            }
            notify.notify_waiters();
            return res;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn prunes_oldest_entries_when_over_quota() {
        let dir = tempdir().unwrap();
        let mut cache = ArtworkCache::new(dir.path().to_path_buf(), 4, b"secret-key").unwrap();
        cache.max_bytes = 200;

        cache.write_cached("k1", &vec![1u8; 100], "image/jpeg").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        cache.write_cached("k2", &vec![2u8; 100], "image/jpeg").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        cache.write_cached("k3", &vec![3u8; 100], "image/jpeg").unwrap();

        assert!(cache.read_cached("k1").is_none());
        assert!(cache.read_cached("k2").is_some());
        assert!(cache.read_cached("k3").is_some());
    }
}
