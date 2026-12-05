use monarr_core::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct PartfileSlot {
    pub offset: u64,
    pub len: u32,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PartfileIndexDisk {
    next_offset: u64,
    slots: HashMap<String, PartfileSlot>,
}

#[derive(Debug, Default)]
struct TorrentPartfileState {
    next_offset: u64,
    slots: HashMap<(u32, usize), PartfileSlot>,
    loaded: bool,
}

/// Manages boundary-piece sparse `.parts` storage for `TransferFilePriority::DoNotDownload` files
/// so skipped files are NEVER created or preallocated on disk while boundary pieces remain 100% seedable.
#[derive(Debug)]
pub struct PartfileStore {
    resume_dir: PathBuf,
    torrents: Mutex<HashMap<String, TorrentPartfileState>>,
}

impl PartfileStore {
    pub fn new(resume_dir: PathBuf) -> Self {
        Self {
            resume_dir,
            torrents: Mutex::new(HashMap::new()),
        }
    }

    pub fn parts_dir(resume_dir: &Path) -> PathBuf {
        resume_dir.join("parts")
    }

    pub fn parts_file_path(resume_dir: &Path, info_hash: &str) -> PathBuf {
        Self::parts_dir(resume_dir).join(format!("{}.parts", info_hash.to_ascii_lowercase()))
    }

    pub fn index_file_path(resume_dir: &Path, info_hash: &str) -> PathBuf {
        Self::parts_dir(resume_dir).join(format!("{}.idx", info_hash.to_ascii_lowercase()))
    }

    fn ensure_loaded_locked(&self, key: &str, state: &mut TorrentPartfileState) -> Result<()> {
        if state.loaded {
            return Ok(());
        }
        let idx_path = Self::index_file_path(&self.resume_dir, key);
        if idx_path.exists() {
            let raw = std::fs::read_to_string(&idx_path)?;
            if let Ok(disk) = serde_json::from_str::<PartfileIndexDisk>(&raw) {
                state.next_offset = disk.next_offset;
                for (k, slot) in disk.slots {
                    if let Some((p_s, f_s)) = k.split_once(':') {
                        if let (Ok(p), Ok(f)) = (p_s.parse::<u32>(), f_s.parse::<usize>()) {
                            state.slots.insert((p, f), slot);
                        }
                    }
                }
            }
        }
        state.loaded = true;
        Ok(())
    }

    fn persist_index_locked(&self, key: &str, state: &TorrentPartfileState) -> Result<()> {
        let dir = Self::parts_dir(&self.resume_dir);
        std::fs::create_dir_all(&self.resume_dir)?;
        restrict_dir_perms(&self.resume_dir);
        std::fs::create_dir_all(&dir)?;
        restrict_dir_perms(&dir);

        let mut slots_map = HashMap::with_capacity(state.slots.len());
        for (&(p, f), &slot) in &state.slots {
            slots_map.insert(format!("{p}:{f}"), slot);
        }
        let disk = PartfileIndexDisk {
            next_offset: state.next_offset,
            slots: slots_map,
        };
        let bytes = serde_json::to_vec(&disk).map_err(|e| MonarrError::Internal(e.to_string()))?;
        let idx_path = Self::index_file_path(&self.resume_dir, key);
        let tmp = idx_path.with_extension("idx.tmp");
        std::fs::write(&tmp, bytes)?;
        restrict_file_perms(&tmp);
        std::fs::rename(&tmp, &idx_path)?;
        restrict_file_perms(&idx_path);
        Ok(())
    }

    /// Write a verified boundary slice belonging to a `DoNotDownload` file into `{hash}.parts`.
    pub fn write_slice(
        &self,
        info_hash: &str,
        piece_idx: u32,
        file_idx: usize,
        data: &[u8],
    ) -> Result<()> {
        let key = info_hash.to_ascii_lowercase();
        let mut guard = self
            .torrents
            .lock()
            .map_err(|_| MonarrError::Internal("partfile lock poisoned".into()))?;
        let state = guard.entry(key.clone()).or_default();
        self.ensure_loaded_locked(&key, state)?;

        let dir = Self::parts_dir(&self.resume_dir);
        std::fs::create_dir_all(&self.resume_dir)?;
        restrict_dir_perms(&self.resume_dir);
        std::fs::create_dir_all(&dir)?;
        restrict_dir_perms(&dir);

        let data_len = u32::try_from(data.len())
            .map_err(|_| MonarrError::Storage("partfile slice exceeds u32".into()))?;
        let slot = if let Some(&existing) = state.slots.get(&(piece_idx, file_idx)) {
            if existing.len == data_len {
                existing
            } else {
                let offset = state.next_offset;
                state.next_offset = state.next_offset.saturating_add(u64::from(data_len));
                let s = PartfileSlot {
                    offset,
                    len: data_len,
                };
                state.slots.insert((piece_idx, file_idx), s);
                s
            }
        } else {
            let offset = state.next_offset;
            state.next_offset = state.next_offset.saturating_add(u64::from(data_len));
            let s = PartfileSlot {
                offset,
                len: data_len,
            };
            state.slots.insert((piece_idx, file_idx), s);
            s
        };

        let parts_path = Self::parts_file_path(&self.resume_dir, &key);
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&parts_path)?;
        restrict_file_perms(&parts_path);
        file.seek(SeekFrom::Start(slot.offset))?;
        file.write_all(data)?;
        self.persist_index_locked(&key, state)?;
        Ok(())
    }

    /// Read a slice (or subrange inside that slice) from `{hash}.parts`.
    pub fn read_slice(
        &self,
        info_hash: &str,
        piece_idx: u32,
        file_idx: usize,
        offset_in_slice: usize,
        len: usize,
    ) -> Result<Option<Vec<u8>>> {
        let key = info_hash.to_ascii_lowercase();
        let mut guard = self
            .torrents
            .lock()
            .map_err(|_| MonarrError::Internal("partfile lock poisoned".into()))?;
        let state = guard.entry(key.clone()).or_default();
        self.ensure_loaded_locked(&key, state)?;

        let Some(&slot) = state.slots.get(&(piece_idx, file_idx)) else {
            return Ok(None);
        };
        if offset_in_slice.saturating_add(len) > slot.len as usize {
            return Err(MonarrError::Storage(
                "partfile slice read out of bounds".into(),
            ));
        }
        let parts_path = Self::parts_file_path(&self.resume_dir, &key);
        if !parts_path.exists() {
            return Ok(None);
        }
        let mut file = File::open(&parts_path)?;
        file.seek(SeekFrom::Start(
            slot.offset.saturating_add(offset_in_slice as u64),
        ))?;
        let mut buf = vec![0u8; len];
        file.read_exact(&mut buf)?;
        Ok(Some(buf))
    }

    pub fn has_slice(&self, info_hash: &str, piece_idx: u32, file_idx: usize) -> bool {
        let key = info_hash.to_ascii_lowercase();
        let Ok(mut guard) = self.torrents.lock() else {
            return false;
        };
        let state = guard.entry(key.clone()).or_default();
        if self.ensure_loaded_locked(&key, state).is_err() {
            return false;
        }
        state.slots.contains_key(&(piece_idx, file_idx))
    }

    pub fn delete_torrent(&self, info_hash: &str) {
        let key = info_hash.to_ascii_lowercase();
        if let Ok(mut guard) = self.torrents.lock() {
            guard.remove(&key);
        }
        let _ = std::fs::remove_file(Self::parts_file_path(&self.resume_dir, &key));
        let _ = std::fs::remove_file(Self::index_file_path(&self.resume_dir, &key));
    }
}

/// Verify `{resume_dir}/parts` uses `0o700` dir and `0o600` file permissions.
pub fn verify_partfile_permissions_0600(resume_dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let parts_dir = PartfileStore::parts_dir(resume_dir);
        if !parts_dir.exists() {
            return true;
        }
        let Ok(d_meta) = std::fs::metadata(&parts_dir) else {
            return false;
        };
        if d_meta.permissions().mode() & 0o077 != 0 {
            return false;
        }
        let Ok(rd) = std::fs::read_dir(&parts_dir) else {
            return false;
        };
        for entry in rd.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() && (meta.permissions().mode() & 0o177 != 0) {
                    return false;
                }
            }
        }
        true
    }
    #[cfg(not(unix))]
    {
        let _ = resume_dir;
        true
    }
}

fn restrict_dir_perms(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn restrict_file_perms(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn partfile_write_read_and_permissions_work() {
        let dir = tempdir().unwrap();
        let store = PartfileStore::new(dir.path().to_path_buf());
        let hash = "0123456789abcdef0123456789abcdef01234567";
        store
            .write_slice(hash, 3, 1, b"boundary-slice-bytes")
            .unwrap();

        let store2 = PartfileStore::new(dir.path().to_path_buf());
        let got = store2
            .read_slice(hash, 3, 1, 9, 5)
            .unwrap()
            .expect("slice present");
        assert_eq!(&got, b"slice");
        assert!(verify_partfile_permissions_0600(dir.path()));

        store2.delete_torrent(hash);
        assert!(!PartfileStore::parts_file_path(dir.path(), hash).exists());
    }
}
