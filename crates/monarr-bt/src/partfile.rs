use monarr_core::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::OpenOptions;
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
            let raw = std::fs::read(&idx_path)?;
            let disk = serde_json::from_slice::<PartfileIndexDisk>(&raw).map_err(|e| {
                MonarrError::Parse(format!(
                    "corrupt partfile index '{}': {e}",
                    idx_path.display()
                ))
            })?;
            let mut parsed_slots = HashMap::with_capacity(disk.slots.len());
            for (k, slot) in disk.slots {
                let Some((p_s, f_s)) = k.split_once(':') else {
                    return Err(MonarrError::Parse(format!(
                        "corrupt partfile index '{}': malformed slot key '{k}'",
                        idx_path.display()
                    )));
                };
                let (Ok(p), Ok(f)) = (p_s.parse::<u32>(), f_s.parse::<usize>()) else {
                    return Err(MonarrError::Parse(format!(
                        "corrupt partfile index '{}': invalid slot indices '{k}'",
                        idx_path.display()
                    )));
                };
                let Some(end) = slot.offset.checked_add(u64::from(slot.len)) else {
                    return Err(MonarrError::Parse(format!(
                        "corrupt partfile index '{}': slot '{k}' offset overflow",
                        idx_path.display()
                    )));
                };
                if end > disk.next_offset {
                    return Err(MonarrError::Parse(format!(
                        "corrupt partfile index '{}': slot '{k}' end {end} exceeds next_offset {}",
                        idx_path.display(),
                        disk.next_offset
                    )));
                }
                parsed_slots.insert((p, f), slot);
            }
            state.next_offset = disk.next_offset;
            state.slots = parsed_slots;
        }
        state.loaded = true;
        Ok(())
    }

    fn persist_index_snapshot_locked(
        &self,
        key: &str,
        next_offset: u64,
        existing_slots: &HashMap<(u32, usize), PartfileSlot>,
        pending_update: ((u32, usize), PartfileSlot),
    ) -> Result<()> {
        let dir = Self::parts_dir(&self.resume_dir);
        crate::resume::create_dir_all_0700(&self.resume_dir)?;
        crate::resume::create_dir_all_0700(&dir)?;

        let mut slots_map = HashMap::with_capacity(existing_slots.len() + 1);
        for (&(p, f), &slot) in existing_slots {
            slots_map.insert(format!("{p}:{f}"), slot);
        }
        let ((up, uf), u_slot) = pending_update;
        slots_map.insert(format!("{up}:{uf}"), u_slot);

        let disk = PartfileIndexDisk {
            next_offset,
            slots: slots_map,
        };
        let bytes = serde_json::to_vec(&disk).map_err(|e| MonarrError::Internal(e.to_string()))?;
        let idx_path = Self::index_file_path(&self.resume_dir, key);
        crate::resume::write_file_atomic_0600_with_sync(&idx_path, &bytes, true)?;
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
        let key = crate::resume::validate_info_hash_hex(info_hash)?;
        let mut guard = self
            .torrents
            .lock()
            .map_err(|_| MonarrError::Internal("partfile lock poisoned".into()))?;
        let state = guard.entry(key.clone()).or_default();
        self.ensure_loaded_locked(&key, state)?;

        let dir = Self::parts_dir(&self.resume_dir);
        crate::resume::create_dir_all_0700(&self.resume_dir)?;
        crate::resume::create_dir_all_0700(&dir)?;

        let data_len = u32::try_from(data.len())
            .map_err(|_| MonarrError::Storage("partfile slice exceeds u32".into()))?;
        // Compute target slot & next_offset without mutating in-memory state until disk writes + sync succeed.
        let (slot, next_offset) = if let Some(&existing) = state.slots.get(&(piece_idx, file_idx)) {
            if existing.len == data_len {
                (existing, state.next_offset)
            } else {
                let offset = state.next_offset;
                let next = state
                    .next_offset
                    .checked_add(u64::from(data_len))
                    .ok_or_else(|| MonarrError::Storage("partfile offset overflow".into()))?;
                (
                    PartfileSlot {
                        offset,
                        len: data_len,
                    },
                    next,
                )
            }
        } else {
            let offset = state.next_offset;
            let next = state
                .next_offset
                .checked_add(u64::from(data_len))
                .ok_or_else(|| MonarrError::Storage("partfile offset overflow".into()))?;
            (
                PartfileSlot {
                    offset,
                    len: data_len,
                },
                next,
            )
        };

        let parts_path = Self::parts_file_path(&self.resume_dir, &key);
        let mut opts = OpenOptions::new();
        opts.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
            opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        let mut file = opts.open(&parts_path)?;
        restrict_file_perms(&parts_path);
        file.seek(SeekFrom::Start(slot.offset))?;
        file.write_all(data)?;
        file.sync_data()?;
        drop(file);

        self.persist_index_snapshot_locked(
            &key,
            next_offset,
            &state.slots,
            ((piece_idx, file_idx), slot),
        )?;

        state.next_offset = next_offset;
        state.slots.insert((piece_idx, file_idx), slot);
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
        let key = crate::resume::validate_info_hash_hex(info_hash)?;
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
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        let mut file = opts.open(&parts_path)?;
        file.seek(SeekFrom::Start(
            slot.offset.saturating_add(offset_in_slice as u64),
        ))?;
        let mut buf = vec![0u8; len];
        file.read_exact(&mut buf)?;
        Ok(Some(buf))
    }

    pub fn has_slice(&self, info_hash: &str, piece_idx: u32, file_idx: usize) -> bool {
        let Ok(key) = crate::resume::validate_info_hash_hex(info_hash) else {
            return false;
        };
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
        let Ok(key) = crate::resume::validate_info_hash_hex(info_hash) else {
            return;
        };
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

    #[test]
    fn corrupt_partfile_index_fails_loud_instead_of_silently_resetting() {
        let dir = tempdir().unwrap();
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let store = PartfileStore::new(dir.path().to_path_buf());
        store.write_slice(hash, 1, 0, b"valid-boundary").unwrap();

        // Corrupt the .idx file to truncated/invalid JSON.
        let idx_path = PartfileStore::index_file_path(dir.path(), hash);
        std::fs::write(&idx_path, b"{truncated").unwrap();

        let fresh = PartfileStore::new(dir.path().to_path_buf());
        let read_err = fresh.read_slice(hash, 1, 0, 0, 5).unwrap_err();
        assert!(
            read_err.to_string().contains("corrupt partfile index"),
            "expected loud corrupt index error, got: {read_err}"
        );
        // Repeated calls must STILL fail loud (state.loaded must remain false).
        assert!(fresh.write_slice(hash, 2, 0, b"new-slice").is_err());
        assert!(!fresh.has_slice(hash, 1, 0));

        // Slot claiming offset + len > next_offset must also fail loud.
        std::fs::write(
            &idx_path,
            br#"{"next_offset":4,"slots":{"1:0":{"offset":0,"len":16}}}"#,
        )
        .unwrap();
        let fresh2 = PartfileStore::new(dir.path().to_path_buf());
        assert!(fresh2.read_slice(hash, 1, 0, 0, 4).is_err());
    }

    #[test]
    fn partfile_rejects_info_hash_path_traversal() {
        let dir = tempdir().unwrap();
        let store = PartfileStore::new(dir.path().to_path_buf());
        for bad in ["../../etc/passwd", "../evil", "", "not-a-hex-hash"] {
            assert!(
                store.write_slice(bad, 0, 0, b"data").is_err(),
                "write_slice must reject '{bad}'"
            );
            assert!(
                store.read_slice(bad, 0, 0, 0, 4).is_err(),
                "read_slice must reject '{bad}'"
            );
            assert!(!store.has_slice(bad, 0, 0));
            store.delete_torrent(bad);
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_partfile_write_does_not_mutate_in_memory_slots_or_offset() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let hash = "fedcba9876543210fedcba9876543210fedcba98";
        let parts_dir = PartfileStore::parts_dir(dir.path());
        std::fs::create_dir_all(&parts_dir).unwrap();
        std::fs::set_permissions(&parts_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let store = PartfileStore::new(dir.path().to_path_buf());
        let res = store.write_slice(hash, 0, 0, b"should-fail-on-ro-dir");

        // Restore permissions before assertions so tempdir always cleans up.
        let _ = std::fs::set_permissions(&parts_dir, std::fs::Permissions::from_mode(0o700));

        if res.is_err() {
            assert!(
                !store.has_slice(hash, 0, 0),
                "failed write must not commit slot into memory"
            );
            // Subsequent write on writable dir must start cleanly at offset 0.
            store.write_slice(hash, 0, 0, b"clean-bytes").unwrap();
            let got = store.read_slice(hash, 0, 0, 0, 11).unwrap().unwrap();
            assert_eq!(&got, b"clean-bytes");
            let idx_raw =
                std::fs::read_to_string(PartfileStore::index_file_path(dir.path(), hash)).unwrap();
            let idx: PartfileIndexDisk = serde_json::from_str(&idx_raw).unwrap();
            assert_eq!(idx.next_offset, 11);
            assert_eq!(idx.slots["0:0"].offset, 0);
        }
    }
}
