use crate::dials::BtTuningDials;
use crate::merkle::{compute_piece_merkle_root, compute_single_piece_file_merkle_root};
use crate::metainfo::{TorrentMetainfo, TorrentVersion};
use crate::partfile::PartfileStore;
use crate::telemetry::BtTelemetryCounters;
use crate::wire::BLOCK_SIZE;
use bytes::Bytes;
use monarr_core::{MonarrError, Result, TransferContentLayout, TransferFilePriority};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

mod incumbent;

const DEFAULT_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MIN_OPEN_FILES: usize = 64;
const DEFAULT_OPEN_FILES: usize = 256;
const MAX_OPEN_FILES_CAP: usize = 1024;
const WRITE_QUEUE_MAX_BYTES: usize = 96 * 1024 * 1024;
const WRITE_WORKERS: usize = 8;
const READ_WORKERS: usize = 8;
const READ_AHEAD_BYTES: usize = 256 * 1024;
const RECHECK_CHUNK_BYTES: usize = 256 * 1024;
const BLOCK_CACHE_SHARDS: usize = 16;
const MOUNT_SPACE_CACHE_TTL: Duration = Duration::from_secs(15);
const MOUNT_SPACE_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const VERIFICATION_CANCELLED_MSG: &str = "bitfield verification cancelled";

/// Returns `true` when `err` indicates `verify_bitfield_with_partfile_cancellable` was
/// aborted early because its `CancellationToken` was triggered.
pub fn is_verification_cancelled_error(err: &MonarrError) -> bool {
    matches!(
        err,
        MonarrError::Transfer { backend, message }
            if backend == "native_bt" && message == VERIFICATION_CANCELLED_MSG
    )
}

/// Strategy for preallocating torrent files on disk before piece writes begin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreallocationMode {
    /// Create 0-byte sparse files without reserving extents (optimal on ZFS/Btrfs CoW).
    #[default]
    Sparse,
    /// Reserve contiguous extents via `fallocate` when supported, falling back safely to sparse
    /// on unsupported filesystems (`ENOTSUP`/`EOPNOTSUPP`/`ENOSYS`).
    Fallocate,
    /// Automatically choose `Fallocate` on non-CoW filesystems (ext4/XFS) and `Sparse` on CoW
    /// filesystems (ZFS/Btrfs) or platforms without `fallocate`.
    Auto,
}

impl PreallocationMode {
    fn to_u8(self) -> u8 {
        match self {
            Self::Sparse => 0,
            Self::Fallocate => 1,
            Self::Auto => 2,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Fallocate,
            2 => Self::Auto,
            _ => Self::Sparse,
        }
    }
}

/// Detect a safe `FileHandlePool` FD capacity from the process open-file limit (`rlimit / 4`,
/// clamped to `64..=1024`), falling back to `256` when limits are unavailable.
pub fn recommended_file_pool_capacity() -> usize {
    #[cfg(target_os = "linux")]
    {
        if let Ok(raw) = std::fs::read_to_string("/proc/self/limits") {
            for line in raw.lines() {
                if let Some(rest) = line.strip_prefix("Max open files") {
                    if let Some(soft_tok) = rest.split_whitespace().next() {
                        if soft_tok.eq_ignore_ascii_case("unlimited") {
                            return MAX_OPEN_FILES_CAP;
                        }
                        if let Ok(soft) = soft_tok.parse::<u64>() {
                            let quarter = (soft / 4).min(usize::MAX as u64) as usize;
                            return quarter.clamp(MIN_OPEN_FILES, MAX_OPEN_FILES_CAP);
                        }
                    }
                }
            }
        }
    }
    DEFAULT_OPEN_FILES
}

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

    monarr_storage::payload::guard_legacy_path(save_root)?;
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
    let avail = available_disk_bytes_uncached(save_root)?;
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

    pub fn byte_at(&self, byte_idx: usize) -> u8 {
        self.bytes.get(byte_idx).copied().unwrap_or(0)
    }

    pub fn is_byte_full(&self, byte_idx: usize) -> bool {
        self.byte_at(byte_idx) == 0xFF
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
    canonical_save_root: Arc<OnceLock<PathBuf>>,
    incumbent: Arc<incumbent::Incumbent>,
    pub files: Vec<MappedFile>,
    pub total_size: u64,
    pub piece_length: u64,
    pub piece_count: usize,
    pub pieces_v1: Arc<[[u8; 20]]>,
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
        Self::from_metainfo_with_layout_and_pieces(meta, save_path, layout, None)
    }

    /// Build a `PieceMap`, optionally sharing an existing `Arc<[[u8; 20]]>` slice to avoid
    /// duplicating SHA-1 piece hashes between `PieceMap` and `TorrentRuntimeEntry`.
    pub fn from_metainfo_with_layout_and_pieces(
        meta: &TorrentMetainfo,
        save_path: &Path,
        layout: TransferContentLayout,
        shared_pieces_v1: Option<Arc<[[u8; 20]]>>,
    ) -> Self {
        let mut cursor = 0u64;
        // An unresolved magnet's display name is a hint, never a file claim.
        let resolved = if meta.files.is_empty() && meta.total_piece_count() == 0 {
            Vec::new()
        } else {
            meta.resolved_file_paths_with_layout(save_path, layout)
        };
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
        let pieces_v1: Arc<[[u8; 20]]> =
            shared_pieces_v1.unwrap_or_else(|| Arc::from(meta.pieces_v1.as_slice()));
        let is_pure_v2 = pieces_v1.is_empty() && meta.protocol_version == TorrentVersion::V2;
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
        } else if !pieces_v1.is_empty() {
            pieces_v1.len()
        } else if meta.total_size > 0 && meta.piece_length > 0 {
            meta.total_size.div_ceil(piece_length) as usize
        } else {
            0
        };
        let canonical_save_root = Arc::new(OnceLock::new());
        let root_probe = if save_path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            save_path
        };
        if let Ok(canon) = std::fs::canonicalize(root_probe) {
            let _ = canonical_save_root.set(canon);
        }
        Self {
            save_root: save_path.to_path_buf(),
            canonical_save_root,
            incumbent: Arc::new(incumbent::Incumbent::new(meta.info_hash_v1)),
            files,
            total_size: meta.total_size,
            piece_length,
            piece_count,
            pieces_v1,
            v2_pieces,
            is_pure_v2,
        }
    }

    /// Return a compacted copy with `pieces_v1` dropped to an empty shared slice while
    /// preserving `piece_count` and file geometry for cold seeding.
    pub fn without_pieces_v1(&self) -> Self {
        let mut copy = self.clone();
        copy.pieces_v1 = Arc::from(&[][..]);
        copy
    }

    /// Return a copy with `pieces_v1` populated from a shared `Arc<[[u8; 20]]>` (e.g. reloaded
    /// lazily from `torrents/{hash}.torrent` on `Recheck`).
    pub fn with_pieces_v1(&self, pieces_v1: Arc<[[u8; 20]]>) -> Self {
        let mut copy = self.clone();
        if !copy.is_pure_v2 && !pieces_v1.is_empty() {
            copy.piece_count = pieces_v1.len();
        }
        copy.pieces_v1 = pieces_v1;
        copy
    }

    /// Returns the cached canonicalized `save_root` path, lazily computing it once `save_root` exists.
    pub fn canonical_save_root(&self) -> Option<&Path> {
        if let Some(p) = self.canonical_save_root.get() {
            return Some(p.as_path());
        }
        let root_probe = if self.save_root.as_os_str().is_empty() {
            Path::new(".")
        } else {
            self.save_root.as_path()
        };
        if let Ok(canon) = std::fs::canonicalize(root_probe) {
            let _ = self.canonical_save_root.set(canon);
            return self.canonical_save_root.get().map(PathBuf::as_path);
        }
        None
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
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut slices = Vec::new();
        let mut cursor = global_offset;
        let mut remaining = len;
        let start_idx = self
            .files
            .partition_point(|f| f.start_offset.saturating_add(f.length) <= cursor);
        for f in &self.files[start_idx..] {
            if remaining == 0 {
                break;
            }
            if f.length == 0 {
                continue;
            }
            if f.start_offset >= end {
                break;
            }
            let f_end = f.start_offset.saturating_add(f.length);
            if cursor >= f_end {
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
    generation: u64,
    info_hash: [u8; 20],
    piece: u32,
    begin: u32,
    len: u32,
}

impl CacheKey {
    /// Canonical, piece-relative read window. A v2 piece is already a single
    /// file. Clip v1 windows to the containing file, leaving split requests
    /// and padding to the ordinary slice reader. No allocation on a hit.
    fn window(self, map: &PieceMap, piece_sz: usize, limit: usize) -> Self {
        let block = BLOCK_SIZE as usize;
        let begin = self.begin as usize;
        let end = begin + self.len as usize;
        if !begin.is_multiple_of(block)
            || (self.len != BLOCK_SIZE && !(end == piece_sz && self.len < BLOCK_SIZE))
        {
            return self;
        }
        let width = limit.clamp(block, READ_AHEAD_BYTES) / block * block;
        let mut start = begin / width * width;
        let mut stop = start.saturating_add(width).min(piece_sz);
        if !map.is_pure_v2 {
            let piece_start = self.piece as u64 * map.piece_length;
            let offset = piece_start + begin as u64;
            let idx = map
                .files
                .partition_point(|f| f.start_offset.saturating_add(f.length) <= offset);
            let Some(file) = map.files.get(idx) else {
                return self;
            };
            let file_end = file.start_offset.saturating_add(file.length);
            if file.is_padding || offset < file.start_offset || file_end - offset < self.len as u64
            {
                return self;
            }
            start = start.max(file.start_offset.saturating_sub(piece_start) as usize);
            stop = stop.min((file_end - piece_start).min(piece_sz as u64) as usize);
        }
        Self {
            begin: start as u32,
            len: (stop - start) as u32,
            ..self
        }
    }

    fn view(self, window: Self, bytes: Bytes) -> Bytes {
        let offset = (self.begin - window.begin) as usize;
        bytes.slice(offset..offset + self.len as usize)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskCacheStats {
    pub max_bytes: usize,
    pub used_bytes: usize,
    /// Number of cached allocations, including whole read-ahead windows.
    pub entry_count: usize,
    pub hits: u64,
    pub misses: u64,
}

/// Pure-safe (`#![forbid(unsafe_code)]`) O(1) index-linked LRU map backed by a dense Vec arena.
#[derive(Debug)]
struct LruEntry<K, V> {
    key: K,
    value: V,
    prev: Option<usize>,
    next: Option<usize>,
}

#[derive(Debug)]
struct LruMap<K, V> {
    index: HashMap<K, usize>,
    nodes: Vec<Option<LruEntry<K, V>>>,
    free_list: Vec<usize>,
    head: Option<usize>, // MRU
    tail: Option<usize>, // LRU
}

impl<K: Eq + std::hash::Hash + Clone, V> LruMap<K, V> {
    fn new() -> Self {
        Self {
            index: HashMap::new(),
            nodes: Vec::new(),
            free_list: Vec::new(),
            head: None,
            tail: None,
        }
    }

    fn len(&self) -> usize {
        self.index.len()
    }

    fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        self.index.contains_key(key)
    }

    fn unlink(&mut self, idx: usize) {
        let (prev, next) = match self.nodes.get(idx).and_then(Option::as_ref) {
            Some(node) => (node.prev, node.next),
            None => return,
        };
        if let Some(p) = prev {
            if let Some(p_node) = self.nodes.get_mut(p).and_then(Option::as_mut) {
                p_node.next = next;
            }
        } else {
            self.head = next;
        }
        if let Some(n) = next {
            if let Some(n_node) = self.nodes.get_mut(n).and_then(Option::as_mut) {
                n_node.prev = prev;
            }
        } else {
            self.tail = prev;
        }
        if let Some(node) = self.nodes.get_mut(idx).and_then(Option::as_mut) {
            node.prev = None;
            node.next = None;
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        if let Some(node) = self.nodes.get_mut(idx).and_then(Option::as_mut) {
            node.prev = None;
            node.next = old_head;
        }
        if let Some(h) = old_head {
            if let Some(h_node) = self.nodes.get_mut(h).and_then(Option::as_mut) {
                h_node.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.unlink(idx);
        self.push_front(idx);
    }

    fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        let idx = *self.index.get(key)?;
        self.move_to_front(idx);
        self.nodes
            .get_mut(idx)
            .and_then(Option::as_mut)
            .map(|n| &mut n.value)
    }

    fn insert(&mut self, key: K, value: V) -> Option<V> {
        if let Some(&idx) = self.index.get(&key) {
            let old = self
                .nodes
                .get_mut(idx)
                .and_then(Option::as_mut)
                .map(|n| std::mem::replace(&mut n.value, value));
            self.move_to_front(idx);
            return old;
        }
        let entry = LruEntry {
            key: key.clone(),
            value,
            prev: None,
            next: None,
        };
        let idx = if let Some(slot) = self.free_list.pop() {
            if let Some(cell) = self.nodes.get_mut(slot) {
                *cell = Some(entry);
            }
            slot
        } else {
            let slot = self.nodes.len();
            self.nodes.push(Some(entry));
            slot
        };
        self.index.insert(key, idx);
        self.push_front(idx);
        None
    }

    fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        let idx = self.index.remove(key)?;
        self.unlink(idx);
        let entry = self.nodes.get_mut(idx).and_then(Option::take)?;
        self.free_list.push(idx);
        self.maybe_compact();
        Some(entry.value)
    }

    fn pop_lru(&mut self) -> Option<(K, V)> {
        let idx = self.tail?;
        self.unlink(idx);
        let entry = self.nodes.get_mut(idx).and_then(Option::take)?;
        self.index.remove(&entry.key);
        self.free_list.push(idx);
        self.maybe_compact();
        Some((entry.key, entry.value))
    }

    fn maybe_compact(&mut self) {
        if self.index.is_empty() {
            self.nodes.clear();
            self.free_list.clear();
            self.head = None;
            self.tail = None;
        }
    }
}

#[derive(Debug)]
struct BlockCacheShard {
    used_bytes: usize,
    hits: u64,
    misses: u64,
    lru: LruMap<CacheKey, Bytes>,
    /// Secondary index mapping `(info_hash, piece)` -> cached block keys in this shard
    /// so verified-piece write invalidation is O(1) when absent and O(blocks_in_piece) when present.
    piece_keys: HashMap<([u8; 20], u32), Vec<CacheKey>>,
}

impl BlockCacheShard {
    fn new() -> Self {
        Self {
            used_bytes: 0,
            hits: 0,
            misses: 0,
            lru: LruMap::new(),
            piece_keys: HashMap::new(),
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<Bytes> {
        if let Some(data) = self.lru.get_mut(key) {
            self.hits = self.hits.saturating_add(1);
            Some(data.clone())
        } else {
            self.misses = self.misses.saturating_add(1);
            None
        }
    }

    /// Insert `data` into this shard and return `(added_bytes, removed_bytes)` delta.
    fn insert(&mut self, key: CacheKey, data: Bytes) -> (usize, usize) {
        let sz = data.len();
        if let Some(old) = self.lru.insert(key, data) {
            let old_sz = old.len();
            self.used_bytes = self.used_bytes.saturating_sub(old_sz).saturating_add(sz);
            (sz, old_sz)
        } else {
            self.piece_keys
                .entry((key.info_hash, key.piece))
                .or_default()
                .push(key);
            self.used_bytes = self.used_bytes.saturating_add(sz);
            (sz, 0)
        }
    }

    fn pop_lru_bytes(&mut self) -> Option<usize> {
        let (k, data) = self.lru.pop_lru()?;
        let sz = data.len();
        self.used_bytes = self.used_bytes.saturating_sub(sz);
        self.detach_piece_key(&k);
        Some(sz)
    }

    fn detach_piece_key(&mut self, key: &CacheKey) {
        let pk = (key.info_hash, key.piece);
        let remove_entry = if let Some(list) = self.piece_keys.get_mut(&pk) {
            if let Some(pos) = list.iter().position(|existing| existing == key) {
                list.swap_remove(pos);
            }
            list.is_empty()
        } else {
            false
        };
        if remove_entry {
            self.piece_keys.remove(&pk);
        }
    }

    /// Remove all cached blocks belonging to `(info_hash, piece)` and return freed bytes.
    fn invalidate_piece(&mut self, info_hash: &[u8; 20], piece: u32) -> usize {
        let Some(keys) = self.piece_keys.remove(&(*info_hash, piece)) else {
            return 0;
        };
        let mut freed = 0usize;
        for k in keys {
            if let Some(data) = self.lru.remove(&k) {
                let sz = data.len();
                self.used_bytes = self.used_bytes.saturating_sub(sz);
                freed = freed.saturating_add(sz);
            }
        }
        freed
    }

    /// Remove all cached blocks belonging to `info_hash` and return freed bytes.
    fn invalidate_info_hash(&mut self, info_hash: &[u8; 20]) -> usize {
        let matching_pieces: Vec<u32> = self
            .piece_keys
            .keys()
            .filter_map(|(h, p)| if h == info_hash { Some(*p) } else { None })
            .collect();
        let mut freed = 0usize;
        for p in matching_pieces {
            freed = freed.saturating_add(self.invalidate_piece(info_hash, p));
        }
        freed
    }

    fn shrink_if_sparse(&mut self) {
        if self.lru.index.capacity() > self.lru.len().saturating_mul(2).max(16) {
            self.lru.index.shrink_to_fit();
        }
        if self.piece_keys.capacity() > self.piece_keys.len().saturating_mul(2).max(16) {
            self.piece_keys.shrink_to_fit();
        }
    }
}

/// 16-way sharded O(1) LRU block cache keyed by `info_hash[0] & 0x0F`.
#[derive(Debug)]
struct ShardedBlockCache {
    shards: [Mutex<BlockCacheShard>; BLOCK_CACHE_SHARDS],
    max_bytes: AtomicUsize,
    used_bytes: AtomicUsize,
    evict_cursor: AtomicUsize,
    reads: Mutex<HashMap<CacheKey, watch::Sender<Option<Bytes>>>>,
}

impl ShardedBlockCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::new(BlockCacheShard::new())),
            max_bytes: AtomicUsize::new(max_bytes.max(64 * 1024)),
            used_bytes: AtomicUsize::new(0),
            evict_cursor: AtomicUsize::new(0),
            reads: Mutex::new(HashMap::new()),
        }
    }

    #[inline]
    fn shard_index(info_hash: &[u8; 20]) -> usize {
        (info_hash[0] as usize) & (BLOCK_CACHE_SHARDS - 1)
    }

    fn get(&self, key: &CacheKey) -> Option<Bytes> {
        let idx = Self::shard_index(&key.info_hash);
        self.shards[idx].lock().ok()?.get(key)
    }

    fn insert(&self, key: CacheKey, data: Bytes) {
        let sz = data.len();
        let max_b = self.max_bytes.load(Ordering::Relaxed);
        if sz == 0 || sz > max_b {
            return;
        }
        let idx = Self::shard_index(&key.info_hash);
        let fair_share = (max_b / BLOCK_CACHE_SHARDS).max(sz);
        if let Ok(mut shard) = self.shards[idx].lock() {
            let (added, replaced) = shard.insert(key, data);
            self.adjust_used_bytes(added, replaced);
            // Fast O(1) local eviction while this shard exceeds its fair share and global cache is full.
            while self.used_bytes.load(Ordering::Relaxed) > max_b
                && shard.used_bytes > fair_share
                && shard.lru.len() > 1
            {
                let Some(freed) = shard.pop_lru_bytes() else {
                    break;
                };
                self.sub_used_bytes(freed);
            }
        }
        if self.used_bytes.load(Ordering::Relaxed) > max_b {
            self.evict_global_down_to(max_b);
        }
    }

    /// Recheck under the same lock that serializes publication and invalidation.
    /// Reserve before waiting for a permit so queued reads can also be invalidated.
    fn start_read(self: &Arc<Self>, key: CacheKey) -> Result<ReadStart> {
        let mut active = self
            .reads
            .lock()
            .map_err(|_| MonarrError::Internal("read registry poisoned".into()))?;
        if let Some(tx) = active.get(&key) {
            return Ok(ReadStart::Wait(tx.subscribe()));
        }
        let idx = Self::shard_index(&key.info_hash);
        let mut shard = self.shards[idx]
            .lock()
            .map_err(|_| MonarrError::Internal("block cache poisoned".into()))?;
        // Initial lookup already counted this request.
        if let Some(bytes) = shard.lru.get_mut(&key) {
            return Ok(ReadStart::Ready(bytes.clone()));
        }
        let (tx, rx) = watch::channel(None);
        active.insert(key, tx);
        Ok(ReadStart::Load(ReadJob {
            cache: Arc::clone(self),
            key,
            rx,
            queued: true,
        }))
    }

    fn invalidate_piece(&self, info_hash: &[u8; 20], piece: u32) {
        let mut active = self.reads.lock().unwrap_or_else(|e| e.into_inner());
        active.retain(|key, _| &key.info_hash != info_hash || key.piece != piece);
        let idx = Self::shard_index(info_hash);
        if let Ok(mut shard) = self.shards[idx].lock() {
            let freed = shard.invalidate_piece(info_hash, piece);
            self.sub_used_bytes(freed);
        }
    }

    fn invalidate_info_hash(&self, info_hash: &[u8; 20]) {
        let mut active = self.reads.lock().unwrap_or_else(|e| e.into_inner());
        active.retain(|key, _| &key.info_hash != info_hash);
        let idx = Self::shard_index(info_hash);
        if let Ok(mut shard) = self.shards[idx].lock() {
            let freed = shard.invalidate_info_hash(info_hash);
            self.sub_used_bytes(freed);
        }
    }

    fn set_max_bytes(&self, new_max: usize) {
        let clamped = new_max.max(64 * 1024);
        self.max_bytes.store(clamped, Ordering::Relaxed);
        self.evict_global_down_to(clamped);
        for s in &self.shards {
            if let Ok(mut shard) = s.lock() {
                shard.shrink_if_sparse();
            }
        }
    }

    fn stats(&self) -> DiskCacheStats {
        let mut used = 0usize;
        let mut entry_count = 0usize;
        let mut hits = 0u64;
        let mut misses = 0u64;
        for s in &self.shards {
            if let Ok(shard) = s.lock() {
                used = used.saturating_add(shard.used_bytes);
                entry_count = entry_count.saturating_add(shard.lru.len());
                hits = hits.saturating_add(shard.hits);
                misses = misses.saturating_add(shard.misses);
            }
        }
        DiskCacheStats {
            max_bytes: self.max_bytes.load(Ordering::Relaxed),
            used_bytes: used,
            entry_count,
            hits,
            misses,
        }
    }

    fn evict_global_down_to(&self, limit: usize) {
        let mut empty_streak = 0usize;
        while self.used_bytes.load(Ordering::Relaxed) > limit && empty_streak < BLOCK_CACHE_SHARDS {
            let idx = self.evict_cursor.fetch_add(1, Ordering::Relaxed) & (BLOCK_CACHE_SHARDS - 1);
            let mut freed_any = false;
            if let Ok(mut shard) = self.shards[idx].lock() {
                if let Some(freed) = shard.pop_lru_bytes() {
                    self.sub_used_bytes(freed);
                    freed_any = true;
                }
            }
            if freed_any {
                empty_streak = 0;
            } else {
                empty_streak += 1;
            }
        }
    }

    #[inline]
    fn adjust_used_bytes(&self, added: usize, removed: usize) {
        if added >= removed {
            let diff = added - removed;
            if diff > 0 {
                self.used_bytes.fetch_add(diff, Ordering::Relaxed);
            }
        } else {
            self.sub_used_bytes(removed - added);
        }
    }

    #[inline]
    fn sub_used_bytes(&self, freed: usize) {
        if freed == 0 {
            return;
        }
        let _ = self
            .used_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(freed))
            });
    }
}

enum ReadStart {
    Ready(Bytes),
    Wait(watch::Receiver<Option<Bytes>>),
    Load(ReadJob),
}

/// Owned by the blocking closure. Dropping the peer future cannot free
/// its slot early or leave another peer waiting for a cancelled leader.
struct ReadJob {
    cache: Arc<ShardedBlockCache>,
    key: CacheKey,
    // Only the registry owns a sender. Removing a key immediately closes
    // that generation's channel, even if the blocking read is still running.
    rx: watch::Receiver<Option<Bytes>>,
    queued: bool,
}

impl ReadJob {
    fn publish(&self, bytes: &Bytes) -> Result<()> {
        let mut active = self
            .cache
            .reads
            .lock()
            .map_err(|_| MonarrError::Internal("read registry poisoned".into()))?;
        if self.rx.has_changed().is_err() {
            return Err(MonarrError::Storage("upload read invalidated".into()));
        }
        // One LRU entry per allocation. A hot 16 KiB view can no longer
        // pin a 256 KiB backing store charged as just one block.
        self.cache.insert(self.key, bytes.clone());
        if let Some(tx) = active.remove(&self.key) {
            let _ = tx.send(Some(bytes.clone()));
        }
        Ok(())
    }
}

impl Drop for ReadJob {
    fn drop(&mut self) {
        if self.rx.has_changed().is_err() {
            return;
        }
        let mut active = self.cache.reads.lock().unwrap_or_else(|e| e.into_inner());
        // Check again under the lock so an invalidated job never removes
        // its replacement. On I/O error or panic, closing wakes all waiters.
        if self.rx.has_changed().is_ok() {
            if let Some(tx) = active.remove(&self.key) {
                if self.queued {
                    // The leader disconnected before dispatch. Let a follower
                    // reserve the window instead of losing its request.
                    let _ = tx.send(None);
                }
            }
        }
    }
}

#[derive(Debug)]
struct FilePoolInner {
    max_open: usize,
    handles: LruMap<PathBuf, (Arc<File>, bool, u64)>,
}

#[derive(Debug)]
struct FileHandlePool {
    inner: Mutex<FilePoolInner>,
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
    let file = opts.open(path)?;
    if need_write {
        require_exclusive(&file)?;
    }
    Ok(file)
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
        opts.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    let file = opts.open(path)?;
    if write {
        require_exclusive(&file)?;
    }
    Ok(file)
}

/// A shared payload is intentionally read-only. Report a distinct permanent
/// error so a writable directory probe never retries this torrent automatically.
#[derive(Debug)]
struct ProtectedPayload(&'static str);

impl std::fmt::Display for ProtectedPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ProtectedPayload {}

pub(crate) fn is_protected_payload_error(error: &MonarrError) -> bool {
    matches!(error, MonarrError::Io(e) if e.get_ref().is_some_and(|inner| inner.is::<ProtectedPayload>()))
}

fn boundary_hold() -> MonarrError {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        ProtectedPayload(
            "Selection requires a boundary copy. Keep the existing seed or select whole pieces.",
        ),
    )
    .into()
}

// A skipped range may already be available through a legacy partfile or
// the ordinary file. Reuse it only if byte-exact. Bound the scratch buffer.
fn check_skipped_range(
    map: &PieceMap,
    piece: u32,
    slice: &FileSlice,
    expected: &[u8],
    partfile: Option<&(Arc<PartfileStore>, String)>,
) -> Result<()> {
    let legacy = match partfile {
        Some((store, hash)) => store
            .slice_reader(hash, piece, slice.file_idx, 0, expected.len())
            .map_err(|_| boundary_hold())?,
        None => None,
    };
    let (file, mut offset) = if let Some(slot) = legacy {
        slot
    } else {
        ensure_no_symlink_escape_with_canon(
            &map.save_root,
            map.canonical_save_root(),
            &slice.path,
        )?;
        let file = open_existing_nofollow(&slice.path, false).map_err(|_| boundary_hold())?;
        (Arc::new(file), slice.file_offset)
    };
    let mut buffer = vec![0; expected.len().min(64 * 1024)];
    for chunk in expected.chunks(64 * 1024) {
        let data = &mut buffer[..chunk.len()];
        read_exact_at_file(&file, offset, data).map_err(|_| boundary_hold())?;
        if data != chunk {
            return Err(boundary_hold());
        }
        offset = offset
            .checked_add(chunk.len() as u64)
            .ok_or_else(boundary_hold)?;
    }
    Ok(())
}

fn check_links(count: u64) -> std::io::Result<()> {
    if count != 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            ProtectedPayload(
                "Shared payload is read-only. Verify the existing seed before resuming.",
            ),
        ));
    }
    Ok(())
}

fn require_exclusive(file: &File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        check_links(file.metadata()?.nlink())
    }
    #[cfg(windows)]
    {
        check_links(winapi_util::file::information(file)?.number_of_links())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        check_links(0)
    }
}

pub(crate) fn check_piece_destination(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    let check = std::fs::symlink_metadata(path).and_then(|m| {
        use std::os::unix::fs::MetadataExt;
        check_links(m.nlink())
    });
    #[cfg(not(unix))]
    let check = open_existing_nofollow(path, false).and_then(|f| require_exclusive(&f));
    match check {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

impl FileHandlePool {
    fn new(max_open: usize, counters: Option<Arc<BtTelemetryCounters>>) -> Self {
        Self {
            inner: Mutex::new(FilePoolInner {
                max_open: max_open.max(4),
                handles: LruMap::new(),
            }),
            counters,
        }
    }

    fn max_open(&self) -> usize {
        self.inner
            .lock()
            .map(|g| g.max_open)
            .unwrap_or(DEFAULT_OPEN_FILES)
    }

    fn insert_handle(&self, path: &Path, arc_file: Arc<File>, writable: bool, generation: u64) {
        if let Ok(mut g) = self.inner.lock() {
            if !g.handles.contains_key(path) {
                while g.handles.len() >= g.max_open {
                    if g.handles.pop_lru().is_none() {
                        break;
                    }
                }
            }
            g.handles
                .insert(path.to_path_buf(), (arc_file, writable, generation));
        }
    }

    fn get_or_open_with_canon(
        &self,
        map: &PieceMap,
        canon_save_root: Option<&Path>,
        slice: &FileSlice,
        need_write: bool,
    ) -> Result<Arc<File>> {
        let path = slice.path.as_path();
        // A writable cached descriptor must obey subsequent pool enrollment too.
        if need_write {
            monarr_storage::payload::guard_legacy_path(path)?;
        }
        #[cfg(any(test, feature = "bt-chaos-hooks"))]
        crate::chaos_hooks::check_fault(crate::chaos_hooks::StorageFaultOp::Open, path)?;

        if let Ok(mut g) = self.inner.lock() {
            if let Some((file, writable, generation)) = g.handles.get_mut(path) {
                if *generation == map.incumbent.generation && (!need_write || *writable) {
                    if need_write {
                        require_exclusive(file)?;
                    }
                    if let Some(ref c) = self.counters {
                        c.file_pool_hits.fetch_add(1, Ordering::Relaxed);
                    }
                    return Ok(Arc::clone(file));
                }
            }
        }

        if let Some(ref c) = self.counters {
            c.file_pool_misses.fetch_add(1, Ordering::Relaxed);
        }
        ensure_no_symlink_escape_with_canon(&map.save_root, canon_save_root, path)?;
        if need_write {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let opened = open_file_nofollow(path, need_write)?;
        if !need_write {
            map.remember_handle(slice.file_idx, &opened);
        }
        let arc_file = Arc::new(opened);
        self.insert_handle(
            path,
            Arc::clone(&arc_file),
            need_write,
            map.incumbent.generation,
        );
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
    require_exclusive(file)?;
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

/// Size-classed reusable bounded pool of full-piece byte buffers to avoid `musl` `>= 128 KiB`
/// `mmap`/`munmap` page-fault and TLB-shootdown churn on every completed piece.
///
/// Buffers are grouped by exact piece size (`BTreeMap<usize, Vec<Vec<u8>>>`) with LRU eviction of
/// unused size classes so 4 MiB–16 MiB piece buffers reuse reliably under a bounded byte cap.
#[derive(Debug)]
struct PieceBufferPoolInner {
    buckets: BTreeMap<usize, Vec<Vec<u8>>>,
    /// Ordered from least-recently-used size class (front) to most-recently-used (back).
    class_lru: Vec<usize>,
    total_count: usize,
    total_bytes: usize,
    max_pooled: usize,
    max_pooled_bytes: usize,
}

impl PieceBufferPoolInner {
    fn touch_class(&mut self, sz: usize) {
        if let Some(pos) = self.class_lru.iter().position(|&s| s == sz) {
            self.class_lru.remove(pos);
        }
        self.class_lru.push(sz);
    }

    fn evict_one_other_class(&mut self, avoid_size: Option<usize>) -> bool {
        let victim_pos = self.class_lru.iter().position(|&s| {
            Some(s) != avoid_size && self.buckets.get(&s).is_some_and(|v| !v.is_empty())
        });
        let Some(pos) = victim_pos else {
            return false;
        };
        let victim_sz = self.class_lru[pos];
        if let Some(bucket) = self.buckets.get_mut(&victim_sz) {
            if let Some(removed) = bucket.pop() {
                self.total_count = self.total_count.saturating_sub(1);
                self.total_bytes = self.total_bytes.saturating_sub(removed.len());
                if bucket.is_empty() {
                    self.buckets.remove(&victim_sz);
                    self.class_lru.remove(pos);
                }
                return true;
            }
        }
        false
    }
}

#[derive(Debug)]
pub struct PieceBufferPool {
    state: Mutex<PieceBufferPoolInner>,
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
            state: Mutex::new(PieceBufferPoolInner {
                buckets: BTreeMap::new(),
                class_lru: Vec::new(),
                total_count: 0,
                total_bytes: 0,
                max_pooled,
                max_pooled_bytes,
            }),
        }
    }

    /// Shared global size-classed piece buffer pool sized for 4 MiB–16 MiB private-tracker pieces
    /// (default 32 buffers / 48 MiB byte cap).
    pub fn global() -> &'static Arc<Self> {
        static GLOBAL_POOL: OnceLock<Arc<PieceBufferPool>> = OnceLock::new();
        GLOBAL_POOL.get_or_init(|| Arc::new(Self::with_byte_cap(32, 48 * 1024 * 1024)))
    }

    pub fn acquire(&self, len: usize) -> Vec<u8> {
        if len > 0 {
            if let Ok(mut g) = self.state.lock() {
                let popped = if let Some(bucket) = g.buckets.get_mut(&len) {
                    let b = bucket.pop();
                    let now_empty = bucket.is_empty();
                    if now_empty {
                        g.buckets.remove(&len);
                        if let Some(pos) = g.class_lru.iter().position(|&s| s == len) {
                            g.class_lru.remove(pos);
                        }
                    } else {
                        g.touch_class(len);
                    }
                    b
                } else {
                    None
                };
                if let Some(buf) = popped {
                    g.total_count = g.total_count.saturating_sub(1);
                    g.total_bytes = g.total_bytes.saturating_sub(buf.len());
                    return buf;
                }
            }
        }
        vec![0u8; len]
    }

    pub fn release(&self, buf: Vec<u8>) {
        let sz = buf.len();
        if sz == 0 {
            return;
        }
        if let Ok(mut g) = self.state.lock() {
            if g.max_pooled == 0 || sz > g.max_pooled_bytes {
                return;
            }
            // Evict least-recently-used *other* size classes if needed to make room for an active
            // piece size class without churning buffers of the same size class.
            while g.total_count >= g.max_pooled
                || g.total_bytes.saturating_add(sz) > g.max_pooled_bytes
            {
                if !g.evict_one_other_class(Some(sz)) {
                    return;
                }
            }
            g.total_count = g.total_count.saturating_add(1);
            g.total_bytes = g.total_bytes.saturating_add(sz);
            g.buckets.entry(sz).or_default().push(buf);
            g.touch_class(sz);
        }
    }

    pub fn set_max_pooled_bytes(&self, new_max_bytes: usize) {
        if let Ok(mut g) = self.state.lock() {
            g.max_pooled_bytes = new_max_bytes;
            while g.total_bytes > g.max_pooled_bytes {
                if !g.evict_one_other_class(None) {
                    break;
                }
            }
        }
    }

    pub fn max_pooled_bytes(&self) -> usize {
        self.state.lock().map(|g| g.max_pooled_bytes).unwrap_or(0)
    }

    pub fn clear(&self) {
        if let Ok(mut g) = self.state.lock() {
            g.buckets.clear();
            g.class_lru.clear();
            g.total_count = 0;
            g.total_bytes = 0;
        }
    }

    pub fn len(&self) -> usize {
        self.state.lock().map(|g| g.total_count).unwrap_or(0)
    }

    pub fn pooled_bytes(&self) -> usize {
        self.state.lock().map(|g| g.total_bytes).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Safe `fallocate` helper: reserves contiguous extents on supported filesystems (ext4/XFS)
/// and falls back cleanly to sparse allocation (`Ok(false)`) on unsupported filesystems/OSes
/// (`ENOTSUP`/`EOPNOTSUPP`/`ENOSYS`/`EINVAL`) while propagating hard disk errors (`ENOSPC`/`EDQUOT`).
pub fn fallocate_file(file: &File, len: u64, mode: PreallocationMode) -> std::io::Result<bool> {
    if len == 0 || matches!(mode, PreallocationMode::Sparse) {
        return Ok(false);
    }
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    {
        require_exclusive(file)?;
        if matches!(mode, PreallocationMode::Auto) && is_cow_or_virtual_fs(file) {
            return Ok(false);
        }
        match rustix::fs::fallocate(file, rustix::fs::FallocateFlags::empty(), 0, len) {
            Ok(()) => Ok(true),
            Err(e)
                if e == rustix::io::Errno::OPNOTSUPP
                    || e == rustix::io::Errno::NOSYS
                    || e == rustix::io::Errno::INVAL =>
            {
                Ok(false)
            }
            Err(e) => Err(std::io::Error::from_raw_os_error(e.raw_os_error())),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    {
        let _ = file;
        Ok(false)
    }
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
fn is_cow_or_virtual_fs(file: &File) -> bool {
    // Btrfs (0x9123683E), ZFS (0x2FC12FC1), tmpfs (0x01021994), FUSE (0x65735546).
    const BTRFS_SUPER_MAGIC: u64 = 0x9123_683E;
    const ZFS_SUPER_MAGIC: u64 = 0x2FC1_2FC1;
    const TMPFS_MAGIC: u64 = 0x0102_1994;
    match rustix::fs::fstatfs(file) {
        Ok(st) => {
            let magic = st.f_type as u64;
            matches!(magic, BTRFS_SUPER_MAGIC | ZFS_SUPER_MAGIC | TMPFS_MAGIC)
        }
        Err(_) => false,
    }
}

fn statvfs_available_bytes_direct(path: &Path) -> Result<u64> {
    #[cfg(any(test, feature = "bt-chaos-hooks"))]
    crate::chaos_hooks::check_fault(crate::chaos_hooks::StorageFaultOp::StatSpace, path)?;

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
    #[cfg(unix)]
    {
        let st = rustix::fs::statvfs(probe)
            .map_err(|e| MonarrError::Io(std::io::Error::from_raw_os_error(e.raw_os_error())))?;
        let block_size = if st.f_frsize > 0 {
            st.f_frsize as u128
        } else {
            st.f_bsize as u128
        };
        let avail = (st.f_bavail as u128).saturating_mul(block_size);
        Ok(u64::try_from(avail).unwrap_or(u64::MAX))
    }
    #[cfg(not(unix))]
    {
        let _ = probe;
        Err(MonarrError::Storage(
            "statvfs is unsupported on this platform".into(),
        ))
    }
}

#[derive(Debug, Clone)]
enum MountProbeResult {
    Ok(u64),
    Err(String, Option<std::io::ErrorKind>),
}

impl MountProbeResult {
    fn from_result(res: &Result<u64>) -> Self {
        match res {
            Ok(v) => Self::Ok(*v),
            Err(MonarrError::Io(e)) => Self::Err(e.to_string(), Some(e.kind())),
            Err(e) => Self::Err(e.to_string(), None),
        }
    }

    fn to_result(&self) -> Result<u64> {
        match self {
            Self::Ok(v) => Ok(*v),
            Self::Err(msg, Some(kind)) => {
                Err(MonarrError::Io(std::io::Error::new(*kind, msg.clone())))
            }
            Self::Err(msg, None) => Err(MonarrError::Storage(msg.clone())),
        }
    }
}

struct InFlightProbe {
    result: Mutex<Option<MountProbeResult>>,
    cv: Condvar,
}

#[derive(Default)]
struct MountCacheSlot {
    cached: Option<(u64, Instant)>,
    in_flight: Option<Arc<InFlightProbe>>,
}

/// 15-second single-flight per-mount free-space cache backed by pure-safe `rustix::fs::statvfs`.
///
/// Guarantees:
/// - Zero subprocess forks (`df -Pk` removed).
/// - Paths with spaces, quotes, or unicode work natively.
/// - At most ONE in-flight probe per mount key; concurrent callers share the in-flight probe and
///   time out cleanly after `probe_timeout` so a hung NFS/SMB NAS mount never exhausts the Tokio
///   blocking thread pool or blocks healthy sibling mounts.
pub struct MountSpaceCache {
    ttl: Duration,
    probe_timeout: Duration,
    entries: Mutex<HashMap<PathBuf, MountCacheSlot>>,
}

impl MountSpaceCache {
    pub fn new(ttl: Duration, probe_timeout: Duration) -> Self {
        Self {
            ttl,
            probe_timeout,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn available_bytes(&self, path: &Path) -> Result<u64> {
        self.available_bytes_with_probe(path, statvfs_available_bytes_direct)
    }

    /// Force an uncached `statvfs` probe and update the cached value on success.
    pub fn probe_fresh(&self, path: &Path) -> Result<u64> {
        let res = statvfs_available_bytes_direct(path);
        if let Ok(bytes) = res {
            if let Ok(mut map) = self.entries.lock() {
                let slot = map.entry(path.to_path_buf()).or_default();
                slot.cached = Some((bytes, Instant::now()));
            }
        }
        res
    }

    pub fn invalidate(&self, path: &Path) {
        if let Ok(mut map) = self.entries.lock() {
            if let Some(slot) = map.get_mut(path) {
                slot.cached = None;
            }
        }
    }

    pub fn clear(&self) {
        if let Ok(mut map) = self.entries.lock() {
            map.clear();
        }
    }

    fn available_bytes_with_probe<F>(&self, path: &Path, probe_fn: F) -> Result<u64>
    where
        F: FnOnce(&Path) -> Result<u64>,
    {
        let key = path.to_path_buf();
        let existing_flight: Option<Arc<InFlightProbe>>;
        let our_flight: Option<Arc<InFlightProbe>>;
        {
            let mut map = self
                .entries
                .lock()
                .map_err(|_| MonarrError::Internal("mount space cache lock poisoned".into()))?;
            let slot = map.entry(key.clone()).or_default();
            if let Some((bytes, fetched_at)) = slot.cached {
                if fetched_at.elapsed() < self.ttl {
                    return Ok(bytes);
                }
            }
            if let Some(ref flight) = slot.in_flight {
                existing_flight = Some(Arc::clone(flight));
                our_flight = None;
            } else {
                let flight = Arc::new(InFlightProbe {
                    result: Mutex::new(None),
                    cv: Condvar::new(),
                });
                slot.in_flight = Some(Arc::clone(&flight));
                existing_flight = None;
                our_flight = Some(flight);
            }
        }

        if let Some(flight) = existing_flight {
            let Ok(mut guard) = flight.result.lock() else {
                return Err(MonarrError::Internal(
                    "mount probe wait lock poisoned".into(),
                ));
            };
            let deadline = Instant::now() + self.probe_timeout;
            while guard.is_none() {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(MonarrError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "mount space probe timed out waiting on hung mount '{}'",
                            path.display()
                        ),
                    )));
                };
                match flight.cv.wait_timeout(guard, rem) {
                    Ok((g, timeout_res)) => {
                        guard = g;
                        if timeout_res.timed_out() && guard.is_none() {
                            return Err(MonarrError::Io(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                format!(
                                    "mount space probe timed out waiting on hung mount '{}'",
                                    path.display()
                                ),
                            )));
                        }
                    }
                    Err(_) => {
                        return Err(MonarrError::Internal("mount probe condvar poisoned".into()));
                    }
                }
            }
            return match guard.as_ref() {
                Some(r) => r.to_result(),
                None => Err(MonarrError::Storage(
                    "mount probe returned no result".into(),
                )),
            };
        }

        // We own the single-flight probe for `key`. Ensure cleanup even on early return.
        struct FlightGuard<'a> {
            cache: &'a MountSpaceCache,
            key: PathBuf,
            flight: Arc<InFlightProbe>,
            completed: bool,
        }
        impl Drop for FlightGuard<'_> {
            fn drop(&mut self) {
                if !self.completed {
                    if let Ok(mut map) = self.cache.entries.lock() {
                        if let Some(slot) = map.get_mut(&self.key) {
                            if slot
                                .in_flight
                                .as_ref()
                                .is_some_and(|f| Arc::ptr_eq(f, &self.flight))
                            {
                                slot.in_flight = None;
                            }
                        }
                    }
                    if let Ok(mut g) = self.flight.result.lock() {
                        if g.is_none() {
                            *g = Some(MountProbeResult::Err(
                                "mount space probe aborted".into(),
                                None,
                            ));
                        }
                    }
                    self.flight.cv.notify_all();
                }
            }
        }

        let Some(flight) = our_flight else {
            return Err(MonarrError::Internal("missing single-flight slot".into()));
        };
        let mut guard = FlightGuard {
            cache: self,
            key: key.clone(),
            flight: Arc::clone(&flight),
            completed: false,
        };

        let res = probe_fn(path);
        let probe_res = MountProbeResult::from_result(&res);

        if let Ok(mut map) = self.entries.lock() {
            let slot = map.entry(key).or_default();
            if let Ok(bytes) = res {
                slot.cached = Some((bytes, Instant::now()));
            }
            if slot
                .in_flight
                .as_ref()
                .is_some_and(|f| Arc::ptr_eq(f, &flight))
            {
                slot.in_flight = None;
            }
        }
        if let Ok(mut r) = flight.result.lock() {
            *r = Some(probe_res);
        }
        flight.cv.notify_all();
        guard.completed = true;
        res
    }
}

/// Returns the process-wide 15s single-flight `MountSpaceCache`.
pub fn global_mount_space_cache() -> &'static MountSpaceCache {
    static CACHE: OnceLock<MountSpaceCache> = OnceLock::new();
    CACHE.get_or_init(|| MountSpaceCache::new(MOUNT_SPACE_CACHE_TTL, MOUNT_SPACE_PROBE_TIMEOUT))
}

/// Query free disk bytes using pure-safe `rustix::fs::statvfs` backed by a 15-second
/// single-flight per-mount cache (zero subprocesses, safe on paths with spaces, isolates hung mounts).
pub fn available_disk_bytes(path: &Path) -> Result<u64> {
    global_mount_space_cache().available_bytes(path)
}

/// Uncached pure-safe `rustix::fs::statvfs` free-space probe (updates the global cache on success).
pub fn available_disk_bytes_uncached(path: &Path) -> Result<u64> {
    global_mount_space_cache().probe_fresh(path)
}

/// Reject any torrent file or parent directory path that escapes `save_root` via
/// path traversal (`..`) or a pre-existing symlink strictly inside `save_root`.
/// Ancestor symlinks *above* `save_root` (e.g. macOS `/var -> /private/var`) are allowed.
pub fn ensure_no_symlink_escape(save_root: &Path, target: &Path) -> Result<()> {
    ensure_no_symlink_escape_with_canon(save_root, None, target)
}

fn ensure_no_symlink_escape_with_canon(
    save_root: &Path,
    cached_canon_root: Option<&Path>,
    target: &Path,
) -> Result<()> {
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
    let mut missing = false;

    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(part) => {
                cur.push(part);
                if !missing {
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
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            missing = true;
                        }
                        Err(e) => {
                            return Err(MonarrError::Io(e));
                        }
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
        let owned_canon_root;
        let canon_root_opt = if let Some(cached) = cached_canon_root {
            Some(cached)
        } else {
            let root_probe = if save_root.as_os_str().is_empty() {
                Path::new(".")
            } else {
                save_root
            };
            match std::fs::canonicalize(root_probe) {
                Ok(p) => {
                    owned_canon_root = p;
                    Some(owned_canon_root.as_path())
                }
                Err(_) => None,
            }
        };
        if let (Some(canon_root), Ok(canon_existing)) =
            (canon_root_opt, std::fs::canonicalize(&existing))
        {
            if !canon_existing.starts_with(canon_root) {
                return Err(MonarrError::Storage(format!(
                    "canonical path '{}' escapes save_root '{}'",
                    canon_existing.display(),
                    canon_root.display()
                )));
            }
        }
    }

    // This guard is also shared by preallocation, rename, delete, move and
    // piece writes. Only the storage owner may operate inside a pool.
    monarr_storage::payload::guard_legacy_path(target)?;
    Ok(())
}

/// Snapshot of live disk I/O latency EMAs, hash verification depth, and dynamic write queue
/// utilization exposed by `DiskIoEngine::io_metrics`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiskIoMetricsSnapshot {
    pub read_latency_us_ema: u64,
    pub write_latency_us_ema: u64,
    pub fsync_latency_us_ema: u64,
    pub hash_queue_depth: u64,
    pub write_queue_in_use_bytes: u64,
    pub write_queue_limit_bytes: u64,
    pub write_workers_active: u64,
    pub write_workers_target: u64,
    pub read_ops_total: u64,
    pub write_ops_total: u64,
    pub fsync_ops_total: u64,
}

#[derive(Default)]
struct DiskIoMetrics {
    read_latency_us_ema: AtomicU64,
    write_latency_us_ema: AtomicU64,
    fsync_latency_us_ema: AtomicU64,
    hash_queue_depth: AtomicU64,
    read_ops_total: AtomicU64,
    write_ops_total: AtomicU64,
    fsync_ops_total: AtomicU64,
}

impl DiskIoMetrics {
    fn record_ema(slot: &AtomicU64, sample_us: u64) {
        let mut prev = slot.load(Ordering::Relaxed);
        loop {
            let next = if prev == 0 {
                sample_us.max(1)
            } else {
                (prev.saturating_mul(7).saturating_add(sample_us)) / 8
            };
            match slot.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(cur) => prev = cur,
            }
        }
    }

    fn record_read(&self, elapsed: Duration) {
        let us = elapsed.as_micros().min(u64::MAX as u128) as u64;
        Self::record_ema(&self.read_latency_us_ema, us);
        self.read_ops_total.fetch_add(1, Ordering::Relaxed);
    }

    fn record_write(&self, elapsed: Duration) {
        let us = elapsed.as_micros().min(u64::MAX as u128) as u64;
        Self::record_ema(&self.write_latency_us_ema, us);
        self.write_ops_total.fetch_add(1, Ordering::Relaxed);
    }

    fn record_fsync(&self, elapsed: Duration) {
        let us = elapsed.as_micros().min(u64::MAX as u128) as u64;
        Self::record_ema(&self.fsync_latency_us_ema, us);
        self.fsync_ops_total.fetch_add(1, Ordering::Relaxed);
    }
}

struct HashQueueGuard(Arc<DiskIoMetrics>);

impl HashQueueGuard {
    fn enter(metrics: &Arc<DiskIoMetrics>) -> Self {
        metrics.hash_queue_depth.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(metrics))
    }
}

impl Drop for HashQueueGuard {
    fn drop(&mut self) {
        self.0.hash_queue_depth.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Dynamic byte-budget gate actuated by `dials.write_queue_max_mib` so shrinking the dial
/// immediately bounds pending write bytes without recreating `DiskIoEngine`.
struct DynamicWriteBudget {
    in_use: Mutex<usize>,
    notify: Notify,
    fallback_max_bytes: usize,
    dials: Option<Arc<BtTuningDials>>,
}

impl DynamicWriteBudget {
    fn new(fallback_max_bytes: usize, dials: Option<Arc<BtTuningDials>>) -> Self {
        Self {
            in_use: Mutex::new(0),
            notify: Notify::new(),
            fallback_max_bytes: fallback_max_bytes.max(1024 * 1024),
            dials,
        }
    }

    fn limit_bytes(&self) -> usize {
        if let Some(ref d) = self.dials {
            let mib = d.write_queue_max_mib.load(Ordering::Relaxed);
            if mib > 0 {
                return (mib as usize).saturating_mul(1024 * 1024);
            }
        }
        self.fallback_max_bytes
    }

    fn in_use_bytes(&self) -> usize {
        self.in_use.lock().map(|g| *g).unwrap_or(0)
    }

    fn notify_limit_changed(&self) {
        self.notify.notify_waiters();
    }

    async fn acquire(self: &Arc<Self>, bytes: usize) -> Result<WriteBudgetGuard> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut in_use = self
                    .in_use
                    .lock()
                    .map_err(|_| MonarrError::Internal("write budget mutex poisoned".into()))?;
                let limit = self.limit_bytes();
                let need = bytes.clamp(1, limit);
                if in_use.saturating_add(need) <= limit {
                    *in_use = in_use.saturating_add(need);
                    return Ok(WriteBudgetGuard {
                        budget: Arc::clone(self),
                        bytes: need,
                    });
                }
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }
    }
}

/// RAII permit releasing reserved bytes back to `DynamicWriteBudget` on drop.
pub struct WriteBudgetGuard {
    budget: Arc<DynamicWriteBudget>,
    bytes: usize,
}

impl Drop for WriteBudgetGuard {
    fn drop(&mut self) {
        if let Ok(mut in_use) = self.budget.in_use.lock() {
            *in_use = in_use.saturating_sub(self.bytes);
        }
        self.budget.notify.notify_waiters();
    }
}

/// Dynamic concurrency gate actuated by `dials.write_workers_target`.
struct DynamicWorkerGate {
    in_flight: Mutex<usize>,
    notify: Notify,
    fallback_max_workers: usize,
    dials: Option<Arc<BtTuningDials>>,
}

impl DynamicWorkerGate {
    fn new(fallback_max_workers: usize, dials: Option<Arc<BtTuningDials>>) -> Self {
        Self {
            in_flight: Mutex::new(0),
            notify: Notify::new(),
            fallback_max_workers: fallback_max_workers.clamp(1, 16),
            dials,
        }
    }

    fn target_workers(&self) -> usize {
        if let Some(ref d) = self.dials {
            let target = d.write_workers_target.load(Ordering::Relaxed);
            if target > 0 {
                return (target as usize).clamp(1, 16);
            }
        }
        self.fallback_max_workers
    }

    fn active_workers(&self) -> usize {
        self.in_flight.lock().map(|g| *g).unwrap_or(0)
    }

    fn notify_limit_changed(&self) {
        self.notify.notify_waiters();
    }

    async fn acquire(self: &Arc<Self>) -> Result<WriteWorkerGuard> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut active = self
                    .in_flight
                    .lock()
                    .map_err(|_| MonarrError::Internal("write worker mutex poisoned".into()))?;
                let limit = self.target_workers();
                if *active < limit {
                    *active = active.saturating_add(1);
                    return Ok(WriteWorkerGuard {
                        gate: Arc::clone(self),
                    });
                }
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }
    }
}

struct WriteWorkerGuard {
    gate: Arc<DynamicWorkerGate>,
}

impl Drop for WriteWorkerGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = self.gate.in_flight.lock() {
            *active = active.saturating_sub(1);
        }
        self.gate.notify.notify_waiters();
    }
}

#[derive(Clone)]
pub struct DiskIoEngine {
    read_workers: Arc<Semaphore>,
    cache: Arc<ShardedBlockCache>,
    pool: Arc<FileHandlePool>,
    piece_buf_pool: Arc<PieceBufferPool>,
    write_budget: Arc<DynamicWriteBudget>,
    write_workers: Arc<DynamicWorkerGate>,
    io_metrics: Arc<DiskIoMetrics>,
    preallocation_mode: Arc<AtomicU8>,
    pub(crate) shared_paths: Arc<crate::path_claims::SharedPaths>,
}

impl Default for DiskIoEngine {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_BYTES)
    }
}

impl DiskIoEngine {
    pub fn new(max_cache_bytes: usize) -> Self {
        Self::build(
            max_cache_bytes,
            WRITE_QUEUE_MAX_BYTES,
            recommended_file_pool_capacity(),
            None,
            None,
        )
    }

    pub fn with_counters(max_cache_bytes: usize, counters: Arc<BtTelemetryCounters>) -> Self {
        Self::build(
            max_cache_bytes,
            WRITE_QUEUE_MAX_BYTES,
            recommended_file_pool_capacity(),
            Some(counters),
            None,
        )
    }

    pub fn with_counters_and_limits(
        max_cache_bytes: usize,
        write_queue_max_bytes: usize,
        counters: Arc<BtTelemetryCounters>,
    ) -> Self {
        Self::build(
            max_cache_bytes,
            write_queue_max_bytes,
            recommended_file_pool_capacity(),
            Some(counters),
            None,
        )
    }

    pub fn with_counters_limits_and_dials(
        max_cache_bytes: usize,
        write_queue_max_bytes: usize,
        counters: Arc<BtTelemetryCounters>,
        dials: Arc<BtTuningDials>,
    ) -> Self {
        Self::build(
            max_cache_bytes,
            write_queue_max_bytes,
            recommended_file_pool_capacity(),
            Some(counters),
            Some(dials),
        )
    }

    pub fn with_file_pool_capacity(
        max_cache_bytes: usize,
        write_queue_max_bytes: usize,
        max_open_files: usize,
        counters: Option<Arc<BtTelemetryCounters>>,
    ) -> Self {
        Self::build(
            max_cache_bytes,
            write_queue_max_bytes,
            max_open_files.clamp(MIN_OPEN_FILES, MAX_OPEN_FILES_CAP),
            counters,
            None,
        )
    }

    fn build(
        max_cache_bytes: usize,
        write_queue_max_bytes: usize,
        max_open_files: usize,
        counters: Option<Arc<BtTelemetryCounters>>,
        dials: Option<Arc<BtTuningDials>>,
    ) -> Self {
        let write_max = write_queue_max_bytes.max(4 * 1024 * 1024);
        let pool_bytes = (write_max / 2).max(32 * 1024 * 1024);
        Self {
            read_workers: Arc::new(Semaphore::new(READ_WORKERS)),
            cache: Arc::new(ShardedBlockCache::new(max_cache_bytes.max(64 * 1024))),
            pool: Arc::new(FileHandlePool::new(max_open_files, counters)),
            piece_buf_pool: Arc::new(PieceBufferPool::with_byte_cap(32, pool_bytes)),
            write_budget: Arc::new(DynamicWriteBudget::new(write_max, dials.clone())),
            write_workers: Arc::new(DynamicWorkerGate::new(WRITE_WORKERS, dials)),
            io_metrics: Arc::new(DiskIoMetrics::default()),
            preallocation_mode: Arc::new(AtomicU8::new(PreallocationMode::Sparse.to_u8())),
            shared_paths: Arc::default(),
        }
    }

    /// Wake any waiters blocked on dynamic write queue or write worker dials after a dial change.
    pub fn notify_dials_changed(&self) {
        self.write_budget.notify_limit_changed();
        self.write_workers.notify_limit_changed();
    }

    /// Snapshot live disk read/write/fsync latency EMAs, hash queue depth, and write queue state.
    pub fn io_metrics(&self) -> DiskIoMetricsSnapshot {
        DiskIoMetricsSnapshot {
            read_latency_us_ema: self.io_metrics.read_latency_us_ema.load(Ordering::Relaxed),
            write_latency_us_ema: self.io_metrics.write_latency_us_ema.load(Ordering::Relaxed),
            fsync_latency_us_ema: self.io_metrics.fsync_latency_us_ema.load(Ordering::Relaxed),
            hash_queue_depth: self.io_metrics.hash_queue_depth.load(Ordering::Relaxed),
            write_queue_in_use_bytes: self.write_budget.in_use_bytes() as u64,
            write_queue_limit_bytes: self.write_budget.limit_bytes() as u64,
            write_workers_active: self.write_workers.active_workers() as u64,
            write_workers_target: self.write_workers.target_workers() as u64,
            read_ops_total: self.io_metrics.read_ops_total.load(Ordering::Relaxed),
            write_ops_total: self.io_metrics.write_ops_total.load(Ordering::Relaxed),
            fsync_ops_total: self.io_metrics.fsync_ops_total.load(Ordering::Relaxed),
        }
    }

    /// Global size-classed piece buffer pool owned by this `DiskIoEngine` (supports 4 MiB–16 MiB
    /// piece buffer reuse across torrents).
    pub fn piece_buffer_pool(&self) -> Arc<PieceBufferPool> {
        Arc::clone(&self.piece_buf_pool)
    }

    pub fn file_pool_capacity(&self) -> usize {
        self.pool.max_open()
    }

    pub fn set_preallocation_mode(&self, mode: PreallocationMode) {
        self.preallocation_mode
            .store(mode.to_u8(), Ordering::Relaxed);
    }

    pub fn preallocation_mode(&self) -> PreallocationMode {
        PreallocationMode::from_u8(self.preallocation_mode.load(Ordering::Relaxed))
    }

    pub fn write_queue_max_bytes(&self) -> usize {
        self.write_budget.limit_bytes()
    }

    pub fn write_queue_in_use_bytes(&self) -> usize {
        self.write_budget.in_use_bytes()
    }

    pub async fn acquire_write_budget(&self, bytes: usize) -> Result<WriteBudgetGuard> {
        self.write_budget.acquire(bytes).await
    }

    pub async fn preallocate_files(&self, map: Arc<PieceMap>) -> Result<()> {
        self.preallocate_files_filtered(map, Vec::new()).await
    }

    pub async fn preallocate_files_filtered(
        &self,
        map: Arc<PieceMap>,
        file_priorities: Vec<TransferFilePriority>,
    ) -> Result<()> {
        let mode = self.preallocation_mode();
        self.preallocate_files_with_mode(map, file_priorities, mode)
            .await
    }

    pub async fn preallocate_files_with_mode(
        &self,
        map: Arc<PieceMap>,
        file_priorities: Vec<TransferFilePriority>,
        mode: PreallocationMode,
    ) -> Result<()> {
        let shared = Arc::clone(&self.shared_paths);
        tokio::task::spawn_blocking(move || -> Result<()> {
            let canon_root = map.canonical_save_root().map(Path::to_path_buf);
            for f in &map.files {
                if f.is_padding
                    || shared.contains(&f.path)
                    || file_priorities.get(f.file_idx).copied()
                        == Some(TransferFilePriority::DoNotDownload)
                {
                    continue;
                }
                ensure_no_symlink_escape_with_canon(
                    &map.save_root,
                    canon_root.as_deref(),
                    &f.path,
                )?;
                if let Some(parent) = f.path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                // Complete read-only cross seeds require no allocation or write handle.
                if std::fs::symlink_metadata(&f.path)
                    .is_ok_and(|m| m.is_file() && m.len() == f.length)
                {
                    continue;
                }
                let handle = open_file_nofollow(&f.path, true)?;
                if f.length > 0 && !matches!(mode, PreallocationMode::Sparse) {
                    let current_len = handle.metadata().map(|m| m.len()).unwrap_or(0);
                    if current_len < f.length {
                        let _ = fallocate_file(&handle, f.length, mode)?;
                    }
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("preallocate join error: {e}")))?
    }

    /// Issue `file.sync_data()` on every existing file in `map` to guarantee
    /// durability on ext4/XFS before completion is announced or persisted.
    pub async fn sync_torrent_files(&self, map: Arc<PieceMap>) -> Result<()> {
        let io_metrics = Arc::clone(&self.io_metrics);
        tokio::task::spawn_blocking(move || -> Result<()> {
            let canon_root = map.canonical_save_root().map(Path::to_path_buf);
            for f in &map.files {
                if f.is_padding {
                    continue;
                }
                ensure_no_symlink_escape_with_canon(
                    &map.save_root,
                    canon_root.as_deref(),
                    &f.path,
                )?;
                if !f.path.exists() {
                    continue;
                }
                let file = open_existing_nofollow(&f.path, true)
                    .or_else(|_| open_existing_nofollow(&f.path, false))?;
                let started = Instant::now();
                file.sync_data()?;
                io_metrics.record_fsync(started.elapsed());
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
        if self.cache.max_bytes.load(Ordering::Relaxed) != clamped {
            self.cache.set_max_bytes(clamped);
        }
    }

    pub fn cache_stats(&self) -> DiskCacheStats {
        self.cache.stats()
    }

    /// Evict cached blocks and open OS file handles for a deleted or recycled torrent
    /// so subsequent re-downloads cannot write into unlinked inodes or read stale cache blocks.
    pub fn invalidate_torrent(&self, info_hash: &[u8; 20], paths: &[PathBuf]) {
        self.cache.invalidate_info_hash(info_hash);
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
        self.read_block_shared(
            info_hash,
            map,
            piece,
            begin,
            len,
            file_priorities.map(Arc::from),
            partfile,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn read_block_shared(
        &self,
        info_hash: [u8; 20],
        map: Arc<PieceMap>,
        piece: u32,
        begin: u32,
        len: u32,
        file_priorities: Option<Arc<[TransferFilePriority]>>,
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

        let request = CacheKey {
            generation: map.incumbent.generation,
            info_hash,
            piece,
            begin,
            len,
        };
        // A skipped slice may come from a different partfile store. Never
        // satisfy it from a normal file's cache, or publish it to other peers.
        let skipped = if let Some(prios) = &file_priorities {
            map.map_piece_slice(piece, begin, len as usize)?
                .iter()
                .any(|s| prios.get(s.file_idx) == Some(&TransferFilePriority::DoNotDownload))
        } else {
            false
        };
        let key = if skipped {
            request
        } else {
            let window =
                request.window(&map, piece_sz, self.cache.max_bytes.load(Ordering::Relaxed));
            if let Some(hit) = self.cache.get(&window) {
                return Ok(request.view(window, hit));
            }
            window
        };

        let mut job = if skipped {
            None
        } else {
            loop {
                match self.cache.start_read(key)? {
                    ReadStart::Ready(bytes) => return Ok(request.view(key, bytes)),
                    ReadStart::Wait(mut rx) => {
                        rx.changed().await.map_err(|_| {
                            MonarrError::Storage("shared upload read failed or invalidated".into())
                        })?;
                        let shared = rx.borrow().clone();
                        if let Some(bytes) = shared {
                            return Ok(request.view(key, bytes));
                        }
                    }
                    ReadStart::Load(job) => break Some(job),
                }
            }
        };
        // Only leaders and non-cacheable reads consume a permit. Move it
        // into the blocking closure so peer cancellation cannot free it early.
        let permit = Arc::clone(&self.read_workers)
            .acquire_owned()
            .await
            .map_err(|_| MonarrError::Internal("upload read gate closed".into()))?;
        if let Some(job) = &mut job {
            if job.rx.has_changed().is_err() {
                return Err(MonarrError::Storage("upload read invalidated".into()));
            }
            job.queued = false;
        }

        let pool = Arc::clone(&self.pool);
        let io_metrics = Arc::clone(&self.io_metrics);
        tokio::task::spawn_blocking(move || -> Result<Bytes> {
            let _permit = permit;
            let read_started = Instant::now();
            let slices = map.map_piece_slice(piece, key.begin, key.len as usize)?;
            let canon_root = map.canonical_save_root();
            let mut out = vec![0u8; key.len as usize];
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
                if skipped {
                    if let Some((ref pf_store, ref pf_hash)) = partfile {
                        // A slot begins where this file first intersects the piece.
                        // v2 pieces are file-relative, v1 pieces span the file list.
                        let slice_base = if map.is_pure_v2 {
                            map.v2_pieces[piece as usize].file_offset
                        } else {
                            (piece as u64 * map.piece_length)
                                .saturating_sub(map.files[slice.file_idx].start_offset)
                        };
                        let offset_in_slice = (slice.file_offset - slice_base) as usize;
                        if pf_store.read_slice_into(
                            pf_hash,
                            piece,
                            slice.file_idx,
                            offset_in_slice,
                            &mut out[pos..pos + slice.len],
                        )? {
                            pos += slice.len;
                            continue;
                        }
                    }
                    if !slice.path.exists() {
                        return Err(MonarrError::Storage(format!(
                            "missing boundary partfile slice piece={piece} file_idx={}",
                            slice.file_idx
                        )));
                    }
                }
                let file = match pool.get_or_open_with_canon(&map, canon_root, &slice, false) {
                    Ok(file) => file,
                    Err(err) if incumbent::enrolled(&err) => {
                        map.read_incumbent_window(
                            key,
                            file_priorities.as_deref(),
                            partfile.as_ref(),
                            &mut out,
                        )?;
                        break;
                    }
                    Err(err) => return Err(err),
                };
                read_exact_at_file(&file, slice.file_offset, &mut out[pos..pos + slice.len])?;
                pos += slice.len;
            }
            io_metrics.record_read(read_started.elapsed());
            let bytes = Bytes::from(out);
            if let Some(job) = job {
                job.publish(&bytes)?;
            }
            Ok(request.view(key, bytes))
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
        info_hash: [u8; 20],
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
            let hash_guard = HashQueueGuard::enter(&self.io_metrics);
            let (d, ok) = tokio::task::spawn_blocking(move || {
                let _hash_guard = hash_guard;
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
                    info_hash,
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
            // Hash before acquiring dynamic write worker slot so ZFS flush latency never serializes
            // SHA-1 verification and corrupt pieces release their buffer without consuming a disk worker slot.
            let hash_guard = HashQueueGuard::enter(&self.io_metrics);
            let (d, ok) = tokio::task::spawn_blocking(move || {
                let _hash_guard = hash_guard;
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
                    info_hash,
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
        info_hash: [u8; 20],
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

        let _worker_permit = self.write_workers.acquire().await?;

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
        let cache = Arc::clone(&self.cache);
        let io_metrics = Arc::clone(&self.io_metrics);
        let shared = Arc::clone(&self.shared_paths);

        tokio::task::spawn_blocking(move || -> Result<()> {
            let write_started = Instant::now();
            let del_read = delete_gate.as_ref().and_then(|g| g.read().ok());
            if del_read.as_deref().copied() == Some(true) {
                drop(del_read);
                if let Some(bp) = buf_pool {
                    bp.release(data);
                }
                return Ok(());
            }
            let canon_root = map.canonical_save_root().map(Path::to_path_buf);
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
                    // Preflight every range before changing even the first file.
                    if !is_padding {
                        let skipped = file_priorities
                            .as_ref()
                            .and_then(|p| p.get(slice.file_idx))
                            == Some(&TransferFilePriority::DoNotDownload);
                        if skipped {
                            check_skipped_range(
                                &map,
                                piece,
                                slice,
                                &data[check_pos..check_pos + slice.len],
                                partfile.as_ref(),
                            )?;
                        } else {
                            if let Some((store, hash)) = &partfile {
                                if store.contains_file(hash, slice.file_idx)
                                    .map_err(|_| boundary_hold())?
                                {
                                    return Err(boundary_hold());
                                }
                            }
                            if shared.contains(&slice.path) {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::PermissionDenied,
                                    ProtectedPayload("Another torrent shares this path. Verify the existing seed before resuming."),
                                ).into());
                            }
                            check_piece_destination(&slice.path)?;
                        }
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
                    if !skipped {
                        let file = pool.get_or_open_with_canon(
                            &map,
                            canon_root.as_deref(),
                            &slice,
                            true,
                        )?;
                        #[cfg(any(test, feature = "bt-chaos-hooks"))]
                        crate::chaos_hooks::check_fault(
                            crate::chaos_hooks::StorageFaultOp::Write,
                            &slice.path,
                        )?;
                        write_all_at_file(&file, slice.file_offset, &data[pos..pos + slice.len])?;
                        map.remember_handle(slice.file_idx, &file);
                    }
                    pos += slice.len;
                }
                // Invalidate any stale cached blocks for this `(info_hash, piece)` after writing.
                cache.invalidate_piece(&info_hash, piece);
                io_metrics.record_write(write_started.elapsed());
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

    /// Recheck re-enabled files in place. A legacy partfile backing the old
    /// selection has to remain readable, so hold that change before mutation.
    #[allow(clippy::too_many_arguments)]
    pub async fn materialize_reenabled_files(
        &self,
        info_hash: [u8; 20],
        info_hash_hex: String,
        map: Arc<PieceMap>,
        have: Bitfield,
        enabled_file_ids: Vec<usize>,
        file_priorities: Vec<TransferFilePriority>,
        partfile: Arc<PartfileStore>,
    ) -> Result<Vec<u32>> {
        let mut enabled_set = BTreeSet::new();
        for fid in enabled_file_ids {
            if let Some(mf) = map.files.get(fid) {
                if !mf.is_padding {
                    enabled_set.insert(fid);
                }
            }
        }
        if enabled_set.is_empty() {
            return Ok(Vec::new());
        }

        let enabled_paths: Vec<PathBuf> = enabled_set
            .iter()
            .map(|&fid| map.files[fid].path.clone())
            .collect();
        let pool = Arc::clone(&self.pool);
        let cache = Arc::clone(&self.cache);
        tokio::task::spawn_blocking(move || -> Result<Vec<u32>> {
            const VERIFY_MAX_OPEN_FILES: usize = 64;
            let canon_root = map.canonical_save_root().map(Path::to_path_buf);
            pool.evict_paths(&enabled_paths);

            for &fid in &enabled_set {
                ensure_no_symlink_escape_with_canon(
                    &map.save_root,
                    canon_root.as_deref(),
                    &map.files[fid].path,
                )?;
                if partfile.contains_file(&info_hash_hex, fid)? {
                    return Err(boundary_hold());
                }
            }

            let mut candidate_pieces = BTreeSet::new();
            for &fid in &enabled_set {
                if let Some((start_p, end_p)) = map.piece_range_for_file(fid) {
                    for p in start_p..=end_p {
                        if have.has(p) {
                            candidate_pieces.insert(p);
                        }
                    }
                }
            }
            if candidate_pieces.is_empty() {
                pool.evict_paths(&enabled_paths);
                return Ok(Vec::new());
            }

            let mut verify_priorities = file_priorities;
            if verify_priorities.len() < map.files.len() {
                verify_priorities.resize(map.files.len(), TransferFilePriority::Normal);
            }
            for &fid in &enabled_set {
                if verify_priorities[fid] == TransferFilePriority::DoNotDownload {
                    verify_priorities[fid] = TransferFilePriority::Normal;
                }
            }

            let pf_pair = (Arc::clone(&partfile), info_hash_hex.clone());
            let mut open_files: LruMap<PathBuf, Option<File>> = LruMap::new();
            let mut v2_piece_buf = if map.is_pure_v2 {
                Vec::with_capacity(map.piece_length.min(16 * 1024 * 1024) as usize)
            } else {
                Vec::new()
            };
            let mut verify_buf = vec![0u8; 64 * 1024];
            let mut invalidated_pieces = Vec::new();
            for p in candidate_pieces {
                cache.invalidate_piece(&info_hash, p);
                if !verify_piece_with_partfile_sync(
                    &map,
                    canon_root.as_deref(),
                    p,
                    Some(&verify_priorities),
                    Some(&pf_pair),
                    None,
                    &mut open_files,
                    VERIFY_MAX_OPEN_FILES,
                    &mut v2_piece_buf,
                    &mut verify_buf,
                    None,
                )? {
                    invalidated_pieces.push(p);
                }
            }
            pool.evict_paths(&enabled_paths);
            Ok(invalidated_pieces)
        })
        .await
        .map_err(|e| {
            MonarrError::Internal(format!("materialize_reenabled_files join error: {e}"))
        })?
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
        let cancel = CancellationToken::new();
        self.verify_bitfield_with_partfile_cancellable(
            map,
            file_priorities,
            partfile,
            &cancel,
            None,
        )
        .await
    }

    /// Verify on-disk piece hashes with cooperative cancellation (`cancel`), optional scanned-piece
    /// `progress` counter, single reused piece buffer for BEP-52 v2 torrents, and O(1) 1-FD LRU
    /// eviction (instead of bulk `.clear()`).
    pub async fn verify_bitfield_with_partfile_cancellable(
        &self,
        map: Arc<PieceMap>,
        file_priorities: Option<Vec<TransferFilePriority>>,
        partfile: Option<(Arc<PartfileStore>, String)>,
        cancel: &CancellationToken,
        progress: Option<&Arc<AtomicU64>>,
    ) -> Result<Bitfield> {
        let cancel_token = cancel.clone();
        let progress_counter = progress.cloned();
        tokio::task::spawn_blocking(move || -> Result<Bitfield> {
            verify_bitfield_sync(
                &map,
                file_priorities.as_deref(),
                partfile.as_ref(),
                Some(&cancel_token),
                progress_counter.as_deref(),
                None,
            )
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("verify_bitfield join error: {e}")))?
    }
}

pub(crate) fn verify_bitfield_sync(
    map: &PieceMap,
    file_priorities: Option<&[TransferFilePriority]>,
    partfile: Option<&(Arc<PartfileStore>, String)>,
    cancel: Option<&CancellationToken>,
    progress_counter: Option<&AtomicU64>,
    claimed: Option<&Bitfield>,
) -> Result<Bitfield> {
    const RECHECK_MAX_OPEN_FILES: usize = 64;
    let mut bf = Bitfield::new(map.piece_count);
    if map.piece_count == 0 || map.total_size == 0 {
        return Ok(bf);
    }
    let canon_root = map.canonical_save_root().map(Path::to_path_buf);
    let chunk_len = if map.is_pure_v2 {
        0
    } else {
        map.piece_length.min(RECHECK_CHUNK_BYTES as u64) as usize
    };
    let mut buf = vec![0u8; chunk_len];
    let mut v2_piece_buf: Vec<u8> = if map.is_pure_v2 {
        Vec::with_capacity(map.piece_length.min(16 * 1024 * 1024) as usize)
    } else {
        Vec::new()
    };
    let mut open_files: LruMap<PathBuf, Option<File>> = LruMap::new();
    for idx in 0..map.piece_count {
        let piece_idx = idx as u32;
        if claimed.is_some_and(|bits| !bits.has(piece_idx)) {
            continue;
        }
        if verify_piece_with_partfile_sync(
            map,
            canon_root.as_deref(),
            piece_idx,
            file_priorities,
            partfile,
            cancel,
            &mut open_files,
            RECHECK_MAX_OPEN_FILES,
            &mut v2_piece_buf,
            &mut buf,
            None,
        )? {
            bf.set(piece_idx);
        }
        if let Some(p) = progress_counter {
            p.store((idx + 1) as u64, Ordering::Relaxed);
        }
    }
    Ok(bf)
}

#[allow(clippy::too_many_arguments)]
fn verify_piece_with_partfile_sync(
    map: &PieceMap,
    canon_root: Option<&Path>,
    piece_idx: u32,
    file_priorities: Option<&[TransferFilePriority]>,
    partfile: Option<&(Arc<PartfileStore>, String)>,
    cancel: Option<&CancellationToken>,
    open_files: &mut LruMap<PathBuf, Option<File>>,
    max_open_files: usize,
    v2_piece_buf: &mut Vec<u8>,
    buf: &mut [u8],
    mut capture: Option<incumbent::Window<'_>>,
) -> Result<bool> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: VERIFICATION_CANCELLED_MSG.into(),
        });
    }
    let Some(piece_sz) = map.piece_size(piece_idx) else {
        return Ok(false);
    };
    let Ok(slices) = map.map_piece_slice(piece_idx, 0, piece_sz) else {
        return Ok(false);
    };

    if map.is_pure_v2 {
        let Some(expected_v2) = map.expected_v2_hash(piece_idx) else {
            return Ok(false);
        };
        v2_piece_buf.resize(piece_sz, 0);
        let mut pos = 0usize;
        for slice in slices {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: VERIFICATION_CANCELLED_MSG.into(),
                });
            }
            if map
                .files
                .get(slice.file_idx)
                .is_some_and(|mf| mf.is_padding)
            {
                v2_piece_buf[pos..pos + slice.len].fill(0);
                pos += slice.len;
                continue;
            }
            let skipped = file_priorities.and_then(|p| p.get(slice.file_idx).copied())
                == Some(TransferFilePriority::DoNotDownload);
            if skipped {
                if let Some((pf_store, pf_hash)) = partfile {
                    if let Ok(true) = pf_store.read_slice_into(
                        pf_hash,
                        piece_idx,
                        slice.file_idx,
                        0,
                        &mut v2_piece_buf[pos..pos + slice.len],
                    ) {
                        pos += slice.len;
                        continue;
                    }
                }
                if !slice.path.exists() {
                    return Ok(false);
                }
            }
            if !open_files.contains_key(&slice.path) {
                if open_files.len() >= max_open_files {
                    let _ = open_files.pop_lru();
                }
                open_files.insert(
                    slice.path.clone(),
                    map.open_for_recheck(canon_root, &slice).ok(),
                );
            }
            let Some(Some(f)) = open_files.get_mut(&slice.path) else {
                return Ok(false);
            };
            if read_exact_at_file(
                f,
                slice.file_offset,
                &mut v2_piece_buf[pos..pos + slice.len],
            )
            .is_err()
            {
                return Ok(false);
            }
            pos += slice.len;
        }
        let got_v2 = if map.is_single_piece_v2_file(piece_idx) {
            compute_single_piece_file_merkle_root(&v2_piece_buf[..piece_sz])
        } else {
            compute_piece_merkle_root(&v2_piece_buf[..piece_sz], map.piece_length as usize)
        };
        if let Some(window) = &mut capture {
            window.collect(0, v2_piece_buf);
        }
        return Ok(got_v2 == expected_v2);
    }

    let Some(expected) = map
        .expected_hash(piece_idx)
        .copied()
        .or_else(|| capture.as_ref().and_then(|window| window.cold_hash))
    else {
        return Ok(false);
    };
    let mut hasher = Sha1::new();
    static ZERO_BUF: [u8; 64 * 1024] = [0u8; 64 * 1024];
    for slice in slices {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: VERIFICATION_CANCELLED_MSG.into(),
            });
        }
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
        let piece_offset = (map.files[slice.file_idx].start_offset + slice.file_offset)
            .saturating_sub(piece_idx as u64 * map.piece_length)
            as usize;
        let skipped = file_priorities.and_then(|p| p.get(slice.file_idx).copied())
            == Some(TransferFilePriority::DoNotDownload);
        if skipped {
            if let Some((pf_store, pf_hash)) = partfile {
                if let Ok(Some((file, offset))) =
                    pf_store.slice_reader(pf_hash, piece_idx, slice.file_idx, 0, slice.len)
                {
                    // A short read must not feed a partial slice into the normal-file fallback.
                    let mut candidate = hasher.clone();
                    if hash_file_slice(
                        &mut candidate,
                        &file,
                        offset,
                        slice.len,
                        buf,
                        cancel,
                        piece_offset,
                        capture.as_mut(),
                    )? {
                        hasher = candidate;
                        continue;
                    }
                }
            }
            if !slice.path.exists() {
                return Ok(false);
            }
        }
        if !open_files.contains_key(&slice.path) {
            if open_files.len() >= max_open_files {
                let _ = open_files.pop_lru();
            }
            open_files.insert(
                slice.path.clone(),
                map.open_for_recheck(canon_root, &slice).ok(),
            );
        }
        let Some(Some(f)) = open_files.get_mut(&slice.path) else {
            return Ok(false);
        };
        if !hash_file_slice(
            &mut hasher,
            f,
            slice.file_offset,
            slice.len,
            buf,
            cancel,
            piece_offset,
            capture.as_mut(),
        )? {
            return Ok(false);
        }
    }
    Ok(hasher.finalize().as_slice() == expected.as_slice())
}

#[allow(clippy::too_many_arguments)]
fn hash_file_slice(
    hasher: &mut Sha1,
    file: &File,
    offset: u64,
    len: usize,
    buf: &mut [u8],
    cancel: Option<&CancellationToken>,
    piece_offset: usize,
    mut capture: Option<&mut incumbent::Window<'_>>,
) -> Result<bool> {
    let mut done = 0;
    while done < len {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: VERIFICATION_CANCELLED_MSG.into(),
            });
        }
        let chunk = (len - done).min(buf.len());
        if read_exact_at_file(file, offset + done as u64, &mut buf[..chunk]).is_err() {
            return Ok(false);
        }
        hasher.update(&buf[..chunk]);
        if let Some(window) = &mut capture {
            window.collect(piece_offset + done, &buf[..chunk]);
        }
        done += chunk;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bencode::BencodeValue;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    fn make_multifile_metainfo(file1: &[u8], file2: &[u8], piece_len: usize) -> TorrentMetainfo {
        TorrentMetainfo::from_bytes(&multifile_bytes(file1, file2, piece_len)).unwrap()
    }

    fn multifile_bytes(file1: &[u8], file2: &[u8], piece_len: usize) -> Vec<u8> {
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
        BencodeValue::Dict(root).encode()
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
    #[cfg(unix)]
    async fn incumbent_seed_reopens_verified_pieces_after_pool_enrollment() {
        let dir = tempdir().unwrap();
        let a = vec![b'a'; 20_000];
        let b = vec![b'b'; 15_000];
        let meta = make_multifile_metainfo(&a, &b, 16_384);
        let hash = meta.info_hash_v1;
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        for (f, data) in map.files.iter().zip([&a, &b]) {
            std::fs::create_dir_all(f.path.parent().unwrap()).unwrap();
            std::fs::write(&f.path, data).unwrap();
        }
        let disk = DiskIoEngine::new(64 * 1024);
        let paths: Vec<_> = map.files.iter().map(|f| f.path.clone()).collect();
        assert!(disk
            .verify_bitfield(Arc::clone(&map))
            .await
            .unwrap()
            .is_complete());
        let read = |map| disk.read_block(hash, map, 1, 3590, 100);
        let before = read(Arc::clone(&map)).await.unwrap();
        assert_eq!(&before[..26], &[b'a'; 26]);
        assert_eq!(&before[26..], &[b'b'; 74]);
        std::fs::write(dir.path().join(".monarr-storage-pool"), [b'a'; 64]).unwrap();
        std::fs::hard_link(&paths[0], dir.path().join("library.mkv")).unwrap();
        // A separate map cannot inherit either the warm block or the old descriptor.
        let fresh = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        assert!(read(Arc::clone(&fresh)).await.is_err());
        assert!(disk.read_block(hash, fresh, 0, 0, 20).await.is_err());
        disk.invalidate_torrent(&hash, &paths);
        assert_eq!(read(Arc::clone(&map)).await.unwrap(), before);
        assert!(disk
            .verify_bitfield(Arc::clone(&map))
            .await
            .unwrap()
            .is_complete());
        assert!(disk
            .write_verified_piece(hash, Arc::clone(&map), 2, b[12_768..].to_vec())
            .await
            .is_err());
        assert_eq!(std::fs::read(&paths[1]).unwrap(), b);
        disk.invalidate_torrent(&hash, &paths);
        let resume = tempdir().unwrap();
        let path = resume.path().join("meta.torrent");
        map.remember_metainfo(path.clone());
        let compact = Arc::new(map.without_pieces_v1());
        std::fs::write(&path, multifile_bytes(&b, &a, 16_384)).unwrap();
        assert!(read(Arc::clone(&compact)).await.is_err());
        std::fs::write(&path, multifile_bytes(&a, &b, 16_384)).unwrap();
        assert_eq!(read(compact).await.unwrap(), before);
        disk.invalidate_torrent(&hash, &paths);
        let moved = dir.path().join("previous");
        std::fs::rename(&paths[1], &moved).unwrap();
        assert!(read(Arc::clone(&map)).await.is_err());
        std::fs::write(&paths[1], vec![b'x'; b.len()]).unwrap();
        assert!(read(Arc::clone(&map)).await.is_err());
        std::fs::remove_file(&paths[1]).unwrap();
        std::fs::rename(moved, &paths[1]).unwrap();
        assert_eq!(read(Arc::clone(&map)).await.unwrap(), before);
        disk.invalidate_torrent(&hash, &paths);
        // Change a byte *outside* the request while restoring metadata.
        use std::os::unix::fs::FileExt;
        let f = OpenOptions::new().write(true).open(&paths[1]).unwrap();
        let mtime = f.metadata().unwrap().modified().unwrap();
        f.write_all_at(b"x", 2048).unwrap();
        f.set_modified(mtime).unwrap();
        assert!(read(map).await.is_err());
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

    fn poll_pending<F: std::future::Future>(f: std::pin::Pin<&mut F>) {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(f.poll(&mut cx).is_pending());
    }

    #[tokio::test]
    async fn upload_reads_share_one_window_even_if_the_first_peer_disconnects() {
        let dir = tempdir().unwrap();
        let data: Vec<u8> = (0..READ_AHEAD_BYTES).map(|i| (i % 251) as u8).collect();
        let meta = make_multifile_metainfo(&data, &[7; 20], READ_AHEAD_BYTES);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::new(READ_AHEAD_BYTES);
        disk.write_verified_piece(meta.info_hash_v1, map.clone(), 0, data.clone())
            .await
            .unwrap();

        // Start at the last block. Keep the file pool locked until all
        // requests overlap, then cancel the initiating peer during I/O.
        let mut reads: Vec<_> = (0..16)
            .rev()
            .map(|b| {
                Box::pin(disk.read_block(
                    meta.info_hash_v1,
                    map.clone(),
                    0,
                    b * BLOCK_SIZE,
                    BLOCK_SIZE,
                ))
            })
            .collect();
        {
            let _block_open = disk.pool.inner.lock().unwrap();
            for read in &mut reads {
                poll_pending(read.as_mut());
            }
            drop(reads.remove(0));
            assert_eq!(disk.read_workers.available_permits(), READ_WORKERS - 1);
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            for (block, read) in reads.into_iter().rev().enumerate() {
                let offset = block * BLOCK_SIZE as usize;
                assert_eq!(
                    read.await.unwrap().as_ref(),
                    &data[offset..offset + BLOCK_SIZE as usize]
                );
            }
        })
        .await
        .unwrap();
        assert_eq!(disk.io_metrics().read_ops_total, 1);
        assert_eq!(disk.cache_stats().used_bytes, data.len());
    }

    #[tokio::test]
    async fn queued_upload_cancellation_hands_off_and_invalidation_fences_old_reads() {
        let dir = tempdir().unwrap();
        let data = vec![0x4c; READ_AHEAD_BYTES];
        let meta = make_multifile_metainfo(&data, &[7; 20], READ_AHEAD_BYTES);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::new(READ_AHEAD_BYTES);
        let hash = meta.info_hash_v1;
        disk.write_verified_piece(hash, map.clone(), 0, data)
            .await
            .unwrap();
        let read = || Box::pin(disk.read_block(hash, map.clone(), 0, 0, BLOCK_SIZE));

        let held = disk
            .read_workers
            .acquire_many(READ_WORKERS as u32)
            .await
            .unwrap();
        let mut leader = read();
        let mut follower = read();
        poll_pending(leader.as_mut());
        poll_pending(follower.as_mut());
        drop(leader);
        drop(held);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), follower)
                .await
                .unwrap()
                .unwrap()[0],
            0x4c
        );
        disk.cache.invalidate_piece(&hash, 0);

        let mut old = read();
        let mut waiting = read();
        let mut replacement = read();
        {
            let _block_open = disk.pool.inner.lock().unwrap();
            poll_pending(old.as_mut());
            poll_pending(waiting.as_mut());
            disk.cache.invalidate_piece(&hash, 0);
            poll_pending(replacement.as_mut());
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            assert!(old.await.is_err());
            assert!(waiting.await.is_err());
            assert_eq!(replacement.await.unwrap()[0], 0x4c);
        })
        .await
        .unwrap();
        assert_eq!(disk.io_metrics().read_ops_total, 3);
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
    async fn hardlink_writes_refused_preserving_cross_seeds() {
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

        let meta_updated = make_multifile_metainfo(&updated_file1, &file2, piece_len);
        let map_updated = Arc::new(PieceMap::from_metainfo(&meta_updated, dir.path()));
        let cold_disk = DiskIoEngine::new(64 * 1024);
        for io in [&disk, &cold_disk] {
            let error = io
                .write_verified_piece(
                    meta_updated.info_hash_v1,
                    map_updated.clone(),
                    0,
                    updated_file1.clone(),
                )
                .await
                .unwrap_err();
            assert!(is_protected_payload_error(&error), "{error}");
            assert_eq!(classify_disk_fault(&error), DiskFaultKind::Denied);
            let block = io
                .read_block(
                    meta_orig.info_hash_v1,
                    map_orig.clone(),
                    0,
                    0,
                    piece_len as u32,
                )
                .await
                .unwrap();
            assert_eq!(block.as_ref(), original_file1.as_slice());
            for path in [&torrent_file, &library_link] {
                let stat = std::fs::metadata(path).unwrap();
                assert_eq!((stat.ino(), stat.nlink()), (orig_ino, 2));
                assert_eq!(std::fs::read(path).unwrap(), original_file1);
            }
        }
        let fd = OpenOptions::new().write(true).open(&torrent_file).unwrap();
        assert_eq!(
            write_all_at_file(&fd, 0, &updated_file1)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(open_file_nofollow(&torrent_file, true).is_err());
        assert_eq!(std::fs::read(&torrent_file).unwrap(), original_file1);
        assert_eq!(
            std::fs::read_dir(torrent_file.parent().unwrap())
                .unwrap()
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shared_late_slice_blocks_earlier_writes_and_allocation() {
        let dir = tempdir().unwrap();
        let data = vec![15; 16_384];
        let meta = make_multifile_metainfo(&data[..8192], &data[8192..], 16_384);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let first = &map.files[0].path;
        let last = &map.files[1].path;
        std::fs::create_dir_all(last.parent().unwrap()).unwrap();
        std::fs::write(first, b"first").unwrap();
        std::fs::write(last, b"last").unwrap();
        std::fs::hard_link(last, dir.path().join("sibling")).unwrap();
        let disk = DiskIoEngine::new(0);
        let error = disk
            .write_verified_piece(meta.info_hash_v1, map.clone(), 0, data)
            .await
            .unwrap_err();
        assert!(is_protected_payload_error(&error));
        assert_eq!(std::fs::read(first).unwrap(), b"first");
        assert!(disk.preallocate_files(map.clone()).await.is_err());
        assert_eq!(std::fs::read(last).unwrap(), b"last");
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

    #[tokio::test]
    async fn sharded_block_cache_o1_eviction_16384_entries_write_invalidation_and_zero_copy_ra() {
        // 1. O(1) eviction at 16,384 entries across 16 shards.
        let cache = ShardedBlockCache::new(16_384 * 64);
        let payload = Bytes::from_static(&[0xABu8; 64]);
        for i in 0..16_384u32 {
            let mut ih = [0u8; 20];
            ih[0] = (i & 0x0F) as u8;
            cache.insert(
                CacheKey {
                    generation: 1,
                    info_hash: ih,
                    piece: i,
                    begin: 0,
                    len: 64,
                },
                payload.clone(),
            );
        }
        assert_eq!(cache.stats().entry_count, 16_384);

        // Trigger 4,096 O(1) evictions at full 16,384 capacity; must finish in milliseconds (not O(N^2)).
        let start = Instant::now();
        for i in 16_384..20_480u32 {
            let mut ih = [0u8; 20];
            ih[0] = (i & 0x0F) as u8;
            cache.insert(
                CacheKey {
                    generation: 1,
                    info_hash: ih,
                    piece: i,
                    begin: 0,
                    len: 64,
                },
                payload.clone(),
            );
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "O(1) eviction of 4,096 entries at 16,384 cap took {elapsed:?}"
        );
        assert!(cache.stats().used_bytes <= 16_384 * 64);

        // 2. Zero-copy read-ahead slices share the same underlying contiguous allocation,
        //    and verified piece write invalidates stale cached blocks for `(info_hash, piece)`.
        let dir = tempdir().unwrap();
        let data_v1: Vec<u8> = (0..(256 * 1024usize)).map(|i| (i % 251) as u8).collect();
        let data_v2: Vec<u8> = (0..(256 * 1024usize))
            .map(|i| ((i + 77) % 251) as u8)
            .collect();
        let meta_v1 =
            make_multifile_metainfo(&data_v1[..128 * 1024], &data_v1[128 * 1024..], 262_144);
        let map_v1 = Arc::new(PieceMap::from_metainfo(&meta_v1, dir.path()));
        let disk = DiskIoEngine::new(2 * 1024 * 1024);

        disk.write_verified_piece(
            meta_v1.info_hash_v1,
            Arc::clone(&map_v1),
            0,
            data_v1.clone(),
        )
        .await
        .unwrap();

        let blk0 = disk
            .read_block(meta_v1.info_hash_v1, Arc::clone(&map_v1), 0, 0, 16_384)
            .await
            .unwrap();
        let blk1 = disk
            .read_block(meta_v1.info_hash_v1, Arc::clone(&map_v1), 0, 16_384, 16_384)
            .await
            .unwrap();
        // Zero-copy invariant: blk1 points exactly 16,384 bytes after blk0 in the same read-ahead buffer.
        assert_eq!(
            blk1.as_ptr() as usize - blk0.as_ptr() as usize,
            16_384,
            "read-ahead slices must be zero-copy views into the same Bytes allocation"
        );
        assert_eq!(blk0.as_ref(), &data_v1[..16_384]);

        // Overwrite the same `(info_hash, piece)` with updated verified bytes (using matching map hash).
        let mut meta_v2 =
            make_multifile_metainfo(&data_v2[..128 * 1024], &data_v2[128 * 1024..], 262_144);
        meta_v2.info_hash_v1 = meta_v1.info_hash_v1;
        let map_v2 = Arc::new(PieceMap::from_metainfo(&meta_v2, dir.path()));
        disk.write_verified_piece(
            meta_v1.info_hash_v1,
            Arc::clone(&map_v2),
            0,
            data_v2.clone(),
        )
        .await
        .unwrap();

        // Next read MUST miss stale cache and serve the freshly written bytes.
        let fresh = disk
            .read_block(meta_v1.info_hash_v1, Arc::clone(&map_v2), 0, 0, 16_384)
            .await
            .unwrap();
        assert_eq!(
            fresh.as_ref(),
            &data_v2[..16_384],
            "verified piece write must invalidate stale BlockCache entries for (info_hash, piece)"
        );
    }

    #[test]
    fn available_disk_bytes_handles_paths_with_spaces_and_isolates_hung_mounts() {
        let dir = tempdir().unwrap();
        let spaced = dir
            .path()
            .join("my nas mount with spaces/sub folder (2026)");
        std::fs::create_dir_all(&spaced).unwrap();

        // Works on existing and non-existing leaf inside path with spaces (pure safe statvfs, 0 forks).
        let avail1 = available_disk_bytes(&spaced).unwrap();
        let avail2 = available_disk_bytes(&spaced.join("pending release dir/file.mkv")).unwrap();
        assert!(avail1 > 0);
        assert!(avail2 > 0);

        // Single-flight + hung mount isolation: mount A hangs 300ms while waiter times out at 40ms
        // and healthy mount B completes immediately without blocking.
        let cache = Arc::new(MountSpaceCache::new(
            Duration::from_secs(15),
            Duration::from_millis(40),
        ));
        let mount_a = PathBuf::from("/virtual/hung mount a");
        let mount_b = PathBuf::from("/virtual/healthy mount b");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let cache_a = Arc::clone(&cache);
        let path_a = mount_a.clone();
        let t_a = std::thread::spawn(move || {
            cache_a.available_bytes_with_probe(&path_a, |_| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
                Ok(123_456)
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        // Healthy mount B succeeds immediately while mount A is hung.
        let b_start = Instant::now();
        let b_res = cache
            .available_bytes_with_probe(&mount_b, |_| Ok(999_000))
            .unwrap();
        assert_eq!(b_res, 999_000);
        assert!(b_start.elapsed() < Duration::from_millis(50));

        // Second caller on hung mount A joins single-flight and times out cleanly without invoking probe_fn.
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let pc = Arc::clone(&probe_calls);
        let err = cache
            .available_bytes_with_probe(&mount_a, |_| {
                pc.fetch_add(1, Ordering::Relaxed);
                Ok(0)
            })
            .unwrap_err();
        assert_eq!(probe_calls.load(Ordering::Relaxed), 0);
        assert!(
            matches!(err, MonarrError::Io(ref e) if e.kind() == std::io::ErrorKind::TimedOut),
            "expected TimedOut on hung mount waiter, got: {err}"
        );

        let _ = release_tx.send(());
        assert_eq!(t_a.join().unwrap().unwrap(), 123_456);
        // Subsequent call hits 15s cache without probing again.
        let cached_val = cache
            .available_bytes_with_probe(&mount_a, |_| panic!("must hit cache"))
            .unwrap();
        assert_eq!(cached_val, 123_456);
    }

    #[test]
    fn map_range_binary_searches_10000_files_in_o_log_f() {
        let mut files = Vec::with_capacity(10_000);
        let mut cursor = 0u64;
        for idx in 0..10_000usize {
            let len = 4_096u64;
            files.push(MappedFile {
                file_idx: idx,
                path: PathBuf::from(format!("/dl/pack/f_{idx:05}.bin")),
                start_offset: cursor,
                length: len,
                is_padding: false,
            });
            cursor += len;
        }
        let map = PieceMap {
            save_root: PathBuf::from("/dl"),
            canonical_save_root: Arc::new(OnceLock::new()),
            incumbent: Arc::new(incumbent::Incumbent::new([0; 20])),
            files,
            total_size: cursor,
            piece_length: 16_384,
            piece_count: (cursor / 16_384) as usize,
            pieces_v1: Arc::from(&[][..]),
            v2_pieces: Vec::new(),
            is_pure_v2: false,
        };

        // Lookup near the very end spanning files 9996..=9999.
        let off = 9_996u64 * 4_096 + 1_000;
        let slices = map.map_range(off, 10_000).unwrap();
        assert_eq!(slices.len(), 3);
        assert_eq!(slices[0].file_idx, 9_996);
        assert_eq!(slices[0].file_offset, 1_000);
        assert_eq!(slices[0].len, 3_096);
        assert_eq!(slices[1].file_idx, 9_997);
        assert_eq!(slices[1].len, 4_096);
        assert_eq!(slices[2].file_idx, 9_998);
        assert_eq!(slices[2].len, 2_808);

        // 1,000 lookups across 10,000 files should stay well under a few milliseconds.
        let start = Instant::now();
        for i in 0..1_000u64 {
            let probe_off = ((i * 9_973) % 9_990) * 4_096;
            let s = map.map_range(probe_off, 8_192).unwrap();
            assert_eq!(s.len(), 2);
        }
        assert!(
            start.elapsed() < Duration::from_millis(250),
            "O(log F) map_range on 10,000 files took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn global_piece_buffer_pool_reuses_4mib_and_16mib_buffers_by_pointer() {
        let disk = DiskIoEngine::new(1024 * 1024);
        let pool = disk.piece_buffer_pool();

        // 4 MiB piece buffer reuse
        let b4 = pool.acquire(4 * 1024 * 1024);
        let ptr4 = b4.as_ptr();
        pool.release(b4);
        assert_eq!(pool.len(), 1);
        assert_eq!(pool.pooled_bytes(), 4 * 1024 * 1024);
        let b4_reused = pool.acquire(4 * 1024 * 1024);
        assert_eq!(
            b4_reused.as_ptr(),
            ptr4,
            "4 MiB buffer must reuse exact allocation"
        );
        pool.release(b4_reused);

        // 16 MiB piece buffer reuse alongside 4 MiB in size-classed pool
        let b16 = pool.acquire(16 * 1024 * 1024);
        let ptr16 = b16.as_ptr();
        pool.release(b16);
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.pooled_bytes(), 20 * 1024 * 1024);
        let b16_reused = pool.acquire(16 * 1024 * 1024);
        assert_eq!(
            b16_reused.as_ptr(),
            ptr16,
            "16 MiB buffer must reuse exact allocation"
        );
        assert_eq!(pool.len(), 1);

        // Verify global singleton pool also supports 16 MiB reuse.
        let g = PieceBufferPool::global();
        assert!(g.max_pooled_bytes() >= 32 * 1024 * 1024);
        assert!(disk.file_pool_capacity() >= MIN_OPEN_FILES);
    }

    #[tokio::test]
    async fn cancellable_recheck_aborts_early_and_tracks_progress() {
        let dir = tempdir().unwrap();
        let piece_len = 16_384usize;
        let file1 = vec![0x33u8; piece_len * 8];
        let file2 = vec![0x44u8; piece_len * 8];
        let meta = make_multifile_metainfo(&file1, &file2, piece_len);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::new(256 * 1024);

        // Pre-cancel before invoking verify: must abort immediately with progress == 0.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let progress = Arc::new(AtomicU64::new(0));
        let err = disk
            .verify_bitfield_with_partfile_cancellable(
                Arc::clone(&map),
                None,
                None,
                &cancel,
                Some(&progress),
            )
            .await
            .unwrap_err();
        assert!(
            is_verification_cancelled_error(&err),
            "expected verification cancelled error, got: {err}"
        );
        assert_eq!(progress.load(Ordering::Relaxed), 0);

        // Uncancelled run completes and advances progress to piece_count (16).
        let active_cancel = CancellationToken::new();
        let bf = disk
            .verify_bitfield_with_partfile_cancellable(
                Arc::clone(&map),
                None,
                None,
                &active_cancel,
                Some(&progress),
            )
            .await
            .unwrap();
        assert_eq!(bf.piece_count(), 16);
        assert_eq!(progress.load(Ordering::Relaxed), 16);

        // PreallocationMode::Fallocate and Auto succeed cleanly without error.
        disk.preallocate_files_with_mode(
            Arc::clone(&map),
            Vec::new(),
            PreallocationMode::Fallocate,
        )
        .await
        .unwrap();
        disk.preallocate_files_with_mode(Arc::clone(&map), Vec::new(), PreallocationMode::Auto)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn dynamic_write_queue_max_mib_8_blocks_over_8mib_and_tracks_io_metrics() {
        let dials = Arc::new(BtTuningDials::default());
        dials.write_queue_max_mib.store(8, Ordering::Relaxed);
        dials.write_workers_target.store(2, Ordering::Relaxed);
        let counters = Arc::new(BtTelemetryCounters::default());
        let disk = DiskIoEngine::with_counters_limits_and_dials(
            4 * 1024 * 1024,
            48 * 1024 * 1024,
            counters,
            Arc::clone(&dials),
        );

        // Dynamic dial immediately overrides the 48 MiB fallback limit down to 8 MiB.
        assert_eq!(disk.write_queue_max_bytes(), 8 * 1024 * 1024);

        let g1 = disk.acquire_write_budget(5 * 1024 * 1024).await.unwrap();
        let g2 = disk.acquire_write_budget(3 * 1024 * 1024).await.unwrap();
        assert_eq!(disk.write_queue_in_use_bytes(), 8 * 1024 * 1024);

        // Acquiring another 1 MiB (> 8 MiB total) MUST block while the 8 MiB cap holds.
        let blocked = tokio::time::timeout(
            Duration::from_millis(80),
            disk.acquire_write_budget(1024 * 1024),
        )
        .await;
        assert!(
            blocked.is_err(),
            "expected >8 MiB write acquisition to block when write_queue_max_mib=8"
        );

        // Dynamically raising write_queue_max_mib to 16 immediately unblocks the acquisition.
        dials.write_queue_max_mib.store(16, Ordering::Relaxed);
        disk.notify_dials_changed();
        let g3 = tokio::time::timeout(
            Duration::from_millis(200),
            disk.acquire_write_budget(4 * 1024 * 1024),
        )
        .await
        .expect("raising write_queue_max_mib should unblock waiter")
        .unwrap();
        assert_eq!(disk.write_queue_in_use_bytes(), 12 * 1024 * 1024);
        drop((g1, g2, g3));
        assert_eq!(disk.write_queue_in_use_bytes(), 0);

        // Write, sync, and read a real piece to verify disk I/O latency EMA & hash queue tracking.
        let td = tempfile::tempdir().unwrap();
        let payload = vec![0x5Au8; 32_768];
        let hash: [u8; 20] = Sha1::digest(&payload).into();
        let meta = TorrentMetainfo {
            info_hash_v1: [0x22; 20],
            info_hash_v1_hex: hex::encode([0x22; 20]),
            info_hash_v2: None,
            info_hash_v2_hex: None,
            protocol_version: TorrentVersion::V1,
            name: "metrics.bin".to_string(),
            announce: None,
            announce_list: Vec::new(),
            url_list: Vec::new(),
            is_private: false,
            piece_length: 32_768,
            pieces_v1: vec![hash],
            piece_layers: BTreeMap::new(),
            total_size: 32_768,
            files: vec![crate::metainfo::MetainfoFile {
                relative_path: PathBuf::from("metrics.bin"),
                length: 32_768,
                is_padding: false,
                pieces_root: None,
            }],
            is_single_file: true,
            comment: None,
            created_by: None,
            source: None,
        };
        let map = Arc::new(PieceMap::from_metainfo(&meta, td.path()));
        disk.write_verified_piece([0x22; 20], Arc::clone(&map), 0, payload.clone())
            .await
            .unwrap();
        disk.sync_torrent_files(Arc::clone(&map)).await.unwrap();
        let read_back = disk
            .read_block([0x22; 20], Arc::clone(&map), 0, 0, 16_384)
            .await
            .unwrap();
        assert_eq!(&read_back[..], &payload[..16_384]);

        let m = disk.io_metrics();
        assert!(m.write_ops_total >= 1 && m.write_latency_us_ema >= 1);
        assert!(m.fsync_ops_total >= 1 && m.fsync_latency_us_ema >= 1);
        assert!(m.read_ops_total >= 1 && m.read_latency_us_ema >= 1);
        assert_eq!(m.hash_queue_depth, 0);
        assert_eq!(m.write_workers_target, 2);
    }

    #[test]
    fn symlink_escape_guard_rejects_parent_dir_traversal_after_missing_segment() {
        let save_root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let traversal = save_root.path().join("missing/../../outside/secret.bin");
        let err = ensure_no_symlink_escape(save_root.path(), &traversal).unwrap_err();
        assert!(
            matches!(err, MonarrError::Storage(_)),
            "expected Storage error for traversal after missing segment, got: {err}"
        );

        let existing_sub = save_root.path().join("existing");
        std::fs::create_dir_all(&existing_sub).unwrap();
        let nested_traversal = existing_sub.join("missing/../../../outside/secret.bin");
        let err2 = ensure_no_symlink_escape(save_root.path(), &nested_traversal).unwrap_err();
        assert!(matches!(err2, MonarrError::Storage(_)));

        // Valid non-existent nested paths inside save_root remain allowed.
        assert!(ensure_no_symlink_escape(
            save_root.path(),
            &save_root.path().join("missing/subdir/file.bin")
        )
        .is_ok());
        drop(outside);
    }

    #[tokio::test]
    async fn truncated_partfile_recheck_restarts_slice_from_ordinary_file() {
        let dir = tempdir().unwrap();
        let prefix = vec![0x31; 8192];
        let tail = vec![0xa5; 512 * 1024 - prefix.len()];
        let meta = make_multifile_metainfo(&prefix, &tail, 512 * 1024);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        for (file, data) in map.files.iter().zip([&prefix, &tail]) {
            std::fs::create_dir_all(file.path.parent().unwrap()).unwrap();
            std::fs::write(&file.path, data).unwrap();
        }
        let resume = dir.path().join("resume");
        let pf = Arc::new(PartfileStore::new(resume.clone()));
        pf.write_slice(&meta.info_hash_v1_hex, 0, 1, &tail).unwrap();
        let partial = PartfileStore::parts_file_path(&resume, &meta.info_hash_v1_hex);
        OpenOptions::new()
            .write(true)
            .open(partial)
            .unwrap()
            .set_len(RECHECK_CHUNK_BYTES as u64)
            .unwrap();
        let bits = DiskIoEngine::default()
            .verify_bitfield_with_partfile(
                map,
                Some(vec![
                    TransferFilePriority::Normal,
                    TransferFilePriority::DoNotDownload,
                ]),
                Some((pf, meta.info_hash_v1_hex)),
            )
            .await
            .unwrap();
        assert!(bits.is_complete());
    }

    #[tokio::test]
    async fn new_spill_is_denied_and_legacy_skipped_slices_stay_seedable() {
        let dir = tempdir().unwrap();
        let bytes: Vec<u8> = (0..32_768).map(|i| (i % 251) as u8).collect();
        // Piece 1 includes the tail of a skipped file, one wanted file, and
        // another skipped file. Keep the same piece hashes when splitting file 2.
        let mut meta = make_multifile_metainfo(&bytes[..20_480], &bytes[20_480..], 16_384);
        meta.files[1].length = 4096;
        meta.files.push(crate::metainfo::MetainfoFile {
            relative_path: "last.bin".into(),
            length: 8192,
            is_padding: false,
            pieces_root: None,
        });
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::default();
        let priorities = vec![
            TransferFilePriority::DoNotDownload,
            TransferFilePriority::Normal,
            TransferFilePriority::DoNotDownload,
        ];
        let resume = dir.path().join("resume");
        let store = Arc::new(PartfileStore::new(resume.clone()));
        let refusal = disk
            .write_verified_piece_with_partfile(
                meta.info_hash_v1,
                map.clone(),
                1,
                bytes[16_384..].to_vec(),
                None,
                None,
                Some(priorities.clone()),
                Some((store.clone(), meta.info_hash_v1_hex.clone())),
            )
            .await
            .unwrap_err();
        assert!(is_protected_payload_error(&refusal));
        assert!(map.files.iter().all(|f| !f.path.exists()));
        assert!(!resume.exists());
        // Emulate an intact partfile created before the upgrade.
        store
            .write_slices_batch(
                &meta.info_hash_v1_hex,
                &[(1, 0, &bytes[16_384..20_480]), (1, 2, &bytes[24_576..])],
            )
            .unwrap();
        disk.write_verified_piece_with_partfile(
            meta.info_hash_v1,
            map.clone(),
            1,
            bytes[16_384..].to_vec(),
            None,
            None,
            Some(priorities.clone()),
            Some((store.clone(), meta.info_hash_v1_hex.clone())),
        )
        .await
        .unwrap();
        // Open a fresh reader before the original store's drop can flush anything.
        let reopened = Arc::new(PartfileStore::new(resume));
        let parts = (reopened, meta.info_hash_v1_hex.clone());
        assert!(!map.files[0].path.exists() && !map.files[2].path.exists());
        assert_eq!(
            std::fs::read(&map.files[1].path).unwrap(),
            bytes[20_480..24_576]
        );
        let block = disk
            .read_block_with_partfile(
                meta.info_hash_v1,
                map.clone(),
                1,
                1024,
                12_288,
                Some(priorities.clone()),
                Some(parts.clone()),
            )
            .await
            .unwrap();
        assert_eq!(&block[..], &bytes[17_408..29_696]);
        let bf = disk
            .verify_bitfield_with_partfile(map, Some(priorities), Some(parts))
            .await
            .unwrap();
        assert!(!bf.has(0) && bf.has(1));
    }

    #[tokio::test]
    async fn read_block_with_partfile_prefers_partfile_over_preallocated_skipped_file() {
        let dir = tempdir().unwrap();
        let file1 = vec![0xA1u8; 10_000];
        let file2 = vec![0xB2u8; 10_000];
        let piece_len = 16_384usize;
        let meta = make_multifile_metainfo(&file1, &file2, piece_len);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::new(256 * 1024);
        let pf = Arc::new(PartfileStore::new(dir.path().join("resume")));
        let prios = vec![
            TransferFilePriority::Normal,
            TransferFilePriority::DoNotDownload,
        ];

        let mut p0 = Vec::with_capacity(piece_len);
        p0.extend_from_slice(&file1);
        p0.extend_from_slice(&file2[..6_384]);

        pf.write_slice(&meta.info_hash_v1_hex, 0, 1, &file2[..6_384])
            .unwrap();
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

        // Simulate a preallocated zero-filled disk file at skipped file2's path.
        let f2_path = dir.path().join("Test.Release/extras/sub.srt");
        std::fs::create_dir_all(f2_path.parent().unwrap()).unwrap();
        std::fs::write(&f2_path, vec![0u8; file2.len()]).unwrap();

        // A warm ordinary-file cache must not mask a skipped partfile slice.
        let ordinary = disk
            .read_block(meta.info_hash_v1, map.clone(), 0, 0, 16_384)
            .await
            .unwrap();
        assert_eq!(&ordinary[file1.len()..], &[0; 6_384]);

        // Reading piece 0 MUST consult partfile first and return verified bytes, not zeros.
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

        // Recheck must also validate piece 0 via partfile rather than failing on preallocated zeros.
        let bf = disk
            .verify_bitfield_with_partfile(
                Arc::clone(&map),
                Some(prios.clone()),
                Some((Arc::clone(&pf), meta.info_hash_v1_hex.clone())),
            )
            .await
            .unwrap();
        assert!(bf.has(0));

        // When partfile returns None (e.g. file2 already held valid bytes on disk before being skipped),
        // read_block_with_partfile falls back cleanly to reading slice.path.
        pf.delete_torrent(&meta.info_hash_v1_hex);
        std::fs::write(&f2_path, &file2).unwrap();
        let pf_empty = Arc::new(PartfileStore::new(dir.path().join("resume_empty")));
        let fresh_disk = DiskIoEngine::new(256 * 1024);
        let blk_fallback = fresh_disk
            .read_block_with_partfile(
                meta.info_hash_v1,
                Arc::clone(&map),
                0,
                0,
                16_384,
                Some(prios),
                Some((pf_empty, meta.info_hash_v1_hex.clone())),
            )
            .await
            .unwrap();
        assert_eq!(&blk_fallback[..], p0.as_slice());
    }

    #[tokio::test]
    async fn reenable_verifies_existing_files_and_invalidates_unrecoverable_holes() {
        let dir = tempdir().unwrap();
        let file1 = vec![0x31u8; 10_000];
        let file2 = vec![0x7Au8; 22_768];
        let piece_len = 16_384usize;
        let meta = make_multifile_metainfo(&file1, &file2, piece_len);
        let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
        let disk = DiskIoEngine::new(256 * 1024);
        let pf = Arc::new(PartfileStore::new(dir.path().join("resume")));
        let skipped_prios = vec![
            TransferFilePriority::Normal,
            TransferFilePriority::DoNotDownload,
        ];

        let mut p0 = Vec::with_capacity(piece_len);
        p0.extend_from_slice(&file1);
        p0.extend_from_slice(&file2[..6_384]);

        let f2_path = map.files[1].path.clone();
        std::fs::create_dir_all(f2_path.parent().unwrap()).unwrap();
        std::fs::write(&f2_path, &file2[..6_384]).unwrap();
        disk.write_verified_piece_with_partfile(
            meta.info_hash_v1,
            Arc::clone(&map),
            0,
            p0.clone(),
            None,
            None,
            Some(skipped_prios),
            Some((Arc::clone(&pf), meta.info_hash_v1_hex.clone())),
        )
        .await
        .unwrap();

        assert!(!pf.has_slice(&meta.info_hash_v1_hex, 0, 1));
        let normal_prios = vec![TransferFilePriority::Normal, TransferFilePriority::Normal];

        // Piece 0 remains available from its original file.
        let mut have_p0 = Bitfield::new(2);
        have_p0.set(0);
        let inv0 = disk
            .materialize_reenabled_files(
                meta.info_hash_v1,
                meta.info_hash_v1_hex.clone(),
                Arc::clone(&map),
                have_p0,
                vec![1],
                normal_prios.clone(),
                Arc::clone(&pf),
            )
            .await
            .unwrap();
        assert!(inv0.is_empty(), "expected no invalidated pieces: {inv0:?}");
        assert_eq!(&std::fs::read(&f2_path).unwrap()[..6_384], &file2[..6_384]);
        let disk_read = disk
            .read_block(meta.info_hash_v1, Arc::clone(&map), 0, 0, 16_384)
            .await
            .unwrap();
        assert_eq!(&disk_read[..], p0.as_slice());

        // 2. If have claims piece 1 as well, but piece 1 is missing from PartfileStore and zeroed on
        //    disk, materialize_reenabled_files must return piece 1 for PiecePicker invalidation.
        let mut have_both = Bitfield::new(2);
        have_both.set(0);
        have_both.set(1);
        let inv1 = disk
            .materialize_reenabled_files(
                meta.info_hash_v1,
                meta.info_hash_v1_hex.clone(),
                Arc::clone(&map),
                have_both,
                vec![1],
                normal_prios.clone(),
                Arc::clone(&pf),
            )
            .await
            .unwrap();
        assert_eq!(inv1, vec![1]);

        // 3. When piece 1 actually exists on disk with valid bytes, it must NOT be invalidated.
        disk.write_verified_piece_with_partfile(
            meta.info_hash_v1,
            Arc::clone(&map),
            1,
            file2[6_384..].to_vec(),
            None,
            None,
            Some(normal_prios.clone()),
            Some((Arc::clone(&pf), meta.info_hash_v1_hex.clone())),
        )
        .await
        .unwrap();
        let mut have_both_ok = Bitfield::new(2);
        have_both_ok.set(0);
        have_both_ok.set(1);
        let inv_none = disk
            .materialize_reenabled_files(
                meta.info_hash_v1,
                meta.info_hash_v1_hex,
                map,
                have_both_ok,
                vec![1],
                normal_prios,
                pf,
            )
            .await
            .unwrap();
        assert!(inv_none.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn materialize_reenabled_files_blocks_symlink_escape() {
        use std::os::unix::fs::symlink;

        let save_root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let outside_file = outside.path().join("victim.bin");
        std::fs::write(&outside_file, b"untouched").unwrap();

        let file1 = vec![0x11u8; 10_000];
        let file2 = vec![0x22u8; 10_000];
        let meta = make_multifile_metainfo(&file1, &file2, 16_384);
        let map = Arc::new(PieceMap::from_metainfo(&meta, save_root.path()));
        let disk = DiskIoEngine::new(256 * 1024);
        let pf = Arc::new(PartfileStore::new(save_root.path().join("resume")));

        let target = save_root.path().join("Test.Release/extras/sub.srt");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        symlink(&outside_file, &target).unwrap();

        let err = disk
            .materialize_reenabled_files(
                meta.info_hash_v1,
                meta.info_hash_v1_hex,
                map,
                Bitfield::full(meta.pieces_v1.len()),
                vec![1],
                vec![TransferFilePriority::Normal, TransferFilePriority::Normal],
                pf,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("symlink escape blocked"),
            "unexpected symlink error: {err}"
        );
        assert_eq!(std::fs::read(&outside_file).unwrap(), b"untouched");
    }
}
