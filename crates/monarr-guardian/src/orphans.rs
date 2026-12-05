use crate::store::{GuardianStore, OrphanRecycleRecord, ProtectedInodeContext};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{GuardianConfig, MutationPolicy};
use monarr_core::{MediaKind, MonarrError, Result, TransferBackend, TransferInfo};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use tracing::warn;
use walkdir::{DirEntry, WalkDir};

pub const MAX_ORPHAN_REPORT_ROWS: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanCandidate {
    pub id: String,
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub size_bytes: u64,
    pub nlink: u64,
    pub modified_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanScanReport {
    pub aborted: bool,
    pub abort_reason: Option<String>,
    pub scanned_roots: Vec<PathBuf>,
    pub total_candidates: usize,
    pub truncated: bool,
    pub candidates: Vec<OrphanCandidate>,
    pub empty_dirs: Vec<PathBuf>,
    pub generated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanCleanReport {
    pub dry_run: bool,
    pub staged: Vec<PathBuf>,
    pub skipped: Vec<String>,
    pub empty_dirs_removed: Vec<PathBuf>,
    pub generated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanPurgeReport {
    pub dry_run: bool,
    pub purged: Vec<PathBuf>,
    pub skipped: Vec<String>,
    pub generated_at: DateTime<Utc>,
}

pub(crate) fn should_skip_orphan_entry(entry: &DirEntry, extra_skip_prefixes: &[PathBuf]) -> bool {
    let p = entry.path();
    for skip in extra_skip_prefixes {
        if !skip.as_os_str().is_empty() && p.starts_with(skip) {
            return true;
        }
    }
    if entry.depth() == 0 {
        return false;
    }
    let Some(name) = entry.file_name().to_str() else {
        return false;
    };
    let low = name.to_ascii_lowercase();
    if matches!(
        low.as_str(),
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
    ) {
        return true;
    }
    low.ends_with(".!qb")
        || low.ends_with(".part")
        || low.ends_with(".monarr-tmp")
        || low.ends_with(".aria2")
}

fn is_protected_inode(
    dev: u64,
    ino: u64,
    nlink: u64,
    active_inodes: &HashSet<(u64, u64)>,
    inode_ctx: &ProtectedInodeContext,
) -> bool {
    if nlink > 1 {
        return true;
    }
    if ino != 0 {
        let key = (dev, ino);
        if active_inodes.contains(&key)
            || inode_ctx.library_inodes.contains(&key)
            || inode_ctx.shared_inodes.contains(&key)
        {
            return true;
        }
    }
    false
}

/// Pure synchronous orphan + empty-directory scanner over `download_roots`, using
/// `active_transfers` + `ProtectedInodeContext`. Fails closed when `hydration_complete == false`.
pub fn scan_orphans_with_context(
    download_roots: &[PathBuf],
    active_transfers: &[TransferInfo],
    inode_ctx: &ProtectedInodeContext,
    cfg: &GuardianConfig,
    extra_skip_dirs: &[PathBuf],
    hydration_complete: bool,
    now: DateTime<Utc>,
) -> OrphanScanReport {
    if download_roots.is_empty() {
        return OrphanScanReport {
            aborted: true,
            abort_reason: Some("no download_roots configured".into()),
            scanned_roots: Vec::new(),
            total_candidates: 0,
            truncated: false,
            candidates: Vec::new(),
            empty_dirs: Vec::new(),
            generated_at: now,
        };
    }
    if !hydration_complete {
        return OrphanScanReport {
            aborted: true,
            abort_reason: Some(
                "fail-closed: transfer hydration incomplete or backend unreachable".into(),
            ),
            scanned_roots: download_roots.to_vec(),
            total_candidates: 0,
            truncated: false,
            candidates: Vec::new(),
            empty_dirs: Vec::new(),
            generated_at: now,
        };
    }

    let mut active_paths: HashSet<PathBuf> = HashSet::new();
    let mut active_inodes: HashSet<(u64, u64)> = HashSet::new();
    for t in active_transfers {
        if t.files.is_empty() && t.total_bytes > 0 {
            return OrphanScanReport {
                aborted: true,
                abort_reason: Some(format!(
                    "fail-closed: active transfer '{}' has unhydrated file list",
                    t.info_hash
                )),
                scanned_roots: download_roots.to_vec(),
                total_candidates: 0,
                truncated: false,
                candidates: Vec::new(),
                empty_dirs: Vec::new(),
                generated_at: now,
            };
        }
        for f in &t.files {
            active_paths.insert(f.path.clone());
            if let Ok(id) = StorageEngine::inspect_file(&f.path) {
                if id.ino != 0 {
                    active_inodes.insert((id.dev, id.ino));
                }
            }
        }
    }

    if active_paths.is_empty() && active_transfers.is_empty() {
        return OrphanScanReport {
            aborted: true,
            abort_reason: Some(
                "fail-closed: zero active transfers reported; refusing to mark download_roots as orphans"
                    .into(),
            ),
            scanned_roots: download_roots.to_vec(),
            total_candidates: 0,
            truncated: false,
            candidates: Vec::new(),
            empty_dirs: Vec::new(),
            generated_at: now,
        };
    }

    let mut skip_prefixes: Vec<PathBuf> = extra_skip_dirs.to_vec();
    if let Some(ref rec) = cfg.orphan_recycle_dir {
        skip_prefixes.push(rec.clone());
    }
    if let Some(ref q) = cfg.cleanuperr.quarantine_dir {
        skip_prefixes.push(q.clone());
    }

    let min_age = ChronoDuration::hours(i64::from(cfg.orphan_grace_hours));
    let mut candidates = Vec::new();
    let mut total_candidates = 0usize;
    let mut truncated = false;
    let mut empty_dirs = Vec::new();

    for root in download_roots {
        if !root.exists() {
            continue;
        }
        let walker = WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| !should_skip_orphan_entry(e, &skip_prefixes));

        for entry in walker.filter_map(|e| e.ok()) {
            let p = entry.path().to_path_buf();
            if entry.file_type().is_symlink() {
                continue;
            }
            if entry.file_type().is_dir() {
                if p != *root && is_dir_truly_empty(&p) && empty_dirs.len() < MAX_ORPHAN_REPORT_ROWS
                {
                    empty_dirs.push(p);
                }
                continue;
            }
            if !entry.file_type().is_file() {
                continue;
            }

            if active_paths.contains(&p)
                || inode_ctx.library_paths.contains(&p)
                || inode_ctx.crossseed_paths.contains(&p)
            {
                continue;
            }

            let Ok(sym_meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if sym_meta.file_type().is_symlink() {
                continue;
            }

            let Ok(id) = StorageEngine::inspect_file(&p) else {
                continue;
            };

            if is_protected_inode(id.dev, id.ino, id.nlink, &active_inodes, inode_ctx) {
                continue;
            }

            if min_age > ChronoDuration::zero() && (now - id.modified_at) < min_age {
                continue;
            }

            total_candidates += 1;
            if candidates.len() < MAX_ORPHAN_REPORT_ROWS {
                candidates.push(OrphanCandidate {
                    id: orphan_id_for_path(&p),
                    path: p,
                    dev: id.dev,
                    ino: id.ino,
                    size_bytes: id.size_bytes,
                    nlink: id.nlink,
                    modified_at: id.modified_at,
                });
            } else {
                truncated = true;
            }
        }
    }

    OrphanScanReport {
        aborted: false,
        abort_reason: None,
        scanned_roots: download_roots.to_vec(),
        total_candidates,
        truncated,
        candidates,
        empty_dirs,
        generated_at: now,
    }
}

fn is_dir_truly_empty(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|mut rd| rd.next().is_none())
        .unwrap_or(false)
}

fn orphan_id_for_path(path: &Path) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    path.to_string_lossy().hash(&mut h);
    format!("orp-{:016x}", h.finish())
}

pub struct OrphanManager {
    store: GuardianStore,
    transfers: TransferRouter,
    download_roots: Vec<PathBuf>,
}

impl OrphanManager {
    pub fn new(
        store: GuardianStore,
        transfers: TransferRouter,
        download_roots: Vec<PathBuf>,
    ) -> Self {
        Self {
            store,
            transfers,
            download_roots,
        }
    }

    pub fn policy_forces_dry_run(
        cfg: &GuardianConfig,
        mutation_policy: &MutationPolicy,
        dry_run_override: Option<bool>,
    ) -> bool {
        if cfg.lock_dry_run
            || mutation_policy.lock_runtime_mutations
            || !mutation_policy.allows_destructive_delete(MediaKind::Tv, true)
        {
            return true;
        }
        dry_run_override.unwrap_or(cfg.dry_run)
    }

    async fn fetch_hydrated_transfers_checked(&self) -> Result<(Vec<TransferInfo>, bool)> {
        let kinds = self.transfers.registered_kinds().await;
        if kinds.is_empty() {
            return Ok((Vec::new(), false));
        }

        let versions = self.transfers.client_versions().await;
        if versions.iter().any(|v| !v.reachable) {
            return Ok((Vec::new(), false));
        }

        let mut transfers = self.transfers.list_transfers().await?;
        let hydrate_ok = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.transfers.hydrate_transfers(&mut transfers),
        )
        .await
        .is_ok();

        Ok((transfers, hydrate_ok))
    }

    pub async fn scan_and_record_orphans(
        &self,
        cfg: &GuardianConfig,
        extra_skip_dirs: &[PathBuf],
    ) -> Result<OrphanScanReport> {
        let (transfers, hydration_complete) = self.fetch_hydrated_transfers_checked().await?;
        self.scan_and_record_with_transfers(cfg, &transfers, hydration_complete, extra_skip_dirs)
            .await
    }

    pub async fn scan_and_record_with_transfers(
        &self,
        cfg: &GuardianConfig,
        transfers: &[TransferInfo],
        hydration_complete: bool,
        extra_skip_dirs: &[PathBuf],
    ) -> Result<OrphanScanReport> {
        let inode_ctx = self.store.load_protected_inode_context().await?;
        let roots = self.download_roots.clone();
        let transfers_owned = transfers.to_vec();
        let cfg_owned = cfg.clone();
        let extra = extra_skip_dirs.to_vec();
        let now = Utc::now();

        let report = tokio::task::spawn_blocking(move || {
            scan_orphans_with_context(
                &roots,
                &transfers_owned,
                &inode_ctx,
                &cfg_owned,
                &extra,
                hydration_complete,
                now,
            )
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("orphan scan blocking task failed: {e}")))?;

        if !report.aborted && !report.candidates.is_empty() {
            let records: Vec<OrphanRecycleRecord> = report
                .candidates
                .iter()
                .map(|c| OrphanRecycleRecord {
                    id: c.id.clone(),
                    original_path: c.path.clone(),
                    staged_path: None,
                    dev: c.dev,
                    ino: c.ino,
                    size_bytes: c.size_bytes,
                    nlink_at_scan: c.nlink,
                    state: "detected".into(),
                    first_seen_at: now,
                    staged_at: None,
                    purge_after: None,
                    updated_at: now,
                })
                .collect();
            self.store.upsert_orphan_detected_batch(&records).await?;
        }

        Ok(report)
    }

    /// Stage verified `nlink <= 1` detected orphans into `.RecycleBin` via atomic `fs::rename`.
    /// Dry-run mode is strictly enforced whenever `!MutationPolicy::allows_destructive_delete()`,
    /// `lock_runtime_mutations == true`, or `cfg.lock_dry_run == true`.
    pub async fn stage_orphans_to_recycle(
        &self,
        cfg: &GuardianConfig,
        mutation_policy: &MutationPolicy,
        ids: Option<&[String]>,
        dry_run_override: Option<bool>,
    ) -> Result<OrphanCleanReport> {
        let dry_run = Self::policy_forces_dry_run(cfg, mutation_policy, dry_run_override);
        let now = Utc::now();

        let (transfers, hydration_complete) = self.fetch_hydrated_transfers_checked().await?;
        if !hydration_complete {
            return Ok(OrphanCleanReport {
                dry_run: true,
                staged: Vec::new(),
                skipped: vec![
                    "fail-closed: backend unreachable or transfer hydration incomplete".into(),
                ],
                empty_dirs_removed: Vec::new(),
                generated_at: now,
            });
        }

        let scan_rep = self
            .scan_and_record_with_transfers(cfg, &transfers, true, &[])
            .await?;
        if scan_rep.aborted {
            return Ok(OrphanCleanReport {
                dry_run: true,
                staged: Vec::new(),
                skipped: vec![scan_rep
                    .abort_reason
                    .unwrap_or_else(|| "orphan scan aborted".into())],
                empty_dirs_removed: Vec::new(),
                generated_at: now,
            });
        }

        let inode_ctx = self.store.load_protected_inode_context().await?;
        let active_inodes: HashSet<(u64, u64)> = transfers
            .iter()
            .flat_map(|t| t.files.iter())
            .filter_map(|f| StorageEngine::inspect_file(&f.path).ok())
            .filter(|id| id.ino != 0)
            .map(|id| (id.dev, id.ino))
            .collect();

        let detected = self
            .store
            .list_orphan_recycle(Some("detected"), MAX_ORPHAN_REPORT_ROWS, 0)
            .await?;

        let id_filter: Option<HashSet<String>> =
            ids.map(|slice| slice.iter().map(|s| s.trim().to_string()).collect());
        let recycle_root = cfg
            .orphan_recycle_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("/data/.RecycleBin/.monarr-orphans"));
        let ttl_days = i64::from(cfg.orphan_recycle_ttl_days.max(1));
        let cap = cfg.max_orphans_per_pass.max(1);

        let mut staged = Vec::new();
        let mut skipped = Vec::new();

        for rec in detected {
            if staged.len() >= cap {
                break;
            }
            if let Some(ref filter) = id_filter {
                if !filter.contains(&rec.id) {
                    continue;
                }
            }
            if !rec.original_path.exists() {
                skipped.push(format!("{}: file missing", rec.original_path.display()));
                continue;
            }

            // Re-verify nlink <= 1 and active/library inodes immediately before rename (TOCTOU guard).
            let path_check = rec.original_path.clone();
            let id_res = tokio::task::spawn_blocking(move || {
                let sym = fs::symlink_metadata(&path_check)?;
                if sym.file_type().is_symlink() {
                    return Err(std::io::Error::other("symlink skipped"));
                }
                StorageEngine::inspect_file(&path_check)
                    .map_err(|e| std::io::Error::other(e.to_string()))
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("orphan recheck failed: {e}")))?;

            let Ok(id_now) = id_res else {
                skipped.push(format!(
                    "{}: stat/symlink skipped",
                    rec.original_path.display()
                ));
                continue;
            };
            if is_protected_inode(
                id_now.dev,
                id_now.ino,
                id_now.nlink,
                &active_inodes,
                &inode_ctx,
            ) {
                skipped.push(format!(
                    "{}: protected inode (nlink={})",
                    rec.original_path.display(),
                    id_now.nlink
                ));
                continue;
            }

            if dry_run {
                staged.push(rec.original_path.clone());
                continue;
            }

            let file_name = rec
                .original_path
                .file_name()
                .map(|s| s.to_os_string())
                .unwrap_or_else(|| std::ffi::OsString::from("orphan.bin"));
            let dest_dir = recycle_root.join(&rec.id);
            let dest_path = dest_dir.join(file_name);
            let src_path = rec.original_path.clone();
            let dest_clone = dest_path.clone();

            let move_res = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                fs::create_dir_all(&dest_dir)?;
                fs::rename(&src_path, &dest_clone)
            })
            .await
            .map_err(|e| MonarrError::Storage(format!("orphan rename task failed: {e}")))?;

            match move_res {
                Ok(()) => {
                    let purge_after = now + ChronoDuration::days(ttl_days);
                    self.store
                        .mark_orphan_staged(&rec.id, &dest_path, now, purge_after)
                        .await?;
                    staged.push(dest_path);
                }
                Err(e) => {
                    warn!(
                        src = %rec.original_path.display(),
                        dst = %dest_path.display(),
                        error = %e,
                        "atomic orphan rename to RecycleBin failed"
                    );
                    skipped.push(format!(
                        "{}: rename failed ({e})",
                        rec.original_path.display()
                    ));
                }
            }
        }

        let empty_dirs_removed = if !dry_run {
            let roots = self.download_roots.clone();
            let empty_dirs = scan_rep.empty_dirs.clone();
            tokio::task::spawn_blocking(move || {
                let mut removed = Vec::new();
                for d in empty_dirs {
                    if roots.iter().any(|r| r == &d) {
                        continue;
                    }
                    if fs::remove_dir(&d).is_ok() {
                        removed.push(d);
                    }
                }
                removed
            })
            .await
            .unwrap_or_default()
        } else {
            scan_rep.empty_dirs
        };

        Ok(OrphanCleanReport {
            dry_run,
            staged,
            skipped,
            empty_dirs_removed,
            generated_at: now,
        })
    }

    pub async fn purge_expired_recycle(
        &self,
        cfg: &GuardianConfig,
        mutation_policy: &MutationPolicy,
        dry_run_override: Option<bool>,
    ) -> Result<OrphanPurgeReport> {
        let dry_run = Self::policy_forces_dry_run(cfg, mutation_policy, dry_run_override);
        let now = Utc::now();
        let expired = self
            .store
            .list_expired_staged_orphans(now, cfg.max_orphans_per_pass.max(1))
            .await?;

        let mut purged = Vec::new();
        let mut skipped = Vec::new();
        for rec in expired {
            let Some(staged_path) = rec.staged_path.clone() else {
                continue;
            };
            if !staged_path.exists() {
                if !dry_run {
                    let _ = self.store.mark_orphan_purged(&rec.id).await;
                }
                purged.push(staged_path);
                continue;
            }
            if let Ok(id) = StorageEngine::inspect_file(&staged_path) {
                if id.nlink > 1 {
                    skipped.push(format!(
                        "{}: staged file unexpectedly has nlink={}",
                        staged_path.display(),
                        id.nlink
                    ));
                    continue;
                }
            }
            if dry_run {
                purged.push(staged_path);
                continue;
            }
            let rm = staged_path.clone();
            let rm_res = tokio::task::spawn_blocking(move || {
                fs::remove_file(&rm)?;
                if let Some(parent) = rm.parent() {
                    let _ = fs::remove_dir(parent);
                }
                Ok::<(), std::io::Error>(())
            })
            .await
            .map_err(|e| MonarrError::Storage(format!("orphan purge task failed: {e}")))?;

            match rm_res {
                Ok(()) => {
                    self.store.mark_orphan_purged(&rec.id).await?;
                    purged.push(staged_path);
                }
                Err(e) => {
                    skipped.push(format!("{}: purge failed ({e})", staged_path.display()));
                }
            }
        }

        Ok(OrphanPurgeReport {
            dry_run,
            purged,
            skipped,
            generated_at: now,
        })
    }

    pub async fn restore_orphan(
        &self,
        id: &str,
        cfg: &GuardianConfig,
        mutation_policy: &MutationPolicy,
    ) -> Result<OrphanRecycleRecord> {
        if cfg.lock_dry_run || mutation_policy.lock_runtime_mutations {
            return Err(MonarrError::Policy(
                "runtime mutations or dry_run lock active; restore refused".into(),
            ));
        }
        let rec = self
            .store
            .get_orphan_recycle(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("orphan record '{id}' not found")))?;
        if rec.state != "staged" {
            return Err(MonarrError::Config(format!(
                "orphan '{id}' is in state '{}', expected 'staged'",
                rec.state
            )));
        }
        let staged_path = rec
            .staged_path
            .clone()
            .ok_or_else(|| MonarrError::Config(format!("orphan '{id}' has no staged_path")))?;
        let orig_path = rec.original_path.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            if let Some(parent) = orig_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(&staged_path, &orig_path)?;
            if let Some(sp) = staged_path.parent() {
                let _ = fs::remove_dir(sp);
            }
            Ok(())
        })
        .await
        .map_err(|e| MonarrError::Storage(format!("orphan restore task failed: {e}")))??;

        self.store.mark_orphan_restored(&rec.id).await?;
        self.store
            .get_orphan_recycle(&rec.id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("orphan record '{id}' vanished")))
    }
}
