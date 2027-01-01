//! File positions belong to the requested torrent. Padding has no storage binding.
mod freshness;
use self::freshness::Stamp;
use crate::Result;
use monarr_bt::{
    merkle::{compute_piece_merkle_root, compute_single_piece_file_merkle_root},
    metainfo::{TorrentMetainfo, TorrentVersion, MAX_TORRENT_BYTES},
    mycelium::sha1_bytes,
};
use monarr_storage::payload::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::Read,
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

const MAX_FILES: usize = 512;

pub(super) fn content_failure(code: &str) -> bool {
    matches!(
        code,
        "v1_piece_mismatch"
            | "v2_piece_mismatch"
            | "short_read"
            | "file_digest_mismatch"
            | "wrong_size"
            | "object_changed"
    )
}

pub(crate) fn read_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .map_err(|_| "file_unavailable")?;
    if !file.metadata().map_err(|_| "file_unavailable")?.is_file() {
        return Err("regular_file_required");
    }
    Ok(file)
}

pub(crate) fn metainfo(path: &Path) -> Result<Vec<u8>> {
    // Never let a managed file be persisted as control-plane metadata.
    monarr_storage::payload::guard_legacy_path(path).map_err(|_| "torrent_unavailable")?;
    let mut raw = Vec::new();
    read_file(path)?
        .take(MAX_TORRENT_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|_| "torrent_unavailable")?;
    if raw.len() > MAX_TORRENT_BYTES {
        return Err("torrent_too_large");
    }
    Ok(raw)
}

// Object IDs are explicit and cannot be mistaken for relative file names.
// Neither the broker nor the paired Mycelium owner needs to disclose a path.
#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum Locations {
    Paths(Vec<PathBuf>),
    Objects { objects: Vec<String> },
}

impl Locations {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Paths(paths) => paths.len(),
            Self::Objects { objects } => objects.len(),
        }
    }
}

pub(crate) fn parse(raw: &[u8], files: &Locations) -> Result<TorrentMetainfo> {
    let m = parse_layout(raw)?;
    if files.len() != m.files.iter().filter(|f| !f.is_padding).count() {
        return Err("complete_file_map_required");
    }
    if let Locations::Objects { objects } = files {
        if objects
            .iter()
            .any(|id| id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            return Err("invalid_object");
        }
    }
    Ok(m)
}

// A read-only preview has no proposed storage objects yet. Keep the same
// metainfo and layout checks as admission, including private tracker policy.
pub(crate) fn parse_layout(raw: &[u8]) -> Result<TorrentMetainfo> {
    let m = TorrentMetainfo::from_bytes(raw).map_err(|_| "invalid_torrent")?;
    if !m.is_private
        || m.all_announce_urls().len() != 1
        || m.tracker_domain().is_none()
        || !m.url_list.is_empty()
    {
        return Err("single_private_tracker_required");
    }
    if !(1..=MAX_FILES).contains(&m.files.iter().filter(|f| !f.is_padding).count())
        || m.total_piece_count() == 0
        || m.files.iter().any(|f| f.length == 0)
    {
        return Err("complete_file_map_required");
    }
    if m.protocol_version != TorrentVersion::V1 {
        let mut cursor = 0u64;
        for f in &m.files {
            if m.protocol_version == TorrentVersion::Hybrid
                && !f.is_padding
                && !cursor.is_multiple_of(m.piece_length)
            {
                return Err("misaligned_hybrid");
            }
            if m.protocol_version == TorrentVersion::V2 && f.is_padding {
                return Err("unsupported_padding");
            }
            if !f.is_padding && f.length > m.piece_length {
                let root = f.pieces_root.ok_or("missing_root")?;
                if m.piece_layers.get(&root).map(|p| p.len() as u64)
                    != Some(f.length.div_ceil(m.piece_length))
                {
                    return Err("missing_piece_layer");
                }
            }
            cursor = cursor.checked_add(f.length).ok_or("size_overflow")?;
        }
    }
    Ok(m)
}

// A restart grant covers the entire metainfo including tracker credentials,
// which are outside the torrent info hash. Check this before opening payload.
pub(crate) fn registration(nonce: &str, raw: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(nonce)
        .chain_update(raw)
        .finalize()
        .into()
}

pub(crate) fn owner(nonce: &str, index: usize) -> String {
    format!("bt.{nonce}.{index}")
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Receipt {
    pub object_id: String,
    pub size: u64,
    pub sha256: String,
    device: u64,
    inode: u64,
}

// Sharing a payload between a pack, an episode and several trackers requires
// one open descriptor per inode. Weak entries cannot keep a descriptor open.
type DescriptorMap = BTreeMap<(u64, u64), Weak<File>>;

#[derive(Default)]
pub(crate) struct Pins(Mutex<DescriptorMap>);

impl Pins {
    fn attach(&self, file: File, receipt: &Receipt) -> Result<(Binding, Stamp)> {
        let actual = file.metadata().map_err(|_| "read_failed")?;
        if !actual.is_file()
            || actual.dev() != receipt.device
            || actual.ino() != receipt.inode
            || actual.len() != receipt.size
        {
            return Err("object_changed");
        }
        let mut files = self.0.lock().map_err(|_| "pin_unavailable")?;
        let slot = files.entry((receipt.device, receipt.inode)).or_default();
        let pinned = slot.upgrade().unwrap_or_else(|| {
            let fd = Arc::new(file);
            *slot = Arc::downgrade(&fd);
            fd
        });
        Ok((Binding(pinned), Stamp::from(&actual)))
    }
}

struct Binding(Arc<File>);

impl Binding {
    async fn read(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let fd = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut out = vec![0; len];
            fd.read_exact_at(&mut out, offset)
                .map_err(|e| match e.kind() {
                    std::io::ErrorKind::UnexpectedEof => "short_read",
                    _ => "read_failed",
                })?;
            Ok(out)
        })
        .await
        .map_err(|_| "read_failed")?
    }
}

struct Slot {
    start: u64,
    end: u64,
    binding: Option<Binding>,
}

pub(crate) struct Job {
    pub meta: TorrentMetainfo,
    pub registration: [u8; 32],
    slots: Vec<Slot>,
    verified_stamps: tokio::sync::Mutex<Vec<Stamp>>,
    pub receipts: Vec<Receipt>,
    // Admission may hash unrelated files while this reader continues serving.
    // Detach drains readers for exactly this job before releasing the broker pins.
    pub active: RwLock<bool>,
    pub retired: CancellationToken,
    corrupt: AtomicBool,
}

impl Job {
    pub async fn verify(
        client: &Client,
        pins: &Pins,
        meta: TorrentMetainfo,
        paths: &Locations,
        nonce: &str,
        raw: &[u8],
        prior: Option<&[Receipt]>,
    ) -> Result<Self> {
        pins.0
            .lock()
            .map_err(|_| "pin_unavailable")?
            .retain(|_, f| f.strong_count() > 0);
        let mut slots = Vec::new();
        let mut stamps = Vec::new();
        let mut receipts = Vec::new();
        let mut pos = 0u64;
        for f in &meta.files {
            let end = pos.checked_add(f.length).ok_or("size_overflow")?;
            let binding = if f.is_padding {
                None
            } else {
                let i = receipts.len();
                let key = owner(nonce, i);
                let obj = if prior.is_some() {
                    client.inspect(&key).await.map_err(|e| {
                        if monarr_storage::payload::is_identity_mismatch(&e) {
                            "object_changed"
                        } else {
                            "missing_binding"
                        }
                    })?
                } else {
                    match paths {
                        Locations::Paths(paths) => client.adopt(&key, &paths[i]).await,
                        Locations::Objects { objects } => client.bind(&key, &objects[i]).await,
                    }
                    .map_err(|_| "admission_held")?
                };
                if obj.size != f.length {
                    return Err("wrong_size");
                }
                let receipt = Receipt {
                    object_id: obj.object_id,
                    size: obj.size,
                    sha256: obj.sha256,
                    device: obj.device,
                    inode: obj.inode,
                };
                if prior.is_some_and(|p| p.get(i) != Some(&receipt)) {
                    return Err("object_changed");
                }
                let path = match paths {
                    Locations::Paths(paths) => Some(&paths[i]),
                    Locations::Objects { objects } if objects[i] == receipt.object_id => None,
                    Locations::Objects { .. } => return Err("object_changed"),
                };
                let fd = if let Some(path) = path.filter(|p| p.is_absolute()) {
                    read_file(path)?
                } else {
                    // Resolve relative and opaque references inside the broker.
                    // Only an authenticated read-only descriptor crosses the socket.
                    client.pin(&key).await.map_err(|_| "pin_unavailable")?
                };
                let (binding, stamp) = pins.attach(fd, &receipt)?;
                stamps.push(stamp);
                receipts.push(receipt);
                Some(binding)
            };
            slots.push(Slot {
                start: pos,
                end,
                binding,
            });
            pos = if meta.protocol_version == TorrentVersion::V2 {
                end.checked_next_multiple_of(meta.piece_length)
                    .ok_or("size_overflow")?
            } else {
                end
            };
        }
        let job = Self {
            meta,
            registration: registration(nonce, raw),
            slots,
            verified_stamps: tokio::sync::Mutex::new(stamps),
            receipts,
            active: RwLock::new(true),
            retired: CancellationToken::new(),
            corrupt: AtomicBool::new(false),
        };
        job.verify_content().await?;
        Ok(job)
    }

    // A successful binding alone grants no service. Verify every piece in its
    // own layout and independently match every complete file to its receipt.
    async fn verify_content(&self) -> Result<()> {
        let mut hashes = vec![Sha256::new(); self.receipts.len()];
        let mut file_no = 0;
        for i in 0..self.meta.total_piece_count() {
            let bytes = self.piece(i as u32).await?;
            let start = i as u64 * self.meta.piece_length;
            let end = start + bytes.len() as u64;
            for slot in self.intersect(start, end) {
                if slot.binding.is_some() {
                    hashes[file_no].update(
                        &bytes[slot.start.saturating_sub(start) as usize
                            ..(slot.end.min(end) - start) as usize],
                    );
                    if slot.end <= end {
                        file_no += 1;
                    }
                }
            }
        }
        for (hash, receipt) in hashes.into_iter().zip(&self.receipts) {
            if hex::encode(hash.finalize()) != receipt.sha256 {
                self.hold();
                return Err("file_digest_mismatch");
            }
        }
        // Cover changes to earlier files during the admission scan.
        self.ensure_current(&tokio::sync::Semaphore::new(1)).await
    }

    fn intersect(&self, start: u64, end: u64) -> &[Slot] {
        let lo = self.slots.partition_point(|s| s.end <= start);
        let hi = self.slots.partition_point(|s| s.start < end);
        &self.slots[lo..hi]
    }

    pub fn corrupt(&self) -> bool {
        self.corrupt.load(Ordering::Acquire)
    }

    fn hold(&self) {
        // Retire this registration only. A new operator check must verify
        // the entire layout again before advertising availability.
        self.corrupt.store(true, Ordering::Release);
        self.retired.cancel();
    }

    // Called only for a fresh verification of this registration and receipt set.
    // Piece checks on the reopened pins are definitive. Inspect/pin errors can
    // also mean a broker outage, so confirm damage on the live descriptors.
    pub async fn check_failure(&self, error: &str) -> Result<()> {
        match error {
            "v1_piece_mismatch" | "v2_piece_mismatch" | "short_read" | "file_digest_mismatch" => {
                self.hold();
            }
            "missing_binding" | "pin_unavailable" | "wrong_size" | "object_changed"
            | "read_failed" => {
                self.verify_content().await?;
            }
            _ => {}
        }
        Ok(())
    }

    pub async fn piece(&self, index: u32) -> Result<Vec<u8>> {
        if self.corrupt() {
            return Err("job_held");
        }
        let result = self.checked_piece(index).await;
        if matches!(
            result,
            Err("v1_piece_mismatch" | "v2_piece_mismatch" | "short_read" | "read_failed")
        ) {
            self.hold();
        }
        result
    }

    async fn checked_piece(&self, index: u32) -> Result<Vec<u8>> {
        let m = &self.meta;
        if index as usize >= m.total_piece_count() {
            return Err("piece_out_of_range");
        }
        let start = u64::from(index) * m.piece_length;
        let mut end = start + m.piece_length;
        if m.protocol_version == TorrentVersion::V2 {
            end = end.min(self.intersect(start, end).first().ok_or("empty_piece")?.end);
        } else {
            end = end.min(m.total_size);
        }
        let mut data = vec![0; (end - start) as usize];
        let first = self.slots.partition_point(|s| s.end <= start);
        for (n, slot) in self.intersect(start, end).iter().enumerate() {
            let Some(b) = &slot.binding else { continue };
            let from = slot.start.max(start);
            let block = b
                .read(from - slot.start, (slot.end.min(end) - from) as usize)
                .await?;
            if m.protocol_version != TorrentVersion::V1 {
                // A hybrid's v1 piece can end with virtual padding. That padding
                // participates in SHA-1, but never in the v2 file Merkle tree.
                let f = &m.files[first + n];
                let root = f.pieces_root.ok_or("missing_root")?;
                let valid = if f.length <= m.piece_length {
                    compute_single_piece_file_merkle_root(&block) == root
                } else {
                    let local = ((from - slot.start) / m.piece_length) as usize;
                    m.piece_layers.get(&root).and_then(|v| v.get(local))
                        == Some(&compute_piece_merkle_root(&block, m.piece_length as usize))
                };
                if !valid {
                    return Err("v2_piece_mismatch");
                }
            }
            let at = (from - start) as usize;
            data[at..at + block.len()].copy_from_slice(&block);
        }
        if m.protocol_version != TorrentVersion::V2
            && sha1_bytes(&data) != m.pieces_v1[index as usize]
        {
            return Err("v1_piece_mismatch");
        }
        Ok(data)
    }
}
