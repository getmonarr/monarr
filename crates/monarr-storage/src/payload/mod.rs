//! Single-owner storage for an explicitly enrolled, local pool.
//!
//! Each client runs under the trusted local operator. The caller must enforce
//! its own release, membership and source policy before issuing a command.
//! The service authorizes one file per owner slot and never accepts a new
//! filesystem root, database path or unverified write from a request.
//!
//! # Operating boundary
//!
//! Start `monarr-storaged --root /pool --state /state --socket /state/run.sock`
//! on a local Unix filesystem. Before first enrollment stop all independent
//! writers. The existing pool must contain all hardlink names, be owned by
//! the operator and deny group and public writes. Symlinks and other devices
//! are unsupported. Keep state outside the pool in a private directory.
//! Preserve the marker, journal and key across upgrades and restarts.
//! Everyone acting as this OS user is trusted. The service cannot prevent
//! direct filesystem changes by other programs acting with the same rights.
//!
//! # Operations
//!
//! Use a stable opaque owner slot for each product's reference to a file.
//! [Client::adopt] registers an existing file in place. [Client::bind_if]
//! adds a reader. [Client::link_if] can additionally create one hardlink in
//! the pool. Replaying a lost reply requires the same slot and arguments.
//! [Client::detach] removes the reference and preserves every file name.
//!
//! With explicit `--allow-writes`, [Client::reserve] requires a trusted file
//! length and BEP 52 root. [Client::write] verifies each contiguous 16 KiB
//! block before writing to its only inode. A short last block is allowed.
//! [Client::finish] verifies the whole file before enabling readers. After
//! interruption inspect the slot for a completed object, otherwise reserve
//! the same file again to recheck the prefix and obtain a current epoch.
//! If a claim or path is ambiguous, keep the claim and stop the acquisition.
//! This service has no fallback copy, overwrite, automatic repair or purge.
//! Unclassified files, including short partials, prevent new acquisitions.
//! Admit each known complete file with [Client::adopt] and recover partials
//! from their original journal. Never adopt a partial as a finished payload.
//! Existing verified readers remain available during this reconciliation.
//!
//! New pools keep the last allocation generation in the original marker and
//! in the journal. Recover only the journal and key, leaving the marker with
//! the files. A mismatch holds mutations while verified readers continue.
//! Legacy pools remain readable without an automatic on-disk upgrade.
//! An audited v3 protection set needs explicit [Client::seal_v3] approval
//! before new writes. Subsequent restarts check its seal before mutation.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(unix)]
mod store;
#[cfg(unix)]
mod wire;
#[cfg(unix)]
pub use wire::{serve, serve_with_startup};

pub const PROTOCOL: u32 = 1;
pub const MAX_READ: u32 = 256 * 1024;
pub const BLOCK: usize = 16 * 1024;

#[derive(Debug)]
struct ManagedPayload;

impl std::fmt::Display for ManagedPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("managed payload requires monarr-storaged")
    }
}

impl std::error::Error for ManagedPayload {}

/// Distinguish an observed enrollment marker from an access failure. This
/// never authorizes a new reader, a writer or a change to the namespace.
pub fn is_managed_payload_error(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<ManagedPayload>())
}

const LEGACY_GUARD_CACHE_TTL: Duration = Duration::from_millis(1500);
const LEGACY_GUARD_CACHE_MAX_DIRS: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
struct DirMarkerStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    mode: u32,
    #[cfg(unix)]
    mtime: (i64, i64),
    #[cfg(unix)]
    ctime: (i64, i64),
}

impl DirMarkerStamp {
    #[cfg(unix)]
    fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        use std::time::{SystemTime, UNIX_EPOCH};
        // Sub-second resolution always distinguishes same-second mutations.
        // When both nanosecond fields are zero (e.g. sealed root `/` or a 1s-resolution
        // mount), still cache once `ctime` is at least 2 seconds in the past because any
        // new `.monarr-storage-pool` creation today advances `ctime` to `now_secs`.
        if meta.ctime_nsec() == 0 && meta.mtime_nsec() == 0 {
            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            if meta.ctime().saturating_add(1) >= now_secs {
                return None;
            }
        }
        Some(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            mode: meta.mode(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    #[cfg(not(unix))]
    fn from_metadata(_meta: &std::fs::Metadata) -> Option<Self> {
        None
    }
}

struct CachedCleanDir {
    stamp: DirMarkerStamp,
    checked_at: Instant,
}

fn legacy_guard_cache() -> &'static Mutex<HashMap<PathBuf, CachedCleanDir>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedCleanDir>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Explicitly clear cached negative `.monarr-storage-pool` directory lookups.
/// Called whenever `monarr-storage` initializes or updates a pool marker.
pub fn invalidate_legacy_path_cache() {
    if let Ok(mut guard) = legacy_guard_cache().lock() {
        guard.clear();
    }
}

#[cfg(test)]
fn test_marker_probe_store() -> &'static Mutex<HashMap<PathBuf, usize>> {
    static PROBES: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    PROBES.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
fn test_marker_probes_under(prefix: &Path) -> usize {
    test_marker_probe_store()
        .lock()
        .map(|m| {
            m.iter()
                .filter(|(k, _)| k.starts_with(prefix))
                .map(|(_, &v)| v)
                .sum()
        })
        .unwrap_or(0)
}

/// Keep legacy importers, cleaners and downloaders out of a managed pool.
/// Check both the path presented by a caller and any resolved aliases. A path
/// may name a file or a directory and need not exist yet. Fail closed on a
/// dangling link or unreadable ancestor. Enrollment persists across restarts.
pub fn guard_legacy_path(path: impl AsRef<Path>) -> io::Result<()> {
    fn check_marker(dir: &Path, dir_meta: &std::fs::Metadata) -> io::Result<()> {
        let now = Instant::now();
        let stamp = DirMarkerStamp::from_metadata(dir_meta);
        if let Some(expected) = stamp {
            if let Ok(guard) = legacy_guard_cache().lock() {
                if let Some(entry) = guard.get(dir) {
                    if entry.stamp == expected
                        && now.saturating_duration_since(entry.checked_at) < LEGACY_GUARD_CACHE_TTL
                    {
                        return Ok(());
                    }
                }
            }
        }
        #[cfg(test)]
        if let Ok(mut map) = test_marker_probe_store().lock() {
            *map.entry(dir.to_path_buf()).or_insert(0) += 1;
        }
        match dir.join(".monarr-storage-pool").symlink_metadata() {
            Ok(_) => {
                if let Ok(mut guard) = legacy_guard_cache().lock() {
                    guard.remove(dir);
                }
                Err(io::Error::new(ErrorKind::PermissionDenied, ManagedPayload))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if let Some(clean_stamp) = stamp {
                    if let Ok(mut guard) = legacy_guard_cache().lock() {
                        if guard.len() >= LEGACY_GUARD_CACHE_MAX_DIRS && !guard.contains_key(dir) {
                            guard.retain(|_, v| {
                                now.saturating_duration_since(v.checked_at) < LEGACY_GUARD_CACHE_TTL
                            });
                            if guard.len() >= LEGACY_GUARD_CACHE_MAX_DIRS {
                                guard.clear();
                            }
                        }
                        guard.insert(
                            dir.to_path_buf(),
                            CachedCleanDir {
                                stamp: clean_stamp,
                                checked_at: now,
                            },
                        );
                    }
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    let path = std::path::absolute(path)?;
    if path
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        // create_dir_all can turn a currently missing "new/../pool" into
        // a real managed destination. Resolve the existing prefix first.
        let resolved = super::resolve_path_for_restriction_check(&path)
            .map_err(|_| io::Error::new(ErrorKind::PermissionDenied, "path traversal blocked"))?;
        guard_legacy_path(resolved)?;
    }
    for ancestor in path.ancestors() {
        if ancestor
            .file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case(".monarr-storage-pool"))
        {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "reserved pool marker",
            ));
        }
        let metadata = match ancestor.symlink_metadata() {
            Ok(value) => value,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if metadata.is_dir() {
            check_marker(ancestor, &metadata)?;
        } else if metadata.is_symlink() {
            let target = ancestor.canonicalize().map_err(|_| {
                io::Error::new(ErrorKind::PermissionDenied, "symlink escape blocked")
            })?;
            let mut parents = target.ancestors();
            if !target.metadata()?.is_dir() {
                parents.next();
            }
            for dir in parents {
                let dir_meta = dir.symlink_metadata()?;
                check_marker(dir, &dir_meta)?;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Health {
    pub protocol: u32,
    pub pool_id: String,
    pub objects: u64,
    pub bindings: u64,
    pub writers: u64,
    pub allow_writes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_hold: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Object {
    pub object_id: String,
    pub size: u64,
    pub sha256: String,
    pub pieces_root: String,
    pub bindings: u64,
    pub device: u64,
    pub inode: u64,
}

/// A capability for a sequential, BEP-52 proof-checked file. Keep the epoch private.
#[derive(Clone, Serialize, Deserialize)]
pub struct Writer {
    pub object_id: String,
    pub size: u64,
    pub offset: u64,
    pub epoch: String,
}

#[derive(Clone)]
pub struct Client {
    socket: PathBuf,
    pool: Arc<OnceLock<String>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    protocol: u32,
    // Bare health is the only discovery call. Older brokers reject the
    // additional field, so a pinned command cannot silently lose its scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_pool: Option<String>,
    request: Request,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Health,
    SealV3,
    Adopt {
        owner: String,
        path: PathBuf,
    },
    Bind {
        owner: String,
        object_id: String,
        expected_sha256: Option<String>,
        link: Option<PathBuf>,
    },
    BindContent {
        owner: String,
        size: u64,
        pieces_root: String,
        sha256: String,
    },
    LookupContent {
        size: u64,
        pieces_root: String,
        sha256: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        after: Vec<(u64, String)>,
    },
    Inspect {
        owner: String,
    },
    Pin {
        owner: String,
    },
    Detach {
        owner: String,
    },
    Read {
        owner: String,
        offset: u64,
        length: u32,
    },
    Proof {
        owner: String,
        offset: u64,
    },
    ProtectFiles {
        files: Vec<(u64, String)>,
    },
    Reserve {
        owner: String,
        path: PathBuf,
        size: u64,
        pieces_root: String,
    },
    Write {
        owner: String,
        epoch: String,
        offset: u64,
        proof: Vec<[u8; 32]>,
    },
    Finish {
        owner: String,
        epoch: String,
    },
    Pause {
        owner: String,
        epoch: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
enum Reply {
    Health(Health),
    Object(Object),
    Pinned {
        object: Object,
        #[serde(skip)]
        file: Option<std::fs::File>,
    },
    Writer(Writer),
    Data,
    Proof {
        hashes: Vec<[u8; 32]>,
    },
    Paused,
    Protected,
    Error {
        kind: String,
        message: String,
    },
}

// Protocol v1 returns a stable kind and message. Keep both ends on the
// same discriminator, including when the peer is an older v1 broker.
const IDENTITY_MISMATCH: &str = "verified storage identity changed";

/// True only when the broker's verification of a registered object failed.
/// A missing binding, disconnected broker or journal hold is inconclusive.
pub fn is_identity_mismatch(error: &io::Error) -> bool {
    error.kind() == ErrorKind::InvalidData && error.to_string() == IDENTITY_MISMATCH
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

impl Client {
    /// Clones share a pool pin. Without an explicit pin the first successful
    /// health check selects the pool, including an implicit check on first use.
    pub fn new(socket: impl AsRef<Path>) -> Self {
        Self {
            socket: socket.as_ref().to_owned(),
            pool: Arc::new(OnceLock::new()),
        }
    }

    /// Apply a persisted pool identity before the first RPC. Reapplying the
    /// same ID is safe. Changing pools requires a new client and explicit
    /// authorization by the caller.
    pub fn pin_pool(&self, expected: &str) -> io::Result<()> {
        if expected.len() != 32
            || !expected
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(invalid("invalid storage pool identity"));
        }
        if self.pool.get_or_init(|| expected.to_owned()) != expected {
            return Err(io::Error::from(ErrorKind::PermissionDenied));
        }
        Ok(())
    }

    async fn exchange(&self, envelope: Envelope, data: &[u8]) -> io::Result<(Reply, Vec<u8>)> {
        #[cfg(unix)]
        {
            wire::exchange(&self.socket, envelope, data).await
        }
        #[cfg(not(unix))]
        {
            let _ = (&self.socket, envelope, data);
            Err(io::Error::new(
                ErrorKind::Unsupported,
                "Local storage transport is unavailable",
            ))
        }
    }

    async fn call(&self, request: Request, data: &[u8]) -> io::Result<(Reply, Vec<u8>)> {
        let pool = match self.pool.get() {
            Some(id) => id.clone(),
            None => self.health().await?.pool_id,
        };
        let envelope = Envelope {
            protocol: PROTOCOL,
            expected_pool: Some(pool),
            request,
        };
        self.exchange(envelope, data).await
    }

    /// Check an independently authorized pool without letting a read-only
    /// observer select the first pool for this client or any of its clones.
    pub async fn probe_health(&self, expected_pool: &str) -> io::Result<Health> {
        let probe = Self::new(&self.socket);
        probe.pin_pool(expected_pool)?;
        let health = probe.health().await;
        if self.pool.get().is_some_and(|pool| pool != expected_pool) {
            return Err(io::Error::from(ErrorKind::PermissionDenied));
        }
        health
    }

    pub async fn health(&self) -> io::Result<Health> {
        let envelope = Envelope {
            protocol: PROTOCOL,
            expected_pool: None,
            request: Request::Health,
        };
        match self.exchange(envelope, &[]).await?.0 {
            Reply::Health(h) if h.protocol == PROTOCOL => {
                self.pin_pool(&h.pool_id)?;
                Ok(h)
            }
            _ => Err(invalid("incompatible storage protocol")),
        }
    }

    /// Accept a separately audited legacy protection set for this exact
    /// pool. Requires a writable broker. This cannot repair a damaged seal,
    /// reapprove an existing one or establish pre-upgrade integrity.
    pub async fn seal_v3(&self, audited_pool: &str) -> io::Result<Health> {
        self.pin_pool(audited_pool)?;
        match self.call(Request::SealV3, &[]).await?.0 {
            Reply::Health(h)
                if h.protocol == PROTOCOL
                    && h.pool_id == audited_pool
                    && h.allow_writes
                    && h.write_hold.is_none() =>
            {
                Ok(h)
            }
            _ => Err(invalid("unconfirmed v3 protection upgrade")),
        }
    }

    async fn object(&self, req: Request) -> io::Result<Object> {
        match self.call(req, &[]).await?.0 {
            Reply::Object(o) => Ok(o),
            _ => Err(invalid("expected storage object")),
        }
    }

    pub async fn adopt(&self, owner: &str, path: impl AsRef<Path>) -> io::Result<Object> {
        self.object(Request::Adopt {
            owner: owner.into(),
            path: path.as_ref().into(),
        })
        .await
    }

    pub async fn bind(&self, owner: &str, object_id: &str) -> io::Result<Object> {
        self.object(Request::Bind {
            owner: owner.into(),
            object_id: object_id.into(),
            expected_sha256: None,
            link: None,
        })
        .await
    }

    pub async fn bind_if(
        &self,
        owner: &str,
        object_id: &str,
        expected_sha256: &str,
    ) -> io::Result<Object> {
        self.object(Request::Bind {
            owner: owner.into(),
            object_id: object_id.into(),
            expected_sha256: Some(expected_sha256.into()),
            link: None,
        })
        .await
    }

    pub async fn link(
        &self,
        owner: &str,
        object_id: &str,
        path: impl AsRef<Path>,
    ) -> io::Result<Object> {
        self.object(Request::Bind {
            owner: owner.into(),
            object_id: object_id.into(),
            expected_sha256: None,
            link: Some(path.as_ref().into()),
        })
        .await
    }

    pub async fn link_if(
        &self,
        owner: &str,
        object_id: &str,
        expected_sha256: &str,
        path: impl AsRef<Path>,
    ) -> io::Result<Object> {
        self.object(Request::Bind {
            owner: owner.into(),
            object_id: object_id.into(),
            expected_sha256: Some(expected_sha256.into()),
            link: Some(path.as_ref().into()),
        })
        .await
    }

    /// Resolve a signed content commitment within this pool. A peer object's
    /// local ID has no authority in another storage pool.
    pub async fn bind_content(
        &self,
        owner: &str,
        size: u64,
        pieces_root: &str,
        sha256: &str,
    ) -> io::Result<Object> {
        self.object(Request::BindContent {
            owner: owner.into(),
            size,
            pieces_root: pieces_root.into(),
            sha256: sha256.into(),
        })
        .await
    }

    /// Advisory, read-only preflight. A matching unregistered file returns
    /// AlreadyExists, a pending acquisition returns WouldBlock. A NotFound
    /// must still be followed by an atomic reservation before writing.
    pub async fn lookup_content(
        &self,
        size: u64,
        pieces_root: &str,
        sha256: &str,
    ) -> io::Result<Object> {
        self.lookup_after(size, pieces_root, sha256, &[]).await
    }

    /// Preview after earlier, still incomplete season files. Their partial
    /// lengths can change before this entry is reached. This does not grant
    /// authority to adopt, reserve or append to any file.
    pub async fn lookup_after(
        &self,
        size: u64,
        pieces_root: &str,
        sha256: &str,
        after: &[(u64, String)],
    ) -> io::Result<Object> {
        self.object(Request::LookupContent {
            size,
            pieces_root: pieces_root.into(),
            sha256: sha256.into(),
            after: after.to_vec(),
        })
        .await
    }

    pub async fn inspect(&self, owner: &str) -> io::Result<Object> {
        self.object(Request::Inspect {
            owner: owner.into(),
        })
        .await
    }

    /// Pin a read-only descriptor for a completed owner binding on Unix.
    /// The descriptor survives storage daemon restarts. The holder must verify
    /// the job's identity and piece bytes, and drop the descriptor on stop or
    /// revocation. Removing a binding cannot recall an already open file.
    pub async fn pin(&self, owner: &str) -> io::Result<std::fs::File> {
        self.pin_object(owner).await.map(|(_, file)| file)
    }

    /// Return the object and its verified read-only descriptor from one broker
    /// lookup. Check the returned identity against the job's expected receipt.
    /// The binding count is a snapshot and can change as other owners join.
    /// The same lifecycle rules as [Self::pin] apply. Unsupported outside Unix.
    pub async fn pin_object(&self, owner: &str) -> io::Result<(Object, std::fs::File)> {
        match self
            .call(
                Request::Pin {
                    owner: owner.into(),
                },
                &[],
            )
            .await?
            .0
        {
            Reply::Pinned {
                object,
                file: Some(file),
            } => Ok((object, file)),
            _ => Err(invalid("missing verified read descriptor")),
        }
    }

    /// Retire the reference only. Neither original nor library names are removed.
    pub async fn detach(&self, owner: &str) -> io::Result<Object> {
        self.object(Request::Detach {
            owner: owner.into(),
        })
        .await
    }

    pub async fn read(&self, owner: &str, offset: u64, length: u32) -> io::Result<Vec<u8>> {
        if length > MAX_READ {
            return Err(invalid("range exceeds maximum read"));
        }
        match self
            .call(
                Request::Read {
                    owner: owner.into(),
                    offset,
                    length,
                },
                &[],
            )
            .await?
        {
            (Reply::Data, bytes) if bytes.len() == length as usize => Ok(bytes),
            _ => Err(invalid("incomplete storage read")),
        }
    }

    pub async fn proof(&self, owner: &str, offset: u64) -> io::Result<Vec<[u8; 32]>> {
        match self
            .call(
                Request::Proof {
                    owner: owner.into(),
                    offset,
                },
                &[],
            )
            .await?
            .0
        {
            Reply::Proof { hashes } => Ok(hashes),
            _ => Err(invalid("expected block proof")),
        }
    }

    /// Protect authenticated direct and season identities before acquisition.
    /// No path, owner, writer capability or payload file is created.
    pub async fn protect_files(&self, files: &[(u64, String)]) -> io::Result<()> {
        match self
            .call(
                Request::ProtectFiles {
                    files: files.to_vec(),
                },
                &[],
            )
            .await?
            .0
        {
            Reply::Protected => Ok(()),
            _ => Err(invalid("expected protection receipt")),
        }
    }

    /// Reserve an empty destination or resume the same writer. The file
    /// identity and size must come from an authenticated file manifest.
    pub async fn reserve(
        &self,
        owner: &str,
        path: impl AsRef<Path>,
        size: u64,
        pieces_root: &str,
    ) -> io::Result<Writer> {
        match self
            .call(
                Request::Reserve {
                    owner: owner.into(),
                    path: path.as_ref().into(),
                    size,
                    pieces_root: pieces_root.into(),
                },
                &[],
            )
            .await?
            .0
        {
            Reply::Writer(w) => Ok(w),
            _ => Err(invalid("expected writer")),
        }
    }

    /// Proof hashes are ordered leaf to root. Supply the short final leaf as is.
    pub async fn write(
        &self,
        owner: &str,
        epoch: &str,
        offset: u64,
        block: &[u8],
        proof: &[[u8; 32]],
    ) -> io::Result<Writer> {
        if block.is_empty() || block.len() > BLOCK || proof.len() > 32 {
            return Err(invalid("invalid block envelope"));
        }
        match self
            .call(
                Request::Write {
                    owner: owner.into(),
                    epoch: epoch.into(),
                    offset,
                    proof: proof.to_vec(),
                },
                block,
            )
            .await?
            .0
        {
            Reply::Writer(w) => Ok(w),
            _ => Err(invalid("expected writer receipt")),
        }
    }

    pub async fn pause(&self, owner: &str, epoch: &str) -> io::Result<()> {
        match self
            .call(
                Request::Pause {
                    owner: owner.into(),
                    epoch: epoch.into(),
                },
                &[],
            )
            .await?
            .0
        {
            Reply::Paused => Ok(()),
            _ => Err(invalid("expected pause receipt")),
        }
    }

    pub async fn finish(&self, owner: &str, epoch: &str) -> io::Result<Object> {
        self.object(Request::Finish {
            owner: owner.into(),
            epoch: epoch.into(),
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_legacy_path_caches_clean_ancestors_and_detects_new_pool_marker_immediately() {
        let tmp = tempfile::tempdir().unwrap();
        let root_prefix = std::path::absolute(tmp.path()).unwrap();
        let library = root_prefix.join("media/movies/Film (2026)");
        std::fs::create_dir_all(&library).unwrap();

        // Prime the cache with the first file under `library`.
        let first = library.join("Film.2026.part0001.mkv");
        guard_legacy_path(&first).unwrap();

        let probes_before = test_marker_probes_under(&root_prefix);
        assert!(probes_before >= 4);
        for i in 2..=200 {
            let sibling = library.join(format!("Film.2026.part{i:04}.mkv"));
            guard_legacy_path(&sibling).unwrap();
        }
        let probes_after = test_marker_probes_under(&root_prefix);
        assert_eq!(
            probes_after, probes_before,
            "200 sibling checks under unchanged directories must hit the ancestor cache without repeating .monarr-storage-pool lstats"
        );

        // Creating `.monarr-storage-pool` directly on an already-cached ancestor MUST be
        // detected immediately on the very next call (0ms stale window) via DirMarkerStamp.
        let pool_root = root_prefix.join("media");
        std::fs::write(pool_root.join(".monarr-storage-pool"), [b'a'; 64]).unwrap();
        let err = guard_legacy_path(&first).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(is_managed_payload_error(&err));

        // Removing the marker and explicitly invalidating restores access cleanly.
        std::fs::remove_file(pool_root.join(".monarr-storage-pool")).unwrap();
        invalidate_legacy_path_cache();
        guard_legacy_path(&first).unwrap();
    }
}
