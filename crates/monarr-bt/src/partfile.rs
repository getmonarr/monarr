use monarr_core::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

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
    write_file: Option<Arc<File>>,
    read_file: Option<Arc<File>>,
    dirty: bool,
    dirty_writes: usize,
    last_flush: Option<Instant>,
}

/// Legacy boundary storage remains readable for incumbent seeders. Production
/// clients cannot create or extend it, even through the low-level writer API.
/// Unit tests can construct pre-upgrade fixtures with the original serializer.
#[derive(Debug)]
pub struct PartfileStore {
    resume_dir: PathBuf,
    torrents: RwLock<HashMap<String, Arc<Mutex<TorrentPartfileState>>>>,
    #[cfg(test)]
    index_flush_batch: usize,
    #[cfg(test)]
    index_flush_interval: Duration,
}

impl Drop for PartfileStore {
    fn drop(&mut self) {
        let _ = self.flush_all();
    }
}

fn read_exact_at_file(file: &File, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset)
    }
    #[cfg(not(unix))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut cloned = file.try_clone()?;
        cloned.seek(SeekFrom::Start(offset))?;
        cloned.read_exact(buf)
    }
}

#[cfg(test)]
fn write_all_at_file(file: &File, offset: u64, buf: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_all_at(buf, offset)
    }
    #[cfg(not(unix))]
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut cloned = file.try_clone()?;
        cloned.seek(SeekFrom::Start(offset))?;
        cloned.write_all(buf)
    }
}

#[cfg(test)]
fn open_parts_file_rw(parts_path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let file = opts.open(parts_path)?;
    restrict_file_perms(parts_path);
    Ok(file)
}

fn open_parts_file_ro(parts_path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    opts.open(parts_path)
}

impl PartfileStore {
    /// Open a read-only legacy store. The files are opened lazily.
    pub fn new(resume_dir: PathBuf) -> Self {
        Self::with_index_coalescing(resume_dir, 1, Duration::ZERO)
    }

    /// Retained for compatibility. Only legacy test fixtures use flush settings.
    pub fn with_index_coalescing(
        resume_dir: PathBuf,
        max_dirty_writes: usize,
        flush_interval: Duration,
    ) -> Self {
        #[cfg(not(test))]
        let _ = (max_dirty_writes, flush_interval);
        Self {
            resume_dir,
            torrents: RwLock::new(HashMap::new()),
            #[cfg(test)]
            index_flush_batch: max_dirty_writes.max(1),
            #[cfg(test)]
            index_flush_interval: flush_interval,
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

    fn torrent_lock(&self, key: &str) -> Result<Arc<Mutex<TorrentPartfileState>>> {
        if let Ok(read_map) = self.torrents.read() {
            if let Some(lock) = read_map.get(key) {
                return Ok(Arc::clone(lock));
            }
        }
        let mut write_map = self
            .torrents
            .write()
            .map_err(|_| MonarrError::Internal("partfile map lock poisoned".into()))?;
        let entry = write_map
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(TorrentPartfileState::default())));
        Ok(Arc::clone(entry))
    }

    fn ensure_loaded_locked(&self, key: &str, state: &mut TorrentPartfileState) -> Result<()> {
        if state.loaded {
            return Ok(());
        }
        let idx_path = Self::index_file_path(&self.resume_dir, key);
        if idx_path.try_exists()? {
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
        } else if Self::parts_file_path(&self.resume_dir, key).try_exists()? {
            return Err(MonarrError::Parse(
                "missing index for existing legacy partfile".into(),
            ));
        }
        state.loaded = true;
        Ok(())
    }

    fn persist_index_snapshot_locked(
        &self,
        key: &str,
        next_offset: u64,
        existing_slots: &HashMap<(u32, usize), PartfileSlot>,
        pending_updates: &[((u32, usize), PartfileSlot)],
    ) -> Result<()> {
        let dir = Self::parts_dir(&self.resume_dir);
        crate::resume::create_dir_all_0700(&self.resume_dir)?;
        crate::resume::create_dir_all_0700(&dir)?;

        let mut slots_map = HashMap::with_capacity(existing_slots.len() + pending_updates.len());
        for (&(p, f), &slot) in existing_slots {
            slots_map.insert(format!("{p}:{f}"), slot);
        }
        for &((up, uf), u_slot) in pending_updates {
            slots_map.insert(format!("{up}:{uf}"), u_slot);
        }

        let disk = PartfileIndexDisk {
            next_offset,
            slots: slots_map,
        };
        let bytes = serde_json::to_vec(&disk).map_err(|e| MonarrError::Internal(e.to_string()))?;
        let idx_path = Self::index_file_path(&self.resume_dir, key);
        crate::resume::write_file_atomic_0600_with_sync(&idx_path, &bytes, true)?;
        Ok(())
    }

    #[cfg(test)]
    fn ensure_write_file_locked(
        &self,
        key: &str,
        state: &mut TorrentPartfileState,
    ) -> Result<Arc<File>> {
        if let Some(ref f) = state.write_file {
            return Ok(Arc::clone(f));
        }
        let dir = Self::parts_dir(&self.resume_dir);
        crate::resume::create_dir_all_0700(&self.resume_dir)?;
        crate::resume::create_dir_all_0700(&dir)?;
        let parts_path = Self::parts_file_path(&self.resume_dir, key);
        let file = Arc::new(open_parts_file_rw(&parts_path)?);
        state.write_file = Some(Arc::clone(&file));
        state.read_file = Some(Arc::clone(&file));
        Ok(file)
    }

    #[cfg(test)]
    fn should_flush_index(
        &self,
        state: &TorrentPartfileState,
        pending_dirty_writes: usize,
    ) -> bool {
        if self.index_flush_batch <= 1 {
            return true;
        }
        if pending_dirty_writes >= self.index_flush_batch {
            return true;
        }
        if !self.index_flush_interval.is_zero() {
            if let Some(last) = state.last_flush {
                if last.elapsed() >= self.index_flush_interval {
                    return true;
                }
            }
        }
        false
    }

    pub(crate) fn contains_file(&self, info_hash: &str, file_idx: usize) -> Result<bool> {
        let key = crate::resume::validate_info_hash_hex(info_hash)?;
        let lock = self.torrent_lock(&key)?;
        let mut state = lock
            .lock()
            .map_err(|_| MonarrError::Internal("partfile torrent lock poisoned".into()))?;
        self.ensure_loaded_locked(&key, &mut state)?;
        Ok(state.slots.keys().any(|(_, f)| *f == file_idx))
    }

    #[cfg(not(test))]
    pub fn write_slice(
        &self,
        _info_hash: &str,
        _piece_idx: u32,
        _file_idx: usize,
        _data: &[u8],
    ) -> Result<()> {
        Err(MonarrError::Policy("legacy partfiles are read-only".into()))
    }

    #[cfg(not(test))]
    pub fn write_slices_batch(
        &self,
        _info_hash: &str,
        _slices: &[(u32, usize, &[u8])],
    ) -> Result<()> {
        Err(MonarrError::Policy("legacy partfiles are read-only".into()))
    }

    /// Write a verified boundary slice belonging to a `DoNotDownload` file into `{hash}.parts`.
    #[cfg(test)]
    pub fn write_slice(
        &self,
        info_hash: &str,
        piece_idx: u32,
        file_idx: usize,
        data: &[u8],
    ) -> Result<()> {
        let key = crate::resume::validate_info_hash_hex(info_hash)?;
        let lock = self.torrent_lock(&key)?;
        let mut state = lock
            .lock()
            .map_err(|_| MonarrError::Internal("partfile torrent lock poisoned".into()))?;
        self.ensure_loaded_locked(&key, &mut state)?;

        let data_len = u32::try_from(data.len())
            .map_err(|_| MonarrError::Storage("partfile slice exceeds u32".into()))?;
        // Compute target slot & next_offset without mutating in-memory state until disk writes succeed.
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

        let file = self.ensure_write_file_locked(&key, &mut state)?;
        write_all_at_file(&file, slot.offset, data)?;

        let next_dirty_writes = state.dirty_writes.saturating_add(1);
        if self.should_flush_index(&state, next_dirty_writes) {
            file.sync_data()?;
            self.persist_index_snapshot_locked(
                &key,
                next_offset,
                &state.slots,
                &[((piece_idx, file_idx), slot)],
            )?;
            state.next_offset = next_offset;
            state.slots.insert((piece_idx, file_idx), slot);
            state.dirty = false;
            state.dirty_writes = 0;
            state.last_flush = Some(Instant::now());
        } else {
            state.next_offset = next_offset;
            state.slots.insert((piece_idx, file_idx), slot);
            state.dirty = true;
            state.dirty_writes = next_dirty_writes;
            if state.last_flush.is_none() {
                state.last_flush = Some(Instant::now());
            }
        }
        Ok(())
    }

    /// Write multiple verified boundary slices for a single torrent with positional I/O,
    /// a single `sync_data()`, and one atomic `.idx` snapshot rewrite.
    #[cfg(test)]
    pub fn write_slices_batch(
        &self,
        info_hash: &str,
        slices: &[(u32, usize, &[u8])],
    ) -> Result<()> {
        if slices.is_empty() {
            return Ok(());
        }
        let key = crate::resume::validate_info_hash_hex(info_hash)?;
        let lock = self.torrent_lock(&key)?;
        let mut state = lock
            .lock()
            .map_err(|_| MonarrError::Internal("partfile torrent lock poisoned".into()))?;
        self.ensure_loaded_locked(&key, &mut state)?;

        let mut planned_next_offset = state.next_offset;
        let mut planned: Vec<((u32, usize), PartfileSlot, &[u8])> =
            Vec::with_capacity(slices.len());
        let mut planned_lookup: HashMap<(u32, usize), PartfileSlot> = HashMap::new();

        for &(piece_idx, file_idx, data) in slices {
            let data_len = u32::try_from(data.len())
                .map_err(|_| MonarrError::Storage("partfile slice exceeds u32".into()))?;
            let existing = planned_lookup
                .get(&(piece_idx, file_idx))
                .copied()
                .or_else(|| state.slots.get(&(piece_idx, file_idx)).copied());
            let slot = if let Some(ex) = existing {
                if ex.len == data_len {
                    ex
                } else {
                    let offset = planned_next_offset;
                    planned_next_offset = planned_next_offset
                        .checked_add(u64::from(data_len))
                        .ok_or_else(|| MonarrError::Storage("partfile offset overflow".into()))?;
                    PartfileSlot {
                        offset,
                        len: data_len,
                    }
                }
            } else {
                let offset = planned_next_offset;
                planned_next_offset = planned_next_offset
                    .checked_add(u64::from(data_len))
                    .ok_or_else(|| MonarrError::Storage("partfile offset overflow".into()))?;
                PartfileSlot {
                    offset,
                    len: data_len,
                }
            };
            planned_lookup.insert((piece_idx, file_idx), slot);
            planned.push(((piece_idx, file_idx), slot, data));
        }

        let file = self.ensure_write_file_locked(&key, &mut state)?;
        for &(_, slot, data) in &planned {
            write_all_at_file(&file, slot.offset, data)?;
        }
        file.sync_data()?;

        let updates: Vec<((u32, usize), PartfileSlot)> =
            planned.iter().map(|&(k, s, _)| (k, s)).collect();
        self.persist_index_snapshot_locked(&key, planned_next_offset, &state.slots, &updates)?;

        state.next_offset = planned_next_offset;
        for (k, s) in updates {
            state.slots.insert(k, s);
        }
        state.dirty = false;
        state.dirty_writes = 0;
        state.last_flush = Some(Instant::now());
        Ok(())
    }

    /// Flush any coalesced/dirty `.parts` + `.idx` state for a single torrent to disk.
    pub fn flush_torrent(&self, info_hash: &str) -> Result<()> {
        let key = crate::resume::validate_info_hash_hex(info_hash)?;
        let maybe_lock = self.torrents.read().ok().and_then(|m| m.get(&key).cloned());
        let Some(lock) = maybe_lock else {
            return Ok(());
        };
        let mut state = lock
            .lock()
            .map_err(|_| MonarrError::Internal("partfile torrent lock poisoned".into()))?;
        if !state.dirty {
            return Ok(());
        }
        if let Some(ref file) = state.write_file {
            file.sync_data()?;
        }
        self.persist_index_snapshot_locked(&key, state.next_offset, &state.slots, &[])?;
        state.dirty = false;
        state.dirty_writes = 0;
        state.last_flush = Some(Instant::now());
        Ok(())
    }

    /// Flush all dirty coalesced torrent partfile indices to disk.
    pub fn flush_all(&self) -> Result<()> {
        let snapshot: Vec<(String, Arc<Mutex<TorrentPartfileState>>)> = match self.torrents.read() {
            Ok(m) => m.iter().map(|(k, v)| (k.clone(), Arc::clone(v))).collect(),
            Err(_) => return Err(MonarrError::Internal("partfile map lock poisoned".into())),
        };
        for (key, lock) in snapshot {
            let Ok(mut state) = lock.lock() else {
                continue;
            };
            if !state.dirty {
                continue;
            }
            if let Some(ref file) = state.write_file {
                file.sync_data()?;
            }
            self.persist_index_snapshot_locked(&key, state.next_offset, &state.slots, &[])?;
            state.dirty = false;
            state.dirty_writes = 0;
            state.last_flush = Some(Instant::now());
        }
        Ok(())
    }

    /// Read a slice (or subrange inside that slice) from `{hash}.parts` using lock-free positional I/O.
    pub fn read_slice(
        &self,
        info_hash: &str,
        piece_idx: u32,
        file_idx: usize,
        offset_in_slice: usize,
        len: usize,
    ) -> Result<Option<Vec<u8>>> {
        let Some((file, offset)) =
            self.slice_reader(info_hash, piece_idx, file_idx, offset_in_slice, len)?
        else {
            return Ok(None);
        };
        let mut buf = vec![0u8; len];
        read_exact_at_file(&file, offset, &mut buf)?;
        Ok(Some(buf))
    }

    /// Read directly into the upload or recheck buffer. A missing slot leaves it untouched.
    pub(crate) fn read_slice_into(
        &self,
        info_hash: &str,
        piece_idx: u32,
        file_idx: usize,
        offset_in_slice: usize,
        out: &mut [u8],
    ) -> Result<bool> {
        let Some((file, offset)) =
            self.slice_reader(info_hash, piece_idx, file_idx, offset_in_slice, out.len())?
        else {
            return Ok(false);
        };
        read_exact_at_file(&file, offset, out)?;
        Ok(true)
    }

    // Validate before allocating or reading. Release the torrent lock before positional I/O.
    pub(crate) fn slice_reader(
        &self,
        info_hash: &str,
        piece_idx: u32,
        file_idx: usize,
        offset_in_slice: usize,
        len: usize,
    ) -> Result<Option<(Arc<File>, u64)>> {
        let key = crate::resume::validate_info_hash_hex(info_hash)?;
        let lock = self.torrent_lock(&key)?;
        let (slot, file) = {
            let mut state = lock
                .lock()
                .map_err(|_| MonarrError::Internal("partfile torrent lock poisoned".into()))?;
            self.ensure_loaded_locked(&key, &mut state)?;
            let Some(&slot) = state.slots.get(&(piece_idx, file_idx)) else {
                return Ok(None);
            };
            if offset_in_slice
                .checked_add(len)
                .is_none_or(|end| end > slot.len as usize)
            {
                return Err(MonarrError::Storage(
                    "partfile slice read out of bounds".into(),
                ));
            }
            let file = if let Some(ref f) = state.read_file {
                Arc::clone(f)
            } else {
                let parts_path = Self::parts_file_path(&self.resume_dir, &key);
                if !parts_path.exists() {
                    return Ok(None);
                }
                let f = Arc::new(open_parts_file_ro(&parts_path)?);
                state.read_file = Some(Arc::clone(&f));
                f
            };
            (slot, file)
        };
        Ok(Some((file, slot.offset + offset_in_slice as u64)))
    }

    pub fn has_slice(&self, info_hash: &str, piece_idx: u32, file_idx: usize) -> bool {
        let Ok(key) = crate::resume::validate_info_hash_hex(info_hash) else {
            return false;
        };
        let Ok(lock) = self.torrent_lock(&key) else {
            return false;
        };
        let Ok(mut state) = lock.lock() else {
            return false;
        };
        if self.ensure_loaded_locked(&key, &mut state).is_err() {
            return false;
        }
        state.slots.contains_key(&(piece_idx, file_idx))
    }

    pub fn delete_torrent(&self, info_hash: &str) {
        let Ok(key) = crate::resume::validate_info_hash_hex(info_hash) else {
            return;
        };
        let removed = self.torrents.write().ok().and_then(|mut g| g.remove(&key));
        if let Some(lock) = removed {
            if let Ok(mut st) = lock.lock() {
                st.write_file = None;
                st.read_file = None;
                st.dirty = false;
                st.slots.clear();
            }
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

#[cfg(test)]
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

    #[test]
    fn per_hash_sharded_partfile_handles_concurrent_torrents_and_coalesced_flushes() {
        let dir = tempdir().unwrap();
        let store = Arc::new(PartfileStore::with_index_coalescing(
            dir.path().to_path_buf(),
            4,
            Duration::from_secs(60),
        ));

        // 16 distinct torrents written and read concurrently across 16 threads.
        let handles: Vec<_> = (0..16usize)
            .map(|tid| {
                let st = Arc::clone(&store);
                std::thread::spawn(move || {
                    let hash = format!("{tid:040x}");
                    for p in 0..8u32 {
                        let payload = vec![(tid as u8).wrapping_mul(17).wrapping_add(p as u8); 256];
                        st.write_slice(&hash, p, 1, &payload).unwrap();
                    }
                    // Concurrent positional subrange read before explicit flush.
                    for p in 0..8u32 {
                        let expected_byte = (tid as u8).wrapping_mul(17).wrapping_add(p as u8);
                        let got = st.read_slice(&hash, p, 1, 64, 128).unwrap().unwrap();
                        assert_eq!(got.len(), 128);
                        assert!(got.iter().all(|&b| b == expected_byte));
                    }
                    // Also exercise single-sync batch API on piece 100..103.
                    let b1 = vec![0xAAu8; 64];
                    let b2 = vec![0xBBu8; 96];
                    st.write_slices_batch(&hash, &[(100, 2, &b1), (101, 2, &b2)])
                        .unwrap();
                    st.flush_torrent(&hash).unwrap();
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }
        store.flush_all().unwrap();

        // Reload with a fresh PartfileStore and verify all 16 torrents persisted cleanly.
        let reloaded = PartfileStore::new(dir.path().to_path_buf());
        for tid in 0..16usize {
            let hash = format!("{tid:040x}");
            for p in 0..8u32 {
                let expected_byte = (tid as u8).wrapping_mul(17).wrapping_add(p as u8);
                let got = reloaded.read_slice(&hash, p, 1, 0, 256).unwrap().unwrap();
                assert!(got.iter().all(|&b| b == expected_byte));
            }
            assert_eq!(
                reloaded.read_slice(&hash, 100, 2, 0, 64).unwrap().unwrap(),
                vec![0xAAu8; 64]
            );
            assert_eq!(
                reloaded.read_slice(&hash, 101, 2, 0, 96).unwrap().unwrap(),
                vec![0xBBu8; 96]
            );
        }
        assert!(verify_partfile_permissions_0600(dir.path()));
    }
}
