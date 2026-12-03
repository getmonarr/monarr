use crate::metainfo::TorrentMetainfo;
use crate::wire::BLOCK_SIZE;
use bytes::Bytes;
use monarr_core::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const DEFAULT_CACHE_BYTES: usize = 16 * 1024 * 1024;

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
    pub path: PathBuf,
    pub start_offset: u64,
    pub length: u64,
}

#[derive(Debug, Clone)]
pub struct FileSlice {
    pub path: PathBuf,
    pub file_offset: u64,
    pub len: usize,
}

#[derive(Debug, Clone)]
pub struct PieceMap {
    pub files: Vec<MappedFile>,
    pub total_size: u64,
    pub piece_length: u64,
    pub piece_count: usize,
    pub pieces_v1: Vec<[u8; 20]>,
}

impl PieceMap {
    pub fn from_metainfo(meta: &TorrentMetainfo, save_path: &Path) -> Self {
        let mut cursor = 0u64;
        let files = meta
            .resolved_file_paths(save_path)
            .into_iter()
            .map(|(path, length)| {
                let mf = MappedFile {
                    path,
                    start_offset: cursor,
                    length,
                };
                cursor = cursor.saturating_add(length);
                mf
            })
            .collect();
        Self {
            files,
            total_size: meta.total_size,
            piece_length: meta.piece_length.max(1),
            piece_count: meta.pieces_v1.len(),
            pieces_v1: meta.pieces_v1.clone(),
        }
    }

    pub fn piece_size(&self, index: u32) -> Option<usize> {
        let idx = index as usize;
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

    pub fn verified_bytes(&self, bf: &Bitfield) -> u64 {
        let mut sum = 0u64;
        for idx in 0..self.piece_count {
            if bf.has(idx as u32) {
                sum = sum.saturating_add(self.piece_size(idx as u32).unwrap_or(0) as u64);
            }
        }
        sum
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
struct BlockCache {
    max_bytes: usize,
    used_bytes: usize,
    hits: u64,
    misses: u64,
    entries: HashMap<CacheKey, Bytes>,
    order: VecDeque<CacheKey>,
}

impl BlockCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            used_bytes: 0,
            hits: 0,
            misses: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<Bytes> {
        if let Some(val) = self.entries.get(key).cloned() {
            self.hits = self.hits.saturating_add(1);
            Some(val)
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
        if let Some(old) = self.entries.insert(key, data) {
            self.used_bytes = self.used_bytes.saturating_sub(old.len());
        } else {
            self.order.push_back(key);
        }
        self.used_bytes = self.used_bytes.saturating_add(sz);
        while self.used_bytes > self.max_bytes {
            let Some(evict) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&evict) {
                self.used_bytes = self.used_bytes.saturating_sub(removed.len());
            }
        }
    }
}

#[derive(Clone)]
pub struct DiskIoEngine {
    cache: Arc<Mutex<BlockCache>>,
}

impl Default for DiskIoEngine {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_BYTES)
    }
}

impl DiskIoEngine {
    pub fn new(max_cache_bytes: usize) -> Self {
        Self {
            cache: Arc::new(Mutex::new(BlockCache::new(max_cache_bytes.max(64 * 1024)))),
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

    pub async fn read_block(
        &self,
        info_hash: [u8; 20],
        map: Arc<PieceMap>,
        piece: u32,
        begin: u32,
        len: u32,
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

        let global_offset = (piece as u64) * map.piece_length + (begin as u64);
        let slices = map.map_range(global_offset, len as usize)?;
        let cache = Arc::clone(&self.cache);

        tokio::task::spawn_blocking(move || -> Result<Bytes> {
            let mut out = vec![0u8; len as usize];
            let mut pos = 0usize;
            for slice in slices {
                let mut f = File::open(&slice.path).map_err(|e| {
                    MonarrError::Storage(format!("open '{}' failed: {e}", slice.path.display()))
                })?;
                f.seek(SeekFrom::Start(slice.file_offset))?;
                f.read_exact(&mut out[pos..pos + slice.len])?;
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
        let expected_len = map
            .piece_size(piece)
            .ok_or_else(|| MonarrError::Storage(format!("invalid piece index {piece}")))?;
        let expected_hash = map
            .expected_hash(piece)
            .ok_or_else(|| MonarrError::Storage(format!("missing hash for piece {piece}")))?;
        if data.len() != expected_len {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!(
                    "piece {piece} length mismatch: expected {expected_len}, got {}",
                    data.len()
                ),
            });
        }
        if Sha1::digest(&data).as_slice() != expected_hash {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("SHA-1 mismatch on piece {piece}"),
            });
        }

        let global_offset = (piece as u64) * map.piece_length;
        let slices = map.map_range(global_offset, data.len())?;
        let cache = Arc::clone(&self.cache);

        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut pos = 0usize;
            for slice in slices {
                if let Some(parent) = slice.path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut f = OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&slice.path)?;
                f.seek(SeekFrom::Start(slice.file_offset))?;
                f.write_all(&data[pos..pos + slice.len])?;
                pos += slice.len;
            }

            if let Ok(mut guard) = cache.lock() {
                let mut off = 0usize;
                let step = BLOCK_SIZE as usize;
                while off < data.len() {
                    let take = step.min(data.len() - off);
                    let key = CacheKey {
                        info_hash,
                        piece,
                        begin: off as u32,
                        len: take as u32,
                    };
                    guard.insert(key, Bytes::copy_from_slice(&data[off..off + take]));
                    off += take;
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("disk write join error: {e}")))?
    }

    pub async fn verify_bitfield(&self, map: Arc<PieceMap>) -> Result<Bitfield> {
        tokio::task::spawn_blocking(move || -> Result<Bitfield> {
            let mut bf = Bitfield::new(map.piece_count);
            if map.piece_count == 0 || map.total_size == 0 {
                return Ok(bf);
            }
            let mut buf = vec![0u8; 64 * 1024];
            for idx in 0..map.piece_count {
                let piece_idx = idx as u32;
                let Some(piece_sz) = map.piece_size(piece_idx) else {
                    continue;
                };
                let Some(expected) = map.expected_hash(piece_idx) else {
                    continue;
                };
                let global_offset = (idx as u64) * map.piece_length;
                let Ok(slices) = map.map_range(global_offset, piece_sz) else {
                    continue;
                };

                let mut hasher = Sha1::new();
                let mut ok = true;
                for slice in slices {
                    let Ok(mut f) = File::open(&slice.path) else {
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
}
