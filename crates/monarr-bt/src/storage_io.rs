use crate::merkle::{compute_piece_merkle_root, compute_single_piece_file_merkle_root};
use crate::metainfo::{TorrentMetainfo, TorrentVersion};
use crate::partfile::PartfileStore;
use crate::telemetry::BtTelemetryCounters;
use crate::wire::BLOCK_SIZE;
use bytes::Bytes;
use monarr_core::{MonarrError, Result, TransferContentLayout, TransferFilePriority};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const DEFAULT_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_OPEN_FILES: usize = 192;
const WRITE_QUEUE_MAX_BYTES: usize = 96 * 1024 * 1024;
const WRITE_WORKERS: usize = 8;
const READ_AHEAD_BYTES: usize = 256 * 1024;

/// Returns `true` when `err` represents a piece that failed hash verification: bytes a peer
/// sent that do not match the torrent (as opposed to a local disk error or a defect in the
/// torrent itself).
pub fn is_hash_mismatch_error(err: &MonarrError) -> bool {
    matches!(
        err,
        MonarrError::Transfer { backend, message }
            if backend == "native_bt"
                && (message.starts_with("SHA-1 mismatch")
                    || message.starts_with("SHA-256 Merkle mismatch"))
    )
}

const MALFORMED_TORRENT_PREFIX: &str = "malformed torrent:";

/// Returns `true` when `err` reports a defect in the torrent itself: a piece that passed hash
/// verification yet cannot be stored faithfully (non-zero BEP-47 padding). The peers that sent
/// it did nothing wrong and no retry can succeed.
pub fn is_malformed_torrent_error(err: &MonarrError) -> bool {
    matches!(
        err,
        MonarrError::Transfer { backend, message }
            if backend == "native_bt" && message.starts_with(MALFORMED_TORRENT_PREFIX)
    )
}

/// Why a verified piece could not be written to local storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskFaultKind {
    /// Out of space or quota: retrying cannot succeed until space is freed.
    Full,
    /// Permission denied or read-only filesystem.
    Denied,
    /// The save location (or its mount) is missing.
    Gone,
    /// Anything else (I/O error, interruption): may succeed on retry.
    Transient,
}

impl DiskFaultKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "disk full",
            Self::Denied => "write denied",
            Self::Gone => "save location missing",
            Self::Transient => "I/O error",
        }
    }

    /// Hard faults cannot be cured by re-downloading the piece.
    pub fn is_hard(self) -> bool {
        !matches!(self, Self::Transient)
    }
}

/// Classify a local storage failure from its underlying OS error kind.
pub fn classify_disk_fault(err: &MonarrError) -> DiskFaultKind {
    use std::io::ErrorKind;
    match err {
        MonarrError::Io(e) => match e.kind() {
            ErrorKind::StorageFull | ErrorKind::QuotaExceeded => DiskFaultKind::Full,
            ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => DiskFaultKind::Denied,
            ErrorKind::NotFound => DiskFaultKind::Gone,
            _ => DiskFaultKind::Transient,
        },
        _ => DiskFaultKind::Transient,
    }
}

/// Whether `save_root` itself is an existing non-symlink directory that accepts a file
/// create+write+remove and has at least `need_bytes` free.
pub fn probe_storage_writable(save_root: &Path, need_bytes: u64) -> Result<()> {
    static PROBE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let meta = std::fs::symlink_metadata(save_root)?;
    if !meta.is_dir() {
        return Err(MonarrError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "save root '{}' is not an existing directory",
                save_root.display()
            ),
        )));
    }
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = save_root.join(format!(".monarr-write-probe-{}-{seq}", std::process::id()));
    let write_res = {
        use std::io::Write;
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)?;
        f.write_all(b"probe")
    };
    let _ = std::fs::remove_file(&probe);
    write_res?;
    let avail = available_disk_bytes(save_root)?;
    if avail < need_bytes {
        return Err(MonarrError::Io(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            format!("{avail} bytes free, {need_bytes} needed"),
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitfield {
    bytes: Vec<u8>,
    piece_count: usize,
}

impl Bitfield {
    pub fn new(piece_count: usize) -> Self {
        Self {
            bytes: vec![0u8; piece_count.div_ceil(8)],
            piece_count,
        }
    }

    pub fn full(piece_count: usize) -> Self {
        let mut bf = Self::new(piece_count);
        for i in 0..piece_count {
            bf.set(i as u32);
        }
        bf
    }

    pub fn from_wire_bytes(raw: &[u8], piece_count: usize) -> Result<Self> {
        let expected_len = piece_count.div_ceil(8);
        if raw.len() != expected_len {
            return Err(MonarrError::Parse(format!(
                "invalid bitfield length: expected {expected_len}, got {}",
                raw.len()
            )));
        }
        let rem = piece_count % 8;
        if rem != 0 && expected_len > 0 {
            let spare_mask = 0xFFu8 >> rem;
            if raw[expected_len - 1] & spare_mask != 0 {
                return Err(MonarrError::Parse(
                    "invalid bitfield: non-zero spare trailing bits".into(),
                ));
            }
        }
        Ok(Self {
            bytes: raw.to_vec(),
            piece_count,
        })
    }

    pub fn has(&self, index: u32) -> bool {
        let idx = index as usize;
        if idx >= self.piece_count {
            return false;
        }
        let byte_idx = idx / 8;
        let mask = 0x80u8 >> (idx % 8);
        (self.bytes[byte_idx] & mask) != 0
    }

    pub fn set(&mut self, index: u32) {
        let idx = index as usize;
        if idx >= self.piece_count {
            return;
        }
        let byte_idx = idx / 8;
        let mask = 0x80u8 >> (idx % 8);
        self.bytes[byte_idx] |= mask;
    }

    pub fn clear(&mut self, index: u32) {
        let idx = index as usize;
        if idx >= self.piece_count {
            return;
        }
        let byte_idx = idx / 8;
        let mask = 0x80u8 >> (idx % 8);
        self.bytes[byte_idx] &= !mask;
    }

    pub fn count_ones(&self) -> usize {
        self.bytes.iter().map(|b| b.count_ones() as usize).sum()
    }

    pub fn piece_count(&self) -> usize {
        self.piece_count
    }

    pub fn is_complete(&self) -> bool {
        self.count_ones() == self.piece_count
    }

    pub fn is_byte_full(&self, byte_idx: usize) -> bool {
        self.bytes.get(byte_idx).copied() == Some(0xFF)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn to_hex(&self) -> String {
        hex::encode(&self.bytes)
    }

    pub fn from_hex(s: &str, piece_count: usize) -> Result<Self> {
        let raw = hex::decode(s.trim())
            .map_err(|e| MonarrError::Parse(format!("invalid bitfield hex: {e}")))?;
        Self::from_wire_bytes(&raw, piece_count)
    }
}

#[derive(Debug, Clone)]
pub struct MappedFile {
    pub file_idx: usize,
    pub path: PathBuf,
    pub start_offset: u64,
    pub length: u64,
    pub is_padding: bool,
}

#[derive(Debug, Clone)]
pub struct FileSlice {
    pub file_idx: usize,
    pub path: PathBuf,
    pub file_offset: u64,
    pub len: usize,
}

#[derive(Debug, Clone)]
pub struct V2PieceSlot {
    pub file_idx: usize,
    pub path: PathBuf,
    pub file_offset: u64,
    pub len: usize,
    pub expected_root: Option<[u8; 32]>,
    pub is_single_piece_file: bool,
}

#[derive(Debug, Clone)]
pub struct PieceMap {
    pub save_root: PathBuf,
    pub files: Vec<MappedFile>,
    pub total_size: u64,
    pub piece_length: u64,
    pub piece_count: usize,
    pub pieces_v1: Vec<[u8; 20]>,
    pub v2_pieces: Vec<V2PieceSlot>,
    pub is_pure_v2: bool,
}

impl PieceMap {
    pub fn from_metainfo(meta: &TorrentMetainfo, save_path: &Path) -> Self {
        Self::from_metainfo_with_layout(meta, save_path, TransferContentLayout::Original)
    }

    pub fn from_metainfo_with_layout(
        meta: &TorrentMetainfo,
        save_path: &Path,
        layout: TransferContentLayout,
    ) -> Self {
        let mut cursor = 0u64;
        let resolved = meta.resolved_file_paths_with_layout(save_path, layout);
        let files: Vec<MappedFile> = resolved
            .into_iter()
            .enumerate()
            .map(|(file_idx, (path, length))| {
                let is_padding = meta.files.get(file_idx).is_some_and(|f| f.is_padding);
                let mf = MappedFile {
                    file_idx,
                    path,
                    start_offset: cursor,
                    length,
                    is_padding,
                };
                cursor = cursor.saturating_add(length);
                mf
            })
            .collect();
        let piece_length = meta.piece_length.max(1);
        let is_pure_v2 = meta.pieces_v1.is_empty() && meta.protocol_version == TorrentVersion::V2;
        let mut v2_pieces = Vec::new();
        if is_pure_v2 {
            for mf in &files {
                if mf.is_padding || mf.length == 0 {
                    continue;
                }
                let root = meta.files.get(mf.file_idx).and_then(|f| f.pieces_root);
                let layer = root.and_then(|r| meta.piece_layers.get(&r));
                let num_p = mf.length.div_ceil(piece_length) as usize;
                for p_i in 0..num_p {
                    let off = (p_i as u64) * piece_length;
                    let len = (mf.length - off).min(piece_length) as usize;
                    let expected_root = layer.and_then(|h| h.get(p_i).copied()).or(if num_p == 1 {
                        root
                    } else {
                        None
                    });
                    v2_pieces.push(V2PieceSlot {
                        file_idx: mf.file_idx,
                        path: mf.path.clone(),
                        file_offset: off,
                        len,
                        expected_root,
                        is_single_piece_file: num_p == 1,
                    });
                }
            }
        }
        let piece_count = if is_pure_v2 {
            v2_pieces.len()
        } else {
            meta.pieces_v1.len()
        };
        Self {
            save_root: save_path.to_path_buf(),
            files,
            total_size: meta.total_size,
            piece_length,
            piece_count,
            pieces_v1: meta.pieces_v1.clone(),
            v2_pieces,
            is_pure_v2,
        }
    }

    pub fn piece_size(&self, index: u32) -> Option<usize> {
        let idx = index as usize;
        if self.is_pure_v2 {
            return self.v2_pieces.get(idx).map(|s| s.len);
        }
        if idx >= self.piece_count || self.total_size == 0 {
            return None;
        }
        let start = (idx as u64).checked_mul(self.piece_length)?;
        if start >= self.total_size {
            return None;
        }
        let rem = self.total_size - start;
        Some(rem.min(self.piece_length) as usize)
    }

    pub fn expected_hash(&self, index: u32) -> Option<&[u8; 20]> {
        self.pieces_v1.get(index as usize)
    }

    pub fn expected_v2_hash(&self, index: u32) -> Option<[u8; 32]> {
        self.v2_pieces
            .get(index as usize)
            .and_then(|s| s.expected_root)
    }

    pub fn is_single_piece_v2_file(&self, index: u32) -> bool {
        self.v2_pieces
            .get(index as usize)
            .is_some_and(|s| s.is_single_piece_file)
    }

    pub fn verified_bytes(&self, bf: &Bitfield) -> u64 {
        let mut sum = 0u64;
        for idx in 0..self.piece_count {
            if bf.has(idx as u32) {
                sum = sum.saturating_add(self.piece_size(idx as u32).unwrap_or(0) as u64);
            }
        }
        sum
    }

    /// Compute exact verified bytes per mapped file in `self.files` order from `bf`,
    /// accounting accurately for pieces that span multi-file boundaries.
    pub fn file_verified_bytes(&self, bf: &Bitfield) -> Vec<u64> {
        let mut out = vec![0u64; self.files.len()];
        if self.piece_count == 0 || self.files.is_empty() {
            return out;
        }
        if self.is_pure_v2 {
            for (p_idx, slot) in self.v2_pieces.iter().enumerate() {
                if bf.has(p_idx as u32) && slot.file_idx < out.len() {
                    out[slot.file_idx] = out[slot.file_idx].saturating_add(slot.len as u64);
                }
            }
            return out;
        }
        for (f_idx, f) in self.files.iter().enumerate() {
            if f.length == 0 {
                continue;
            }
            let f_start = f.start_offset;
            let f_end = f.start_offset.saturating_add(f.length);
            let first_p = (f_start / self.piece_length) as usize;
            let last_p = ((f_end.saturating_sub(1)) / self.piece_length)
                .min((self.piece_count - 1) as u64) as usize;
            let mut sum = 0u64;
            for p in first_p..=last_p {
                if bf.has(p as u32) {
                    let p_start = (p as u64).saturating_mul(self.piece_length);
                    let p_len = self.piece_size(p as u32).unwrap_or(0) as u64;
                    let p_end = p_start.saturating_add(p_len);
                    let overlap_start = p_start.max(f_start);
                    let overlap_end = p_end.min(f_end);
                    if overlap_end > overlap_start {
                        sum = sum.saturating_add(overlap_end - overlap_start);
                    }
                }
            }
            out[f_idx] = sum.min(f.length);
        }
        out
    }

    /// Derive per-piece priority bytes (`0` = skip, `1` = normal, `6` = high, `7` = maximal)
    /// taking the maximum priority of any file overlapping each piece so shared boundary
    /// pieces are never dropped when an adjacent file is set to `DoNotDownload`.
    pub fn piece_priorities_from_files(&self, file_priorities: &[TransferFilePriority]) -> Vec<u8> {
        if self.piece_count == 0 {
            return Vec::new();
        }
        if self.files.is_empty() {
            return vec![TransferFilePriority::Normal.as_u8(); self.piece_count];
        }
        let mut out = vec![0u8; self.piece_count];
        if self.is_pure_v2 {
            for (p_idx, slot) in self.v2_pieces.iter().enumerate() {
                let p = file_priorities
                    .get(slot.file_idx)
                    .copied()
                    .unwrap_or(TransferFilePriority::Normal)
                    .as_u8();
                if let Some(cell) = out.get_mut(p_idx) {
                    *cell = (*cell).max(p);
                }
            }
            return out;
        }
        for (f_idx, f) in self.files.iter().enumerate() {
            if f.length == 0 {
                continue;
            }
            let prio = file_priorities
                .get(f_idx)
                .copied()
                .unwrap_or(TransferFilePriority::Normal)
                .as_u8();
            if prio == 0 {
                continue;
            }
            let f_start = f.start_offset;
            let f_end = f.start_offset.saturating_add(f.length);
            let first_p = (f_start / self.piece_length) as usize;
            let last_p = ((f_end.saturating_sub(1)) / self.piece_length)
                .min((self.piece_count - 1) as u64) as usize;
            for cell in out.iter_mut().take(last_p + 1).skip(first_p) {
                *cell = (*cell).max(prio);
            }
        }
        out
    }

    pub fn map_piece_slice(&self, piece: u32, begin: u32, len: usize) -> Result<Vec<FileSlice>> {
        if self.is_pure_v2 {
            let slot = self
                .v2_pieces
                .get(piece as usize)
                .ok_or_else(|| MonarrError::Storage(format!("invalid v2 piece {piece}")))?;
            if (begin as usize).saturating_add(len) > slot.len {
                return Err(MonarrError::Storage("v2 piece slice out of bounds".into()));
            }
            return Ok(vec![FileSlice {
                file_idx: slot.file_idx,
                path: slot.path.clone(),
                file_offset: slot.file_offset + begin as u64,
                len,
            }]);
        }
        let global_offset = (piece as u64) * self.piece_length + (begin as u64);
        self.map_range(global_offset, len)
    }

    pub fn files_for_piece(&self, piece: u32) -> Vec<usize> {
        let Some(sz) = self.piece_size(piece) else {
            return Vec::new();
        };
        if sz == 0 {
            return Vec::new();
        }
        self.map_piece_slice(piece, 0, sz)
            .map(|slices| slices.into_iter().map(|s| s.file_idx).collect())
            .unwrap_or_default()
    }

    pub fn piece_range_for_file(&self, file_idx: usize) -> Option<(u32, u32)> {
        if self.piece_count == 0 {
            return None;
        }
        if self.is_pure_v2 {
            let mut first = None;
            let mut last = None;
            for (idx, s) in self.v2_pieces.iter().enumerate() {
                if s.file_idx == file_idx {
                    if first.is_none() {
                        first = Some(idx as u32);
                    }
                    last = Some(idx as u32);
                }
            }
            return first.zip(last);
        }
        let mf = self.files.get(file_idx)?;
        if mf.length == 0 {
            return None;
        }
        let start_p = (mf.start_offset / self.piece_length) as u32;
        let end_byte = mf.start_offset.saturating_add(mf.length).saturating_sub(1);
        let end_p = (end_byte / self.piece_length) as u32;
        Some((start_p, end_p.min((self.piece_count - 1) as u32)))
    }

    pub fn map_range(&self, global_offset: u64, len: usize) -> Result<Vec<FileSlice>> {
        let end = global_offset
            .checked_add(len as u64)
            .ok_or_else(|| MonarrError::Storage("piece offset overflow".into()))?;
        if end > self.total_size {
            return Err(MonarrError::Storage(format!(
                "range [{global_offset}, {end}) exceeds torrent size {}",
                self.total_size
            )));
        }
        let mut slices = Vec::new();
        let mut cursor = global_offset;
        let mut remaining = len;
        for f in &self.files {
            if remaining == 0 {
                break;
            }
            if f.length == 0 {
                continue;
            }
            let f_end = f.start_offset + f.length;
            if cursor >= f_end || cursor + (remaining as u64) <= f.start_offset {
                continue;
            }
            let file_offset = cursor - f.start_offset;
            let avail = (f_end - cursor) as usize;
            let take = avail.min(remaining);
            slices.push(FileSlice {
                file_idx: f.file_idx,
                path: f.path.clone(),
                file_offset,
                len: take,
            });
            cursor += take as u64;
            remaining -= take;
        }
        if remaining != 0 {
            return Err(MonarrError::Storage(
                "incomplete piece-to-file slice mapping".into(),
            ));
        }
        Ok(slices)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    info_hash: [u8; 20],
    piece: u32,
    begin: u32,
    len: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskCacheStats {
    pub max_bytes: usize,
    pub used_bytes: usize,
    pub entry_count: usize,
    pub hits: u64,
    pub misses: u64,
}

#[derive(Debug)]
struct CacheEntry {
    data: Bytes,
    last_tick: u64,
}

#[derive(Debug)]
struct BlockCache {
    max_bytes: usize,
    used_bytes: usize,
    hits: u64,
    misses: u64,
    tick: u64,
    entries: HashMap<CacheKey, CacheEntry>,
}

impl BlockCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            used_bytes: 0,
            hits: 0,
            misses: 0,
            tick: 0,
            entries: HashMap::new(),
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<Bytes> {
        if let Some(entry) = self.entries.get_mut(key) {
            self.tick = self.tick.wrapping_add(1);
            entry.last_tick = self.tick;
            self.hits = self.hits.saturating_add(1);
            Some(entry.data.clone())
        } else {
            self.misses = self.misses.saturating_add(1);
            None
        }
    }

    fn insert(&mut self, key: CacheKey, data: Bytes) {
        let sz = data.len();
        if sz == 0 || sz > self.max_bytes {
            return;
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(old) = self.entries.insert(
            key,
            CacheEntry {
                data,
                last_tick: tick,
            },
        ) {
            self.used_bytes = self.used_bytes.saturating_sub(old.data.len());
        }
        self.used_bytes = self.used_bytes.saturating_add(sz);
        while self.used_bytes > self.max_bytes {
            let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_tick)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&evict_key) {
                self.used_bytes = self.used_bytes.saturating_sub(removed.data.len());
            }
        }
    }

    fn invalidate_info_hash(&mut self, info_hash: &[u8; 20]) {
        self.entries.retain(|k, _| &k.info_hash != info_hash);
        self.used_bytes = self.entries.values().map(|e| e.data.len()).sum();
    }

    fn set_max_bytes(&mut self, new_max: usize) {
        self.max_bytes = new_max.max(64 * 1024);
        while self.used_bytes > self.max_bytes {
            let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_tick)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&evict_key) {
                self.used_bytes = self.used_bytes.saturating_sub(removed.data.len());
            }
        }
        if self.entries.capacity() > self.entries.len().saturating_mul(2).max(16) {
            self.entries.shrink_to_fit();
        }
    }
}

#[derive(Debug)]
struct FilePoolInner {
    max_open: usize,
    tick: u64,
    handles: HashMap<PathBuf, (Arc<File>, u64, bool)>,
}

#[derive(Debug)]
struct FileHandlePool {
    inner: Mutex<FilePoolInner>,
    cow_lock: Mutex<()>,
    counters: Option<Arc<BtTelemetryCounters>>,
}

fn open_file_nofollow(path: &Path, need_write: bool) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    if need_write {
        opts.create(true).read(true).write(true).truncate(false);
    } else {
        opts.read(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    opts.open(path)
}

fn open_existing_nofollow(path: &Path, write: bool) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    if write {
        opts.write(true);
    } else {
        opts.read(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    opts.open(path)
}

#[cfg(unix)]
fn file_is_hardlinked(file: &File) -> bool {
    use std::os::unix::fs::MetadataExt;
    file.metadata().is_ok_and(|m| m.is_file() && m.nlink() > 1)
}

#[cfg(not(unix))]
fn file_is_hardlinked(_file: &File) -> bool {
    false
}

#[cfg(unix)]
fn path_is_hardlinked(path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_file() && meta.nlink() > 1),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(not(unix))]
fn path_is_hardlinked(_path: &Path) -> std::io::Result<bool> {
    Ok(false)
}

/// Break a shared hardlink (`nlink > 1`) via copy-on-write so in-place torrent piece
/// writes never mutate sibling cross-seed or `*arr` media library files.
#[cfg(unix)]
fn break_hardlink_cow(path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    static COW_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if !meta.is_file() || meta.nlink() <= 1 {
        return Ok(false);
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let seq = COW_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".monarr-cow-{}-{seq}.tmp", std::process::id()));

    let copy_res: std::io::Result<()> = match reflink_copy::reflink(path, &tmp) {
        Ok(()) => {
            if let Ok(f) = open_existing_nofollow(&tmp, false) {
                f.sync_data()?;
            }
            Ok(())
        }
        Err(_) => {
            let _ = std::fs::remove_file(&tmp);
            let mut src = open_existing_nofollow(path, false)?;
            let mut dst = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(meta.mode() & 0o777)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(&tmp)?;
            std::io::copy(&mut src, &mut dst)?;
            dst.sync_data()?;
            drop(dst);
            let _ = std::fs::set_permissions(&tmp, meta.permissions());
            Ok(())
        }
    };

    if let Err(e) = copy_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    let _ = crate::resume::sync_dir(parent);
    Ok(true)
}

#[cfg(not(unix))]
fn break_hardlink_cow(_path: &Path) -> std::io::Result<bool> {
    Ok(false)
}

impl FileHandlePool {
    fn new(max_open: usize, counters: Option<Arc<BtTelemetryCounters>>) -> Self {
        Self {
            inner: Mutex::new(FilePoolInner {
                max_open: max_open.max(4),
                tick: 0,
                handles: HashMap::new(),
            }),
            cow_lock: Mutex::new(()),
            counters,
        }
    }

    fn insert_handle(&self, path: &Path, arc_file: Arc<File>, writable: bool) {
        if let Ok(mut g) = self.inner.lock() {
            if g.handles.len() >= g.max_open && !g.handles.contains_key(path) {
                if let Some(evict) = g
                    .handles
                    .iter()
                    .min_by_key(|(_, (_, t, _))| *t)
                    .map(|(p, _)| p.clone())
                {
                    g.handles.remove(&evict);
                }
            }
            g.tick = g.tick.wrapping_add(1);
            let tick = g.tick;
            g.handles
                .insert(path.to_path_buf(), (arc_file, tick, writable));
        }
    }

    fn get_or_open(&self, save_root: &Path, path: &Path, need_write: bool) -> Result<Arc<File>> {
        if let Ok(mut g) = self.inner.lock() {
            let mut evict_hardlinked = false;
            let mut hit: Option<Arc<File>> = None;
            let next_tick = g.tick.wrapping_add(1);
            if let Some((file, last_tick, writable)) = g.handles.get_mut(path) {
                if !need_write || *writable {
                    if need_write && file_is_hardlinked(file) {
                        evict_hardlinked = true;
                    } else {
                        *last_tick = next_tick;
                        hit = Some(Arc::clone(file));
                    }
                }
            }
            if evict_hardlinked {
                g.handles.remove(path);
            } else if let Some(cloned) = hit {
                g.tick = next_tick;
                if let Some(ref c) = self.counters {
                    c.file_pool_hits.fetch_add(1, Ordering::Relaxed);
                }
                return Ok(cloned);
            }
        }

        if let Some(ref c) = self.counters {
            c.file_pool_misses.fetch_add(1, Ordering::Relaxed);
        }
        ensure_no_symlink_escape(save_root, path)?;
        if need_write {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
        }

        if need_write && path_is_hardlinked(path)? {
            let _cow_guard = self
                .cow_lock
                .lock()
                .map_err(|_| MonarrError::Internal("file pool cow lock poisoned".into()))?;
            ensure_no_symlink_escape(save_root, path)?;
            let broke = break_hardlink_cow(path)?;
            if broke {
                if let Ok(mut g) = self.inner.lock() {
                    g.handles.remove(path);
                }
            } else if let Ok(mut g) = self.inner.lock() {
                let next_tick = g.tick.wrapping_add(1);
                let mut hit: Option<Arc<File>> = None;
                if let Some((file, last_tick, writable)) = g.handles.get_mut(path) {
                    if *writable && !file_is_hardlinked(file) {
                        *last_tick = next_tick;
                        hit = Some(Arc::clone(file));
                    }
                }
                if let Some(cloned) = hit {
                    g.tick = next_tick;
                    return Ok(cloned);
                }
            }
            let opened = open_file_nofollow(path, true)?;
            let arc_file = Arc::new(opened);
            self.insert_handle(path, Arc::clone(&arc_file), true);
            return Ok(arc_file);
        }

        let opened = open_file_nofollow(path, need_write)?;
        let arc_file = Arc::new(opened);
        self.insert_handle(path, Arc::clone(&arc_file), need_write);
        Ok(arc_file)
    }

    fn evict_paths(&self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        if let Ok(mut g) = self.inner.lock() {
            for p in paths {
                g.handles.remove(p);
            }
        }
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
        let mut cloned = file.try_clone()?;
        cloned.seek(SeekFrom::Start(offset))?;
        cloned.read_exact(buf)
    }
}

fn write_all_at_file(file: &File, offset: u64, buf: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_all_at(buf, offset)
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        let mut cloned = file.try_clone()?;
        cloned.seek(SeekFrom::Start(offset))?;
        cloned.write_all(buf)
    }
}

/// Reusable bounded pool of full-piece byte buffers to avoid `musl` `>= 128 KiB`
/// `mmap`/`munmap` page-fault and TLB-shootdown churn on every completed piece.
#[derive(Debug)]
pub struct PieceBufferPool {
    state: Mutex<(Vec<Vec<u8>>, usize)>,
    max_pooled: usize,
    max_pooled_bytes: usize,
}

impl Default for PieceBufferPool {
    fn default() -> Self {
        Self::new(64)
    }
}

impl PieceBufferPool {
    pub fn new(max_pooled: usize) -> Self {
        Self::with_byte_cap(max_pooled, usize::MAX)
    }

    pub fn with_byte_cap(max_pooled: usize, max_pooled_bytes: usize) -> Self {
        Self {
            state: Mutex::new((Vec::with_capacity(max_pooled.min(64)), 0)),
            max_pooled,
            max_pooled_bytes,
        }
    }

    pub fn acquire(&self, len: usize) -> Vec<u8> {
        if len > 0 {
            if let Ok(mut g) = self.state.lock() {
                if let Some(pos) = g.0.iter().rposition(|b| b.len() == len) {
                    let buf = g.0.swap_remove(pos);
                    g.1 = g.1.saturating_sub(buf.len());
                    return buf;
                }
            }
        }
        vec![0u8; len]
    }

    pub fn release(&self, buf: Vec<u8>) {
        if buf.is_empty() || self.max_pooled == 0 || self.max_pooled_bytes == 0 {
            return;
        }
        if let Ok(mut g) = self.state.lock() {
            if g.0.len() < self.max_pooled && g.1.saturating_add(buf.len()) <= self.max_pooled_bytes
            {
                g.1 = g.1.saturating_add(buf.len());
                g.0.push(buf);
            }
        }
    }

    pub fn clear(&self) {
        if let Ok(mut g) = self.state.lock() {
            g.0.clear();
            g.1 = 0;
        }
    }

    pub fn len(&self) -> usize {
        self.state.lock().map(|g| g.0.len()).unwrap_or(0)
    }

    pub fn pooled_bytes(&self) -> usize {
        self.state.lock().map(|g| g.1).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub fn available_disk_bytes(path: &Path) -> Result<u64> {
    let mut probe = path;
    while !probe.exists() {
        let Some(parent) = probe.parent() else {
            break;
        };
        probe = parent;
    }
    if !probe.exists() {
        return Err(MonarrError::Storage(format!(
            "cannot stat free disk space: no existing ancestor for '{}'",
            path.display()
        )));
    }
    let out = std::process::Command::new("df")
        .arg("-Pk")
        .arg(probe)
        .output()
        .map_err(|e| MonarrError::Storage(format!("df -Pk failed: {e}")))?;
    if !out.status.success() {
        return Err(MonarrError::Storage(format!(
            "df -Pk exited {} for '{}'",
            out.status,
            probe.display()
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let data_line = stdout
        .lines()
        .skip(1)
        .filter(|l| !l.trim().is_empty())
        .last()
        .ok_or_else(|| MonarrError::Storage("unexpected empty df -Pk output".into()))?;
    let cols: Vec<&str> = data_line.split_whitespace().collect();
    if cols.len() < 4 {
        return Err(MonarrError::Storage(format!(
            "unexpected df -Pk columns: {data_line}"
        )));
    }
    let avail_kib: u64 = cols[3]
        .parse()
        .map_err(|e| MonarrError::Storage(format!("invalid df -Pk available column: {e}")))?;
    Ok(avail_kib.saturating_mul(1024))
}

/// Reject any torrent file or parent directory path that escapes `save_root` via
/// path traversal (`..`) or a pre-existing symlink strictly inside `save_root`.
/// Ancestor symlinks *above* `save_root` (e.g. macOS `/var -> /private/var`) are allowed.
pub fn ensure_no_symlink_escape(save_root: &Path, target: &Path) -> Result<()> {
    let rel = target.strip_prefix(save_root).map_err(|_| {
        MonarrError::Storage(format!(
            "symlink escape guard: target '{}' is outside save_root '{}'",
            target.display(),
            save_root.display()
        ))
    })?;

    let mut cur = save_root.to_path_buf();
    let mut deepest_existing: Option<PathBuf> = if save_root.exists() {
        Some(save_root.to_path_buf())
    } else {
        None
    };

    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(part) => {
                cur.push(part);
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(MonarrError::Storage(format!(
                                "symlink escape blocked at '{}' inside save_root '{}'",
                                cur.display(),
                                save_root.display()
                            )));
                        }
                        deepest_existing = Some(cur.clone());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(e) => {
                        return Err(MonarrError::Io(e));
                    }
                }
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return Err(MonarrError::Storage(format!(
                    "unsafe path component in '{}' relative to '{}'",
                    target.display(),
                    save_root.display()
                )));
            }
        }
    }

    if let Some(existing) = deepest_existing {
        let root_probe = if save_root.as_os_str().is_empty() {
            Path::new(".")
        } else {
            save_root
        };
        if let (Ok(canon_root), Ok(canon_existing)) = (
            std::fs::canonicalize(root_probe),
            std::fs::canonicalize(&existing),
        ) {
            if !canon_existing.starts_with(&canon_root) {
                return Err(MonarrError::Storage(format!(
                    "canonical path '{}' escapes save_root '{}'",
                    canon_existing.display(),
                    canon_root.display()
                )));
            }
        }
    }

    Ok(())
}

#[derive(Clone)]
pub struct DiskIoEngine {
    cache: Arc<Mutex<BlockCache>>,
    pool: Arc<FileHandlePool>,
    write_byte_sem: Arc<Semaphore>,
    write_worker_sem: Arc<Semaphore>,
    write_queue_max_bytes: usize,
}

impl Default for DiskIoEngine {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_BYTES)
    }
}

impl DiskIoEngine {
    pub fn new(max_cache_bytes: usize) -> Self {
        Self::build(max_cache_bytes, WRITE_QUEUE_MAX_BYTES, None)
    }

    pub fn with_counters(max_cache_bytes: usize, counters: Arc<BtTelemetryCounters>) -> Self {
        Self::build(max_cache_bytes, WRITE_QUEUE_MAX_BYTES, Some(counters))
    }

    pub fn with_counters_and_limits(
        max_cache_bytes: usize,
        write_queue_max_bytes: usize,
        counters: Arc<BtTelemetryCounters>,
    ) -> Self {
        Self::build(max_cache_bytes, write_queue_max_bytes, Some(counters))
    }

    fn build(
        max_cache_bytes: usize,
        write_queue_max_bytes: usize,
        counters: Option<Arc<BtTelemetryCounters>>,
    ) -> Self {
        let write_max = write_queue_max_bytes.max(4 * 1024 * 1024);
        Self {
            cache: Arc::new(Mutex::new(BlockCache::new(max_cache_bytes.max(64 * 1024)))),
            pool: Arc::new(FileHandlePool::new(MAX_OPEN_FILES, counters)),
            write_byte_sem: Arc::new(Semaphore::new(write_max)),
            write_worker_sem: Arc::new(Semaphore::new(WRITE_WORKERS)),
            write_queue_max_bytes: write_max,
        }
    }

    pub fn write_queue_max_bytes(&self) -> usize {
        self.write_queue_max_bytes
    }

    pub async fn acquire_write_budget(&self, bytes: usize) -> Result<OwnedSemaphorePermit> {
        let permits = bytes.clamp(1, self.write_queue_max_bytes) as u32;
        self.write_byte_sem
            .clone()
            .acquire_many_owned(permits)
            .await
            .map_err(|e| MonarrError::Internal(format!("write budget semaphore closed: {e}")))
    }

    pub async fn preallocate_files(&self, map: Arc<PieceMap>) -> Result<()> {
        self.preallocate_files_filtered(map, Vec::new()).await
    }

    pub async fn preallocate_files_filtered(
        &self,
        map: Arc<PieceMap>,
        file_priorities: Vec<TransferFilePriority>,
    ) -> Result<()> {
        tokio::task::spawn_blocking(move || -> Result<()> {
            for f in &map.files {
                if f.is_padding
                    || file_priorities.get(f.file_idx).copied()
                        == Some(TransferFilePriority::DoNotDownload)
                {
                    continue;
                }
                ensure_no_symlink_escape(&map.save_root, &f.path)?;
                if let Some(parent) = f.path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let _handle = open_file_nofollow(&f.path, true)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("preallocate join error: {e}")))?
    }

    /// Issue `file.sync_data()` on every existing file in `map` to guarantee
    /// durability on ext4/XFS before completion is announced or persisted.
    pub async fn sync_torrent_files(&self, map: Arc<PieceMap>) -> Result<()> {
        tokio::task::spawn_blocking(move || -> Result<()> {
            for f in &map.files {
                if f.is_padding {
                    continue;
                }
                ensure_no_symlink_escape(&map.save_root, &f.path)?;
                if !f.path.exists() {
                    continue;
                }
                let file = open_existing_nofollow(&f.path, true)
                    .or_else(|_| open_existing_nofollow(&f.path, false))?;
                file.sync_data()?;
            }
            Ok(())
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("sync_torrent_files join error: {e}")))?
    }

    /// Dynamically adjust the in-memory read block cache ceiling and immediately evict
    /// LRU entries down to `new_max_bytes` (clamped at 256 KiB floor) on memory pressure.
    pub fn set_cache_limit_bytes(&self, new_max_bytes: usize) {
        let clamped = new_max_bytes.max(256 * 1024);
        if let Ok(mut cache) = self.cache.lock() {
            if cache.max_bytes != clamped {
                cache.set_max_bytes(clamped);
            }
        }
    }

    pub fn cache_stats(&self) -> DiskCacheStats {
        let Ok(g) = self.cache.lock() else {
            return DiskCacheStats {
                max_bytes: 0,
                used_bytes: 0,
                entry_count: 0,
                hits: 0,
                misses: 0,
            };
        };
        DiskCacheStats {
            max_bytes: g.max_bytes,
            used_bytes: g.used_bytes,
            entry_count: g.entries.len(),
            hits: g.hits,
            misses: g.misses,
        }
    }

    /// Evict cached blocks and open OS file handles for a deleted or recycled torrent
    /// so subsequent re-downloads cannot write into unlinked inodes or read stale cache blocks.
    pub fn invalidate_torrent(&self, info_hash: &[u8; 20], paths: &[PathBuf]) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.invalidate_info_hash(info_hash);
        }
        self.pool.evict_paths(paths);
    }

    pub async fn read_block(
        &self,
        info_hash: [u8; 20],
        map: Arc<PieceMap>,
        piece: u32,
        begin: u32,
        len: u32,
    ) -> Result<Bytes> {
        self.read_block_with_partfile(info_hash, map, piece, begin, len, None, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn read_block_with_partfile(
        &self,
        info_hash: [u8; 20],
        map: Arc<PieceMap>,
        piece: u32,
        begin: u32,
        len: u32,
        file_priorities: Option<Vec<TransferFilePriority>>,
        partfile: Option<(Arc<PartfileStore>, String)>,
    ) -> Result<Bytes> {
        let piece_sz = map
            .piece_size(piece)
            .ok_or_else(|| MonarrError::Storage(format!("invalid piece index {piece}")))?;
        let end = (begin as usize)
            .checked_add(len as usize)
            .ok_or_else(|| MonarrError::Storage("block offset overflow".into()))?;
        if len == 0 || end > piece_sz || len > BLOCK_SIZE * 4 {
            return Err(MonarrError::Storage(format!(
                "invalid block request piece={piece} begin={begin} len={len}"
            )));
        }

        let key = CacheKey {
            info_hash,
            piece,
            begin,
            len,
        };
        if let Ok(mut guard) = self.cache.lock() {
            if let Some(hit) = guard.get(&key) {
                return Ok(hit);
            }
        }

        let full_piece_slices = map.map_piece_slice(piece, 0, piece_sz)?;
        let slices = map.map_piece_slice(piece, begin, len as usize)?;
        let cache = Arc::clone(&self.cache);
        let pool = Arc::clone(&self.pool);

        let is_skipped = |file_idx: usize| -> bool {
            file_priorities
                .as_ref()
                .and_then(|p| p.get(file_idx).copied())
                == Some(TransferFilePriority::DoNotDownload)
        };
        let is_padding =
            |file_idx: usize| -> bool { map.files.get(file_idx).is_some_and(|mf| mf.is_padding) };

        // Compute bounded single-file sequential read-ahead inside current piece & file bounds.
        let single_file_ra = if slices.len() == 1
            && len == BLOCK_SIZE
            && !is_padding(slices[0].file_idx)
            && !is_skipped(slices[0].file_idx)
        {
            let s = &slices[0];
            map.files
                .iter()
                .find(|mf| mf.file_idx == s.file_idx && s.file_offset < mf.length)
                .map(|mf| {
                    let file_rem = (mf.length - s.file_offset) as usize;
                    let piece_rem = piece_sz.saturating_sub(begin as usize);
                    file_rem
                        .min(piece_rem)
                        .min(READ_AHEAD_BYTES)
                        .max(len as usize)
                })
        } else {
            None
        };

        tokio::task::spawn_blocking(move || -> Result<Bytes> {
            if let Some(ra_len) = single_file_ra {
                let s = &slices[0];
                let file = pool.get_or_open(&map.save_root, &s.path, false)?;
                let mut ra_buf = vec![0u8; ra_len];
                read_exact_at_file(&file, s.file_offset, &mut ra_buf)?;
                let requested = Bytes::copy_from_slice(&ra_buf[..len as usize]);
                if let Ok(mut guard) = cache.lock() {
                    let mut off = 0usize;
                    let step = BLOCK_SIZE as usize;
                    while off < ra_len {
                        let take = step.min(ra_len - off);
                        let k = CacheKey {
                            info_hash,
                            piece,
                            begin: begin.saturating_add(off as u32),
                            len: take as u32,
                        };
                        guard.insert(k, Bytes::copy_from_slice(&ra_buf[off..off + take]));
                        off += take;
                    }
                }
                return Ok(requested);
            }

            let mut out = vec![0u8; len as usize];
            let mut pos = 0usize;
            for slice in slices {
                if map
                    .files
                    .get(slice.file_idx)
                    .is_some_and(|mf| mf.is_padding)
                {
                    out[pos..pos + slice.len].fill(0);
                    pos += slice.len;
                    continue;
                }
                let skipped = file_priorities
                    .as_ref()
                    .and_then(|p| p.get(slice.file_idx).copied())
                    == Some(TransferFilePriority::DoNotDownload);
                if skipped && !slice.path.exists() {
                    if let Some((ref pf_store, ref pf_hash)) = partfile {
                        let slice_base_off = full_piece_slices
                            .iter()
                            .find(|fs| fs.file_idx == slice.file_idx)
                            .map(|fs| fs.file_offset)
                            .unwrap_or(slice.file_offset);
                        let offset_in_slice =
                            slice.file_offset.saturating_sub(slice_base_off) as usize;
                        if let Some(buf) = pf_store.read_slice(
                            pf_hash,
                            piece,
                            slice.file_idx,
                            offset_in_slice,
                            slice.len,
                        )? {
                            out[pos..pos + slice.len].copy_from_slice(&buf);
                            pos += slice.len;
                            continue;
                        }
                    }
                    return Err(MonarrError::Storage(format!(
                        "missing boundary partfile slice piece={piece} file_idx={}",
                        slice.file_idx
                    )));
                }
                let file = pool.get_or_open(&map.save_root, &slice.path, false)?;
                read_exact_at_file(&file, slice.file_offset, &mut out[pos..pos + slice.len])?;
                pos += slice.len;
            }
            let bytes = Bytes::from(out);
            if let Ok(mut guard) = cache.lock() {
                guard.insert(key, bytes.clone());
            }
            Ok(bytes)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("disk read join error: {e}")))?
    }

    pub async fn write_verified_piece(
        &self,
        info_hash: [u8; 20],
        map: Arc<PieceMap>,
        piece: u32,
        data: Vec<u8>,
    ) -> Result<()> {
        self.write_verified_piece_pooled(info_hash, map, piece, data, None)
            .await
    }

    pub async fn write_verified_piece_pooled(
        &self,
        info_hash: [u8; 20],
        map: Arc<PieceMap>,
        piece: u32,
        data: Vec<u8>,
        buf_pool: Option<Arc<PieceBufferPool>>,
    ) -> Result<()> {
        self.write_verified_piece_guarded(info_hash, map, piece, data, buf_pool, None)
            .await
    }

    pub async fn write_verified_piece_guarded(
        &self,
        info_hash: [u8; 20],
        map: Arc<PieceMap>,
        piece: u32,
        data: Vec<u8>,
        buf_pool: Option<Arc<PieceBufferPool>>,
        delete_gate: Option<Arc<std::sync::RwLock<bool>>>,
    ) -> Result<()> {
        self.write_verified_piece_with_partfile(
            info_hash,
            map,
            piece,
            data,
            buf_pool,
            delete_gate,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn write_verified_piece_with_partfile(
        &self,
        _info_hash: [u8; 20],
        map: Arc<PieceMap>,
        piece: u32,
        data: Vec<u8>,
        buf_pool: Option<Arc<PieceBufferPool>>,
        delete_gate: Option<Arc<std::sync::RwLock<bool>>>,
        file_priorities: Option<Vec<TransferFilePriority>>,
        partfile: Option<(Arc<PartfileStore>, String)>,
    ) -> Result<()> {
        if delete_gate
            .as_ref()
            .and_then(|g| g.read().ok())
            .is_some_and(|v| *v)
        {
            if let Some(bp) = buf_pool {
                bp.release(data);
            }
            return Ok(());
        }
        let expected_len = map
            .piece_size(piece)
            .ok_or_else(|| MonarrError::Storage(format!("invalid piece index {piece}")))?;
        if data.len() != expected_len {
            let actual_len = data.len();
            if let Some(bp) = buf_pool {
                bp.release(data);
            }
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!(
                    "piece {piece} length mismatch: expected {expected_len}, got {actual_len}"
                ),
            });
        }

        if map.is_pure_v2 {
            let expected_v2 = map.expected_v2_hash(piece).ok_or_else(|| {
                MonarrError::Storage(format!("missing BEP-52 hash for piece {piece}"))
            })?;
            let piece_len = map.piece_length as usize;
            let is_single_piece_file = map.is_single_piece_v2_file(piece);
            let (d, ok) = tokio::task::spawn_blocking(move || {
                let got = if is_single_piece_file {
                    compute_single_piece_file_merkle_root(&data)
                } else {
                    compute_piece_merkle_root(&data, piece_len)
                };
                (data, got == expected_v2)
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("sha256 verify join error: {e}")))?;
            if !ok {
                if let Some(bp) = buf_pool {
                    bp.release(d);
                }
                return Err(MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: format!("SHA-256 Merkle mismatch on piece {piece}"),
                });
            }
            return self
                .commit_verified_piece_slices(
                    d,
                    map,
                    piece,
                    buf_pool,
                    delete_gate,
                    file_priorities,
                    partfile,
                )
                .await;
        } else {
            let expected_hash = *map
                .expected_hash(piece)
                .ok_or_else(|| MonarrError::Storage(format!("missing hash for piece {piece}")))?;
            // Hash before acquiring disk write_worker_sem so ZFS flush latency never serializes SHA-1
            // verification and corrupt pieces release their buffer without consuming a disk worker slot.
            let (d, ok) = tokio::task::spawn_blocking(move || {
                let ok = Sha1::digest(&data).as_slice() == expected_hash;
                (data, ok)
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("sha1 verify join error: {e}")))?;
            if !ok {
                if let Some(bp) = buf_pool {
                    bp.release(d);
                }
                return Err(MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: format!("SHA-1 mismatch on piece {piece}"),
                });
            }
            return self
                .commit_verified_piece_slices(
                    d,
                    map,
                    piece,
                    buf_pool,
                    delete_gate,
                    file_priorities,
                    partfile,
                )
                .await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_verified_piece_slices(
        &self,
        data: Vec<u8>,
        map: Arc<PieceMap>,
        piece: u32,
        buf_pool: Option<Arc<PieceBufferPool>>,
        delete_gate: Option<Arc<std::sync::RwLock<bool>>>,
        file_priorities: Option<Vec<TransferFilePriority>>,
        partfile: Option<(Arc<PartfileStore>, String)>,
    ) -> Result<()> {
        if delete_gate
            .as_ref()
            .and_then(|g| g.read().ok())
            .is_some_and(|v| *v)
        {
            if let Some(bp) = buf_pool {
                bp.release(data);
            }
            return Ok(());
        }

        let _worker_permit = self
            .write_worker_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| MonarrError::Internal(format!("write worker semaphore closed: {e}")))?;

        if delete_gate
            .as_ref()
            .and_then(|g| g.read().ok())
            .is_some_and(|v| *v)
        {
            if let Some(bp) = buf_pool {
                bp.release(data);
            }
            return Ok(());
        }

        let pool = Arc::clone(&self.pool);

        tokio::task::spawn_blocking(move || -> Result<()> {
            let del_read = delete_gate.as_ref().and_then(|g| g.read().ok());
            if del_read.as_deref().copied() == Some(true) {
                drop(del_read);
                if let Some(bp) = buf_pool {
                    bp.release(data);
                }
                return Ok(());
            }
            let res = (|| -> Result<()> {
                let slices = map.map_piece_slice(piece, 0, data.len())?;

                // Validate BEP-47 padding slices are zero before mutating any real file on disk.
                let mut check_pos = 0usize;
                for slice in &slices {
                    let is_padding = map
                        .files
                        .get(slice.file_idx)
                        .is_some_and(|mf| mf.is_padding);
                    if is_padding
                        && data[check_pos..check_pos + slice.len]
                            .iter()
                            .any(|&b| b != 0)
                    {
                        return Err(MonarrError::Transfer {
                            backend: "native_bt".into(),
                            message: format!(
                                "{MALFORMED_TORRENT_PREFIX} BEP-47 padding in piece {piece} is not zero-filled"
                            ),
                        });
                    }
                    check_pos += slice.len;
                }

                let mut pos = 0usize;
                for slice in slices {
                    let is_padding = map
                        .files
                        .get(slice.file_idx)
                        .is_some_and(|mf| mf.is_padding);
                    if is_padding {
                        pos += slice.len;
                        continue;
                    }
                    let skipped = file_priorities
                        .as_ref()
                        .and_then(|p| p.get(slice.file_idx).copied())
                        == Some(TransferFilePriority::DoNotDownload);
                    if skipped {
                        if let Some((ref pf_store, ref pf_hash)) = partfile {
                            pf_store.write_slice(
                                pf_hash,
                                piece,
                                slice.file_idx,
                                &data[pos..pos + slice.len],
                            )?;
                        }
                    } else {
                        let file = pool.get_or_open(&map.save_root, &slice.path, true)?;
                        write_all_at_file(&file, slice.file_offset, &data[pos..pos + slice.len])?;
                    }
                    pos += slice.len;
                }
                Ok(())
            })();
            drop(del_read);
            if let Some(bp) = buf_pool {
                bp.release(data);
            }
            res
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("disk write join error: {e}")))?
    }

    pub async fn verify_bitfield(&self, map: Arc<PieceMap>) -> Result<Bitfield> {
        self.verify_bitfield_with_partfile(map, None, None).await
    }

    pub async fn verify_bitfield_with_partfile(
        &self,
        map: Arc<PieceMap>,
        file_priorities: Option<Vec<TransferFilePriority>>,
        partfile: Option<(Arc<PartfileStore>, String)>,
    ) -> Result<Bitfield> {
        tokio::task::spawn_blocking(move || -> Result<Bitfield> {
            let mut bf = Bitfield::new(map.piece_count);
            if map.piece_count == 0 || map.total_size == 0 {
                return Ok(bf);
            }
            let mut buf = vec![0u8; 64 * 1024];
            let mut open_files: HashMap<PathBuf, Option<File>> = HashMap::new();
            for idx in 0..map.piece_count {
                let piece_idx = idx as u32;
                let Some(piece_sz) = map.piece_size(piece_idx) else {
                    continue;
                };
                let Ok(slices) = map.map_piece_slice(piece_idx, 0, piece_sz) else {
                    continue;
                };

                if map.is_pure_v2 {
                    let Some(expected_v2) = map.expected_v2_hash(piece_idx) else {
                        continue;
                    };
                    let mut piece_buf = vec![0u8; piece_sz];
                    let mut pos = 0usize;
                    let mut ok = true;
                    for slice in slices {
                        if map
                            .files
                            .get(slice.file_idx)
                            .is_some_and(|mf| mf.is_padding)
                        {
                            piece_buf[pos..pos + slice.len].fill(0);
                            pos += slice.len;
                            continue;
                        }
                        if !open_files.contains_key(&slice.path) {
                            if ensure_no_symlink_escape(&map.save_root, &slice.path).is_err() {
                                ok = false;
                                break;
                            }
                            if open_files.len() >= 64 {
                                open_files.clear();
                            }
                            open_files.insert(
                                slice.path.clone(),
                                open_existing_nofollow(&slice.path, false).ok(),
                            );
                        }
                        let Some(Some(f)) = open_files.get_mut(&slice.path) else {
                            ok = false;
                            break;
                        };
                        if f.seek(SeekFrom::Start(slice.file_offset)).is_err()
                            || f.read_exact(&mut piece_buf[pos..pos + slice.len]).is_err()
                        {
                            ok = false;
                            break;
                        }
                        pos += slice.len;
                    }
                    let got_v2 = if map.is_single_piece_v2_file(piece_idx) {
                        compute_single_piece_file_merkle_root(&piece_buf)
                    } else {
                        compute_piece_merkle_root(&piece_buf, map.piece_length as usize)
                    };
                    if ok && got_v2 == expected_v2 {
                        bf.set(piece_idx);
                    }
                    continue;
                }

                let Some(expected) = map.expected_hash(piece_idx) else {
                    continue;
                };
                let mut hasher = Sha1::new();
                let mut ok = true;
                static ZERO_BUF: [u8; 64 * 1024] = [0u8; 64 * 1024];
                for slice in slices {
                    if map
                        .files
                        .get(slice.file_idx)
                        .is_some_and(|mf| mf.is_padding)
                    {
                        let mut rem = slice.len;
                        while rem > 0 {
                            let chunk = rem.min(ZERO_BUF.len());
                            hasher.update(&ZERO_BUF[..chunk]);
                            rem -= chunk;
                        }
                        continue;
                    }
                    let skipped = file_priorities
                        .as_ref()
                        .and_then(|p| p.get(slice.file_idx).copied())
                        == Some(TransferFilePriority::DoNotDownload);
                    if skipped && !slice.path.exists() {
                        if let Some((ref pf_store, ref pf_hash)) = partfile {
                            if let Ok(Some(pf_bytes)) = pf_store.read_slice(
                                pf_hash,
                                piece_idx,
                                slice.file_idx,
                                0,
                                slice.len,
                            ) {
                                hasher.update(&pf_bytes);
                                continue;
                            }
                        }
                        ok = false;
                        break;
                    }
                    if !open_files.contains_key(&slice.path) {
                        if ensure_no_symlink_escape(&map.save_root, &slice.path).is_err() {
                            ok = false;
                            break;
                        }
                        if open_files.len() >= 64 {
                            open_files.clear();
                        }
                        open_files.insert(
                            slice.path.clone(),
                            open_existing_nofollow(&slice.path, false).ok(),
                        );
                    }
                    let Some(Some(f)) = open_files.get_mut(&slice.path) else {
                        ok = false;
                        break;
                    };
                    if f.seek(SeekFrom::Start(slice.file_offset)).is_err() {
                        ok = false;
                        break;
                    }
                    let mut rem = slice.len;
                    while rem > 0 {
                        let chunk = rem.min(buf.len());
                        if f.read_exact(&mut buf[..chunk]).is_err() {
                            ok = false;
                            break;
                        }
                        hasher.update(&buf[..chunk]);
                        rem -= chunk;
                    }
                    if !ok {
                        break;
                    }
                }
                if ok && hasher.finalize().as_slice() == expected {
                    bf.set(piece_idx);
                }
            }
            Ok(bf)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("verify_bitfield join error: {e}")))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bencode::BencodeValue;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    fn make_multifile_metainfo(file1: &[u8], file2: &[u8], piece_len: usize) -> TorrentMetainfo {
        let mut combined = Vec::with_capacity(file1.len() + file2.len());
        combined.extend_from_slice(file1);
        combined.extend_from_slice(file2);
        let mut pieces = Vec::new();
        for chunk in combined.chunks(piece_len) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }

        let mut f1 = BTreeMap::new();
        f1.insert(b"length".to_vec(), BencodeValue::Int(file1.len() as i64));
        f1.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"disc1.mkv".to_vec())]),
        );

        let mut f2 = BTreeMap::new();
        f2.insert(b"length".to_vec(), BencodeValue::Int(file2.len() as i64));
        f2.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![
                BencodeValue::Bytes(b"extras".to_vec()),
                BencodeValue::Bytes(b"sub.srt".to_vec()),
            ]),
        );

        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"Test.Release".to_vec()),
        );
        info.insert(
            b"piece length".to_vec(),
            BencodeValue::Int(piece_len as i64),
        );
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
        info.insert(
            b"files".to_vec(),
            BencodeValue::List(vec![BencodeValue::Dict(f1), BencodeValue::Dict(f2)]),
        );
        info.insert(b"private".to_vec(), BencodeValue::Int(1));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"https://tracker.test/announce".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).unwrap()
    }

    #[test]
    fn bitfield_rejects_nonzero_trailing_bits() {
        assert!(Bitfield::from_wire_bytes(&[0b1010_0000], 3).is_ok());
        assert!(Bitfield::from_wire_bytes(&[0b1010_0001], 3).is_err());
        let full = Bitfield::full(10);
        assert!(full.is_complete());
        let hex = full.to_hex();
        assert_eq!(Bitfield::from_hex(&hex, 10).unwrap(), full);
    }

    #[tokio::test]
    async fn disk_io_writes_verifies_and_reads_spanning_multifile_pieces() {
        let dir = tempdir().unwrap();
        let file1 = vec![0x41u8; 20_000];
        let file2 = vec![0x5Au8; 15_000];
        let piece_len = 16_384usize;
        let meta = make_multifile_metainfo(&file1, &file2, piece_len);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::new(64 * 1024);

        let mut combined = file1.clone();
        combined.extend_from_slice(&file2);

        for (idx, chunk) in combined.chunks(piece_len).enumerate() {
            disk.write_verified_piece(
                meta.info_hash_v1,
                Arc::clone(&map),
                idx as u32,
                chunk.to_vec(),
            )
            .await
            .unwrap();
        }

        // Corrupt piece fails SHA-1 before touching disk
        let bad = vec![0u8; piece_len];
        assert!(disk
            .write_verified_piece(meta.info_hash_v1, Arc::clone(&map), 0, bad)
            .await
            .is_err());

        let bf = disk.verify_bitfield(Arc::clone(&map)).await.unwrap();
        assert!(bf.is_complete());
        assert_eq!(bf.count_ones(), 3);

        // Read block spanning file1 -> file2 boundary inside piece 1
        let blk = disk
            .read_block(meta.info_hash_v1, Arc::clone(&map), 1, 0, 16_384)
            .await
            .unwrap();
        assert_eq!(blk.as_ref(), &combined[piece_len..piece_len * 2]);
        assert_eq!(
            std::fs::read(dir.path().join("Test.Release/disc1.mkv")).unwrap(),
            file1
        );
        assert_eq!(
            std::fs::read(dir.path().join("Test.Release/extras/sub.srt")).unwrap(),
            file2
        );
    }

    #[tokio::test]
    async fn lru_read_ahead_and_file_pool_achieve_high_hit_rate_on_sequential_reads() {
        let dir = tempdir().unwrap();
        let data: Vec<u8> = (0..(512 * 1024usize)).map(|i| (i % 251) as u8).collect();
        let meta = make_multifile_metainfo(&data[..256 * 1024], &data[256 * 1024..], 262_144);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let counters = Arc::new(BtTelemetryCounters::default());
        let disk = DiskIoEngine::with_counters(1024 * 1024, Arc::clone(&counters));

        disk.preallocate_files(Arc::clone(&map)).await.unwrap();
        // Write only first piece directly without polluting cache via separate engine
        let writer = DiskIoEngine::new(64 * 1024);
        writer
            .write_verified_piece(
                meta.info_hash_v1,
                Arc::clone(&map),
                0,
                data[..262_144].to_vec(),
            )
            .await
            .unwrap();

        // Sequentially read 16 blocks of piece 0 from cold cache; 256 KiB read-ahead should make blocks 1..15 hit!
        for b in 0..16u32 {
            let blk = disk
                .read_block(meta.info_hash_v1, Arc::clone(&map), 0, b * 16_384, 16_384)
                .await
                .unwrap();
            assert_eq!(
                blk.as_ref(),
                &data[(b as usize * 16_384)..((b as usize + 1) * 16_384)]
            );
        }

        let stats = disk.cache_stats();
        assert_eq!(stats.misses, 1, "only block 0 should miss");
        assert_eq!(stats.hits, 15, "blocks 1..15 should hit read-ahead cache");
        assert_eq!(counters.file_pool_misses.load(Ordering::Relaxed), 1);

        // Next read on same file evicting or bypassing cache still reuses open File handle
        let _ = disk
            .read_block(meta.info_hash_v1, Arc::clone(&map), 0, 0, 8192)
            .await
            .unwrap();
        assert!(counters.file_pool_hits.load(Ordering::Relaxed) >= 1);
    }

    #[test]
    fn piece_buffer_pool_recycles_and_caps_buffers() {
        let pool = PieceBufferPool::new(2);
        let b1 = pool.acquire(262_144);
        let p1 = b1.as_ptr();
        let b2 = pool.acquire(262_144);
        let b3 = pool.acquire(262_144);
        assert_eq!(b1.len(), 262_144);

        pool.release(b1);
        pool.release(b2);
        pool.release(b3);
        assert_eq!(pool.len(), 2, "pool must respect max_pooled cap");

        // Size mismatch skips wrong-size pooled buffers and keeps them intact.
        let other = pool.acquire(65_536);
        assert_eq!(other.len(), 65_536);
        assert_eq!(pool.len(), 2);

        let reused_a = pool.acquire(262_144);
        let reused_b = pool.acquire(262_144);
        assert!(reused_a.as_ptr() == p1 || reused_b.as_ptr() == p1);
        assert!(pool.is_empty());

        pool.release(reused_a);
        pool.clear();
        assert!(pool.is_empty());
    }

    #[test]
    fn piece_buffer_pool_enforces_byte_cap() {
        let pool = PieceBufferPool::with_byte_cap(16, 512 * 1024);
        let b1 = pool.acquire(262_144);
        let b2 = pool.acquire(262_144);
        let b3 = pool.acquire(262_144);
        pool.release(b1);
        pool.release(b2);
        pool.release(b3);
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.pooled_bytes(), 512 * 1024);
        let reused = pool.acquire(262_144);
        assert_eq!(reused.len(), 262_144);
        assert_eq!(pool.pooled_bytes(), 262_144);
    }

    #[tokio::test]
    async fn invalidate_torrent_evicts_cached_fd_and_blocks_for_redownload() {
        let dir = tempdir().unwrap();
        let data: Vec<u8> = (0..262_144usize).map(|i| (i % 241) as u8).collect();
        let meta = make_multifile_metainfo(&data[..131_072], &data[131_072..], 262_144);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::new(1024 * 1024);

        disk.write_verified_piece(meta.info_hash_v1, Arc::clone(&map), 0, data.clone())
            .await
            .unwrap();
        let blk = disk
            .read_block(meta.info_hash_v1, Arc::clone(&map), 0, 0, 16_384)
            .await
            .unwrap();
        assert_eq!(blk.as_ref(), &data[..16_384]);
        assert!(disk.cache_stats().entry_count > 0);

        let paths: Vec<PathBuf> = map.files.iter().map(|f| f.path.clone()).collect();
        disk.invalidate_torrent(&meta.info_hash_v1, &paths);
        assert_eq!(disk.cache_stats().entry_count, 0);
        for p in &paths {
            std::fs::remove_file(p).unwrap();
        }

        // Re-download onto the same path must create new files on disk, not write to unlinked inodes.
        disk.write_verified_piece(meta.info_hash_v1, Arc::clone(&map), 0, data.clone())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("Test.Release/disc1.mkv")).unwrap(),
            &data[..131_072]
        );
        assert_eq!(
            std::fs::read(dir.path().join("Test.Release/extras/sub.srt")).unwrap(),
            &data[131_072..]
        );
    }

    #[tokio::test]
    async fn write_verified_piece_guarded_skips_disk_when_delete_gate_set() {
        let dir = tempdir().unwrap();
        let data: Vec<u8> = (0..262_144usize).map(|i| (i % 241) as u8).collect();
        let meta = make_multifile_metainfo(&data[..131_072], &data[131_072..], 262_144);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::new(1024 * 1024);
        let pool = Arc::new(PieceBufferPool::with_byte_cap(4, 1024 * 1024));
        let delete_gate = Arc::new(std::sync::RwLock::new(true));

        disk.write_verified_piece_guarded(
            meta.info_hash_v1,
            Arc::clone(&map),
            0,
            data,
            Some(Arc::clone(&pool)),
            Some(delete_gate),
        )
        .await
        .unwrap();

        assert!(!dir.path().join("Test.Release/disc1.mkv").exists());
        assert!(!dir.path().join("Test.Release/extras/sub.srt").exists());
        assert_eq!(pool.len(), 1);
    }

    #[tokio::test]
    async fn available_disk_bytes_and_sync_torrent_files_succeed() {
        let dir = tempdir().unwrap();
        let avail = available_disk_bytes(dir.path()).unwrap();
        assert!(avail > 0);

        let data: Vec<u8> = (0..64 * 1024usize).map(|i| (i % 251) as u8).collect();
        let meta = make_multifile_metainfo(&data[..32 * 1024], &data[32 * 1024..], 64 * 1024);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::new(256 * 1024);
        disk.write_verified_piece(meta.info_hash_v1, Arc::clone(&map), 0, data)
            .await
            .unwrap();
        disk.sync_torrent_files(map).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_escape_guard_blocks_parent_dir_and_leaf_symlinks_inside_save_root() {
        use std::os::unix::fs::symlink;

        let save_root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let outside_file = outside.path().join("secret.txt");
        std::fs::write(&outside_file, b"untouched").unwrap();

        // Plant a symlink directory inside save_root pointing outside.
        symlink(outside.path(), save_root.path().join("Test.Release")).unwrap();

        let data: Vec<u8> = (0..32 * 1024usize).map(|i| (i % 199) as u8).collect();
        let meta = make_multifile_metainfo(&data[..16 * 1024], &data[16 * 1024..], 32 * 1024);
        let map = Arc::new(PieceMap::from_metainfo(&meta, save_root.path()));
        let disk = DiskIoEngine::new(256 * 1024);

        let err = disk.preallocate_files(Arc::clone(&map)).await.unwrap_err();
        assert!(
            err.to_string().contains("symlink escape blocked"),
            "unexpected preallocate error: {err}"
        );

        let write_err = disk
            .write_verified_piece(meta.info_hash_v1, Arc::clone(&map), 0, data.clone())
            .await
            .unwrap_err();
        assert!(
            write_err.to_string().contains("symlink escape blocked"),
            "unexpected write error: {write_err}"
        );

        // Replace directory symlink with real directory, but plant leaf file symlink.
        std::fs::remove_file(save_root.path().join("Test.Release")).unwrap();
        std::fs::create_dir_all(save_root.path().join("Test.Release")).unwrap();
        symlink(
            &outside_file,
            save_root.path().join("Test.Release/disc1.mkv"),
        )
        .unwrap();

        let leaf_err = disk
            .write_verified_piece(meta.info_hash_v1, Arc::clone(&map), 0, data)
            .await
            .unwrap_err();
        assert!(
            leaf_err.to_string().contains("symlink escape blocked"),
            "unexpected leaf symlink error: {leaf_err}"
        );
        assert_eq!(std::fs::read(&outside_file).unwrap(), b"untouched");

        // verify_bitfield also refuses symlinked files rather than reading outside save_root.
        let bf = disk.verify_bitfield(map).await.unwrap();
        assert_eq!(bf.count_ones(), 0);
    }

    #[test]
    fn symlink_escape_guard_rejects_path_outside_save_root() {
        let save_root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let err = ensure_no_symlink_escape(save_root.path(), &outside.path().join("evil.bin"))
            .unwrap_err();
        assert!(err.to_string().contains("outside save_root"));
    }

    #[tokio::test]
    async fn set_cache_limit_bytes_evicts_cached_blocks_immediately() {
        let dir = tempdir().unwrap();
        let data: Vec<u8> = (0..128 * 1024usize).map(|i| (i % 251) as u8).collect();
        let meta = make_multifile_metainfo(&data[..64 * 1024], &data[64 * 1024..], 128 * 1024);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::new(2 * 1024 * 1024);
        disk.write_verified_piece(meta.info_hash_v1, Arc::clone(&map), 0, data)
            .await
            .unwrap();
        let _ = disk
            .read_block(meta.info_hash_v1, Arc::clone(&map), 0, 0, 16_384)
            .await
            .unwrap();
        let _ = disk
            .read_block(meta.info_hash_v1, Arc::clone(&map), 0, 32_768, 16_384)
            .await
            .unwrap();
        assert!(disk.cache_stats().used_bytes > 0);

        disk.set_cache_limit_bytes(256 * 1024);
        assert_eq!(disk.cache_stats().max_bytes, 256 * 1024);
        disk.set_cache_limit_bytes(0); // Clamped to 256 KiB floor safely
        assert_eq!(disk.cache_stats().max_bytes, 256 * 1024);
    }

    #[test]
    fn piece_map_computes_exact_per_file_progress_and_boundary_priorities() {
        let f1 = vec![0x11u8; 20_000];
        let f2 = vec![0x22u8; 15_000];
        let meta = make_multifile_metainfo(&f1, &f2, 16_384);
        let dir = tempdir().unwrap();
        let map = PieceMap::from_metainfo(&meta, dir.path());

        // Piece 0 (0..16384): 100% in f1
        // Piece 1 (16384..32768): 3616 bytes in f1 + 12768 bytes in f2
        // Piece 2 (32768..35000): 2232 bytes in f2
        let mut bf = Bitfield::new(3);
        bf.set(1);
        assert_eq!(map.file_verified_bytes(&bf), vec![3_616, 12_768]);

        let prios = map.piece_priorities_from_files(&[
            TransferFilePriority::DoNotDownload,
            TransferFilePriority::High,
        ]);
        assert_eq!(prios, vec![0, 6, 6]);
    }

    /// Two real files separated by a BEP-47 padding file filled with `pad_byte`; piece hashes
    /// are computed over exactly those bytes. Returns `(meta, piece0, piece1, pad_len)`.
    fn padded_torrent(pad_byte: u8) -> (TorrentMetainfo, Vec<u8>, Vec<u8>, usize) {
        let real1 = vec![0xA5u8; 10_000];
        let pad_len = 6_384usize; // 10_000 + 6_384 = 16_384 (aligns file2 to piece boundary)
        let real2 = vec![0x5Au8; 16_384];

        let mut p0 = Vec::new();
        p0.extend_from_slice(&real1);
        p0.extend(std::iter::repeat_n(pad_byte, pad_len));
        let mut pieces = Vec::new();
        pieces.extend_from_slice(&Sha1::digest(&p0));
        pieces.extend_from_slice(&Sha1::digest(&real2));

        let mut f1 = BTreeMap::new();
        f1.insert(b"length".to_vec(), BencodeValue::Int(real1.len() as i64));
        f1.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"track01.flac".to_vec())]),
        );

        let mut f_pad = BTreeMap::new();
        f_pad.insert(b"length".to_vec(), BencodeValue::Int(pad_len as i64));
        f_pad.insert(b"attr".to_vec(), BencodeValue::Bytes(b"p".to_vec()));
        f_pad.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![
                BencodeValue::Bytes(b".pad".to_vec()),
                BencodeValue::Bytes(pad_len.to_string().into_bytes()),
            ]),
        );

        let mut f2 = BTreeMap::new();
        f2.insert(b"length".to_vec(), BencodeValue::Int(real2.len() as i64));
        f2.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"track02.flac".to_vec())]),
        );

        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"PadRelease".to_vec()),
        );
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
        info.insert(
            b"files".to_vec(),
            BencodeValue::List(vec![
                BencodeValue::Dict(f1),
                BencodeValue::Dict(f_pad),
                BencodeValue::Dict(f2),
            ]),
        );
        info.insert(b"private".to_vec(), BencodeValue::Int(1));
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"https://priv.tracker/announce".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let meta = TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).unwrap();
        assert!(meta.files[1].is_padding);
        (meta, p0, real2, pad_len)
    }

    #[tokio::test]
    async fn bep47_padding_files_virtual_zeros_never_touch_disk_or_partfile() {
        let dir = tempdir().unwrap();
        let (meta, p0, real2, pad_len) = padded_torrent(0);

        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::new(1024 * 1024);
        let pf = Arc::new(PartfileStore::new(dir.path().join("resume")));
        let prios = vec![
            TransferFilePriority::Normal,
            TransferFilePriority::Normal,
            TransferFilePriority::Normal,
        ];

        disk.preallocate_files_filtered(Arc::clone(&map), prios.clone())
            .await
            .unwrap();
        let pad_dir = dir.path().join("PadRelease/.pad");
        assert!(!pad_dir.exists(), ".pad directory must never be created");

        disk.write_verified_piece_with_partfile(
            meta.info_hash_v1,
            Arc::clone(&map),
            0,
            p0.clone(),
            None,
            None,
            Some(prios.clone()),
            Some((Arc::clone(&pf), meta.info_hash_v1_hex.clone())),
        )
        .await
        .unwrap();
        disk.write_verified_piece_with_partfile(
            meta.info_hash_v1,
            Arc::clone(&map),
            1,
            real2.clone(),
            None,
            None,
            Some(prios.clone()),
            Some((Arc::clone(&pf), meta.info_hash_v1_hex.clone())),
        )
        .await
        .unwrap();
        assert!(
            !pad_dir.exists(),
            ".pad directory must never be created on write"
        );
        assert!(
            pf.read_slice(&meta.info_hash_v1_hex, 0, 1, 0, pad_len)
                .unwrap()
                .is_none(),
            "BEP-47 padding must never write to partfile"
        );

        let blk = disk
            .read_block_with_partfile(
                meta.info_hash_v1,
                Arc::clone(&map),
                0,
                0,
                16_384,
                Some(prios.clone()),
                Some((Arc::clone(&pf), meta.info_hash_v1_hex.clone())),
            )
            .await
            .unwrap();
        assert_eq!(&blk[..], p0.as_slice());

        let bf = disk
            .verify_bitfield_with_partfile(
                Arc::clone(&map),
                Some(prios),
                Some((Arc::clone(&pf), meta.info_hash_v1_hex.clone())),
            )
            .await
            .unwrap();
        assert_eq!(bf.count_ones(), 2);

        // verify_pieces_against_paths must succeed with content-only paths (omitting .pad/).
        let (ok_c, tot_c) = meta
            .verify_pieces_against_paths(&[
                dir.path().join("PadRelease/track01.flac"),
                dir.path().join("PadRelease/track02.flac"),
            ])
            .unwrap();
        assert_eq!((ok_c, tot_c), (2, 2));

        assert!(!is_hash_mismatch_error(&MonarrError::Storage(
            "ENOSPC".into()
        )));
        assert!(is_hash_mismatch_error(&MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "SHA-1 mismatch on piece 0".into(),
        }));
    }

    #[tokio::test]
    async fn bep47_non_zero_padding_is_a_torrent_defect_not_a_hash_failure() {
        let dir = tempdir().unwrap();
        let (meta, p0, _real2, _pad_len) = padded_torrent(0xFF);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::new(1024 * 1024);

        // The piece matches its SHA-1 (hash covers the 0xFF padding), yet cannot be stored:
        // padding is virtual zeros on read, so it could never be verified or served again.
        let err = disk
            .write_verified_piece_with_partfile(
                meta.info_hash_v1,
                Arc::clone(&map),
                0,
                p0,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(is_malformed_torrent_error(&err), "unexpected error: {err}");
        assert!(!is_hash_mismatch_error(&err));
        // Nothing was written for the rejected piece.
        assert!(!dir.path().join("PadRelease/track01.flac").exists());

        // The first padding-bearing piece is probed before anything else.
        let prios = crate::piece_picker::compute_piece_priorities(&map, &[], false);
        assert!(
            prios[0] > prios[1],
            "padding piece not prioritised: {prios:?}"
        );

        use std::io::{Error, ErrorKind};
        let io = |k: ErrorKind| MonarrError::Io(Error::new(k, "x"));
        assert_eq!(
            classify_disk_fault(&io(ErrorKind::StorageFull)),
            DiskFaultKind::Full
        );
        assert_eq!(
            classify_disk_fault(&io(ErrorKind::QuotaExceeded)),
            DiskFaultKind::Full
        );
        assert_eq!(
            classify_disk_fault(&io(ErrorKind::PermissionDenied)),
            DiskFaultKind::Denied
        );
        assert_eq!(
            classify_disk_fault(&io(ErrorKind::ReadOnlyFilesystem)),
            DiskFaultKind::Denied
        );
        assert_eq!(
            classify_disk_fault(&io(ErrorKind::NotFound)),
            DiskFaultKind::Gone
        );
        assert_eq!(
            classify_disk_fault(&io(ErrorKind::Interrupted)),
            DiskFaultKind::Transient
        );
        assert_eq!(
            classify_disk_fault(&MonarrError::Storage("x".into())),
            DiskFaultKind::Transient
        );
        assert!(probe_storage_writable(dir.path(), 1).is_ok());
        assert!(probe_storage_writable(dir.path(), u64::MAX).is_err());
    }

    #[test]
    fn probe_storage_writable_rejects_missing_dir_without_creating_it() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("vanished_mount/subdir");
        let err = probe_storage_writable(&missing, 1).unwrap_err();
        assert_eq!(classify_disk_fault(&err), DiskFaultKind::Gone);
        assert!(!dir.path().join("vanished_mount").exists());
        assert!(!missing.exists());

        // Also reject a regular file passed as save_root.
        let file_root = dir.path().join("not_a_dir");
        std::fs::write(&file_root, b"x").unwrap();
        let err = probe_storage_writable(&file_root, 1).unwrap_err();
        assert_eq!(classify_disk_fault(&err), DiskFaultKind::Gone);
    }

    #[cfg(unix)]
    #[test]
    fn probe_storage_writable_rejects_symlink_save_root() {
        let dir = tempdir().unwrap();
        let real_target = dir.path().join("real_target");
        std::fs::create_dir(&real_target).unwrap();
        let symlink_root = dir.path().join("symlink_root");
        std::os::unix::fs::symlink(&real_target, &symlink_root).unwrap();

        let err = probe_storage_writable(&symlink_root, 1).unwrap_err();
        assert_eq!(classify_disk_fault(&err), DiskFaultKind::Gone);
        assert_eq!(std::fs::read_dir(&real_target).unwrap().count(), 0);
    }

    #[test]
    fn probe_storage_writable_succeeds_across_16_concurrent_threads() {
        let dir = tempdir().unwrap();
        let root = Arc::new(dir.path().to_path_buf());
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let r = Arc::clone(&root);
                std::thread::spawn(move || {
                    for _ in 0..8 {
                        probe_storage_writable(&r, 1).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(std::fs::read_dir(root.as_ref()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_only_dir_open_classifies_as_disk_fault_denied_not_transient() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let release_dir = dir.path().join("Test.Release");
        std::fs::create_dir_all(&release_dir).unwrap();
        // Make parent directory read+execute only so open(O_CREAT|O_RDWR) fails with EACCES.
        std::fs::set_permissions(&release_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let file1 = vec![0x41u8; 16_384];
        let file2 = vec![0x5Au8; 16_384];
        let meta = make_multifile_metainfo(&file1, &file2, 16_384);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::new(64 * 1024);

        let res = disk
            .write_verified_piece(meta.info_hash_v1, Arc::clone(&map), 0, file1)
            .await;

        // Always restore write permissions before assertions so tempdir cleans up cleanly.
        let _ = std::fs::set_permissions(&release_dir, std::fs::Permissions::from_mode(0o700));

        // If tests run as root (uid 0), DAC bypass allows opening inside 0o500 dirs.
        if let Err(err) = res {
            let kind = classify_disk_fault(&err);
            assert_eq!(
                kind,
                DiskFaultKind::Denied,
                "open() EACCES must classify as Denied (hard fault), not Transient: {err}"
            );
            assert!(kind.is_hard());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hardlink_cow_protects_sibling_inode_and_bytes_on_write() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempdir().unwrap();
        let piece_len = 16_384usize;
        let original_file1 = vec![0x11u8; piece_len];
        let file2 = vec![0x22u8; piece_len];
        let updated_file1 = vec![0x99u8; piece_len];

        // First write the initial version of file1 and hardlink it to a sibling library path.
        let meta_orig = make_multifile_metainfo(&original_file1, &file2, piece_len);
        let map_orig = Arc::new(PieceMap::from_metainfo(&meta_orig, dir.path()));
        let disk = DiskIoEngine::new(64 * 1024);
        disk.write_verified_piece(
            meta_orig.info_hash_v1,
            Arc::clone(&map_orig),
            0,
            original_file1.clone(),
        )
        .await
        .unwrap();

        let torrent_file = dir.path().join("Test.Release/disc1.mkv");
        let library_link = dir.path().join("library_disc1.mkv");
        std::fs::hard_link(&torrent_file, &library_link).unwrap();

        let orig_ino = std::fs::metadata(&library_link).unwrap().ino();
        assert_eq!(std::fs::metadata(&torrent_file).unwrap().nlink(), 2);
        assert_eq!(std::fs::metadata(&library_link).unwrap().nlink(), 2);

        // Case 1 (hot cached writable FD in FileHandlePool): writing a different verified piece
        // to the same path MUST detect nlink > 1, break the hardlink via CoW, and leave sibling untouched.
        let meta_updated = make_multifile_metainfo(&updated_file1, &file2, piece_len);
        let map_updated = Arc::new(PieceMap::from_metainfo(&meta_updated, dir.path()));
        disk.write_verified_piece(
            meta_updated.info_hash_v1,
            Arc::clone(&map_updated),
            0,
            updated_file1.clone(),
        )
        .await
        .unwrap();

        let after_lib_meta = std::fs::metadata(&library_link).unwrap();
        let after_tor_meta = std::fs::metadata(&torrent_file).unwrap();
        assert_eq!(
            after_lib_meta.ino(),
            orig_ino,
            "sibling inode must not change"
        );
        assert_eq!(after_lib_meta.nlink(), 1, "sibling link count drops to 1");
        assert_eq!(after_tor_meta.nlink(), 1, "torrent file is now unshared");
        assert_ne!(
            after_tor_meta.ino(),
            orig_ino,
            "torrent file must occupy a fresh CoW inode"
        );
        assert_eq!(
            std::fs::read(&library_link).unwrap(),
            original_file1,
            "sibling cross-seed/library bytes must remain untouched"
        );
        assert_eq!(
            std::fs::read(&torrent_file).unwrap(),
            updated_file1,
            "torrent path must hold the new verified bytes"
        );

        // Case 2 (cold FileHandlePool): re-link and write via a fresh DiskIoEngine.
        let library_link2 = dir.path().join("library_disc1_cold.mkv");
        std::fs::hard_link(&torrent_file, &library_link2).unwrap();
        let cold_orig_ino = std::fs::metadata(&library_link2).unwrap().ino();
        assert_eq!(std::fs::metadata(&torrent_file).unwrap().nlink(), 2);

        let cold_disk = DiskIoEngine::new(64 * 1024);
        cold_disk
            .write_verified_piece(
                meta_orig.info_hash_v1,
                Arc::clone(&map_orig),
                0,
                original_file1.clone(),
            )
            .await
            .unwrap();

        assert_eq!(
            std::fs::metadata(&library_link2).unwrap().ino(),
            cold_orig_ino
        );
        assert_eq!(std::fs::read(&library_link2).unwrap(), updated_file1);
        assert_eq!(std::fs::read(&torrent_file).unwrap(), original_file1);
        assert_ne!(
            std::fs::metadata(&torrent_file).unwrap().ino(),
            cold_orig_ino
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_file_nofollow_rejects_symlink_target() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let real = dir.path().join("real.bin");
        let link = dir.path().join("link.bin");
        std::fs::write(&real, b"hello").unwrap();
        symlink(&real, &link).unwrap();

        assert!(
            open_file_nofollow(&link, false).is_err(),
            "O_NOFOLLOW read open must reject symlink"
        );
        assert!(
            open_file_nofollow(&link, true).is_err(),
            "O_NOFOLLOW write open must reject symlink"
        );
        assert_eq!(std::fs::read(&real).unwrap(), b"hello");
    }
}
