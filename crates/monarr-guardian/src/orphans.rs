use crate::store::{GuardianStore, OrphanRecycleRecord, ProtectedInodeContext};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{GuardianConfig, MutationPolicy};
use monarr_core::{MediaKind, MonarrError, Result, TransferBackend, TransferInfo};
use monarr_db::ProtectedInodeRaw;
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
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

fn build_protected_inode_context(raw: ProtectedInodeRaw) -> ProtectedInodeContext {
    let mut ctx = ProtectedInodeContext {
        library_paths: HashSet::with_capacity(raw.media_files.len()),
        library_inodes: HashSet::with_capacity(raw.media_files.len()),
        shared_inodes: HashSet::with_capacity(raw.shared_inodes.len()),
        crossseed_paths: HashSet::with_capacity(raw.crossseed_rows.len() * 2),
        crossseed_hashes: HashSet::with_capacity(raw.crossseed_rows.len() * 2),
        inode_count: raw.inode_count,
    };
    for (path_s, dev, ino) in raw.media_files {
        ctx.library_paths.insert(PathBuf::from(path_s));
        if ino > 0 {
            ctx.library_inodes.insert((dev.max(0) as u64, ino as u64));
        }
    }
    for (src_h, cand_h, link_p, src_p) in raw.crossseed_rows {
        if !src_h.trim().is_empty() {
            ctx.crossseed_hashes
                .insert(src_h.trim().to_ascii_lowercase());
        }
        if !cand_h.trim().is_empty() {
            ctx.crossseed_hashes
                .insert(cand_h.trim().to_ascii_lowercase());
        }
        if !link_p.trim().is_empty() {
            ctx.crossseed_paths.insert(PathBuf::from(link_p));
        }
        if let Some(sp) = src_p.filter(|s| !s.trim().is_empty()) {
            ctx.crossseed_paths.insert(PathBuf::from(sp));
        }
    }
    for (dev, ino) in raw.shared_inodes {
        if ino > 0 {
            ctx.shared_inodes.insert((dev.max(0) as u64, ino as u64));
        }
    }
    ctx
}

fn metadata_identity(meta: &fs::Metadata) -> (u64, u64, u64, u64, DateTime<Utc>) {
    let modified_at = meta
        .modified()
        .ok()
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(Utc::now);
    #[cfg(unix)]
    let (dev, ino, nlink) = (meta.dev(), meta.ino(), meta.nlink());
    #[cfg(not(unix))]
    let (dev, ino, nlink) = (0u64, 0u64, 1u64);
    (dev, ino, nlink, meta.len(), modified_at)
}

fn collect_active_inodes(active_transfers: &[TransferInfo]) -> HashSet<(u64, u64)> {
    active_transfers
        .iter()
        .flat_map(|t| t.files.iter())
        .filter_map(|f| StorageEngine::inspect_file(&f.path).ok())
        .filter(|id| id.ino != 0)
        .map(|id| (id.dev, id.ino))
        .collect()
}

fn is_protected_by_context(
    dev: u64,
    ino: u64,
    nlink: u64,
    inode_ctx: &ProtectedInodeContext,
) -> bool {
    if nlink > 1 {
        return true;
    }
    if ino != 0 {
        let key = (dev, ino);
        if inode_ctx.library_inodes.contains(&key) || inode_ctx.shared_inodes.contains(&key) {
            return true;
        }
    }
    false
}

fn is_protected_inode(
    dev: u64,
    ino: u64,
    nlink: u64,
    active_inodes: &HashSet<(u64, u64)>,
    inode_ctx: &ProtectedInodeContext,
) -> bool {
    is_protected_by_context(dev, ino, nlink, inode_ctx)
        || (ino != 0 && active_inodes.contains(&(dev, ino)))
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

    let total_transfer_files: usize = active_transfers.iter().map(|t| t.files.len()).sum();
    let mut active_paths: HashSet<PathBuf> = HashSet::with_capacity(total_transfer_files);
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
        }
    }
    // Defer stat()ing every active transfer file unless at least one unlinked, aged file passes
    // path/context/nlink checks.
    let mut active_inodes: Option<HashSet<(u64, u64)>> = None;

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
            let ft = entry.file_type();
            if ft.is_symlink() {
                continue;
            }
            let p = entry.path();
            if ft.is_dir() {
                if empty_dirs.len() < MAX_ORPHAN_REPORT_ROWS
                    && p != root.as_path()
                    && is_dir_truly_empty(p)
                {
                    empty_dirs.push(p.to_path_buf());
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }

            if active_paths.contains(p)
                || inode_ctx.library_paths.contains(p)
                || inode_ctx.crossseed_paths.contains(p)
            {
                continue;
            }

            let Ok(sym_meta) = fs::symlink_metadata(p) else {
                continue;
            };
            if sym_meta.file_type().is_symlink() {
                continue;
            }

            let (dev, ino, nlink, size_bytes, modified_at) = metadata_identity(&sym_meta);

            if min_age > ChronoDuration::zero() && (now - modified_at) < min_age {
                continue;
            }

            if is_protected_by_context(dev, ino, nlink, inode_ctx) {
                continue;
            }

            if ino != 0 {
                let inodes =
                    active_inodes.get_or_insert_with(|| collect_active_inodes(active_transfers));
                if inodes.contains(&(dev, ino)) {
                    continue;
                }
            }

            total_candidates += 1;
            if candidates.len() < MAX_ORPHAN_REPORT_ROWS {
                candidates.push(OrphanCandidate {
                    id: orphan_id_for_path(p),
                    path: p.to_path_buf(),
                    dev,
                    ino,
                    size_bytes,
                    nlink,
                    modified_at,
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
        let (report, _) = self
            .scan_and_record_with_transfers_and_ctx(
                cfg,
                transfers,
                hydration_complete,
                extra_skip_dirs,
            )
            .await?;
        Ok(report)
    }

    async fn discovered_download_roots(&self) -> Vec<PathBuf> {
        let mut roots = self.download_roots.clone();
        for qb in self.transfers.qbit_backends().await {
            if let Ok(default_save) = qb.default_save_path().await {
                let trimmed = default_save.trim();
                if !trimmed.is_empty() {
                    if let Ok(local) = qb.translate_remote_to_local(Path::new(trimmed)) {
                        if local.is_dir() && !roots.contains(&local) {
                            roots.push(local);
                        }
                    }
                }
            }
            if let Ok(cats) = qb.list_categories_impl().await {
                for cat in cats {
                    let trimmed = cat.save_path.trim();
                    if !trimmed.is_empty() {
                        if let Ok(local) = qb.translate_remote_to_local(Path::new(trimmed)) {
                            if local.is_dir() && !roots.contains(&local) {
                                roots.push(local);
                            }
                        }
                    }
                }
            }
        }
        roots
    }

    async fn translate_transfers_to_local(&self, transfers: &[TransferInfo]) -> Vec<TransferInfo> {
        let mut out = Vec::with_capacity(transfers.len());
        for t in transfers {
            let mut cloned = t.clone();
            if let Ok(local_save) = self
                .transfers
                .translate_remote_to_local_for_instance(
                    (!t.instance_id.is_empty()).then_some(t.instance_id.as_str()),
                    &t.save_path,
                )
                .await
            {
                cloned.save_path = local_save;
            }
            for f in &mut cloned.files {
                if let Ok(local_file) = self
                    .transfers
                    .translate_remote_to_local_for_instance(
                        (!t.instance_id.is_empty()).then_some(t.instance_id.as_str()),
                        &f.path,
                    )
                    .await
                {
                    f.path = local_file;
                }
            }
            out.push(cloned);
        }
        out
    }

    async fn scan_and_record_with_transfers_and_ctx(
        &self,
        cfg: &GuardianConfig,
        transfers: &[TransferInfo],
        hydration_complete: bool,
        extra_skip_dirs: &[PathBuf],
    ) -> Result<(OrphanScanReport, Option<ProtectedInodeContext>)> {
        let now = Utc::now();
        let roots = self.discovered_download_roots().await;
        if roots.is_empty()
            || !hydration_complete
            || transfers.is_empty()
            || transfers
                .iter()
                .any(|t| t.files.is_empty() && t.total_bytes > 0)
        {
            return Ok((
                scan_orphans_with_context(
                    &roots,
                    transfers,
                    &ProtectedInodeContext::default(),
                    cfg,
                    extra_skip_dirs,
                    hydration_complete,
                    now,
                ),
                None,
            ));
        }

        let raw_ctx = self.store.database().load_protected_inode_raw().await?;
        let transfers_owned = self.translate_transfers_to_local(transfers).await;
        let cfg_owned = cfg.clone();
        let extra = extra_skip_dirs.to_vec();

        let (report, inode_ctx) = tokio::task::spawn_blocking(move || {
            let inode_ctx = build_protected_inode_context(raw_ctx);
            let report = scan_orphans_with_context(
                &roots,
                &transfers_owned,
                &inode_ctx,
                &cfg_owned,
                &extra,
                hydration_complete,
                now,
            );
            (report, inode_ctx)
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

        Ok((report, Some(inode_ctx)))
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
        let (transfers, hydration_complete) = self.fetch_hydrated_transfers_checked().await?;
        self.stage_orphans_with_transfers_to_recycle(
            cfg,
            mutation_policy,
            &transfers,
            hydration_complete,
            ids,
            dry_run_override,
        )
        .await
    }

    async fn stage_orphans_with_transfers_to_recycle(
        &self,
        cfg: &GuardianConfig,
        mutation_policy: &MutationPolicy,
        transfers: &[TransferInfo],
        hydration_complete: bool,
        ids: Option<&[String]>,
        dry_run_override: Option<bool>,
    ) -> Result<OrphanCleanReport> {
        let dry_run = Self::policy_forces_dry_run(cfg, mutation_policy, dry_run_override);
        let now = Utc::now();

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

        let (scan_rep, mut inode_ctx_opt) = self
            .scan_and_record_with_transfers_and_ctx(cfg, transfers, true, &[])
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

        if !detected.is_empty() {
            let inode_ctx = match inode_ctx_opt.take() {
                Some(ctx) => ctx,
                None => {
                    let raw_ctx = self.store.database().load_protected_inode_raw().await?;
                    build_protected_inode_context(raw_ctx)
                }
            };
            let mut active_inodes: Option<HashSet<(u64, u64)>> = None;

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
                    Ok(metadata_identity(&sym))
                })
                .await
                .map_err(|e| MonarrError::Internal(format!("orphan recheck failed: {e}")))?;

                let Ok((dev_now, ino_now, nlink_now, _, _)) = id_res else {
                    skipped.push(format!(
                        "{}: stat/symlink skipped",
                        rec.original_path.display()
                    ));
                    continue;
                };
                let active = active_inodes.get_or_insert_with(|| collect_active_inodes(transfers));
                if is_protected_inode(dev_now, ino_now, nlink_now, active, &inode_ctx) {
                    skipped.push(format!(
                        "{}: protected inode (nlink={})",
                        rec.original_path.display(),
                        nlink_now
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

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::ExternalClientsConfig;
    use monarr_core::{CatalogItem, TransferBackendKind, TransferFile, TransferState};
    use monarr_db::{Database, MediaFileEntry};
    use tempfile::tempdir;

    fn sample_transfer(files: Vec<TransferFile>, total_bytes: u64) -> TransferInfo {
        TransferInfo {
            id: "hash1".into(),
            info_hash: "hash1".into(),
            name: "Sample.Release".into(),
            backend: TransferBackendKind::Qbittorrent,
            state: TransferState::Seeding,
            is_private: true,
            tracker_domain: None,
            tracker_status: None,
            category: None,
            tags: Vec::new(),
            save_path: PathBuf::from("/dl"),
            total_bytes,
            downloaded_bytes: total_bytes,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 1.0,
            ratio: 1.0,
            seed_time_secs: 0,
            added_at: Utc::now(),
            completed_at: None,
            files,
            last_activity_at: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
            ..TransferInfo::default()
        }
    }

    #[test]
    fn lazy_active_inodes_and_single_stat_protect_links_and_find_aged_orphans() {
        let dir = tempdir().unwrap();
        let dl_root = dir.path().join("downloads");
        let lib_root = dir.path().join("library");
        fs::create_dir_all(&dl_root).unwrap();
        fs::create_dir_all(&lib_root).unwrap();

        let active_path = dl_root.join("active.mkv");
        fs::write(&active_path, b"active-payload").unwrap();

        let linked_dl = dl_root.join("linked_dl.mkv");
        let linked_lib = lib_root.join("linked_lib.mkv");
        fs::write(&linked_lib, b"hardlink-payload").unwrap();
        fs::hard_link(&linked_lib, &linked_dl).unwrap();

        let lib_inode_file = dl_root.join("same_inode_no_nlink_entry.mkv");
        fs::write(&lib_inode_file, b"single-link-library-inode").unwrap();
        let lib_id = StorageEngine::inspect_file(&lib_inode_file).unwrap();

        let orphan_file = dl_root.join("aged_orphan.mkv");
        fs::write(&orphan_file, b"orphan-payload").unwrap();

        // Also include an active transfer entry pointing to a nonexistent path to confirm
        // skipped files don't require inspecting nonexistent entries unless needed, AND a real
        // symlink which must be ignored.
        #[cfg(unix)]
        std::os::unix::fs::symlink(&orphan_file, dl_root.join("sym_orphan.mkv")).unwrap();

        let mut ctx = ProtectedInodeContext::default();
        ctx.library_paths.insert(linked_lib);
        ctx.library_inodes.insert((lib_id.dev, lib_id.ino));

        let active = vec![sample_transfer(
            vec![TransferFile {
                index: 0,
                path: active_path,
                size_bytes: 14,
                verified_bytes: 14,
                progress: 1.0,
                priority: Default::default(),
            }],
            14,
        )];

        // With grace hours = 1 and scan timestamp +2h in future, only `aged_orphan.mkv` is reported.
        let cfg = GuardianConfig {
            orphan_grace_hours: 1,
            ..Default::default()
        };
        let report = scan_orphans_with_context(
            std::slice::from_ref(&dl_root),
            &active,
            &ctx,
            &cfg,
            &[],
            true,
            Utc::now() + ChronoDuration::hours(2),
        );
        assert!(!report.aborted);
        assert_eq!(report.total_candidates, 1);
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].path, orphan_file);
        assert_eq!(report.candidates[0].nlink, 1);

        // Inside grace window, zero candidates are reported even with active transfers.
        let recent_report = scan_orphans_with_context(
            std::slice::from_ref(&dl_root),
            &active,
            &ctx,
            &cfg,
            &[],
            true,
            Utc::now(),
        );
        assert!(!recent_report.aborted);
        assert_eq!(recent_report.total_candidates, 0);
    }

    #[tokio::test]
    async fn scan_and_record_with_transfers_uses_raw_context_and_keeps_shm_absent() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let shm_path = dir.path().join("monarr.db-shm");
        let dl_root = dir.path().join("downloads");
        fs::create_dir_all(&dl_root).unwrap();

        let db = Database::open(&db_path).unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "mov-1".into(),
            kind: MediaKind::Movie,
            title: "Test Movie".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("library"),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let active_media = dl_root.join("protected_media.mkv");
        fs::write(&active_media, b"keep").unwrap();
        let active_id = StorageEngine::inspect_file(&active_media).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-active".into(),
            catalog_item_id: "mov-1".into(),
            path: active_media.clone(),
            size_bytes: active_id.size_bytes,
            dev: active_id.dev,
            ino: active_id.ino,
            quality_label: "Bluray-1080p".into(),
            score: 100,
            source_info_hash: Some("hash1".into()),
            imported_at: now,
        })
        .await
        .unwrap();

        // Superseded file must NOT protect a remaining orphan copy.
        let stale_orphan = dl_root.join("superseded_orphan.mkv");
        fs::write(&stale_orphan, b"orphan").unwrap();
        let stale_id = StorageEngine::inspect_file(&stale_orphan).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-superseded".into(),
            catalog_item_id: "mov-1".into(),
            path: stale_orphan.clone(),
            size_bytes: stale_id.size_bytes,
            dev: stale_id.dev,
            ino: stale_id.ino,
            quality_label: "HDTV-720p".into(),
            score: 50,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        db.mark_media_file_superseded("mf-superseded")
            .await
            .unwrap();

        let store = GuardianStore::new(db.clone());
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = OrphanManager::new(store, router, vec![dl_root.clone()]);

        let cfg = GuardianConfig {
            orphan_grace_hours: 0,
            ..Default::default()
        };

        // Fail-closed incomplete hydration short-circuits safely.
        let aborted = mgr
            .scan_and_record_with_transfers(&cfg, &[], false, &[])
            .await
            .unwrap();
        assert!(aborted.aborted);

        let active_transfer = sample_transfer(
            vec![TransferFile {
                index: 0,
                path: dl_root.join("seed.mkv"),
                size_bytes: 10,
                verified_bytes: 10,
                progress: 1.0,
                priority: Default::default(),
            }],
            10,
        );
        let active_transfers = vec![active_transfer];
        let rep = mgr
            .scan_and_record_with_transfers(&cfg, &active_transfers, true, &[])
            .await
            .unwrap();
        assert!(!rep.aborted);
        assert_eq!(rep.total_candidates, 1);
        assert_eq!(rep.candidates[0].path, stale_orphan);

        // Staging dry-run reuses the scan context and leaves files and -shm untouched.
        let stage_rep = mgr
            .stage_orphans_with_transfers_to_recycle(
                &cfg,
                &MutationPolicy::default(),
                &active_transfers,
                true,
                Some(&[rep.candidates[0].id.clone()]),
                Some(true),
            )
            .await
            .unwrap();
        assert!(stage_rep.dry_run);
        assert_eq!(stage_rep.staged, vec![stale_orphan.clone()]);
        assert!(stale_orphan.exists());
        assert!(
            !shm_path.exists(),
            "monarr.db-shm must stay absent after guardian orphan scan"
        );
    }
}
