use chrono::{DateTime, Utc};
use monarr_core::{DeletePolicy, ImportMode, InodeRecord, MonarrError, Result};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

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

#[derive(Clone)]
pub struct StorageEngine {
    db: Database,
}

impl StorageEngine {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    pub fn inspect_file(path: &Path) -> Result<FileIdentity> {
        let meta = fs::metadata(path).map_err(|e| {
            MonarrError::Storage(format!("stat failed for '{}': {e}", path.display()))
        })?;
        let modified_at = meta
            .modified()
            .ok()
            .map(DateTime::<Utc>::from)
            .unwrap_or_else(Utc::now);

        #[cfg(unix)]
        let (dev, ino, nlink) = (meta.dev(), meta.ino(), meta.nlink());

        #[cfg(not(unix))]
        let (dev, ino, nlink) = (0u64, 0u64, 1u64);

        Ok(FileIdentity {
            dev,
            ino,
            nlink,
            size_bytes: meta.len(),
            modified_at,
        })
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
        if !source.exists() {
            return Err(MonarrError::NotFound(format!(
                "source file '{}' does not exist",
                source.display()
            )));
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }

        let tmp_dest = dest.with_extension(format!(
            "{}.monarr-tmp",
            dest.extension().and_then(|e| e.to_str()).unwrap_or("part")
        ));
        if tmp_dest.exists() {
            let _ = fs::remove_file(&tmp_dest);
        }

        let (mut hardlinked, mut copied, mut moved) = (false, false, false);
        match mode {
            ImportMode::Hardlink => {
                fs::hard_link(source, &tmp_dest).map_err(|e| {
                    MonarrError::Storage(format!(
                        "hardlink '{}' -> '{}' failed (ensure same filesystem): {e}",
                        source.display(),
                        dest.display()
                    ))
                })?;
                fs::rename(&tmp_dest, dest)?;
                hardlinked = true;
            }
            ImportMode::HardlinkOrCopy => match fs::hard_link(source, &tmp_dest) {
                Ok(()) => {
                    fs::rename(&tmp_dest, dest)?;
                    hardlinked = true;
                }
                Err(_) => {
                    fs::copy(source, &tmp_dest)?;
                    fs::rename(&tmp_dest, dest)?;
                    copied = true;
                }
            },
            ImportMode::Copy => {
                fs::copy(source, &tmp_dest)?;
                fs::rename(&tmp_dest, dest)?;
                copied = true;
            }
            ImportMode::Move => match fs::rename(source, dest) {
                Ok(()) => moved = true,
                Err(_) => {
                    fs::copy(source, &tmp_dest)?;
                    fs::rename(&tmp_dest, dest)?;
                    fs::remove_file(source)?;
                    moved = true;
                }
            },
        }

        let identity = Self::inspect_file(dest)?;
        let fp = Self::partial_fingerprint(dest).ok();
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

        if source.exists() {
            if let Ok(src_id) = Self::inspect_file(source) {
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
    /// or are referenced by multiple DB records.
    pub async fn delete_with_policy(
        &self,
        path: &Path,
        policy: DeletePolicy,
        dry_run: bool,
    ) -> Result<DeleteOutcome> {
        if !path.exists() {
            let _ = self.db.remove_inode(path).await;
            return Ok(DeleteOutcome {
                path: path.to_path_buf(),
                deleted: false,
                policy_applied: policy,
                reason: "file already absent".into(),
                nlink_before: 0,
            });
        }

        let id = Self::inspect_file(path)?;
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
                fs::remove_file(path)?;
                self.db.remove_inode(path).await?;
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
                fs::remove_file(path)?;
                self.db.remove_inode(path).await?;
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

    /// Recursively scan a directory tree and upsert every regular file into the shared `inode_index`.
    pub async fn scan_root(&self, root: &Path, compute_fingerprints: bool) -> Result<usize> {
        if !root.exists() {
            return Ok(0);
        }
        let root_owned = root.to_path_buf();
        let records: Vec<InodeRecord> = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            for entry in WalkDir::new(&root_owned).into_iter().filter_map(|e| e.ok()) {
                if !entry.file_type().is_file() {
                    continue;
                }
                let p = entry.path();
                if let Ok(id) = Self::inspect_file(p) {
                    let partial_hash = if compute_fingerprints {
                        Self::partial_fingerprint(p).ok()
                    } else {
                        None
                    };
                    out.push(InodeRecord {
                        path: p.to_path_buf(),
                        dev: id.dev,
                        ino: id.ino,
                        nlink: id.nlink,
                        size_bytes: id.size_bytes,
                        partial_hash,
                        modified_at: id.modified_at,
                        source_transfer_hash: None,
                    });
                }
            }
            out
        })
        .await
        .map_err(|e| MonarrError::Storage(format!("scan task failed: {e}")))?;

        let count = records.len();
        for rec in &records {
            self.db.upsert_inode(rec).await?;
        }
        Ok(count)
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
}
