use crate::share_limits::is_incomplete;
use crate::store::{GuardianStore, OrphanRecycleRecord, ProtectedInodeContext};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{GuardianConfig, MutationPolicy};
use monarr_core::{
    ActiveReaderEvidence, BatchReviewReceipt, DeletePolicy, MediaKind, MonarrError,
    ObservedFileIdentity, ObservedMountInfo, Result, SafetyDecision, SafetyEvidenceFacts,
    StagingReceiptState, StagingRestoreReceipt, TrackerRuleEvidence, TransferBackend, TransferInfo,
    WriterLeaseEvidence,
};
use monarr_db::ProtectedInodeRaw;
use monarr_storage::{FileIdentity, StorageEngine};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tracing::warn;
use walkdir::{DirEntry, WalkDir};

static ORPHAN_RECEIPT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Predicate returning `true` when an active media reader holds the file at `(path, dev, ino)`.
pub type OrphanActiveReaderCheck = Arc<dyn Fn(&Path, u64, u64) -> bool + Send + Sync>;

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
    #[serde(default)]
    pub review_digest: String,
    #[serde(default)]
    pub policy_digest: String,
    #[serde(default)]
    pub decisions: Vec<SafetyDecision>,
    #[serde(default)]
    pub staging_receipts: Vec<StagingRestoreReceipt>,
    pub generated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanPurgeFileEntry {
    pub id: String,
    pub staged_path: PathBuf,
    pub original_path: PathBuf,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanPurgeReport {
    pub dry_run: bool,
    pub purged: Vec<PathBuf>,
    pub skipped: Vec<String>,
    #[serde(default)]
    pub purge_disabled: bool,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub files: Vec<OrphanPurgeFileEntry>,
    #[serde(default)]
    pub review_digest: String,
    #[serde(default)]
    pub policy_digest: String,
    pub generated_at: DateTime<Utc>,
}

type DevAndOwnership = (u64, Option<u32>, Option<u32>, Option<u32>);
type PlannedOrphan = (
    OrphanRecycleRecord,
    FileIdentity,
    Option<u32>,
    Option<u32>,
    Option<u32>,
    SafetyDecision,
);

fn stat_ownership_and_dev(path: &Path) -> Option<DevAndOwnership> {
    let meta = fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    {
        Some((
            meta.dev(),
            Some(meta.uid()),
            Some(meta.gid()),
            Some(meta.mode()),
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        Some((0, None, None, None))
    }
}

fn ensure_private_orphan_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_orphan_receipt_atomic(path: &Path, receipt: &StagingRestoreReceipt) -> Result<()> {
    TransferRouter::write_staging_receipt_atomic(path, receipt)
}

fn restore_orphan_receipt_inner(
    receipt: &mut StagingRestoreReceipt,
    receipt_path: Option<&Path>,
) -> Result<()> {
    TransferRouter::inspect_or_restore_staging_receipt(receipt, receipt_path, false).map(|_| ())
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

pub(crate) fn build_protected_inode_context(raw: ProtectedInodeRaw) -> ProtectedInodeContext {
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
    let mut incomplete_paths = Vec::new();
    for t in active_transfers.iter().filter(|t| is_incomplete(t)) {
        if t.progress > 0.0 && !incomplete_data_found(t) {
            return OrphanScanReport {
                aborted: true,
                abort_reason: Some(format!(
                    "fail-closed: the partial data of incomplete transfer '{}' ({}) was not found",
                    t.name, t.info_hash
                )),
                scanned_roots: download_roots.to_vec(),
                total_candidates: 0,
                truncated: false,
                candidates: Vec::new(),
                empty_dirs: Vec::new(),
                generated_at: now,
            };
        }
        incomplete_paths.extend(t.download_path.clone());
        // Without a folder of its own the content path is the shared save path, where the
        // file list already says what belongs to the transfer.
        incomplete_paths.extend(t.content_path.clone().filter(|p| *p != t.save_path));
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
    skip_prefixes.append(&mut incomplete_paths);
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
                || inode_ctx
                    .crossseed_paths
                    .iter()
                    .any(|cp| !cp.as_os_str().is_empty() && p.starts_with(cp))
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

/// Whether any data of an incomplete transfer is where the client says it is. The client can
/// keep it in a separate download folder and add its own suffix to the name.
fn incomplete_data_found(t: &TransferInfo) -> bool {
    let on_disk = |p: &Path| {
        ["", ".!qB", ".part"].iter().any(|suffix| {
            let mut name = p.as_os_str().to_os_string();
            name.push(suffix);
            fs::symlink_metadata(PathBuf::from(name)).is_ok()
        })
    };
    t.content_path
        .as_ref()
        .is_some_and(|p| *p != t.save_path && on_disk(p))
        || t.files.iter().any(|f| {
            on_disk(&f.path)
                || t.download_path
                    .as_ref()
                    .zip(f.path.strip_prefix(&t.save_path).ok())
                    .is_some_and(|(dir, relative)| on_disk(&dir.join(relative)))
        })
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
    exclusions: Option<crate::OrphanExclusions>,
    active_reader_check: Option<OrphanActiveReaderCheck>,
    review_scope: Option<(monarr_core::ReviewReceiptStore, String)>,
    purge_review_scope: Option<(monarr_core::ReviewReceiptStore, String)>,
    scheduled_write_gate: Option<std::sync::Arc<dyn monarr_core::ScheduledWriteGate>>,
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
            exclusions: None,
            active_reader_check: None,
            review_scope: None,
            purge_review_scope: None,
            scheduled_write_gate: None,
        }
    }

    pub(super) fn with_exclusions(mut self, exclusions: Option<crate::OrphanExclusions>) -> Self {
        self.exclusions = exclusions;
        self
    }

    pub fn with_active_reader_check(mut self, check: Option<OrphanActiveReaderCheck>) -> Self {
        self.active_reader_check = check;
        self
    }

    pub(super) fn with_review_scope(
        mut self,
        store: monarr_core::ReviewReceiptStore,
        principal: &str,
    ) -> Self {
        self.review_scope = Some((store, monarr_core::normalize_principal(principal)));
        self
    }

    pub(super) fn with_purge_review_scope(
        mut self,
        store: monarr_core::ReviewReceiptStore,
        principal: &str,
    ) -> Self {
        self.purge_review_scope = Some((store, monarr_core::normalize_principal(principal)));
        self
    }

    pub fn with_scheduled_write_gate(
        mut self,
        gate: Option<std::sync::Arc<dyn monarr_core::ScheduledWriteGate>>,
    ) -> Self {
        self.scheduled_write_gate = gate;
        self
    }

    /// Returns the exact active lock name blocking explicit 2-phase manual reviewed orphan
    /// mutations, if any. Decoupled from `auto_replace_unregistered`.
    pub fn manual_reviewed_lock_reason(
        cfg: &GuardianConfig,
        mutation_policy: &MutationPolicy,
    ) -> Option<&'static str> {
        if cfg.manual_reviewed_cleanup_locked() {
            return Some("lock_dry_run");
        }
        if mutation_policy.lock_runtime_mutations {
            return Some("lock_runtime_mutations");
        }
        let any_kind_allowed = [
            MediaKind::Tv,
            MediaKind::Movie,
            MediaKind::Music,
            MediaKind::Book,
            MediaKind::Comic,
            MediaKind::Manga,
        ]
        .into_iter()
        .any(|kind| mutation_policy.allows_destructive_delete(kind, true));
        if !any_kind_allowed {
            return Some("media_kind_delete_policy");
        }
        None
    }

    pub fn policy_forces_dry_run(
        cfg: &GuardianConfig,
        mutation_policy: &MutationPolicy,
        dry_run_override: Option<bool>,
    ) -> bool {
        let any_kind_allowed = [
            MediaKind::Tv,
            MediaKind::Movie,
            MediaKind::Music,
            MediaKind::Book,
            MediaKind::Comic,
            MediaKind::Manga,
        ]
        .into_iter()
        .any(|kind| mutation_policy.allows_destructive_delete(kind, true));
        if cfg.background_cleanup_locked()
            || mutation_policy.lock_runtime_mutations
            || !any_kind_allowed
        {
            return true;
        }
        // Omitted dry_run defaults to preview (`true`) across Guardian unless explicitly applied.
        let _ = cfg.dry_run;
        dry_run_override.unwrap_or(true)
    }

    /// Validates an orphan ignore path: absolute, non-empty, no NUL/control/traversal,
    /// no symlink target or symlink components under download root, and confined to
    /// configured `download_roots` when present.
    pub fn validate_ignored_orphan_path(raw: &str, download_roots: &[PathBuf]) -> Result<PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().any(char::is_control) {
            return Err(MonarrError::Policy(
                "ignored orphan path cannot be empty or contain NUL/control characters".into(),
            ));
        }
        let path = Path::new(trimmed);
        if !path.is_absolute() {
            return Err(MonarrError::Policy(
                "ignored orphan path must be absolute".into(),
            ));
        }
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(MonarrError::Policy(
                "ignored orphan path must not contain '..' traversal".into(),
            ));
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(MonarrError::Policy(format!(
                    "refusing symlink in ignored orphan path '{}'",
                    path.display()
                )));
            }
        }
        if !download_roots.is_empty() {
            let mut matched_root = None;
            for root in download_roots {
                let Ok(canon_root) = fs::canonicalize(root) else {
                    if path.starts_with(root) {
                        matched_root = Some((root.clone(), None));
                        break;
                    }
                    continue;
                };
                if path.starts_with(root) || path.starts_with(&canon_root) {
                    matched_root = Some((root.clone(), Some(canon_root)));
                    break;
                }
            }
            let Some((raw_root, canon_root_opt)) = matched_root else {
                return Err(MonarrError::Policy(format!(
                    "ignored orphan path '{}' must lie under a configured download root",
                    path.display()
                )));
            };
            // Refuse any symlink component between the matched root and the target path.
            let rel = path
                .strip_prefix(&raw_root)
                .or_else(|_| {
                    canon_root_opt
                        .as_deref()
                        .ok_or(())
                        .and_then(|cr| path.strip_prefix(cr).map_err(|_| ()))
                })
                .map_err(|_| {
                    MonarrError::Policy("ignored orphan path escaped download root".into())
                })?;
            let mut cur = canon_root_opt.unwrap_or(raw_root);
            for comp in rel.components() {
                match comp {
                    std::path::Component::CurDir => {}
                    std::path::Component::Normal(part) => {
                        cur.push(part);
                        if let Ok(m) = fs::symlink_metadata(&cur) {
                            if m.file_type().is_symlink() {
                                return Err(MonarrError::Policy(format!(
                                    "refusing symlink component '{}' in ignored orphan path",
                                    cur.display()
                                )));
                            }
                        }
                    }
                    _ => {
                        return Err(MonarrError::Policy(
                            "ignored orphan path contains unsafe component".into(),
                        ));
                    }
                }
            }
            if cur.exists() {
                return Ok(fs::canonicalize(&cur)?);
            }
            return Ok(cur);
        }
        if path.exists() {
            Ok(fs::canonicalize(path)?)
        } else {
            Ok(path.to_path_buf())
        }
    }

    pub async fn list_ignored_paths(&self) -> Result<Vec<String>> {
        self.store.load_ignored_orphan_paths().await
    }

    pub async fn ignore_orphan_path(&self, raw: &str) -> Result<Vec<String>> {
        let validated = Self::validate_ignored_orphan_path(raw, &self.download_roots)?;
        let validated_str = validated.to_string_lossy().into_owned();
        let mut list = self.store.load_ignored_orphan_paths().await?;
        if list.len() >= 500 && !list.iter().any(|p| p == &validated_str) {
            return Err(MonarrError::Policy(
                "maximum ignored orphan paths limit (500) reached".into(),
            ));
        }
        list.push(validated_str);
        self.store.save_ignored_orphan_paths(&list).await?;

        // Clear matching `detected` DB rows immediately.
        let detected = self.store.list_all_detected_orphans().await?;
        let stale: Vec<String> = detected
            .into_iter()
            .filter(|rec| rec.original_path.starts_with(&validated))
            .map(|rec| rec.id)
            .collect();
        if !stale.is_empty() {
            self.store.delete_orphan_detected_by_ids(&stale).await?;
        }
        self.store.load_ignored_orphan_paths().await
    }

    pub async fn unignore_orphan_path(&self, raw: &str) -> Result<Vec<String>> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.contains('\0')
            || trimmed.chars().any(char::is_control)
            || Path::new(trimmed)
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(MonarrError::Policy(
                "invalid ignored orphan path for unignore".into(),
            ));
        }
        let canon = fs::canonicalize(trimmed).ok();
        let mut list = self.store.load_ignored_orphan_paths().await?;
        list.retain(|entry| {
            entry != trimmed
                && canon
                    .as_ref()
                    .is_none_or(|c| Path::new(entry) != c.as_path())
        });
        self.store.save_ignored_orphan_paths(&list).await?;
        self.store.load_ignored_orphan_paths().await
    }

    pub(crate) fn infer_orphan_media_kind(path: &Path) -> MediaKind {
        for component in path.components() {
            let s = component.as_os_str().to_string_lossy().to_ascii_lowercase();
            if s.contains("movie") || s.contains("radarr") {
                return MediaKind::Movie;
            }
            if s.contains("music") || s.contains("lidarr") {
                return MediaKind::Music;
            }
            if s.contains("book") || s.contains("readarr") || s.contains("audiobook") {
                return MediaKind::Book;
            }
            if s.contains("comic") {
                return MediaKind::Comic;
            }
            if s.contains("manga") {
                return MediaKind::Manga;
            }
        }
        MediaKind::Tv
    }

    pub(crate) fn resolve_stage_same_mount_with(
        recycle_root: &Path,
        dev_now: u64,
        dev_of: impl Fn(&Path) -> Option<u64>,
    ) -> bool {
        dev_of(recycle_root)
            .or_else(|| {
                recycle_root
                    .ancestors()
                    .find(|p| !p.as_os_str().is_empty() && p.exists())
                    .and_then(dev_of)
            })
            .is_some_and(|sdev| sdev == dev_now)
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

        match tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.transfers.list_transfers_for_prune(true),
        )
        .await
        {
            Ok(Ok(transfers)) => Ok((transfers, true)),
            _ => Ok((Vec::new(), false)),
        }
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

    fn is_under_configured_root(&self, file: &Path) -> bool {
        file.parent()
            .and_then(|parent| fs::canonicalize(parent).ok())
            .is_some_and(|parent| {
                self.download_roots
                    .iter()
                    .filter_map(|root| fs::canonicalize(root).ok())
                    .any(|root| parent.starts_with(root))
            })
    }

    async fn translate_transfers_to_local(
        &self,
        transfers: &[TransferInfo],
    ) -> Result<Vec<TransferInfo>> {
        let mut out = Vec::with_capacity(transfers.len());
        for t in transfers {
            let mut cloned = t.clone();
            let instance = (!t.instance_id.is_empty()).then_some(t.instance_id.as_str());
            cloned.save_path = self
                .transfers
                .translate_remote_to_local_for_instance(instance, &t.save_path)
                .await?;
            // Only an incomplete transfer still has data at these two.
            if is_incomplete(t) {
                for path in [&mut cloned.download_path, &mut cloned.content_path]
                    .into_iter()
                    .flatten()
                {
                    *path = self
                        .transfers
                        .translate_remote_to_local_for_instance(instance, path)
                        .await?;
                }
            }
            for f in &mut cloned.files {
                f.path = self
                    .transfers
                    .translate_remote_to_local_for_instance(instance, &f.path)
                    .await?;
            }
            out.push(cloned);
        }
        Ok(out)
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
        let transfers_owned = self.translate_transfers_to_local(transfers).await?;
        let cfg_owned = cfg.clone();
        let ignored_paths: Vec<PathBuf> = self
            .store
            .load_ignored_orphan_paths()
            .await?
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let mut extra = extra_skip_dirs.to_vec();
        extra.extend(ignored_paths.iter().cloned());
        if let Some(exclusions) = &self.exclusions {
            extra.extend(exclusions()?);
        }
        let extra_for_reconcile = extra.clone();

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

        if !report.aborted {
            if !report.candidates.is_empty() {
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
            // Reconcile stale `detected` DB rows after a complete non-aborted scan.
            let candidate_paths: HashSet<&Path> =
                report.candidates.iter().map(|c| c.path.as_path()).collect();
            let detected = self.store.list_all_detected_orphans().await?;
            let stale_ids: Vec<String> = detected
                .into_iter()
                .filter(|rec| {
                    let p = rec.original_path.as_path();
                    if fs::symlink_metadata(p).is_err() {
                        return true;
                    }
                    if extra_for_reconcile
                        .iter()
                        .any(|skip| !skip.as_os_str().is_empty() && p.starts_with(skip))
                    {
                        return true;
                    }
                    if ignored_paths
                        .iter()
                        .any(|ig| !ig.as_os_str().is_empty() && p.starts_with(ig))
                    {
                        return true;
                    }
                    !report.truncated && !candidate_paths.contains(p)
                })
                .map(|rec| rec.id)
                .collect();
            if !stale_ids.is_empty() {
                self.store.delete_orphan_detected_by_ids(&stale_ids).await?;
            }
        }

        Ok((report, Some(inode_ctx)))
    }

    /// Restores a staged orphan exactly once from its durable JSON restore receipt.
    pub fn restore_staged_orphan_from_receipt(
        receipt_path: &Path,
    ) -> Result<StagingRestoreReceipt> {
        let raw = fs::read(receipt_path)?;
        let mut receipt: StagingRestoreReceipt = serde_json::from_slice(&raw)
            .map_err(|e| MonarrError::Parse(format!("invalid orphan receipt JSON: {e}")))?;
        restore_orphan_receipt_inner(&mut receipt, Some(receipt_path))?;
        Ok(receipt)
    }

    /// Stage verified `nlink <= 1` detected orphans into `.RecycleBin` via same-mount staging.
    /// Dry-run mode is strictly enforced whenever `!MutationPolicy::allows_destructive_delete()`,
    /// `lock_runtime_mutations == true`, `cfg.general_cleanup_locked() == true`, or `dry_run_override.is_none()`.
    pub async fn stage_orphans_to_recycle(
        &self,
        cfg: &GuardianConfig,
        mutation_policy: &MutationPolicy,
        ids: Option<&[String]>,
        dry_run_override: Option<bool>,
    ) -> Result<OrphanCleanReport> {
        self.stage_orphans_reviewed(
            cfg,
            mutation_policy,
            ids,
            dry_run_override,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn stage_orphans_reviewed(
        &self,
        cfg: &GuardianConfig,
        mutation_policy: &MutationPolicy,
        ids: Option<&[String]>,
        dry_run_override: Option<bool>,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
        fail_staging_after: Option<usize>,
    ) -> Result<OrphanCleanReport> {
        let (transfers, hydration_complete) = self.fetch_hydrated_transfers_checked().await?;
        self.stage_orphans_with_transfers_reviewed(
            cfg,
            mutation_policy,
            &transfers,
            hydration_complete,
            ids,
            dry_run_override,
            review_digest,
            policy_digest,
            fail_staging_after,
        )
        .await
    }

    #[cfg(test)]
    async fn stage_orphans_with_transfers_to_recycle(
        &self,
        cfg: &GuardianConfig,
        mutation_policy: &MutationPolicy,
        transfers: &[TransferInfo],
        hydration_complete: bool,
        ids: Option<&[String]>,
        dry_run_override: Option<bool>,
    ) -> Result<OrphanCleanReport> {
        self.stage_orphans_with_transfers_reviewed(
            cfg,
            mutation_policy,
            transfers,
            hydration_complete,
            ids,
            dry_run_override,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn stage_orphans_with_transfers_reviewed(
        &self,
        cfg: &GuardianConfig,
        mutation_policy: &MutationPolicy,
        transfers: &[TransferInfo],
        hydration_complete: bool,
        ids: Option<&[String]>,
        dry_run_override: Option<bool>,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
        fail_staging_after: Option<usize>,
    ) -> Result<OrphanCleanReport> {
        let (dry_run, manual_lock) = if self.review_scope.is_some() {
            let lock = Self::manual_reviewed_lock_reason(cfg, mutation_policy);
            (lock.is_some() || dry_run_override.unwrap_or(true), lock)
        } else {
            let lock = Self::manual_reviewed_lock_reason(cfg, mutation_policy).or_else(|| {
                cfg.background_cleanup_locked()
                    .then_some("auto_replace_unregistered")
            });
            (
                Self::policy_forces_dry_run(cfg, mutation_policy, dry_run_override),
                lock,
            )
        };
        if self.review_scope.is_some() && dry_run && dry_run_override == Some(false) {
            return Err(MonarrError::Policy(format!(
                "orphan staging is locked by {}",
                manual_lock.unwrap_or("policy")
            )));
        }
        let now = Utc::now();

        if !hydration_complete {
            return Ok(OrphanCleanReport {
                dry_run: true,
                staged: Vec::new(),
                skipped: vec![
                    "fail-closed: backend unreachable or transfer hydration incomplete".into(),
                ],
                empty_dirs_removed: Vec::new(),
                review_digest: String::new(),
                policy_digest: String::new(),
                decisions: Vec::new(),
                staging_receipts: Vec::new(),
                generated_at: now,
            });
        }

        let (mut scan_rep, mut inode_ctx_opt) = self
            .scan_and_record_with_transfers_and_ctx(cfg, transfers, true, &[])
            .await?;
        // An explicit file selection never authorizes unrelated directory cleanup.
        if ids.is_some() {
            scan_rep.empty_dirs.clear();
        }
        if scan_rep.aborted {
            return Ok(OrphanCleanReport {
                dry_run: true,
                staged: Vec::new(),
                skipped: vec![scan_rep
                    .abort_reason
                    .unwrap_or_else(|| "orphan scan aborted".into())],
                empty_dirs_removed: Vec::new(),
                review_digest: String::new(),
                policy_digest: String::new(),
                decisions: Vec::new(),
                staging_receipts: Vec::new(),
                generated_at: now,
            });
        }

        let detected = self
            .store
            .list_orphan_recycle(Some("detected"), MAX_ORPHAN_REPORT_ROWS, 0)
            .await?;

        let id_filter: Option<HashSet<String>> =
            ids.map(|slice| slice.iter().map(|s| s.trim().to_string()).collect());
        let recycle_root = cfg.orphan_recycle_dir.clone().unwrap_or_else(|| {
            if let Some(root) = self.download_roots.first() {
                root.join(".RecycleBin/.monarr-orphans")
            } else if Path::new("/data").is_dir() {
                PathBuf::from("/data/.RecycleBin/.monarr-orphans")
            } else {
                PathBuf::from("./monarr-data/recycle/.monarr-orphans")
            }
        });
        let ttl_days = u64::from(cfg.orphan_recycle_ttl_days.max(1));
        let cap = cfg.max_orphans_per_pass.max(1);
        let policy_rev = format!(
            "orphan:grace_h={};ttl_d={};cap={};destination={recycle_root:?}",
            cfg.orphan_grace_hours, ttl_days, cap
        );

        let mut planned: Vec<PlannedOrphan> = Vec::new();
        let mut decisions = Vec::new();
        let mut staged = Vec::new();
        let mut skipped = Vec::new();
        let mut receipts = Vec::new();

        if !detected.is_empty() {
            let inode_ctx = match inode_ctx_opt.take() {
                Some(ctx) => ctx,
                None => {
                    let raw_ctx = self.store.database().load_protected_inode_raw().await?;
                    build_protected_inode_context(raw_ctx)
                }
            };
            // Historical detections can outlive an active transfer, a root change,
            // or a grace-period update. Only this pass's candidates are eligible.
            let candidates: std::collections::HashMap<_, _> = scan_rep
                .candidates
                .iter()
                .map(|c| (c.path.as_path(), (c.dev, c.ino)))
                .collect();
            let local = self.translate_transfers_to_local(transfers).await?;
            let mut active_inodes: Option<HashSet<(u64, u64)>> = None;

            for rec in detected {
                if planned.len() >= cap {
                    break;
                }
                if let Some(ref filter) = id_filter {
                    if !filter.contains(&rec.id) {
                        continue;
                    }
                }
                let Some(expected) = candidates.get(rec.original_path.as_path()) else {
                    skipped.push(format!(
                        "{}: no longer an orphan candidate",
                        rec.original_path.display()
                    ));
                    continue;
                };
                // The scan also reports on folders the client names. Only those the user
                // configured may lose files.
                if !self.is_under_configured_root(&rec.original_path) {
                    skipped.push(format!(
                        "{}: not under a configured download root",
                        rec.original_path.display()
                    ));
                    continue;
                }
                let grace = ChronoDuration::hours(i64::from(cfg.orphan_grace_hours));
                if grace > ChronoDuration::zero() && (now - rec.first_seen_at) < grace {
                    skipped.push(format!(
                        "{}: within orphan grace window ({}h)",
                        rec.original_path.display(),
                        cfg.orphan_grace_hours
                    ));
                    continue;
                }
                let orphan_kind = Self::infer_orphan_media_kind(&rec.original_path);
                if !dry_run && !mutation_policy.allows_destructive_delete(orphan_kind, true) {
                    skipped.push(format!(
                        "{}: destructive delete disallowed for media kind {:?}",
                        rec.original_path.display(),
                        orphan_kind
                    ));
                    continue;
                }
                if !rec.original_path.exists() {
                    skipped.push(format!("{}: file missing", rec.original_path.display()));
                    continue;
                }

                // Re-verify nlink <= 1 and active/library inodes immediately before decision/stage (TOCTOU guard).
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

                let Ok((dev_now, ino_now, nlink_now, size_now, _)) = id_res else {
                    skipped.push(format!(
                        "{}: stat/symlink skipped",
                        rec.original_path.display()
                    ));
                    continue;
                };
                if (dev_now, ino_now) != *expected {
                    skipped.push(format!(
                        "{}: identity changed during scan",
                        rec.original_path.display()
                    ));
                    continue;
                }
                let active = active_inodes.get_or_insert_with(|| collect_active_inodes(&local));
                let protected = is_protected_inode(dev_now, ino_now, nlink_now, active, &inode_ctx);
                let reader_active = self
                    .active_reader_check
                    .as_ref()
                    .is_some_and(|f| f(&rec.original_path, dev_now, ino_now));
                let file_id = StorageEngine::inspect_file(&rec.original_path);
                let own = stat_ownership_and_dev(&rec.original_path);
                let stage_same_mount =
                    Self::resolve_stage_same_mount_with(&recycle_root, dev_now, |p| {
                        stat_ownership_and_dev(p).map(|(sdev, _, _, _)| sdev)
                    });

                let facts = SafetyEvidenceFacts {
                    instance_id: Some("orphan".into()),
                    info_hash: rec.id.clone(),
                    attempt_generation: None,
                    delete_policy: Some(DeletePolicy::SafeHardlink),
                    policy_revision: Some(policy_rev.clone()),
                    files: vec![ObservedFileIdentity {
                        path: rec.original_path.to_string_lossy().into_owned(),
                        dev: dev_now,
                        ino: ino_now,
                        nlink: nlink_now,
                        size_bytes: size_now,
                        revision: file_id.as_ref().ok().map(|f| f.modified_at.to_rfc3339()),
                        stat_ok: file_id.is_ok(),
                        library_owned: protected,
                        uid: own.and_then(|o| o.1),
                        gid: own.and_then(|o| o.2),
                        mode: own.and_then(|o| o.3),
                    }],
                    file_list_present: true,
                    total_bytes: size_now,
                    is_private_metainfo: Some(false),
                    legacy_hnr_protected: false,
                    tracker_rule: Some(TrackerRuleEvidence {
                        tracker_domain: None,
                        matched_rule: Some("orphan-recycle".into()),
                        rule_verified: true,
                        duty_satisfied: true,
                        remaining_seed_secs: 0,
                        bonus_point_keep: false,
                        min_seed_hours: 0.0,
                        min_ratio: 0.0,
                        max_seed_days: None,
                    }),
                    protected_tag_or_category: false,
                    active_transfer_busy: false,
                    siblings: Vec::new(),
                    offline_siblings: 0,
                    mirrored_instance_ambiguous: false,
                    mount: ObservedMountInfo {
                        root_path: rec
                            .original_path
                            .parent()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        exists: true,
                        dev: Some(dev_now),
                        same_mount_for_all_files: true,
                        staging_same_mount: stage_same_mount,
                    },
                    active_readers: ActiveReaderEvidence {
                        check_available: true,
                        active_count: usize::from(reader_active),
                        blocks_detach: reader_active,
                        sources: if reader_active {
                            vec!["orphan_active_reader".into()]
                        } else {
                            Vec::new()
                        },
                    },
                    writer_lease: WriterLeaseEvidence {
                        lease_active: active.contains(&(dev_now, ino_now)),
                        locked_publication: false,
                        owner_job_id: None,
                        attempt_generation: None,
                    },
                    guardian_enabled: true,
                    guardian_healthy: hydration_complete && !scan_rep.aborted,
                    caller_owns_catalog_item: false,
                    target_present: true,
                    evidence_timestamp: Some(now),
                    observation_max_age_secs: 300,
                    policy_context: policy_rev.clone(),
                };
                let decision = SafetyDecision::evaluate(facts, now);
                if !decision.permissions.stage.is_known_safe() {
                    skipped.push(format!(
                        "{}: {}",
                        rec.original_path.display(),
                        decision.reasons.join("; ")
                    ));
                    decisions.push(decision);
                    continue;
                }
                let Ok(fid) = file_id else {
                    skipped.push(format!("{}: stat failed", rec.original_path.display()));
                    decisions.push(decision);
                    continue;
                };
                decisions.push(decision.clone());
                planned.push((
                    rec,
                    fid,
                    own.and_then(|o| o.1),
                    own.and_then(|o| o.2),
                    own.and_then(|o| o.3),
                    decision,
                ));
            }
        }

        let batch_policy_digest = monarr_core::compute_policy_digest(&policy_rev, None);
        let review_receipt = if let Some((store, principal)) = &self.review_scope {
            if ids.is_none_or(|ids| ids.len() != planned.len()) {
                return Err(MonarrError::Policy(
                    "not every selected orphan can be staged; review the selection again".into(),
                ));
            }
            let scope = monarr_core::ReviewScopeKind::OrphanStage;
            let checked_at = Utc::now();
            if dry_run {
                let receipt = BatchReviewReceipt::from_decisions_for_principal(
                    &batch_policy_digest,
                    principal,
                    &decisions,
                    checked_at,
                    300,
                );
                store.issue(scope, principal, receipt, checked_at)
            } else {
                store.validate_and_consume(
                    scope,
                    principal,
                    review_digest.unwrap_or_default(),
                    policy_digest.unwrap_or_default(),
                    &decisions,
                    &batch_policy_digest,
                    checked_at,
                )?
            }
        } else {
            BatchReviewReceipt::from_decisions(&batch_policy_digest, &decisions, now, 300)
        };

        if dry_run {
            for (rec, _, _, _, _, _) in planned {
                staged.push(rec.original_path);
            }
            return Ok(OrphanCleanReport {
                dry_run: true,
                staged,
                skipped,
                empty_dirs_removed: scan_rep.empty_dirs,
                review_digest: review_receipt.review_digest,
                policy_digest: review_receipt.policy_digest,
                decisions,
                staging_receipts: Vec::new(),
                generated_at: now,
            });
        }

        if let Some(expected_pd) = policy_digest {
            if expected_pd.trim() != review_receipt.policy_digest {
                return Err(MonarrError::Policy(
                    "orphan policy_digest mismatch since preview; re-preview required".into(),
                ));
            }
        }
        if let Some(expected_rd) = review_digest {
            if expected_rd.trim() != review_receipt.review_digest {
                return Err(MonarrError::Policy(
                    "orphan review_digest mismatch or state changed since preview; re-preview required"
                        .into(),
                ));
            }
        }

        let mut staged_batch: Vec<(String, StagingRestoreReceipt, PathBuf)> = Vec::new();
        let mut halted_by_fence = false;
        let receipts_dir = recycle_root.join(".receipts");

        for (rec, expected_id, uid, gid, mode, _decision) in planned {
            let _permit = match monarr_core::ScheduledWritePermit::acquire(
                self.scheduled_write_gate.as_deref(),
                "orphan_scheduled_stage",
                None,
            )
            .await
            {
                Ok(permit) => permit,
                Err(err) => {
                    warn!(
                        path = %rec.original_path.display(),
                        error = %err,
                        "orphan staging held by writer fence"
                    );
                    skipped.push(format!(
                        "{}: held_writer_fence ({err})",
                        rec.original_path.display()
                    ));
                    halted_by_fence = true;
                    break;
                }
            };
            if fail_staging_after.is_some_and(|limit| staged_batch.len() >= limit) {
                for (id, r, rp) in staged_batch.iter_mut().rev() {
                    let _ = restore_orphan_receipt_inner(r, Some(rp.as_path()));
                    let _ = self.store.mark_orphan_restored(id).await;
                }
                return Err(MonarrError::Storage(format!(
                    "orphan staging interrupted at '{}'; restored {} staged file(s)",
                    rec.original_path.display(),
                    staged_batch.len()
                )));
            }

            let file_name = rec
                .original_path
                .file_name()
                .map(|s| s.to_os_string())
                .unwrap_or_else(|| std::ffi::OsString::from("orphan.bin"));
            let dest_dir = recycle_root.join(&rec.id);
            let dest_path = dest_dir.join(&file_name);
            let seq = ORPHAN_RECEIPT_SEQ.fetch_add(1, Ordering::Relaxed);
            let receipt_id = format!("{}-{seq}", rec.id);
            let receipt_path = receipts_dir.join(format!("{receipt_id}.json"));
            let root_hint = self
                .download_roots
                .iter()
                .find(|r| rec.original_path.starts_with(r))
                .cloned();
            let _ = (uid, gid, mode);

            let src_path = rec.original_path.clone();
            let recycle_clone = recycle_root.clone();
            let dest_dir_clone = dest_dir.clone();
            let rp_clone = receipt_path.clone();
            let rid_clone = receipt_id.clone();
            let policy_rev_clone = policy_rev.clone();
            let active_reader_check = self.active_reader_check.clone();

            let permit = std::sync::Arc::new(_permit);
            let worker_permit = permit.clone();
            let move_res = tokio::task::spawn_blocking(move || -> Result<StagingRestoreReceipt> {
                let _permit = worker_permit;
                ensure_private_orphan_dir(&recycle_clone)?;
                ensure_private_orphan_dir(&dest_dir_clone)?;
                let canon_dest_dir = fs::canonicalize(&dest_dir_clone)?;
                let (mut receipt_clone, canon_dest, verified_id) =
                    TransferRouter::prepare_pending_staging_receipt(
                        rid_clone,
                        "orphan_stage",
                        &src_path,
                        &canon_dest_dir,
                        &file_name,
                        root_hint.as_deref(),
                        Some(policy_rev_clone),
                    )?;
                if verified_id != expected_id {
                    return Err(MonarrError::Storage(
                        "orphan file identity drifted before staging".into(),
                    ));
                }
                let stage_dev = stat_ownership_and_dev(&canon_dest_dir)
                    .map(|(d, _, _, _)| d)
                    .ok_or_else(|| {
                        MonarrError::Storage("failed to inspect orphan stage directory".into())
                    })?;
                if stage_dev != verified_id.dev {
                    return Err(MonarrError::Policy(
                        "orphan recycle directory is on a different mount; cross-mount staging refused"
                            .into(),
                    ));
                }
                if active_reader_check.as_ref().is_some_and(|check| {
                    check(&src_path, verified_id.dev, verified_id.ino)
                }) {
                    return Err(MonarrError::Policy(
                        "orphan staging held by active reader".into(),
                    ));
                }
                write_orphan_receipt_atomic(&rp_clone, &receipt_clone)?;
                let canon_src = PathBuf::from(&receipt_clone.original_path);
                let parent_id = receipt_clone.parent_dev.zip(receipt_clone.parent_ino);
                StorageEngine::recycle_file_under_parent(
                    &canon_src,
                    &canon_dest,
                    &verified_id,
                    parent_id,
                    true,
                )?;
                receipt_clone.state = StagingReceiptState::Staged;
                write_orphan_receipt_atomic(&rp_clone, &receipt_clone)?;
                Ok(receipt_clone)
            })
            .await
            .map_err(|e| MonarrError::Storage(format!("orphan staging task failed: {e}")))?;

            match move_res {
                Ok(receipt) => {
                    let purge_after = monarr_core::utc_days_from(now, ttl_days);
                    self.store
                        .mark_orphan_staged(&rec.id, &dest_path, now, purge_after)
                        .await?;
                    staged.push(dest_path);
                    staged_batch.push((rec.id.clone(), receipt.clone(), receipt_path));
                    receipts.push(receipt);
                }
                Err(e) => {
                    warn!(
                        src = %rec.original_path.display(),
                        dst = %dest_path.display(),
                        error = %e,
                        "same-mount orphan staging failed"
                    );
                    skipped.push(format!(
                        "{}: stage failed ({e})",
                        rec.original_path.display()
                    ));
                }
            }
        }

        let roots = self.download_roots.clone();
        let empty_dirs = scan_rep.empty_dirs.clone();
        let mut preserved_ancestors: HashSet<PathBuf> = HashSet::new();
        for (_, rec_r, _) in &staged_batch {
            let p = Path::new(&rec_r.original_path);
            for anc in p.ancestors().skip(1) {
                preserved_ancestors.insert(anc.to_path_buf());
            }
        }
        let mut cleanup_permit = None;
        if !halted_by_fence && !scan_rep.empty_dirs.is_empty() {
            match monarr_core::ScheduledWritePermit::acquire(
                self.scheduled_write_gate.as_deref(),
                "orphan_scheduled_stage",
                None,
            )
            .await
            {
                Ok(permit) => cleanup_permit = Some(permit),
                Err(err) => {
                    warn!(
                        error = %err,
                        "orphan empty_dirs cleanup held by writer fence"
                    );
                    skipped.push(format!("empty_dirs: held_writer_fence ({err})"));
                    halted_by_fence = true;
                }
            }
        }
        let empty_dirs_removed = if halted_by_fence {
            Vec::new()
        } else {
            tokio::task::spawn_blocking(move || {
                let _permit = cleanup_permit;
                let mut removed = Vec::new();
                for d in empty_dirs {
                    if roots.iter().any(|r| r == &d)
                        || preserved_ancestors.contains(&d)
                        || fs::canonicalize(&d)
                            .ok()
                            .is_some_and(|cd| preserved_ancestors.contains(&cd))
                    {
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
        };

        Ok(OrphanCleanReport {
            dry_run: false,
            staged,
            skipped,
            empty_dirs_removed,
            review_digest: review_receipt.review_digest,
            policy_digest: review_receipt.policy_digest,
            decisions,
            staging_receipts: receipts,
            generated_at: now,
        })
    }

    pub async fn purge_expired_recycle(
        &self,
        cfg: &GuardianConfig,
        _mutation_policy: &MutationPolicy,
        _dry_run_override: Option<bool>,
    ) -> Result<OrphanPurgeReport> {
        // W02 / Tier-0B invariant: irreversible purge remains disabled even when
        // callers pass `dry_run_override = Some(false)`. Retain staged files for restore.
        let now = Utc::now();
        let expired = self
            .store
            .list_expired_staged_orphans(now, cfg.max_orphans_per_pass.max(1))
            .await?;
        let mut skipped = Vec::new();
        for rec in expired {
            let Some(staged_path) = rec.staged_path else {
                continue;
            };
            skipped.push(format!(
                "{}: irreversible orphan purge disabled; staged copy retained for restore",
                staged_path.display()
            ));
        }
        Ok(OrphanPurgeReport {
            dry_run: true,
            purged: Vec::new(),
            skipped,
            purge_disabled: true,
            total_bytes: 0,
            files: Vec::new(),
            review_digest: String::new(),
            policy_digest: String::new(),
            generated_at: now,
        })
    }

    fn resolve_recycle_root(&self, cfg: &GuardianConfig) -> (PathBuf, bool) {
        if let Some(ref dir) = cfg.orphan_recycle_dir {
            (dir.clone(), false)
        } else if let Some(root) = self.download_roots.first() {
            (root.join(".RecycleBin/.monarr-orphans"), true)
        } else if Path::new("/data").is_dir() {
            (PathBuf::from("/data/.RecycleBin/.monarr-orphans"), true)
        } else {
            (PathBuf::from("./monarr-data/recycle/.monarr-orphans"), true)
        }
    }

    fn verify_staged_inside_recycle_root(
        staged_path: &Path,
        recycle_root: &Path,
        require_recycle_bin_component: bool,
    ) -> Result<(PathBuf, PathBuf, fs::Metadata)> {
        if !staged_path.is_absolute()
            || staged_path.to_string_lossy().contains('\0')
            || staged_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(MonarrError::Policy(format!(
                "invalid staged path '{}'",
                staged_path.display()
            )));
        }
        let rec_meta = fs::symlink_metadata(recycle_root).map_err(|e| {
            MonarrError::Storage(format!(
                "recycle root '{}' unavailable: {e}",
                recycle_root.display()
            ))
        })?;
        if rec_meta.file_type().is_symlink() || !rec_meta.is_dir() {
            return Err(MonarrError::Policy(format!(
                "recycle root '{}' is symlinked or not a directory",
                recycle_root.display()
            )));
        }
        let canon_recycle = fs::canonicalize(recycle_root)?;
        let staged_meta = fs::symlink_metadata(staged_path).map_err(|e| {
            MonarrError::Storage(format!(
                "staged file '{}' unavailable: {e}",
                staged_path.display()
            ))
        })?;
        if staged_meta.file_type().is_symlink() || !staged_meta.is_file() {
            return Err(MonarrError::Policy(format!(
                "refusing symlink or non-regular staged file '{}'",
                staged_path.display()
            )));
        }
        let rel = staged_path
            .strip_prefix(recycle_root)
            .or_else(|_| staged_path.strip_prefix(&canon_recycle))
            .map_err(|_| {
                MonarrError::Policy(format!(
                    "staged file '{}' is outside recycle root '{}'",
                    staged_path.display(),
                    recycle_root.display()
                ))
            })?;
        let mut cur = canon_recycle.clone();
        let rel_comps: Vec<_> = rel.components().collect();
        for (idx, comp) in rel_comps.iter().enumerate() {
            match comp {
                std::path::Component::CurDir => {}
                std::path::Component::Normal(part) => {
                    cur.push(part);
                    let m = fs::symlink_metadata(&cur)?;
                    if m.file_type().is_symlink() {
                        return Err(MonarrError::Policy(format!(
                            "refusing symlink component '{}' inside recycle root",
                            cur.display()
                        )));
                    }
                    if idx + 1 < rel_comps.len() && !m.is_dir() {
                        return Err(MonarrError::Policy(format!(
                            "expected directory at '{}' inside recycle root",
                            cur.display()
                        )));
                    }
                }
                _ => {
                    return Err(MonarrError::Policy(
                        "unsafe component in staged file path".into(),
                    ));
                }
            }
        }
        let canon_staged = fs::canonicalize(&cur)?;
        if !canon_staged.starts_with(&canon_recycle) || canon_staged == canon_recycle {
            return Err(MonarrError::Policy(format!(
                "staged file '{}' escaped recycle root '{}'",
                staged_path.display(),
                canon_recycle.display()
            )));
        }
        if require_recycle_bin_component
            && !canon_staged
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new(".RecycleBin"))
        {
            return Err(MonarrError::Policy(format!(
                "staged file '{}' is not inside .RecycleBin",
                canon_staged.display()
            )));
        }
        let final_meta = fs::symlink_metadata(&canon_staged)?;
        if final_meta.file_type().is_symlink() || !final_meta.is_file() {
            return Err(MonarrError::Policy(format!(
                "refusing symlink or non-regular staged file '{}'",
                canon_staged.display()
            )));
        }
        Ok((canon_recycle, canon_staged, final_meta))
    }

    fn is_monarr_internal_dir_name(name: &std::ffi::OsStr) -> bool {
        let s = name.to_string_lossy();
        s.starts_with(".monarr-recovery-") || s.starts_with(".reseed-protected-")
    }

    fn remove_empty_internal_dirs_after_purge(
        staged_parent: Option<&Path>,
        canon_recycle: &Path,
        orig_path: &Path,
        download_roots: &[PathBuf],
    ) {
        // Remove empty per-orphan directory inside recycle root (never remove recycle root itself).
        let mut cur = staged_parent.map(Path::to_path_buf);
        while let Some(dir) = cur {
            if dir == canon_recycle || !dir.starts_with(canon_recycle) {
                break;
            }
            if fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                && is_dir_truly_empty(&dir)
                && fs::remove_dir(&dir).is_ok()
            {
                cur = dir.parent().map(Path::to_path_buf);
                continue;
            }
            break;
        }
        // Remove now-empty `.monarr-recovery-*` / `.reseed-protected-*` ancestors of `orig_path`
        // strictly under configured download roots.
        let canon_roots: Vec<PathBuf> = download_roots
            .iter()
            .filter_map(|r| fs::canonicalize(r).ok())
            .collect();
        let mut orig_cur = orig_path.parent().map(Path::to_path_buf);
        while let Some(dir) = orig_cur {
            let Some(name) = dir.file_name() else {
                break;
            };
            if !Self::is_monarr_internal_dir_name(name) {
                break;
            }
            let Ok(meta) = fs::symlink_metadata(&dir) else {
                break;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                break;
            }
            let Ok(canon_dir) = fs::canonicalize(&dir) else {
                break;
            };
            if !canon_roots
                .iter()
                .any(|cr| canon_dir.starts_with(cr) && canon_dir != *cr)
            {
                break;
            }
            if !is_dir_truly_empty(&canon_dir) || fs::remove_dir(&canon_dir).is_err() {
                break;
            }
            orig_cur = dir.parent().map(Path::to_path_buf);
        }
    }

    /// Explicit 2-phase operator-reviewed purge of staged `.RecycleBin` files.
    /// Background `purge_expired_recycle` remains hard-disabled.
    #[allow(clippy::too_many_arguments)]
    pub async fn purge_staged_orphans_reviewed(
        &self,
        cfg: &GuardianConfig,
        mutation_policy: &MutationPolicy,
        ids: Option<&[String]>,
        dry_run: bool,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
    ) -> Result<OrphanPurgeReport> {
        let now = Utc::now();
        let principal_norm = monarr_core::normalize_principal(principal);
        if principal_norm.is_empty() {
            return Err(MonarrError::Parse(
                "orphan purge requires a principal".into(),
            ));
        }
        if let Some(slice) = ids {
            if slice.is_empty()
                || slice
                    .iter()
                    .any(|id| !monarr_core::is_valid_staging_receipt_id(id))
                || slice.iter().collect::<HashSet<_>>().len() != slice.len()
            {
                return Err(MonarrError::Parse(
                    "orphan purge ids must be non-empty distinct valid IDs".into(),
                ));
            }
        }
        if !dry_run {
            if let Some(lock_name) = Self::manual_reviewed_lock_reason(cfg, mutation_policy) {
                return Err(MonarrError::Policy(format!(
                    "orphan purge is locked by {lock_name}"
                )));
            }
        }

        let (recycle_root, require_recycle_bin) = self.resolve_recycle_root(cfg);
        let policy_rev = format!(
            "orphan_purge:v1;destination={recycle_root:?};ids={}",
            ids.map(|s| {
                let mut sorted = s.to_vec();
                sorted.sort();
                sorted.join(",")
            })
            .unwrap_or_else(|| "*".into())
        );
        let batch_policy_digest = monarr_core::compute_policy_digest(&policy_rev, None);

        let all_staged = self
            .store
            .list_orphan_recycle(Some("staged"), MAX_ORPHAN_REPORT_ROWS, 0)
            .await?;
        let id_filter: Option<HashSet<&str>> =
            ids.map(|slice| slice.iter().map(|s| s.trim()).collect());
        let selected: Vec<OrphanRecycleRecord> = all_staged
            .into_iter()
            .filter(|rec| {
                id_filter
                    .as_ref()
                    .is_none_or(|f| f.contains(rec.id.as_str()))
            })
            .collect();

        let mut skipped = Vec::new();
        if let Some(ref filter) = id_filter {
            for want in filter {
                if !selected.iter().any(|r| r.id == *want) {
                    skipped.push(format!("{want}: staged orphan not found"));
                }
            }
        }

        struct VerifiedPurgeItem {
            rec: OrphanRecycleRecord,
            canon_recycle: PathBuf,
            canon_staged: PathBuf,
            receipt_path: PathBuf,
            dev: u64,
            ino: u64,
            size_bytes: u64,
        }

        let mut verified: Vec<VerifiedPurgeItem> = Vec::new();
        let mut decisions: Vec<SafetyDecision> = Vec::new();

        for rec in selected {
            let Some(staged_path) = rec.staged_path.clone() else {
                skipped.push(format!("{}: missing staged_path", rec.id));
                continue;
            };
            let rec_root_cl = recycle_root.clone();
            let rec_orig_cl = rec.original_path.clone();
            let rec_id_cl = rec.id.clone();
            let rec_dev = rec.dev;
            let rec_ino = rec.ino;
            let staged_cl = staged_path.clone();
            let reader_chk = self.active_reader_check.clone();

            let check_res = tokio::task::spawn_blocking(move || -> Result<_> {
                let (canon_recycle, canon_staged, meta) = Self::verify_staged_inside_recycle_root(
                    &staged_cl,
                    &rec_root_cl,
                    require_recycle_bin,
                )?;
                let (dev_now, ino_now, nlink_now, size_now, modified_at) = metadata_identity(&meta);
                if nlink_now != 1 {
                    return Err(MonarrError::Policy(format!(
                        "staged file has nlink={nlink_now} (expected 1)"
                    )));
                }
                if rec_ino != 0 && (dev_now != rec_dev || ino_now != rec_ino) {
                    return Err(MonarrError::Policy(
                        "staged file (dev, ino) does not match recorded orphan identity".into(),
                    ));
                }
                if reader_chk
                    .as_ref()
                    .is_some_and(|chk| chk(&canon_staged, dev_now, ino_now))
                {
                    return Err(MonarrError::Policy(
                        "staged file is held by an active reader".into(),
                    ));
                }
                let (receipt_path, receipt) = Self::find_orphan_staging_receipt(
                    &rec_id_cl,
                    &rec_orig_cl,
                    &canon_staged,
                    Some(&canon_recycle),
                    dev_now,
                    ino_now,
                )?;
                if receipt.dev != dev_now || receipt.ino != ino_now {
                    return Err(MonarrError::Policy(
                        "staged file (dev, ino) does not match staging receipt".into(),
                    ));
                }
                let own = stat_ownership_and_dev(&canon_staged);
                Ok((
                    canon_recycle,
                    canon_staged,
                    receipt_path,
                    dev_now,
                    ino_now,
                    size_now,
                    modified_at,
                    own,
                ))
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("orphan purge verify task failed: {e}")))?;

            match check_res {
                Ok((
                    canon_recycle,
                    canon_staged,
                    receipt_path,
                    dev_now,
                    ino_now,
                    size_now,
                    modified_at,
                    own,
                )) => {
                    let facts = SafetyEvidenceFacts {
                        instance_id: Some("orphan_purge".into()),
                        info_hash: rec.id.clone(),
                        attempt_generation: None,
                        delete_policy: Some(DeletePolicy::SafeHardlink),
                        policy_revision: Some(policy_rev.clone()),
                        files: vec![ObservedFileIdentity {
                            path: canon_staged.to_string_lossy().into_owned(),
                            dev: dev_now,
                            ino: ino_now,
                            nlink: 1,
                            size_bytes: size_now,
                            revision: Some(modified_at.to_rfc3339()),
                            stat_ok: true,
                            library_owned: false,
                            uid: own.and_then(|o| o.1),
                            gid: own.and_then(|o| o.2),
                            mode: own.and_then(|o| o.3),
                        }],
                        file_list_present: true,
                        total_bytes: size_now,
                        is_private_metainfo: Some(false),
                        legacy_hnr_protected: false,
                        tracker_rule: Some(TrackerRuleEvidence {
                            tracker_domain: None,
                            matched_rule: Some("orphan-purge".into()),
                            rule_verified: true,
                            duty_satisfied: true,
                            remaining_seed_secs: 0,
                            bonus_point_keep: false,
                            min_seed_hours: 0.0,
                            min_ratio: 0.0,
                            max_seed_days: None,
                        }),
                        protected_tag_or_category: false,
                        active_transfer_busy: false,
                        siblings: Vec::new(),
                        offline_siblings: 0,
                        mirrored_instance_ambiguous: false,
                        mount: ObservedMountInfo {
                            root_path: canon_recycle.to_string_lossy().into_owned(),
                            exists: true,
                            dev: Some(dev_now),
                            same_mount_for_all_files: true,
                            staging_same_mount: true,
                        },
                        active_readers: ActiveReaderEvidence {
                            check_available: true,
                            active_count: 0,
                            blocks_detach: false,
                            sources: Vec::new(),
                        },
                        writer_lease: WriterLeaseEvidence::default(),
                        guardian_enabled: true,
                        guardian_healthy: true,
                        caller_owns_catalog_item: false,
                        target_present: true,
                        evidence_timestamp: Some(now),
                        observation_max_age_secs: 300,
                        policy_context: policy_rev.clone(),
                    };
                    let decision = SafetyDecision::evaluate(facts, now);
                    decisions.push(decision);
                    verified.push(VerifiedPurgeItem {
                        rec,
                        canon_recycle,
                        canon_staged,
                        receipt_path,
                        dev: dev_now,
                        ino: ino_now,
                        size_bytes: size_now,
                    });
                }
                Err(e) => {
                    skipped.push(format!("{}: {e}", staged_path.display()));
                }
            }
        }

        let Some((purge_store, scoped_principal)) = &self.purge_review_scope else {
            return Err(MonarrError::Policy(
                "orphan purge requires a scoped review receipt store".into(),
            ));
        };
        if dry_run {
            let receipt = BatchReviewReceipt::from_decisions_for_principal(
                &batch_policy_digest,
                scoped_principal,
                &decisions,
                now,
                300,
            );
            let issued = purge_store.issue(
                monarr_core::ReviewScopeKind::OrphanStage,
                scoped_principal,
                receipt,
                now,
            );
            let total_bytes = verified.iter().map(|v| v.size_bytes).sum();
            let files = verified
                .into_iter()
                .map(|v| OrphanPurgeFileEntry {
                    id: v.rec.id,
                    staged_path: v.canon_staged,
                    original_path: v.rec.original_path,
                    size_bytes: v.size_bytes,
                })
                .collect();
            return Ok(OrphanPurgeReport {
                dry_run: true,
                purged: Vec::new(),
                skipped,
                purge_disabled: false,
                total_bytes,
                files,
                review_digest: issued.review_digest,
                policy_digest: issued.policy_digest,
                generated_at: now,
            });
        }

        if verified.is_empty() {
            return Err(MonarrError::Policy(if skipped.is_empty() {
                "no staged files eligible to purge".into()
            } else {
                format!("no staged files verified for purge: {}", skipped.join("; "))
            }));
        }

        let consumed = purge_store.validate_and_consume(
            monarr_core::ReviewScopeKind::OrphanStage,
            scoped_principal,
            review_digest.unwrap_or_default(),
            policy_digest.unwrap_or_default(),
            &decisions,
            &batch_policy_digest,
            now,
        )?;

        let mut purged = Vec::new();
        let mut files = Vec::new();
        let mut total_bytes = 0u64;
        for item in verified {
            let _permit = monarr_core::ScheduledWritePermit::acquire(
                self.scheduled_write_gate.as_deref(),
                "orphan_reviewed_purge",
                None,
            )
            .await?;
            let canon_recycle = item.canon_recycle.clone();
            let canon_staged = item.canon_staged.clone();
            let receipt_path = item.receipt_path.clone();
            let orig_path = item.rec.original_path.clone();
            let dl_roots = self.download_roots.clone();
            let exp_dev = item.dev;
            let exp_ino = item.ino;
            let exp_size = item.size_bytes;
            let reader_chk = self.active_reader_check.clone();

            let unlink_res = tokio::task::spawn_blocking(move || -> Result<()> {
                let (_, rechecked_staged, meta) = Self::verify_staged_inside_recycle_root(
                    &canon_staged,
                    &canon_recycle,
                    require_recycle_bin,
                )?;
                let (dev_now, ino_now, nlink_now, size_now, _) = metadata_identity(&meta);
                if dev_now != exp_dev
                    || ino_now != exp_ino
                    || nlink_now != 1
                    || size_now != exp_size
                {
                    return Err(MonarrError::Policy(
                        "staged file identity drifted before unlink".into(),
                    ));
                }
                if reader_chk
                    .as_ref()
                    .is_some_and(|chk| chk(&rechecked_staged, dev_now, ino_now))
                {
                    return Err(MonarrError::Policy(
                        "staged file held by active reader before unlink".into(),
                    ));
                }
                let r_meta = fs::symlink_metadata(&receipt_path)?;
                if r_meta.file_type().is_symlink() || !r_meta.is_file() {
                    return Err(MonarrError::Policy(
                        "staging receipt became symlink or non-regular file".into(),
                    ));
                }
                let canon_r = fs::canonicalize(&receipt_path)?;
                if !canon_r.starts_with(&canon_recycle) {
                    return Err(MonarrError::Policy(
                        "staging receipt escaped recycle root".into(),
                    ));
                }
                fs::remove_file(&rechecked_staged)?;
                fs::remove_file(&canon_r)?;
                Self::remove_empty_internal_dirs_after_purge(
                    rechecked_staged.parent(),
                    &canon_recycle,
                    &orig_path,
                    &dl_roots,
                );
                Ok(())
            })
            .await
            .map_err(|e| MonarrError::Storage(format!("orphan purge unlink task failed: {e}")))?;

            match unlink_res {
                Ok(()) => {
                    self.store.mark_orphan_purged(&item.rec.id).await?;
                    total_bytes = total_bytes.saturating_add(item.size_bytes);
                    purged.push(item.canon_staged.clone());
                    files.push(OrphanPurgeFileEntry {
                        id: item.rec.id,
                        staged_path: item.canon_staged,
                        original_path: item.rec.original_path,
                        size_bytes: item.size_bytes,
                    });
                }
                Err(e) => {
                    skipped.push(format!("{}: {e}", item.canon_staged.display()));
                }
            }
        }

        Ok(OrphanPurgeReport {
            dry_run: false,
            purged,
            skipped,
            purge_disabled: false,
            total_bytes,
            files,
            review_digest: consumed.review_digest,
            policy_digest: consumed.policy_digest,
            generated_at: now,
        })
    }

    fn matches_orphan_receipt_stem(orphan_id: &str, stem: &str) -> Option<u64> {
        if stem == orphan_id {
            return Some(0);
        }
        let prefix = format!("{orphan_id}-");
        let suffix = stem.strip_prefix(&prefix)?;
        if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        suffix.parse::<u64>().ok()
    }

    fn find_orphan_staging_receipt(
        orphan_id: &str,
        orig_path: &Path,
        staged_path: &Path,
        recycle_dir: Option<&Path>,
        expected_dev: u64,
        expected_ino: u64,
    ) -> Result<(PathBuf, StagingRestoreReceipt)> {
        if orphan_id.is_empty()
            || orphan_id.starts_with('.')
            || orphan_id.contains('/')
            || orphan_id.contains('\\')
            || orphan_id.contains('\0')
            || orphan_id.contains("..")
        {
            return Err(MonarrError::Storage(format!(
                "invalid orphan id '{orphan_id}' for staging receipt lookup"
            )));
        }
        let mut candidate_dirs: Vec<PathBuf> = Vec::new();
        if let Some(root) = staged_path.parent().and_then(|p| p.parent()) {
            candidate_dirs.push(root.join(".receipts"));
        }
        if let Some(root) = staged_path.parent() {
            candidate_dirs.push(root.join(".receipts"));
        }
        if let Some(root) = recycle_dir {
            candidate_dirs.push(root.join(".receipts"));
        }

        let mut seen_dirs: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        let mut matches = Vec::new();
        for dir in candidate_dirs {
            let meta = match fs::symlink_metadata(&dir) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(MonarrError::Storage(format!(
                    "staging receipt directory '{}' is symlinked or not a directory",
                    dir.display()
                )));
            }
            let canon_dir = fs::canonicalize(&dir)?;
            if !seen_dirs.insert(canon_dir.clone()) {
                continue;
            }
            for entry_res in fs::read_dir(&canon_dir)? {
                let entry = entry_res?;
                let name_os = entry.file_name();
                let Some(name) = name_os.to_str() else {
                    continue;
                };
                if name.starts_with('.') || !name.ends_with(".json") {
                    continue;
                }
                let stem = &name[..name.len() - 5];
                let Some(seq) = Self::matches_orphan_receipt_stem(orphan_id, stem) else {
                    continue;
                };
                let entry_path = entry.path();
                let entry_meta = fs::symlink_metadata(&entry_path)?;
                if entry_meta.file_type().is_symlink() || !entry_meta.is_file() {
                    return Err(MonarrError::Storage(format!(
                        "staging receipt '{}' is symlinked or not a regular file",
                        entry_path.display()
                    )));
                }
                let canon_entry = fs::canonicalize(&entry_path)?;
                if canon_entry.parent() != Some(canon_dir.as_path()) {
                    return Err(MonarrError::Storage(format!(
                        "staging receipt '{}' escaped receipt directory",
                        entry_path.display()
                    )));
                }
                let raw = fs::read(&canon_entry)?;
                let receipt: StagingRestoreReceipt = serde_json::from_slice(&raw)
                    .map_err(|e| MonarrError::Parse(format!("invalid orphan receipt JSON: {e}")))?;
                if receipt.receipt_id != stem {
                    continue;
                }
                if Path::new(&receipt.original_path).file_name() != orig_path.file_name() {
                    continue;
                }
                if expected_ino != 0 && (receipt.dev != expected_dev || receipt.ino != expected_ino)
                {
                    continue;
                }
                matches.push((
                    (receipt.created_at, seq, name.to_string()),
                    canon_entry,
                    receipt,
                ));
            }
        }
        matches.sort_by(|a, b| b.0.cmp(&a.0));
        matches
            .into_iter()
            .next()
            .map(|(_, path, receipt)| (path, receipt))
            .ok_or_else(|| {
                MonarrError::Storage(format!(
                    "staging receipt missing for orphan '{orphan_id}'; refusing unverified restore"
                ))
            })
    }

    pub async fn restore_orphan(
        &self,
        id: &str,
        cfg: &GuardianConfig,
        mutation_policy: &MutationPolicy,
    ) -> Result<OrphanRecycleRecord> {
        if cfg.manual_reviewed_cleanup_locked() {
            return Err(MonarrError::Policy(
                "lock_dry_run active; restore refused".into(),
            ));
        }
        if mutation_policy.lock_runtime_mutations {
            return Err(MonarrError::Policy(
                "lock_runtime_mutations active; restore refused".into(),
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
        let orphan_id = rec.id.clone();
        let orig_path = rec.original_path.clone();
        let recycle_dir = cfg.orphan_recycle_dir.clone();
        let expected_dev = rec.dev;
        let expected_ino = rec.ino;
        tokio::task::spawn_blocking(move || -> Result<()> {
            let (receipt_path, mut receipt) = Self::find_orphan_staging_receipt(
                &orphan_id,
                &orig_path,
                &staged_path,
                recycle_dir.as_deref(),
                expected_dev,
                expected_ino,
            )?;
            // Restore strictly via the durable staging receipt (stage-time mount,
            // parent_dev/parent_ino, and sha256 verification; persists Held on mismatch).
            restore_orphan_receipt_inner(&mut receipt, Some(&receipt_path))?;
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

    #[test]
    fn partial_data_in_a_separate_download_folder_is_not_an_orphan() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("downloads");
        let write = |name: &str| {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"data").unwrap();
            path
        };
        let partial = write("incomplete/Show/e01.mkv");
        let single = write("elsewhere/film.mkv");
        let orphan = write("incomplete-old/left.mkv");
        let cfg = GuardianConfig {
            orphan_grace_hours: 0,
            ..Default::default()
        };
        let transfer = |file: &str| {
            let mut t = sample_transfer(
                vec![TransferFile {
                    path: root.join("tv").join(file),
                    size_bytes: 4,
                    ..Default::default()
                }],
                4,
            );
            t.save_path = root.join("tv");
            t.state = TransferState::Paused;
            t.progress = 0.5;
            t
        };
        let mut show = transfer("Show/e01.mkv");
        show.download_path = Some(root.join("incomplete"));
        let mut film = transfer("film.mkv");
        film.content_path = Some(single.clone());
        let scan = |transfers: &[TransferInfo]| {
            scan_orphans_with_context(
                std::slice::from_ref(&root),
                transfers,
                &ProtectedInodeContext::default(),
                &cfg,
                &[],
                true,
                Utc::now(),
            )
        };

        let report = scan(&[show.clone(), film.clone()]);
        assert!(!report.aborted, "{:?}", report.abort_reason);
        let found: Vec<_> = report.candidates.iter().map(|c| &c.path).collect();
        assert_eq!(found, [&orphan]);

        // Partial data the scan cannot find might be any file it would report.
        fs::remove_file(&partial).unwrap();
        let report = scan(&[show.clone(), film.clone()]);
        assert!(report.aborted);
        assert!(report.abort_reason.unwrap().contains(&show.info_hash));
        show.progress = 0.0;
        assert!(!scan(&[show, film]).aborted);
    }

    #[tokio::test]
    async fn only_files_under_a_configured_root_are_staged() {
        use axum::routing::{get, post};
        let dir = tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let (root, client_root) = (base.join("downloads"), base.join("downloads-client"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&client_root).unwrap();
        let (ours, theirs) = (root.join("a.mkv"), client_root.join("b.mkv"));
        fs::write(&ours, b"ours").unwrap();
        fs::write(&theirs, b"theirs").unwrap();

        let save_path = client_root.to_string_lossy().into_owned();
        let app = axum::Router::new()
            .route("/api/v2/auth/login", post(|| async { "Ok." }))
            .route("/api/v2/app/version", get(|| async { "v5.2.3" }))
            .route("/api/v2/app/webapiVersion", get(|| async { "2.11.8" }))
            .route(
                "/api/v2/app/defaultSavePath",
                get(move || async move { save_path }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_qbit_backend(Arc::new(
                monarr_clients::QbittorrentBackend::new(monarr_core::config::QbittorrentConfig {
                    id: Some("main".into()),
                    url,
                    ..Default::default()
                })
                .unwrap(),
            ))
            .await;
        let mgr = OrphanManager::new(
            GuardianStore::new(Database::open_in_memory().unwrap()),
            router,
            vec![root.clone()],
        );
        let cfg = GuardianConfig {
            orphan_grace_hours: 0,
            orphan_recycle_dir: Some(base.join("recycle")),
            ..Default::default()
        };
        let active = [sample_transfer(
            vec![TransferFile {
                path: root.join("seed.mkv"),
                size_bytes: 1,
                ..Default::default()
            }],
            1,
        )];

        let report = mgr
            .stage_orphans_with_transfers_to_recycle(
                &cfg,
                &MutationPolicy::default(),
                &active,
                true,
                None,
                Some(true),
            )
            .await
            .unwrap();
        assert_eq!(report.staged, [ours]);
        assert_eq!(
            report.skipped,
            [format!(
                "{}: not under a configured download root",
                theirs.display()
            )]
        );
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

    #[tokio::test]
    async fn orphan_purge_fails_closed_on_hardlink_identity_change_active_reader_and_inflight_crossseed(
    ) {
        let dir = tempdir().unwrap();
        let dl_root = dir.path().join("downloads");
        let xseed_root = dl_root.join("xseed/inflight-hash");
        let recycle_root = dir.path().join("recycle");
        fs::create_dir_all(&xseed_root).unwrap();
        fs::create_dir_all(&recycle_root).unwrap();

        let inflight_file = xseed_root.join("Show.S01E01.mkv");
        fs::write(&inflight_file, b"inflight-crossseed").unwrap();

        let db = Database::open_in_memory().unwrap();
        db.set_kv(
            "bt.crossseed.v1.inflight-hash",
            &serde_json::json!({
                "stage": "rechecking",
                "hash": "inflight-hash",
                "root": xseed_root,
            }),
        )
        .await
        .unwrap();

        let store = GuardianStore::new(db.clone());
        db.set_kv(
            "bt.crossseed.v1.rejected-hash",
            &serde_json::json!({
                "stage": "Rejected",
                "hash": "rejected-hash",
                "root": dl_root.join("rejected"),
            }),
        )
        .await
        .unwrap();
        let inode_ctx = store.load_protected_inode_context().await.unwrap();
        let scan_ctx = build_protected_inode_context(db.load_protected_inode_raw().await.unwrap());
        assert_eq!(inode_ctx.crossseed_paths, scan_ctx.crossseed_paths);
        assert_eq!(inode_ctx.crossseed_hashes, scan_ctx.crossseed_hashes);
        assert!(scan_ctx.crossseed_paths.contains(&xseed_root));
        assert!(scan_ctx.crossseed_hashes.contains("inflight-hash"));
        assert!(!scan_ctx.crossseed_hashes.contains("rejected-hash"));
        let active = vec![sample_transfer(
            vec![TransferFile {
                index: 0,
                path: dl_root.join("seed.mkv"),
                size_bytes: 10,
                verified_bytes: 10,
                progress: 1.0,
                priority: Default::default(),
            }],
            10,
        )];
        let cfg = GuardianConfig {
            dry_run: false,
            lock_dry_run: false,
            orphan_grace_hours: 0,
            orphan_recycle_dir: Some(recycle_root.clone()),
            ..Default::default()
        };
        let scan = scan_orphans_with_context(
            std::slice::from_ref(&dl_root),
            &active,
            &inode_ctx,
            &cfg,
            &[],
            true,
            Utc::now() + ChronoDuration::hours(2),
        );
        assert!(
            scan.candidates.is_empty(),
            "in-flight cross-seed link tree must never be flagged as orphan: {:?}",
            scan.candidates
        );

        let now = Utc::now();
        let past = now - ChronoDuration::days(1);
        let live_policy = MutationPolicy {
            lock_runtime_mutations: false,
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: true,
        };

        // Create 3 expired staged orphans: (1) active reader held, (2) hardlink appeared, (3) inode swapped.
        let staged_reader = recycle_root.join("orp-reader/r.mkv");
        let staged_hl = recycle_root.join("orp-hl/h.mkv");
        let staged_hl_other = dir.path().join("hardlinked-elsewhere.mkv");
        let staged_swap = recycle_root.join("orp-swap/s.mkv");
        for p in [&staged_reader, &staged_hl, &staged_swap] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"staged-bytes").unwrap();
        }
        fs::hard_link(&staged_hl, &staged_hl_other).unwrap();
        let id_reader = StorageEngine::inspect_file(&staged_reader).unwrap();
        let id_hl = StorageEngine::inspect_file(&staged_hl).unwrap();
        let id_swap = StorageEngine::inspect_file(&staged_swap).unwrap();

        store
            .upsert_orphan_detected_batch(&[
                OrphanRecycleRecord {
                    id: "orp-reader".into(),
                    original_path: dl_root.join("r.mkv"),
                    staged_path: None,
                    dev: id_reader.dev,
                    ino: id_reader.ino,
                    size_bytes: id_reader.size_bytes,
                    nlink_at_scan: 1,
                    state: "detected".into(),
                    first_seen_at: past,
                    staged_at: None,
                    purge_after: None,
                    updated_at: past,
                },
                OrphanRecycleRecord {
                    id: "orp-hl".into(),
                    original_path: dl_root.join("h.mkv"),
                    staged_path: None,
                    dev: id_hl.dev,
                    ino: id_hl.ino,
                    size_bytes: id_hl.size_bytes,
                    nlink_at_scan: 1,
                    state: "detected".into(),
                    first_seen_at: past,
                    staged_at: None,
                    purge_after: None,
                    updated_at: past,
                },
                OrphanRecycleRecord {
                    id: "orp-swap".into(),
                    original_path: dl_root.join("s.mkv"),
                    staged_path: None,
                    dev: id_swap.dev,
                    ino: id_swap.ino.wrapping_add(1),
                    size_bytes: id_swap.size_bytes,
                    nlink_at_scan: 1,
                    state: "detected".into(),
                    first_seen_at: past,
                    staged_at: None,
                    purge_after: None,
                    updated_at: past,
                },
            ])
            .await
            .unwrap();
        store
            .mark_orphan_staged("orp-reader", &staged_reader, past, past)
            .await
            .unwrap();
        store
            .mark_orphan_staged("orp-hl", &staged_hl, past, past)
            .await
            .unwrap();
        store
            .mark_orphan_staged("orp-swap", &staged_swap, past, past)
            .await
            .unwrap();

        let router = TransferRouter::new(ExternalClientsConfig::default());
        let reader_path = staged_reader.clone();
        let mgr = OrphanManager::new(store, router, vec![dl_root])
            .with_active_reader_check(Some(Arc::new(move |p, _, _| p == reader_path.as_path())));
        let report = mgr
            .purge_expired_recycle(&cfg, &live_policy, Some(false))
            .await
            .unwrap();
        assert!(
            report.purged.is_empty(),
            "expected 0 purges, got {:?}",
            report.purged
        );
        assert_eq!(report.skipped.len(), 3, "skipped={:?}", report.skipped);
        assert!(staged_reader.exists());
        assert!(staged_hl.exists());
        assert!(staged_swap.exists());

        // An incomplete protection receipt cannot be treated as an empty tree.
        db.set_kv(
            "bt.crossseed.v1.broken",
            &serde_json::json!({"stage": "linking", "hash": "broken"}),
        )
        .await
        .unwrap();
        assert!(mgr.store.load_protected_inode_context().await.is_err());
        assert!(db.load_protected_inode_raw().await.is_err());
    }

    #[tokio::test]
    async fn orphan_staging_interruption_restores_once_and_purge_remains_disabled() {
        let dir = tempdir().unwrap();
        let dl_root = dir.path().join("downloads");
        let recycle_root = dl_root.join(".RecycleBin/.monarr-orphans");
        fs::create_dir_all(&dl_root).unwrap();

        let f1 = dl_root.join("orphan-one.mkv");
        let f2 = dl_root.join("orphan-two.mkv");
        fs::write(&f1, b"orphan-one-payload").unwrap();
        fs::write(&f2, b"orphan-two-payload").unwrap();
        let id1_before = StorageEngine::inspect_file(&f1).unwrap();
        let meta1_before = fs::symlink_metadata(&f1).unwrap();

        let db = Database::open_in_memory().unwrap();
        let store = GuardianStore::new(db);
        let past = Utc::now() - ChronoDuration::hours(48);
        store
            .upsert_orphan_detected_batch(&[
                OrphanRecycleRecord {
                    id: "orp-int-1".into(),
                    original_path: f1.clone(),
                    staged_path: None,
                    dev: id1_before.dev,
                    ino: id1_before.ino,
                    size_bytes: id1_before.size_bytes,
                    nlink_at_scan: 1,
                    state: "detected".into(),
                    first_seen_at: past,
                    staged_at: None,
                    purge_after: None,
                    updated_at: past,
                },
                OrphanRecycleRecord {
                    id: "orp-int-2".into(),
                    original_path: f2.clone(),
                    staged_path: None,
                    dev: id1_before.dev,
                    ino: StorageEngine::inspect_file(&f2).unwrap().ino,
                    size_bytes: 18,
                    nlink_at_scan: 1,
                    state: "detected".into(),
                    first_seen_at: past,
                    staged_at: None,
                    purge_after: None,
                    updated_at: past,
                },
            ])
            .await
            .unwrap();

        let cfg = GuardianConfig {
            orphan_grace_hours: 0,
            orphan_recycle_dir: Some(recycle_root.clone()),
            ..Default::default()
        };
        let live_policy = MutationPolicy {
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: true,
            ..MutationPolicy::default()
        };
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = OrphanManager::new(store.clone(), router, vec![dl_root.clone()]);
        let active_keep = dl_root.join("active-keep.mkv");
        fs::write(&active_keep, b"active-keep").unwrap();
        let mut active_tr = sample_transfer(
            vec![monarr_core::TransferFile {
                index: 0,
                path: active_keep,
                size_bytes: 11,
                verified_bytes: 11,
                progress: 1.0,
                priority: monarr_core::TransferFilePriority::Normal,
            }],
            11,
        );
        active_tr.info_hash = "active-keep".into();
        let active_transfers = vec![active_tr];

        // Interruption during multi-file staging rolls back staged item #1 cleanly.
        let err = mgr
            .stage_orphans_with_transfers_reviewed(
                &cfg,
                &live_policy,
                &active_transfers,
                true,
                None,
                Some(false),
                None,
                None,
                Some(1),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("interrupted"), "{err}");
        assert_eq!(fs::read(&f1).unwrap(), b"orphan-one-payload");
        assert_eq!(fs::read(&f2).unwrap(), b"orphan-two-payload");
        let id1_after = StorageEngine::inspect_file(&f1).unwrap();
        assert_eq!(
            (id1_after.dev, id1_after.ino, id1_after.nlink),
            (id1_before.dev, id1_before.ino, id1_before.nlink)
        );
        #[cfg(unix)]
        {
            let meta1_after = fs::symlink_metadata(&f1).unwrap();
            assert_eq!(meta1_after.uid(), meta1_before.uid());
            assert_eq!(meta1_after.gid(), meta1_before.gid());
            assert_eq!(meta1_after.mode(), meta1_before.mode());
        }

        // Exact-once idempotent restore from durable receipt JSON.
        let receipt_path = fs::read_dir(recycle_root.join(".receipts"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let r1 = OrphanManager::restore_staged_orphan_from_receipt(&receipt_path).unwrap();
        assert_eq!(r1.state, StagingReceiptState::Restored);
        let r2 = OrphanManager::restore_staged_orphan_from_receipt(&receipt_path).unwrap();
        assert_eq!(r2.state, StagingReceiptState::Restored);

        // Live stage + backdate -> irreversible purge remains disabled even with Some(false).
        let preview = mgr
            .stage_orphans_with_transfers_reviewed(
                &cfg,
                &live_policy,
                &active_transfers,
                true,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        assert!(preview.dry_run);
        assert!(!preview.review_digest.is_empty());

        let staged = mgr
            .stage_orphans_with_transfers_reviewed(
                &cfg,
                &live_policy,
                &active_transfers,
                true,
                None,
                Some(false),
                Some(&preview.review_digest),
                Some(&preview.policy_digest),
                None,
            )
            .await
            .unwrap();
        assert!(!staged.dry_run);
        assert_eq!(staged.staged.len(), 2);
        let past_purge = Utc::now() - ChronoDuration::days(10);
        store
            .mark_orphan_staged("orp-int-1", &staged.staged[0], past_purge, past_purge)
            .await
            .unwrap();
        store
            .mark_orphan_staged("orp-int-2", &staged.staged[1], past_purge, past_purge)
            .await
            .unwrap();
        let purge_rep = mgr
            .purge_expired_recycle(&cfg, &live_policy, Some(false))
            .await
            .unwrap();
        assert!(purge_rep.dry_run);
        assert!(purge_rep.purge_disabled);
        assert!(purge_rep.purged.is_empty());
        assert!(staged.staged[0].exists());
    }

    #[tokio::test]
    async fn w02_orphan_preserves_staged_parents_and_never_recreates_unverified_parent() {
        let dir = tempdir().unwrap();
        let dl_root = dir.path().join("downloads");
        let nested_parent = dl_root.join("Orphan.Release/Sub");
        let recycle_root = dl_root.join(".RecycleBin/.monarr-orphans");
        fs::create_dir_all(&nested_parent).unwrap();

        let orphan_file = nested_parent.join("orphan.mkv");
        fs::write(&orphan_file, b"nested-orphan-bytes").unwrap();
        let id_before = StorageEngine::inspect_file(&orphan_file).unwrap();
        let parent_id_before = StorageEngine::inspect_file(&nested_parent).unwrap();

        let db = Database::open_in_memory().unwrap();
        let store = GuardianStore::new(db);
        let past = Utc::now() - ChronoDuration::hours(48);
        store
            .upsert_orphan_detected_batch(&[OrphanRecycleRecord {
                id: "orp-nested-1".into(),
                original_path: orphan_file.clone(),
                staged_path: None,
                dev: id_before.dev,
                ino: id_before.ino,
                size_bytes: id_before.size_bytes,
                nlink_at_scan: 1,
                state: "detected".into(),
                first_seen_at: past,
                staged_at: None,
                purge_after: None,
                updated_at: past,
            }])
            .await
            .unwrap();

        let cfg = GuardianConfig {
            orphan_grace_hours: 0,
            orphan_recycle_dir: Some(recycle_root.clone()),
            ..Default::default()
        };
        let live_policy = MutationPolicy {
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: true,
            ..MutationPolicy::default()
        };
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = OrphanManager::new(store.clone(), router, vec![dl_root.clone()]);
        let active_keep = dl_root.join("active-keep.mkv");
        fs::write(&active_keep, b"active-keep").unwrap();
        let mut active_tr = sample_transfer(
            vec![monarr_core::TransferFile {
                index: 0,
                path: active_keep,
                size_bytes: 11,
                verified_bytes: 11,
                progress: 1.0,
                priority: monarr_core::TransferFilePriority::Normal,
            }],
            11,
        );
        active_tr.info_hash = "active-keep".into();
        let active_transfers = vec![active_tr];

        let preview = mgr
            .stage_orphans_with_transfers_reviewed(
                &cfg,
                &live_policy,
                &active_transfers,
                true,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let staged = mgr
            .stage_orphans_with_transfers_reviewed(
                &cfg,
                &live_policy,
                &active_transfers,
                true,
                None,
                Some(false),
                Some(&preview.review_digest),
                Some(&preview.policy_digest),
                None,
            )
            .await
            .unwrap();
        assert_eq!(staged.staged.len(), 1);
        assert!(!orphan_file.exists());
        assert!(
            nested_parent.is_dir(),
            "empty parent of staged orphan must stay preserved"
        );
        assert!(
            staged
                .empty_dirs_removed
                .iter()
                .all(|d| d != &nested_parent),
            "empty_dirs_removed must skip staged orphan ancestors: {:?}",
            staged.empty_dirs_removed
        );
        assert_eq!(
            (
                StorageEngine::inspect_file(&nested_parent).unwrap().dev,
                StorageEngine::inspect_file(&nested_parent).unwrap().ino
            ),
            (parent_id_before.dev, parent_id_before.ino)
        );

        // Removing the original parent must fail closed and persist Held without recreating the directory.
        fs::remove_dir_all(dl_root.join("Orphan.Release")).unwrap();
        let receipt_path = fs::read_dir(recycle_root.join(".receipts"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let receipt_err =
            OrphanManager::restore_staged_orphan_from_receipt(&receipt_path).unwrap_err();
        assert!(receipt_err.to_string().contains("held"), "{receipt_err}");
        let held_rec: StagingRestoreReceipt =
            serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
        assert_eq!(held_rec.state, StagingReceiptState::Held);
        assert!(
            !nested_parent.exists(),
            "receipt restore must never recreate missing parent"
        );

        let db_restore_err = mgr
            .restore_orphan("orp-nested-1", &cfg, &live_policy)
            .await
            .unwrap_err();
        assert!(
            db_restore_err.to_string().contains("held"),
            "restore_orphan must fail closed via receipt hold when parent is missing: {db_restore_err}"
        );
        assert!(
            !nested_parent.exists(),
            "restore_orphan must never recreate missing parent"
        );
        let held_after_missing: StagingRestoreReceipt =
            serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
        assert_eq!(held_after_missing.state, StagingReceiptState::Held);
        assert!(Path::new(&held_after_missing.staged_path).exists());

        // Replaced-parent negative control: recreating the original parent directory with a new
        // inode must STILL fail closed via receipt parent_dev/parent_ino check and persist Held,
        // leaving the staged payload untouched.
        fs::create_dir_all(&nested_parent).unwrap();
        let replaced_err = mgr
            .restore_orphan("orp-nested-1", &cfg, &live_policy)
            .await
            .unwrap_err();
        assert!(
            replaced_err.to_string().contains("held"),
            "restore_orphan must reject replaced parent with new inode and persist Held: {replaced_err}"
        );
        let held_after_replaced: StagingRestoreReceipt =
            serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
        assert_eq!(held_after_replaced.state, StagingReceiptState::Held);
        assert!(held_after_replaced.hold_reason.is_some());
        assert!(Path::new(&held_after_replaced.staged_path).exists());
        assert!(!Path::new(&held_after_replaced.original_path).exists());
        assert_eq!(
            mgr.store
                .get_orphan_recycle("orp-nested-1")
                .await
                .unwrap()
                .unwrap()
                .state,
            "staged"
        );
    }

    #[tokio::test]
    async fn auto027_upsert_orphan_preserves_staged_identity_and_resets_restored_first_seen() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let orig = root.join("dup.mkv");
        let recycle = root.join(".recycle");
        std::fs::write(&orig, b"payload-a").unwrap();
        let id_a = StorageEngine::inspect_file(&orig).unwrap();

        let db = Database::open_in_memory().unwrap();
        let store = GuardianStore::new(db);
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = OrphanManager::new(store.clone(), router, vec![root.clone()]);
        let past = Utc::now() - ChronoDuration::hours(48);
        store
            .upsert_orphan_detected_batch(&[OrphanRecycleRecord {
                id: "orp-a".into(),
                original_path: orig.clone(),
                staged_path: None,
                dev: id_a.dev,
                ino: id_a.ino,
                size_bytes: id_a.size_bytes,
                nlink_at_scan: 1,
                state: "detected".into(),
                first_seen_at: past,
                staged_at: None,
                purge_after: None,
                updated_at: past,
            }])
            .await
            .unwrap();

        let cfg = GuardianConfig {
            orphan_grace_hours: 0,
            orphan_recycle_dir: Some(recycle.clone()),
            ..Default::default()
        };
        let live_policy = MutationPolicy {
            lock_runtime_mutations: false,
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: true,
        };
        let mut active = sample_transfer(vec![], 10);
        let dummy = root.join("active.mkv");
        std::fs::write(&dummy, b"0123456789").unwrap();
        active.files.push(TransferFile {
            path: dummy,
            size_bytes: 10,
            progress: 1.0,
            ..Default::default()
        });

        let staged = mgr
            .stage_orphans_with_transfers_to_recycle(
                &cfg,
                &live_policy,
                std::slice::from_ref(&active),
                true,
                Some(&["orp-a".to_string()]),
                Some(false),
            )
            .await
            .unwrap();
        assert_eq!(staged.staged.len(), 1);

        // Recreate a new orphan B at the exact same original path and upsert it.
        std::fs::write(&orig, b"payload-b-longer").unwrap();
        let id_b = StorageEngine::inspect_file(&orig).unwrap();
        assert_ne!(id_a.ino, id_b.ino);
        store
            .upsert_orphan_detected_batch(&[OrphanRecycleRecord {
                id: "orp-b".into(),
                original_path: orig.clone(),
                staged_path: None,
                dev: id_b.dev,
                ino: id_b.ino,
                size_bytes: id_b.size_bytes,
                nlink_at_scan: 2,
                state: "detected".into(),
                first_seen_at: Utc::now(),
                staged_at: None,
                purge_after: None,
                updated_at: Utc::now(),
            }])
            .await
            .unwrap();
        let rec_staged = store.get_orphan_recycle("orp-a").await.unwrap().unwrap();
        assert_eq!(rec_staged.state, "staged");
        assert_eq!(rec_staged.dev, id_a.dev);
        assert_eq!(rec_staged.ino, id_a.ino);
        assert_eq!(rec_staged.size_bytes, id_a.size_bytes);
        assert_eq!(rec_staged.nlink_at_scan, 1);

        // Remove B so A can be restored via receipt; verify restore succeeds using preserved dev/ino.
        std::fs::remove_file(&orig).unwrap();
        let restored = mgr
            .restore_orphan("orp-a", &cfg, &live_policy)
            .await
            .unwrap();
        assert_eq!(restored.state, "restored");

        // Re-detecting a restored orphan resets first_seen_at so 24h grace prevents immediate re-stage.
        let redetect_at = Utc::now();
        store
            .upsert_orphan_detected_batch(&[OrphanRecycleRecord {
                id: "orp-a".into(),
                original_path: orig.clone(),
                staged_path: None,
                dev: id_a.dev,
                ino: id_a.ino,
                size_bytes: id_a.size_bytes,
                nlink_at_scan: 1,
                state: "detected".into(),
                first_seen_at: redetect_at,
                staged_at: None,
                purge_after: None,
                updated_at: redetect_at,
            }])
            .await
            .unwrap();
        let rec_redetected = store.get_orphan_recycle("orp-a").await.unwrap().unwrap();
        assert_eq!(rec_redetected.state, "detected");
        assert!(
            (rec_redetected.first_seen_at - redetect_at)
                .num_seconds()
                .abs()
                < 2
        );

        let grace_cfg = GuardianConfig {
            orphan_grace_hours: 24,
            orphan_recycle_dir: Some(recycle),
            ..Default::default()
        };
        let blocked = mgr
            .stage_orphans_with_transfers_to_recycle(
                &grace_cfg,
                &live_policy,
                std::slice::from_ref(&active),
                true,
                Some(&["orp-a".to_string()]),
                Some(false),
            )
            .await
            .unwrap();
        assert!(blocked.staged.is_empty());
        assert!(orig.exists());
    }

    #[test]
    fn auto033_dry_run_resolves_nonexistent_cross_mount_and_multi_kind_policy() {
        let tmp = tempdir().unwrap();
        let existing_ancestor = tmp.path().canonicalize().unwrap();
        let nonexistent_recycle = existing_ancestor.join("missing/nested/recycle");
        assert!(!nonexistent_recycle.exists());
        assert!(
            !OrphanManager::resolve_stage_same_mount_with(&nonexistent_recycle, 42, |p| {
                if p == existing_ancestor {
                    Some(99)
                } else {
                    None
                }
            },),
            "non-existent cross-mount recycle dir must report stage_same_mount = false"
        );
        assert!(OrphanManager::resolve_stage_same_mount_with(
            &nonexistent_recycle,
            99,
            |p| if p == existing_ancestor {
                Some(99)
            } else {
                None
            },
        ));
        assert_eq!(
            OrphanManager::infer_orphan_media_kind(Path::new("/data/movies/Film.mkv")),
            MediaKind::Movie
        );
        assert_eq!(
            OrphanManager::infer_orphan_media_kind(Path::new("/data/music/Track.flac")),
            MediaKind::Music
        );
        assert_eq!(
            OrphanManager::infer_orphan_media_kind(Path::new("/data/books/Book.epub")),
            MediaKind::Book
        );
    }

    #[tokio::test]
    async fn orphan_ignore_reconcile_lock_split_and_reviewed_purge() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let dl_root = root.join("downloads");
        let recycle_root = dl_root.join(".RecycleBin/.monarr-orphans");
        let internal_dir = dl_root.join(".monarr-recovery-123");
        fs::create_dir_all(&internal_dir).unwrap();
        fs::create_dir_all(&recycle_root).unwrap();

        let ignored_file = dl_root.join("ignore_me.mkv");
        let stale_gone = dl_root.join("vanished.mkv");
        let leftover = internal_dir.join("leftover.mkv");
        let sym_orphan = dl_root.join("sym_target.mkv");
        fs::write(&ignored_file, b"ignored-data").unwrap();
        fs::write(&leftover, b"leftover-data").unwrap();
        fs::write(&sym_orphan, b"sym-data").unwrap();
        #[cfg(unix)]
        let sym_link = {
            let link = dl_root.join("evil_link.mkv");
            std::os::unix::fs::symlink(&sym_orphan, &link).unwrap();
            link
        };

        let db = Database::open_in_memory().unwrap();
        let store = GuardianStore::new(db.clone());
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let receipt_store = monarr_core::ReviewReceiptStore::default();
        let purge_store = monarr_core::ReviewReceiptStore::default();
        let mgr = OrphanManager::new(store.clone(), router, vec![dl_root.clone()])
            .with_review_scope(receipt_store.clone(), "admin")
            .with_purge_review_scope(purge_store.clone(), "admin");

        // 1. Ignore validation rejects traversal, NUL, relative paths, outside root, and symlinks.
        for bad in [
            "",
            "relative/path.mkv",
            "/tmp/../etc/passwd",
            &format!("{}/a\0b.mkv", dl_root.display()),
            &root.join("outside.mkv").to_string_lossy(),
        ] {
            assert!(
                mgr.ignore_orphan_path(bad).await.is_err(),
                "expected ignore rejection for {bad:?}"
            );
        }
        #[cfg(unix)]
        assert!(mgr
            .ignore_orphan_path(&sym_link.to_string_lossy())
            .await
            .is_err());

        // 2. Seed detected rows including vanished + ignored + leftover.
        let now = Utc::now();
        let past = now - ChronoDuration::hours(48);
        let id_ig = StorageEngine::inspect_file(&ignored_file).unwrap();
        let id_left = StorageEngine::inspect_file(&leftover).unwrap();
        store
            .upsert_orphan_detected_batch(&[
                OrphanRecycleRecord {
                    id: orphan_id_for_path(&ignored_file),
                    original_path: ignored_file.clone(),
                    staged_path: None,
                    dev: id_ig.dev,
                    ino: id_ig.ino,
                    size_bytes: id_ig.size_bytes,
                    nlink_at_scan: 1,
                    state: "detected".into(),
                    first_seen_at: past,
                    staged_at: None,
                    purge_after: None,
                    updated_at: past,
                },
                OrphanRecycleRecord {
                    id: "orp-vanished".into(),
                    original_path: stale_gone.clone(),
                    staged_path: None,
                    dev: 1,
                    ino: 999_999,
                    size_bytes: 10,
                    nlink_at_scan: 1,
                    state: "detected".into(),
                    first_seen_at: past,
                    staged_at: None,
                    purge_after: None,
                    updated_at: past,
                },
                OrphanRecycleRecord {
                    id: "orp-leftover".into(),
                    original_path: leftover.clone(),
                    staged_path: None,
                    dev: id_left.dev,
                    ino: id_left.ino,
                    size_bytes: id_left.size_bytes,
                    nlink_at_scan: 1,
                    state: "detected".into(),
                    first_seen_at: past,
                    staged_at: None,
                    purge_after: None,
                    updated_at: past,
                },
            ])
            .await
            .unwrap();

        // Ignore removes matching detected row and persists under KV key.
        let ignored = mgr
            .ignore_orphan_path(&ignored_file.to_string_lossy())
            .await
            .unwrap();
        assert_eq!(ignored, vec![ignored_file.to_string_lossy().to_string()]);
        assert!(db
            .get_kv(crate::store::ORPHAN_IGNORED_PATHS_KEY)
            .await
            .unwrap()
            .is_some());
        assert!(store
            .get_orphan_recycle(&orphan_id_for_path(&ignored_file))
            .await
            .unwrap()
            .is_none());

        // 3. Scan skips ignored path and reconciles vanished detected row.
        let active_keep = dl_root.join("active.mkv");
        fs::write(&active_keep, b"active").unwrap();
        let active = vec![sample_transfer(
            vec![TransferFile {
                index: 0,
                path: active_keep,
                size_bytes: 6,
                progress: 1.0,
                ..Default::default()
            }],
            6,
        )];
        let cfg = GuardianConfig {
            auto_replace_unregistered: true,
            lock_dry_run: false,
            orphan_grace_hours: 0,
            orphan_recycle_dir: Some(recycle_root.clone()),
            ..Default::default()
        };
        let scan = mgr
            .scan_and_record_with_transfers(&cfg, &active, true, &[])
            .await
            .unwrap();
        assert!(!scan.aborted);
        assert!(scan.candidates.iter().all(|c| c.path != ignored_file));
        assert!(store
            .get_orphan_recycle("orp-vanished")
            .await
            .unwrap()
            .is_none());

        // Unignore removes path cleanly.
        let after_un = mgr
            .unignore_orphan_path(&ignored_file.to_string_lossy())
            .await
            .unwrap();
        assert!(after_un.is_empty());

        // 4. Lock split: auto_replace_unregistered=true does NOT lock manual reviewed staging/purge,
        // while lock_dry_run=true and lock_runtime_mutations=true return exact lock names.
        let live_policy = MutationPolicy {
            lock_runtime_mutations: false,
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: true,
        };
        assert!(cfg.background_cleanup_locked());
        assert!(!cfg.manual_reviewed_cleanup_locked());
        assert_eq!(
            OrphanManager::manual_reviewed_lock_reason(&cfg, &live_policy),
            None
        );
        let mut locked_dry = cfg.clone();
        locked_dry.lock_dry_run = true;
        assert_eq!(
            OrphanManager::manual_reviewed_lock_reason(&locked_dry, &live_policy),
            Some("lock_dry_run")
        );
        let lock_err = mgr
            .purge_staged_orphans_reviewed(
                &locked_dry,
                &live_policy,
                None,
                false,
                "admin",
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(lock_err.to_string().contains("lock_dry_run"), "{lock_err}");
        let mut locked_rt = live_policy.clone();
        locked_rt.lock_runtime_mutations = true;
        assert_eq!(
            OrphanManager::manual_reviewed_lock_reason(&cfg, &locked_rt),
            Some("lock_runtime_mutations")
        );

        // Stage leftover using manual reviewed flow while auto_replace_unregistered=true!
        let stage_ids = vec!["orp-leftover".to_string()];
        let stage_preview = mgr
            .stage_orphans_with_transfers_reviewed(
                &cfg,
                &live_policy,
                &active,
                true,
                Some(&stage_ids),
                Some(true),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let staged = mgr
            .stage_orphans_with_transfers_reviewed(
                &cfg,
                &live_policy,
                &active,
                true,
                Some(&stage_ids),
                Some(false),
                Some(&stage_preview.review_digest),
                Some(&stage_preview.policy_digest),
                None,
            )
            .await
            .unwrap();
        assert_eq!(staged.staged.len(), 1);
        let staged_file = staged.staged[0].clone();
        assert!(staged_file.exists());
        assert!(internal_dir.is_dir());

        // 5. Background purge remains hard-disabled.
        let bg_purge = mgr
            .purge_expired_recycle(&cfg, &live_policy, Some(false))
            .await
            .unwrap();
        assert!(bg_purge.purge_disabled);
        assert!(bg_purge.purged.is_empty());
        assert!(staged_file.exists());

        // 6. Reviewed purge rejects missing/mismatched digests and wrong principal.
        let p_preview = mgr
            .purge_staged_orphans_reviewed(
                &cfg,
                &live_policy,
                Some(&stage_ids),
                true,
                "admin",
                None,
                None,
            )
            .await
            .unwrap();
        assert!(p_preview.dry_run);
        assert_eq!(p_preview.total_bytes, id_left.size_bytes);
        assert_eq!(p_preview.files.len(), 1);
        assert!(!p_preview.review_digest.is_empty());
        assert!(!p_preview.policy_digest.is_empty());

        for (principal, rd, pd) in [
            ("admin", None, Some(p_preview.policy_digest.as_str())),
            (
                "admin",
                Some("wrong"),
                Some(p_preview.policy_digest.as_str()),
            ),
            (
                "admin",
                Some(p_preview.review_digest.as_str()),
                Some("wrong"),
            ),
            (
                "other",
                Some(p_preview.review_digest.as_str()),
                Some(p_preview.policy_digest.as_str()),
            ),
        ] {
            let mgr_p = OrphanManager::new(
                store.clone(),
                TransferRouter::new(ExternalClientsConfig::default()),
                vec![dl_root.clone()],
            )
            .with_purge_review_scope(purge_store.clone(), principal);
            assert!(
                mgr_p
                    .purge_staged_orphans_reviewed(
                        &cfg,
                        &live_policy,
                        Some(&stage_ids),
                        false,
                        principal,
                        rd,
                        pd,
                    )
                    .await
                    .is_err(),
                "expected purge rejection for principal={principal} rd={rd:?} pd={pd:?}"
            );
        }

        // Mismatched policy_digest burns the single-use review_digest, so re-preview before applying.
        let p_preview2 = mgr
            .purge_staged_orphans_reviewed(
                &cfg,
                &live_policy,
                Some(&stage_ids),
                true,
                "admin",
                None,
                None,
            )
            .await
            .unwrap();
        // Valid reviewed purge unlinks staged file + receipt JSON + empty .monarr-recovery-* dir + marks purged.
        let purged = mgr
            .purge_staged_orphans_reviewed(
                &cfg,
                &live_policy,
                Some(&stage_ids),
                false,
                "admin",
                Some(&p_preview2.review_digest),
                Some(&p_preview2.policy_digest),
            )
            .await
            .unwrap();
        assert!(!purged.dry_run);
        assert_eq!(purged.purged, vec![staged_file.clone()]);
        assert!(!staged_file.exists());
        assert!(
            !internal_dir.exists(),
            "empty .monarr-recovery-* dir should be removed after purge"
        );
        assert_eq!(
            store
                .get_orphan_recycle("orp-leftover")
                .await
                .unwrap()
                .unwrap()
                .state,
            "purged"
        );
        assert_eq!(
            fs::read_dir(recycle_root.join(".receipts"))
                .unwrap()
                .count(),
            0
        );

        // Symlinked staged file is rejected fail-closed!
        #[cfg(unix)]
        {
            let sym_staged_dir = recycle_root.join("orp-sym");
            fs::create_dir_all(&sym_staged_dir).unwrap();
            let sym_staged = sym_staged_dir.join("evil.mkv");
            std::os::unix::fs::symlink(&sym_orphan, &sym_staged).unwrap();
            store
                .upsert_orphan_detected_batch(&[OrphanRecycleRecord {
                    id: "orp-sym".into(),
                    original_path: dl_root.join("evil.mkv"),
                    staged_path: None,
                    dev: 1,
                    ino: 123,
                    size_bytes: 8,
                    nlink_at_scan: 1,
                    state: "detected".into(),
                    first_seen_at: past,
                    staged_at: None,
                    purge_after: None,
                    updated_at: past,
                }])
                .await
                .unwrap();
            store
                .mark_orphan_staged("orp-sym", &sym_staged, past, past)
                .await
                .unwrap();
            let sym_rep = mgr
                .purge_staged_orphans_reviewed(
                    &cfg,
                    &live_policy,
                    Some(&["orp-sym".to_string()]),
                    true,
                    "admin",
                    None,
                    None,
                )
                .await
                .unwrap();
            assert!(sym_rep.files.is_empty());
            assert_eq!(sym_rep.skipped.len(), 1);
            assert!(sym_orphan.exists());
        }
    }
}
