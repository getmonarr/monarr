pub mod artwork;

pub use artwork::ArtworkStore;

use chrono::{DateTime, Utc};
use monarr_core::{
    CrossSeedLinkType, DeletePolicy, DiskSpaceInfo, ImportMode, InodeRecord, InodeStats,
    MonarrError, Result,
};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tracing::warn;
use walkdir::{DirEntry, WalkDir};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub size_bytes: u64,
    pub modified_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportOutcome {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub hardlinked: bool,
    pub copied: bool,
    pub moved: bool,
    pub identity: FileIdentity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteOutcome {
    pub path: PathBuf,
    pub deleted: bool,
    pub policy_applied: DeletePolicy,
    pub reason: String,
    pub nlink_before: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InodeScanReport {
    pub roots_scanned: Vec<PathBuf>,
    pub files_indexed: usize,
    pub skipped_entries: usize,
    pub duration_ms: u64,
    pub stats: InodeStats,
}

fn should_skip_entry(entry: &DirEntry) -> bool {
    if entry.depth() == 0 {
        return false;
    }
    let Some(name) = entry.file_name().to_str() else {
        return false;
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".recyclebin"
            | "@recycle"
            | ".@upload_cache"
            | ".streams"
            | ".trash"
            | ".trashes"
            | "#recycle"
            | "tdarr_library"
            | ".appledouble"
            | ".ds_store"
            | "@eadir"
    )
}

#[derive(Clone)]
pub struct StorageEngine {
    db: Database,
}

impl StorageEngine {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    fn identity_from_metadata(meta: &fs::Metadata) -> FileIdentity {
        let modified_at = meta
            .modified()
            .ok()
            .map(DateTime::<Utc>::from)
            .unwrap_or_else(Utc::now);

        #[cfg(unix)]
        let (dev, ino, nlink) = (meta.dev(), meta.ino(), meta.nlink());

        #[cfg(not(unix))]
        let (dev, ino, nlink) = (0u64, 0u64, 1u64);

        FileIdentity {
            dev,
            ino,
            nlink,
            size_bytes: meta.len(),
            modified_at,
        }
    }

    pub fn inspect_file(path: &Path) -> Result<FileIdentity> {
        let meta = fs::metadata(path).map_err(|e| {
            MonarrError::Storage(format!("stat failed for '{}': {e}", path.display()))
        })?;
        Ok(Self::identity_from_metadata(&meta))
    }

    fn inspect_file_nofollow(path: &Path) -> Result<Option<FileIdentity>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(MonarrError::Storage(format!(
                    "stat failed for '{}': {e}",
                    path.display()
                )));
            }
        };
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Storage(format!(
                "symlink escape blocked during delete: refusing symlink '{}'",
                path.display()
            )));
        }
        Ok(Some(Self::identity_from_metadata(&meta)))
    }

    fn ensure_delete_path_under_root(save_root: &Path, path: &Path) -> Result<()> {
        let rel = path.strip_prefix(save_root).map_err(|_| {
            MonarrError::Storage(format!(
                "symlink escape blocked during delete: '{}' is outside save_root '{}'",
                path.display(),
                save_root.display()
            ))
        })?;

        let mut cur = save_root.to_path_buf();
        let mut missing = false;
        let mut saw_normal = false;
        let mut deepest_existing: Option<PathBuf> =
            match fs::symlink_metadata(if save_root.as_os_str().is_empty() {
                Path::new(".")
            } else {
                save_root
            }) {
                Ok(_) => Some(save_root.to_path_buf()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    missing = true;
                    None
                }
                Err(e) => {
                    return Err(MonarrError::Storage(format!(
                        "stat failed for save_root '{}': {e}",
                        save_root.display()
                    )));
                }
            };

        for comp in rel.components() {
            match comp {
                std::path::Component::Normal(part) => {
                    saw_normal = true;
                    cur.push(part);
                    if !missing {
                        match fs::symlink_metadata(&cur) {
                            Ok(meta) => {
                                if meta.file_type().is_symlink() {
                                    return Err(MonarrError::Storage(format!(
                                        "symlink escape blocked during delete at '{}' inside save_root '{}'",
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
                                return Err(MonarrError::Storage(format!(
                                    "stat failed for '{}': {e}",
                                    cur.display()
                                )));
                            }
                        }
                    }
                }
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_) => {
                    return Err(MonarrError::Storage(format!(
                        "symlink escape blocked during delete: unsafe path component in '{}' relative to '{}'",
                        path.display(),
                        save_root.display()
                    )));
                }
            }
        }

        if !saw_normal {
            return Err(MonarrError::Storage(format!(
                "symlink escape blocked during delete: '{}' does not name a child under save_root '{}'",
                path.display(),
                save_root.display()
            )));
        }

        if let Some(existing) = deepest_existing {
            let root_probe = if save_root.as_os_str().is_empty() {
                Path::new(".")
            } else {
                save_root
            };
            if let (Ok(canon_root), Ok(canon_existing)) =
                (fs::canonicalize(root_probe), fs::canonicalize(&existing))
            {
                if !canon_existing.starts_with(&canon_root) {
                    return Err(MonarrError::Storage(format!(
                        "symlink escape blocked during delete: canonical path '{}' escapes save_root '{}'",
                        canon_existing.display(),
                        canon_root.display()
                    )));
                }
            }
        }

        Ok(())
    }

    /// Compute a fast partial SHA-256 fingerprint (first 64 KiB + last 64 KiB + file size)
    /// for quick cross-seed pre-filtering before full piece verification.
    pub fn partial_fingerprint(path: &Path) -> Result<String> {
        let mut f = File::open(path).map_err(|e| {
            MonarrError::Storage(format!("open failed for '{}': {e}", path.display()))
        })?;
        let len = f.metadata()?.len();
        let mut hasher = Sha256::new();
        hasher.update(len.to_be_bytes());

        const CHUNK: usize = 64 * 1024;
        let mut buf = vec![0u8; CHUNK.min(len as usize)];
        if !buf.is_empty() {
            f.read_exact(&mut buf)?;
            hasher.update(&buf);
        }
        if len > CHUNK as u64 {
            let tail_len = CHUNK.min((len - CHUNK as u64) as usize);
            f.seek(SeekFrom::End(-(tail_len as i64)))?;
            let mut tail = vec![0u8; tail_len];
            f.read_exact(&mut tail)?;
            hasher.update(&tail);
        }
        Ok(hex::encode(hasher.finalize()))
    }

    /// Atomically import `source` to `dest` using the requested `ImportMode`.
    /// Records the resulting inode in `monarr-db` so hardlinks, cross-seeds, and
    /// safe-deletion policies stay synchronized.
    pub async fn import_file(
        &self,
        source: &Path,
        dest: &Path,
        mode: ImportMode,
        source_transfer_hash: Option<String>,
    ) -> Result<ImportOutcome> {
        let src_owned = source.to_path_buf();
        let dst_owned = dest.to_path_buf();
        let has_transfer_hash = source_transfer_hash.is_some();

        let (hardlinked, copied, moved, identity, fp, src_identity_opt) =
            tokio::task::spawn_blocking(move || -> Result<_> {
                if !src_owned.exists() {
                    return Err(MonarrError::NotFound(format!(
                        "source file '{}' does not exist",
                        src_owned.display()
                    )));
                }
                if let Some(parent) = dst_owned.parent() {
                    fs::create_dir_all(parent)?;
                }

                let tmp_dest = dst_owned.with_extension(format!(
                    "{}.monarr-tmp",
                    dst_owned
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("part")
                ));
                if tmp_dest.exists() {
                    let _ = fs::remove_file(&tmp_dest);
                }

                let effective_mode = if mode == ImportMode::Move && has_transfer_hash {
                    warn!(
                        source = %src_owned.display(),
                        dest = %dst_owned.display(),
                        "refusing ImportMode::Move for active transfer source (BTN/private H&R protection); falling back to HardlinkOrCopy"
                    );
                    ImportMode::HardlinkOrCopy
                } else {
                    mode
                };

                let (mut hardlinked, mut copied, mut moved) = (false, false, false);
                match effective_mode {
                    ImportMode::Hardlink => {
                        fs::hard_link(&src_owned, &tmp_dest).map_err(|e| {
                            MonarrError::Storage(format!(
                                "hardlink '{}' -> '{}' failed (ensure same filesystem): {e}",
                                src_owned.display(),
                                dst_owned.display()
                            ))
                        })?;
                        fs::rename(&tmp_dest, &dst_owned)?;
                        hardlinked = true;
                    }
                    ImportMode::HardlinkOrCopy => match fs::hard_link(&src_owned, &tmp_dest) {
                        Ok(()) => {
                            fs::rename(&tmp_dest, &dst_owned)?;
                            hardlinked = true;
                        }
                        Err(_) => {
                            fs::copy(&src_owned, &tmp_dest)?;
                            fs::rename(&tmp_dest, &dst_owned)?;
                            copied = true;
                        }
                    },
                    ImportMode::Copy => {
                        fs::copy(&src_owned, &tmp_dest)?;
                        fs::rename(&tmp_dest, &dst_owned)?;
                        copied = true;
                    }
                    ImportMode::Move => match fs::rename(&src_owned, &dst_owned) {
                        Ok(()) => moved = true,
                        Err(_) => {
                            fs::copy(&src_owned, &tmp_dest)?;
                            fs::rename(&tmp_dest, &dst_owned)?;
                            fs::remove_file(&src_owned)?;
                            moved = true;
                        }
                    },
                    ImportMode::Reflink => {
                        reflink_copy::reflink(&src_owned, &tmp_dest).map_err(|e| {
                            MonarrError::Storage(format!(
                                "reflink '{}' -> '{}' failed: {e}",
                                src_owned.display(),
                                dst_owned.display()
                            ))
                        })?;
                        fs::rename(&tmp_dest, &dst_owned)?;
                        copied = true;
                    }
                    ImportMode::Symlink => {
                        #[cfg(unix)]
                        {
                            std::os::unix::fs::symlink(&src_owned, &tmp_dest)?;
                            fs::rename(&tmp_dest, &dst_owned)?;
                            hardlinked = false;
                        }
                        #[cfg(not(unix))]
                        {
                            return Err(MonarrError::Storage(
                                "symlink import mode is only supported on unix".into(),
                            ));
                        }
                    }
                }

                let identity = Self::inspect_file(&dst_owned)?;
                let fp = Self::partial_fingerprint(&dst_owned).ok();
                let src_identity = if src_owned.exists() {
                    Self::inspect_file(&src_owned).ok()
                } else {
                    None
                };
                Ok((hardlinked, copied, moved, identity, fp, src_identity))
            })
            .await
            .map_err(|e| MonarrError::Storage(format!("import_file blocking task failed: {e}")))??;

        self.db
            .upsert_inode(&InodeRecord {
                path: dest.to_path_buf(),
                dev: identity.dev,
                ino: identity.ino,
                nlink: identity.nlink,
                size_bytes: identity.size_bytes,
                partial_hash: fp.clone(),
                modified_at: identity.modified_at,
                source_transfer_hash: source_transfer_hash.clone(),
            })
            .await?;

        if let Some(src_id) = src_identity_opt {
            let _ = self
                .db
                .upsert_inode(&InodeRecord {
                    path: source.to_path_buf(),
                    dev: src_id.dev,
                    ino: src_id.ino,
                    nlink: src_id.nlink,
                    size_bytes: src_id.size_bytes,
                    partial_hash: fp,
                    modified_at: src_id.modified_at,
                    source_transfer_hash,
                })
                .await;
        }

        Ok(ImportOutcome {
            source: source.to_path_buf(),
            destination: dest.to_path_buf(),
            hardlinked,
            copied,
            moved,
            identity,
        })
    }

    /// Evaluate and execute file deletion according to the operator's `DeletePolicy`.
    /// Under `SafeHardlink`, refuses to unlink files that share an inode (`nlink > 1`)
    /// or are referenced by multiple DB records. Inspects the leaf with `symlink_metadata`
    /// and refuses symlinks without following them.
    pub async fn delete_with_policy(
        &self,
        path: &Path,
        policy: DeletePolicy,
        dry_run: bool,
    ) -> Result<DeleteOutcome> {
        self.delete_with_policy_inner(None, path, policy, dry_run)
            .await
    }

    /// Evaluate and execute file deletion confined strictly inside `save_root`.
    /// Rejects any path outside `save_root`, any `..` traversal (even after missing segments),
    /// any symlinked parent directory or symlinked leaf inside `save_root`, and any canonical escape.
    pub async fn delete_with_policy_under_root(
        &self,
        save_root: &Path,
        path: &Path,
        policy: DeletePolicy,
        dry_run: bool,
    ) -> Result<DeleteOutcome> {
        self.delete_with_policy_inner(Some(save_root), path, policy, dry_run)
            .await
    }

    async fn unlink_verified(&self, save_root: Option<&Path>, path: &Path) -> Result<()> {
        let rm_path = path.to_path_buf();
        let root_guard = save_root.map(Path::to_path_buf);
        tokio::task::spawn_blocking(move || -> Result<()> {
            if let Some(ref root) = root_guard {
                Self::ensure_delete_path_under_root(root, &rm_path)?;
            }
            let _ = Self::inspect_file_nofollow(&rm_path)?;
            fs::remove_file(&rm_path)?;
            Ok(())
        })
        .await
        .map_err(|e| {
            MonarrError::Storage(format!("delete_with_policy remove task failed: {e}"))
        })??;
        self.db.remove_inode(path).await?;
        Ok(())
    }

    async fn delete_with_policy_inner(
        &self,
        save_root: Option<&Path>,
        path: &Path,
        policy: DeletePolicy,
        dry_run: bool,
    ) -> Result<DeleteOutcome> {
        let path_owned = path.to_path_buf();
        let save_root_owned = save_root.map(Path::to_path_buf);
        let id_opt = tokio::task::spawn_blocking(move || -> Result<Option<FileIdentity>> {
            if let Some(ref root) = save_root_owned {
                Self::ensure_delete_path_under_root(root, &path_owned)?;
            }
            Self::inspect_file_nofollow(&path_owned)
        })
        .await
        .map_err(|e| MonarrError::Storage(format!("delete_with_policy stat task failed: {e}")))??;

        let Some(id) = id_opt else {
            let _ = self.db.remove_inode(path).await;
            return Ok(DeleteOutcome {
                path: path.to_path_buf(),
                deleted: false,
                policy_applied: policy,
                reason: "file already absent".into(),
                nlink_before: 0,
            });
        };

        match policy {
            DeletePolicy::TorrentOnly => Ok(DeleteOutcome {
                path: path.to_path_buf(),
                deleted: false,
                policy_applied: policy,
                reason: "policy=torrent_only preserves file on disk".into(),
                nlink_before: id.nlink,
            }),
            DeletePolicy::SafeHardlink => {
                let db_siblings = if id.ino != 0 {
                    self.db.find_inodes_by_dev_ino(id.dev, id.ino).await?
                } else {
                    Vec::new()
                };
                if id.nlink > 1 || db_siblings.len() > 1 {
                    return Ok(DeleteOutcome {
                        path: path.to_path_buf(),
                        deleted: false,
                        policy_applied: policy,
                        reason: format!(
                            "protected by safe_hardlink policy (nlink={}, indexed_links={})",
                            id.nlink,
                            db_siblings.len()
                        ),
                        nlink_before: id.nlink,
                    });
                }
                if dry_run {
                    return Ok(DeleteOutcome {
                        path: path.to_path_buf(),
                        deleted: false,
                        policy_applied: policy,
                        reason: "dry_run: eligible for deletion (nlink=1)".into(),
                        nlink_before: id.nlink,
                    });
                }
                self.unlink_verified(save_root, path).await?;
                Ok(DeleteOutcome {
                    path: path.to_path_buf(),
                    deleted: true,
                    policy_applied: policy,
                    reason: "deleted unshared file (nlink=1)".into(),
                    nlink_before: id.nlink,
                })
            }
            DeletePolicy::ForceDelete => {
                if dry_run {
                    return Ok(DeleteOutcome {
                        path: path.to_path_buf(),
                        deleted: false,
                        policy_applied: policy,
                        reason: format!(
                            "dry_run: force_delete would unlink path (nlink={})",
                            id.nlink
                        ),
                        nlink_before: id.nlink,
                    });
                }
                self.unlink_verified(save_root, path).await?;
                Ok(DeleteOutcome {
                    path: path.to_path_buf(),
                    deleted: true,
                    policy_applied: policy,
                    reason: format!("force_delete unlinked path (nlink was {})", id.nlink),
                    nlink_before: id.nlink,
                })
            }
        }
    }

    /// Recursively scan multiple directory roots in bounded 1,000-file SQLite WAL batches,
    /// skipping NAS trash directories and transient `ENOENT` entries.
    pub async fn scan_roots(
        &self,
        roots: &[PathBuf],
        compute_fingerprints: bool,
    ) -> Result<InodeScanReport> {
        const BATCH_SIZE: usize = 1000;
        let started = Instant::now();

        let mut seen = HashSet::new();
        let existing_roots: Vec<PathBuf> = roots
            .iter()
            .filter(|r| r.exists() && seen.insert((*r).clone()))
            .cloned()
            .collect();

        if existing_roots.is_empty() {
            let stats = self.db.inode_stats().await.unwrap_or_default();
            return Ok(InodeScanReport {
                roots_scanned: Vec::new(),
                files_indexed: 0,
                skipped_entries: 0,
                duration_ms: started.elapsed().as_millis() as u64,
                stats,
            });
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<InodeRecord>>(4);
        let skipped_entries = Arc::new(AtomicUsize::new(0));
        let skipped_clone = Arc::clone(&skipped_entries);
        let walk_roots = existing_roots.clone();

        let walk_handle = tokio::task::spawn_blocking(move || {
            let mut batch = Vec::with_capacity(BATCH_SIZE);
            'roots: for root in walk_roots {
                for entry_res in WalkDir::new(&root)
                    .into_iter()
                    .filter_entry(|e| !should_skip_entry(e))
                {
                    let entry = match entry_res {
                        Ok(e) => e,
                        Err(_) => {
                            skipped_clone.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    };
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    let p = entry.path();
                    let id = match Self::inspect_file(p) {
                        Ok(id) => id,
                        Err(_) => {
                            skipped_clone.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    };
                    let partial_hash = if compute_fingerprints {
                        Self::partial_fingerprint(p).ok()
                    } else {
                        None
                    };
                    batch.push(InodeRecord {
                        path: p.to_path_buf(),
                        dev: id.dev,
                        ino: id.ino,
                        nlink: id.nlink,
                        size_bytes: id.size_bytes,
                        partial_hash,
                        modified_at: id.modified_at,
                        source_transfer_hash: None,
                    });
                    if batch.len() >= BATCH_SIZE
                        && tx.blocking_send(std::mem::take(&mut batch)).is_err()
                    {
                        break 'roots;
                    }
                }
            }
            if !batch.is_empty() {
                let _ = tx.blocking_send(batch);
            }
        });

        let mut files_indexed = 0usize;
        while let Some(batch) = rx.recv().await {
            files_indexed += self.db.upsert_inodes_batch(&batch).await?;
        }

        walk_handle
            .await
            .map_err(|e| MonarrError::Storage(format!("scan task failed: {e}")))?;

        let stats = self.db.inode_stats().await?;
        Ok(InodeScanReport {
            roots_scanned: existing_roots,
            files_indexed,
            skipped_entries: skipped_entries.load(Ordering::Relaxed),
            duration_ms: started.elapsed().as_millis() as u64,
            stats,
        })
    }

    /// Recursively scan a directory tree and upsert every regular file into the shared `inode_index`.
    pub async fn scan_root(&self, root: &Path, compute_fingerprints: bool) -> Result<usize> {
        let rep = self
            .scan_roots(&[root.to_path_buf()], compute_fingerprints)
            .await?;
        Ok(rep.files_indexed)
    }

    /// Count how many hardlinks (`nlink > 1`) exist across a set of file paths.
    pub fn count_shared_hardlinks(paths: &[PathBuf]) -> usize {
        paths
            .iter()
            .filter(|p| {
                Self::inspect_file(p)
                    .map(|id| id.nlink > 1)
                    .unwrap_or(false)
            })
            .count()
    }

    fn existing_ancestor(path: &Path) -> PathBuf {
        for anc in path.ancestors() {
            if anc.exists() {
                return anc.to_path_buf();
            }
        }
        path.to_path_buf()
    }

    /// Check whether paths `a` and `b` reside on the same filesystem (`st_dev`),
    /// walking up to the nearest existing ancestor when a configured root has not
    /// been created yet.
    pub fn same_filesystem(a: &Path, b: &Path) -> Result<bool> {
        let ea = Self::existing_ancestor(a);
        let eb = Self::existing_ancestor(b);
        let id_a = Self::inspect_file(&ea)?;
        let id_b = Self::inspect_file(&eb)?;

        #[cfg(unix)]
        {
            Ok(id_a.dev == id_b.dev)
        }
        #[cfg(not(unix))]
        {
            let _ = (id_a, id_b);
            Ok(true)
        }
    }

    /// Collect `(dev, ino)` pairs for all readable paths, ignoring `ENOENT` or
    /// unreadable entries gracefully. Follows symlinks via `fs::metadata`.
    pub fn collect_active_inodes(paths: &[PathBuf]) -> HashSet<(u64, u64)> {
        let mut set = HashSet::new();
        for p in paths {
            if let Ok(id) = Self::inspect_file(p) {
                if id.ino != 0 {
                    set.insert((id.dev, id.ino));
                }
            }
        }
        set
    }

    /// Return true if `path` shares `(dev, ino)` with any active inode in `active_inodes`.
    pub fn is_active_inode(path: &Path, active_inodes: &HashSet<(u64, u64)>) -> bool {
        Self::inspect_file(path)
            .map(|id| id.ino != 0 && active_inodes.contains(&(id.dev, id.ino)))
            .unwrap_or(false)
    }

    /// Query real filesystem free & total space via safe `rustix::fs::statvfs` (zero `unsafe`).
    pub fn disk_space(path: &Path) -> DiskSpaceInfo {
        let probe_path = if path.exists() {
            path.to_path_buf()
        } else {
            path.ancestors()
                .find(|p| p.exists())
                .unwrap_or(Path::new("/"))
                .to_path_buf()
        };
        let label = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| path.to_str().unwrap_or("/"))
            .to_string();
        #[cfg(unix)]
        {
            match rustix::fs::statvfs(&probe_path) {
                // statvfs field widths differ by platform (u32 on some 32-bit
                // targets), so the casts are required off 64-bit hosts.
                #[allow(clippy::unnecessary_cast)]
                Ok(v) => {
                    let block_size = if v.f_frsize > 0 {
                        v.f_frsize as u64
                    } else {
                        v.f_bsize as u64
                    };
                    let free_space_bytes = (v.f_bavail as u64).saturating_mul(block_size);
                    let total_space_bytes = (v.f_blocks as u64).saturating_mul(block_size);
                    DiskSpaceInfo {
                        path: path.to_path_buf(),
                        label,
                        free_space_bytes,
                        total_space_bytes,
                        accessible: path.exists(),
                    }
                }
                Err(_) => DiskSpaceInfo {
                    path: path.to_path_buf(),
                    label,
                    free_space_bytes: 0,
                    total_space_bytes: 0,
                    accessible: false,
                },
            }
        }
        #[cfg(not(unix))]
        {
            DiskSpaceInfo {
                path: path.to_path_buf(),
                label,
                free_space_bytes: 0,
                total_space_bytes: 0,
                accessible: path.exists(),
            }
        }
    }

    /// Strictly link `source` -> `dest` using the requested `CrossSeedLinkType` (fail-closed, zero silent copy fallback).
    pub fn link_file_strict(
        source: &Path,
        dest: &Path,
        link_type: CrossSeedLinkType,
    ) -> Result<()> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        match link_type {
            CrossSeedLinkType::HardlinkStrict => fs::hard_link(source, dest).map_err(|e| {
                MonarrError::Storage(format!(
                    "strict hardlink '{}' -> '{}' failed: {e}",
                    source.display(),
                    dest.display()
                ))
            }),
            CrossSeedLinkType::Reflink => reflink_copy::reflink(source, dest).map_err(|e| {
                MonarrError::Storage(format!(
                    "strict reflink '{}' -> '{}' failed: {e}",
                    source.display(),
                    dest.display()
                ))
            }),
            CrossSeedLinkType::Symlink => {
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(source, dest).map_err(|e| {
                        MonarrError::Storage(format!(
                            "strict symlink '{}' -> '{}' failed: {e}",
                            source.display(),
                            dest.display()
                        ))
                    })
                }
                #[cfg(not(unix))]
                {
                    Err(MonarrError::Storage(
                        "symlink linking is only supported on unix".into(),
                    ))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn safe_hardlink_policy_protects_shared_inodes_while_force_delete_unlinks() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db);

        let dl_file = dir.path().join("downloads/movie.mkv");
        let lib_file = dir.path().join("media/Movie (2024)/movie.mkv");
        fs::create_dir_all(dl_file.parent().unwrap()).unwrap();
        fs::write(&dl_file, b"fake video bytes for hardlink test").unwrap();

        let imported = storage
            .import_file(
                &dl_file,
                &lib_file,
                ImportMode::Hardlink,
                Some("abc123".into()),
            )
            .await
            .unwrap();
        assert!(imported.hardlinked);
        assert!(imported.identity.nlink >= 2);

        // Default SafeHardlink policy must refuse to unlink the shared download path.
        let safe_res = storage
            .delete_with_policy(&dl_file, DeletePolicy::SafeHardlink, false)
            .await
            .unwrap();
        assert!(!safe_res.deleted);
        assert!(dl_file.exists());
        assert!(lib_file.exists());

        // Explicit ForceDelete unlinks the download copy while the library copy stays intact.
        let force_res = storage
            .delete_with_policy(&dl_file, DeletePolicy::ForceDelete, false)
            .await
            .unwrap();
        assert!(force_res.deleted);
        assert!(!dl_file.exists());
        assert!(lib_file.exists());

        // Now lib_file has nlink == 1, so SafeHardlink allows deleting it when requested.
        let final_res = storage
            .delete_with_policy(&lib_file, DeletePolicy::SafeHardlink, false)
            .await
            .unwrap();
        assert!(final_res.deleted);
        assert!(!lib_file.exists());
    }

    #[test]
    fn same_filesystem_and_active_inode_helpers_work() {
        let dir = tempdir().unwrap();
        let sub_a = dir.path().join("downloads");
        let sub_b_nonexistent = dir.path().join("media/tv/season1");
        fs::create_dir_all(&sub_a).unwrap();

        assert!(StorageEngine::same_filesystem(&sub_a, &sub_b_nonexistent).unwrap());

        let orig = sub_a.join("release.mkv");
        let hardlink = dir.path().join("linked.mkv");
        let unrelated = dir.path().join("orphan.mkv");
        fs::write(&orig, b"payload").unwrap();
        fs::hard_link(&orig, &hardlink).unwrap();
        fs::write(&unrelated, b"orphan").unwrap();

        let active =
            StorageEngine::collect_active_inodes(&[orig, dir.path().join("ghost_enoent.mkv")]);
        assert!(StorageEngine::is_active_inode(&hardlink, &active));
        assert!(!StorageEngine::is_active_inode(&unrelated, &active));
    }

    #[tokio::test]
    async fn scan_roots_batches_skips_trash_and_reports_hardlink_stats() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db);

        let dl_dir = dir.path().join("downloads");
        let lib_dir = dir.path().join("library");
        let trash_dir = lib_dir.join(".RecycleBin");
        let hidden_ds = lib_dir.join(".DS_Store");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&trash_dir).unwrap();

        let seed = dl_dir.join("Show.S01E01.mkv");
        let linked = lib_dir.join("Show (2024)/Season 01/Show - S01E01.mkv");
        let standalone = lib_dir.join("Movie (2024)/Movie (2024).mkv");
        let trashed = trash_dir.join("deleted.mkv");
        fs::create_dir_all(linked.parent().unwrap()).unwrap();
        fs::create_dir_all(standalone.parent().unwrap()).unwrap();

        fs::write(&seed, vec![0x42u8; 4096]).unwrap();
        fs::hard_link(&seed, &linked).unwrap();
        fs::write(&standalone, vec![0x99u8; 2048]).unwrap();
        fs::write(&trashed, b"ignored trash").unwrap();
        fs::write(&hidden_ds, b"ignored ds_store").unwrap();

        let missing_root = dir.path().join("nonexistent_root");
        let report = storage
            .scan_roots(&[lib_dir.clone(), dl_dir.clone(), missing_root], false)
            .await
            .unwrap();

        assert_eq!(report.roots_scanned.len(), 2);
        assert_eq!(report.files_indexed, 3);
        assert_eq!(report.stats.total_files, 3);
        assert_eq!(report.stats.unique_inodes, 2);
        assert_eq!(report.stats.shared_hardlink_files, 2);
        assert_eq!(report.stats.total_bytes, 4096 * 2 + 2048);
        assert_eq!(report.stats.unique_bytes, 4096 + 2048);
        assert_eq!(report.stats.saved_bytes, 4096);
    }

    #[tokio::test]
    async fn move_mode_falls_back_to_hardlink_when_transfer_hash_present() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db);

        let src = dir.path().join("downloads/Show.S01E01.mkv");
        let dest = dir.path().join("library/Show/Season 01/Show - S01E01.mkv");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, b"seeding-payload").unwrap();

        let outcome = storage
            .import_file(
                &src,
                &dest,
                ImportMode::Move,
                Some("0123456789abcdef".to_string()),
            )
            .await
            .unwrap();

        assert!(!outcome.moved);
        assert!(outcome.hardlinked || outcome.copied);
        assert!(src.exists(), "seeding source must remain untouched");
        assert!(dest.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_with_policy_under_root_blocks_symlink_and_traversal_escapes() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let save_root = dir.path().join("downloads");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&save_root).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let outside_secret = outside.join("secret.mkv");
        fs::write(&outside_secret, b"important-data").unwrap();

        // 1. Symlinked directory inside save_root pointing outside must be refused.
        let sym_dir = save_root.join("EvilRelease");
        symlink(&outside, &sym_dir).unwrap();
        let err_dir = StorageEngine::new(Database::open_in_memory().unwrap())
            .delete_with_policy_under_root(
                &save_root,
                &sym_dir.join("secret.mkv"),
                DeletePolicy::ForceDelete,
                false,
            )
            .await
            .unwrap_err();
        assert!(
            err_dir.to_string().contains("symlink escape blocked"),
            "unexpected dir symlink error: {err_dir}"
        );
        assert_eq!(fs::read(&outside_secret).unwrap(), b"important-data");

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db);

        // 2. Path outside save_root and traversal after missing segments must be refused.
        let err_outside = storage
            .delete_with_policy_under_root(
                &save_root,
                &outside_secret,
                DeletePolicy::ForceDelete,
                false,
            )
            .await
            .unwrap_err();
        assert!(err_outside.to_string().contains("symlink escape blocked"));

        let err_trav = storage
            .delete_with_policy_under_root(
                &save_root,
                &save_root.join("missing/../../outside/secret.mkv"),
                DeletePolicy::ForceDelete,
                false,
            )
            .await
            .unwrap_err();
        assert!(err_trav.to_string().contains("symlink escape blocked"));
        assert!(outside_secret.exists());

        // 3. Leaf symlinks (both live and broken) must be inspected via symlink_metadata and refused.
        let real_dir = save_root.join("RealRelease");
        fs::create_dir_all(&real_dir).unwrap();
        let live_leaf_link = real_dir.join("live_link.mkv");
        let broken_leaf_link = real_dir.join("broken_link.mkv");
        symlink(&outside_secret, &live_leaf_link).unwrap();
        symlink(outside.join("nonexistent.mkv"), &broken_leaf_link).unwrap();

        let err_leaf = storage
            .delete_with_policy_under_root(
                &save_root,
                &live_leaf_link,
                DeletePolicy::ForceDelete,
                false,
            )
            .await
            .unwrap_err();
        assert!(err_leaf.to_string().contains("symlink escape blocked"));
        assert_eq!(fs::read(&outside_secret).unwrap(), b"important-data");

        let err_broken = storage
            .delete_with_policy_under_root(
                &save_root,
                &broken_leaf_link,
                DeletePolicy::ForceDelete,
                false,
            )
            .await
            .unwrap_err();
        assert!(err_broken.to_string().contains("symlink escape blocked"));

        let err_direct = storage
            .delete_with_policy(&broken_leaf_link, DeletePolicy::ForceDelete, false)
            .await
            .unwrap_err();
        assert!(err_direct.to_string().contains("symlink escape blocked"));

        // 4. Legitimate non-symlinked hardlinks inside save_root still honor SafeHardlink & ForceDelete.
        let dl_file = real_dir.join("movie.mkv");
        let lib_file = outside.join("library_movie.mkv");
        fs::write(&dl_file, b"shared-bytes").unwrap();
        fs::hard_link(&dl_file, &lib_file).unwrap();

        let safe_res = storage
            .delete_with_policy_under_root(&save_root, &dl_file, DeletePolicy::SafeHardlink, false)
            .await
            .unwrap();
        assert!(!safe_res.deleted);
        assert_eq!(safe_res.nlink_before, 2);
        assert!(dl_file.exists());

        let force_res = storage
            .delete_with_policy_under_root(&save_root, &dl_file, DeletePolicy::ForceDelete, false)
            .await
            .unwrap();
        assert!(force_res.deleted);
        assert!(!dl_file.exists());
        assert_eq!(fs::read(&lib_file).unwrap(), b"shared-bytes");
    }
}
