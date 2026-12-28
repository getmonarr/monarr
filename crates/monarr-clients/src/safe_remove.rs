//! Removal needs a complete inventory. The dashboard deliberately tolerates
//! unavailable backends and stale snapshots, so it cannot supply this data.
use super::TransferRouter;
use chrono::{DateTime, Utc};
use monarr_core::{
    normalize_principal, ActiveReaderEvidence, BatchReviewReceipt, DeletePolicy, MonarrError,
    ObservedFileIdentity, ObservedMountInfo, RemovalApplyAuth, RemovalFileOutcome,
    RemovalHoldRecord, RemovalTargetOutcome, Result, ReviewScopeKind, SafetyDecision,
    SafetyEvidenceFacts, SiblingObservation, StagingReceiptState, StagingRestoreReceipt,
    TransferBackend, TransferBackendKind, TransferFilePriority, TransferInfo, TransferState,
};
use monarr_storage::{FileIdentity, StorageEngine};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::warn;

const FLEET_SNAPSHOT_TTL: Duration = Duration::from_secs(15);
const FLEET_FINGERPRINT_TTL: Duration = Duration::from_secs(2);

/// Actionable fleet-level blocker preventing safe standalone file deletion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FleetPayloadBlocker {
    pub code: &'static str,
    pub instance_id: String,
    pub torrent_name: String,
    pub info_hash: String,
    pub state: String,
    pub path: Option<String>,
    pub message: String,
}

/// Structured outcome explaining why payload absence verification failed.
#[derive(Debug)]
pub enum PayloadCheckFailure {
    FleetBlocker(Box<FleetPayloadBlocker>),
    InUse {
        instance_id: String,
        torrent_name: String,
        info_hash: String,
        message: String,
    },
    TargetDrifted(String),
    Other(MonarrError),
}

impl PayloadCheckFailure {
    pub fn into_monarr_error(self) -> MonarrError {
        match self {
            Self::FleetBlocker(b) => MonarrError::Policy(b.message),
            Self::InUse { message, .. } | Self::TargetDrifted(message) => {
                MonarrError::Policy(message)
            }
            Self::Other(err) => err,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TransferFingerprint {
    instance_id: String,
    id: String,
    info_hash: String,
    info_hash_v2: Option<String>,
    state: String,
    client_state: Option<String>,
    has_metadata: Option<bool>,
    save_path: PathBuf,
    download_path: Option<PathBuf>,
    total_bytes: u64,
    progress_complete: bool,
    completed_at: Option<DateTime<Utc>>,
    added_at: DateTime<Utc>,
}

impl TransferFingerprint {
    fn from_info(info: &TransferInfo) -> Self {
        Self {
            instance_id: info.instance_id.to_ascii_lowercase(),
            id: info.id.clone(),
            info_hash: info.info_hash.trim().to_ascii_lowercase(),
            info_hash_v2: info
                .info_hash_v2
                .as_ref()
                .map(|s| s.trim().to_ascii_lowercase()),
            state: format!("{:?}", info.state),
            client_state: info.client_state.clone(),
            has_metadata: info.has_metadata,
            save_path: info.save_path.clone(),
            download_path: info.download_path.clone(),
            total_bytes: info.total_bytes,
            progress_complete: info.progress >= 1.0,
            completed_at: info.completed_at,
            added_at: info.added_at,
        }
    }
}

#[derive(Clone, Debug)]
struct TorrentMeta {
    instance_id: String,
    name: String,
    info_hash: String,
    state: String,
    backend_kind: TransferBackendKind,
}

impl TorrentMeta {
    fn from_info(info: &TransferInfo) -> Self {
        Self {
            instance_id: info.instance_id.clone(),
            name: monarr_core::redact_embedded_urls(&info.name),
            info_hash: info.info_hash.clone(),
            state: info
                .client_state
                .clone()
                .unwrap_or_else(|| format!("{:?}", info.state)),
            backend_kind: info.backend,
        }
    }
}

#[derive(Clone, Debug)]
struct IndexedTorrentFile {
    meta: TorrentMeta,
    places: Vec<PathBuf>,
    size_bytes: u64,
}

#[derive(Clone, Debug)]
struct MissingSafeEntry {
    meta: TorrentMeta,
    save_root: PathBuf,
    dl_root: Option<PathBuf>,
    path: PathBuf,
}

/// Cached, fingerprint-validated fleet inventory snapshot for fast batch cleanup.
pub struct FleetPayloadSnapshot {
    backend_ptrs: Vec<Arc<dyn TransferBackend>>,
    captured_at: Instant,
    last_fingerprint_check: Instant,
    fingerprint: Vec<TransferFingerprint>,
    active_hashes: HashSet<String>,
    active_ids: HashSet<String>,
    active_paths: HashMap<PathBuf, TorrentMeta>,
    active_inodes: HashMap<(u64, u64), TorrentMeta>,
    files_by_size: HashMap<u64, Vec<usize>>,
    files_by_name: HashMap<std::ffi::OsString, Vec<usize>>,
    dynamic_files: Vec<usize>,
    indexed_files: Vec<IndexedTorrentFile>,
    missing_safe: Vec<MissingSafeEntry>,
    invalid_released_reason: Option<String>,
    blocker: Option<FleetPayloadBlocker>,
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .map(monarr_core::redact_embedded_urls)
        .unwrap_or_else(|| monarr_core::redact_embedded_urls(&path.to_string_lossy()))
}

fn make_blocker(
    code: &'static str,
    meta: &TorrentMeta,
    path: Option<&Path>,
    message: String,
) -> FleetPayloadBlocker {
    FleetPayloadBlocker {
        code,
        instance_id: meta.instance_id.clone(),
        torrent_name: meta.name.clone(),
        info_hash: meta.info_hash.clone(),
        state: meta.state.clone(),
        path: path.map(file_label),
        message: monarr_core::redact_embedded_urls(&message),
    }
}

fn in_use_failure(meta: &TorrentMeta, path: &Path) -> PayloadCheckFailure {
    let fname = file_label(path);
    PayloadCheckFailure::InUse {
        instance_id: meta.instance_id.clone(),
        torrent_name: meta.name.clone(),
        info_hash: meta.info_hash.clone(),
        message: monarr_core::redact_embedded_urls(&format!(
            "File '{fname}' shares data with active torrent '{}' on '{}'.",
            meta.name, meta.instance_id
        )),
    }
}

fn is_unfetched_magnet(info: &TransferInfo) -> bool {
    info.backend != TransferBackendKind::Usenet
        && info.has_metadata == Some(false)
        && info.completed_at.is_none()
        && info.seed_time_secs == 0
        && info.progress == 0.0
        && info.total_bytes == 0
        && !matches!(
            info.state,
            TransferState::Seeding | TransferState::Completed
        )
}

fn is_normalized_path(path: &Path) -> bool {
    path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
}

fn valid_v1_hash(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()) && s.bytes().any(|b| b != b'0')
}

fn check_local_target_state(
    expected: &FileIdentity,
    current: &Path,
    original: &Path,
) -> std::result::Result<(), PayloadCheckFailure> {
    let fname = file_label(current);
    if expected.dev == 0 || expected.ino == 0 || expected.size_bytes == 0 {
        return Err(PayloadCheckFailure::TargetDrifted(format!(
            "Target file '{fname}' has incomplete identity metadata."
        )));
    }
    let canon = current.canonicalize().map_err(|e| {
        PayloadCheckFailure::TargetDrifted(format!(
            "Target file '{fname}' could not be resolved: {e}."
        ))
    })?;
    if canon != *current {
        return Err(PayloadCheckFailure::TargetDrifted(format!(
            "Target file '{fname}' path contains a symlink or changed location."
        )));
    }
    let meta = std::fs::symlink_metadata(current).map_err(|e| {
        PayloadCheckFailure::TargetDrifted(format!("Target file '{fname}' is missing: {e}."))
    })?;
    if !meta.is_file() {
        return Err(PayloadCheckFailure::TargetDrifted(format!(
            "Target file '{fname}' is no longer a regular file."
        )));
    }
    let obs = StorageEngine::inspect_file(current).map_err(|e| {
        PayloadCheckFailure::TargetDrifted(format!("Target file '{fname}' could not be read: {e}."))
    })?;
    if obs != *expected {
        return Err(PayloadCheckFailure::TargetDrifted(format!(
            "Target file '{fname}' changed on disk after it was reviewed."
        )));
    }
    if current != original {
        let parent = original.parent().ok_or_else(|| {
            PayloadCheckFailure::TargetDrifted(format!(
                "Original path '{fname}' has no parent directory."
            ))
        })?;
        let parent_canon = parent.canonicalize().map_err(|e| {
            PayloadCheckFailure::TargetDrifted(format!(
                "Original parent for '{fname}' could not be resolved: {e}."
            ))
        })?;
        if parent_canon != parent
            || current.parent() != Some(parent.join(".monarr-recycle").as_path())
            || !matches!(std::fs::symlink_metadata(original), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(PayloadCheckFailure::TargetDrifted(format!(
                "Staged recovery layout for '{fname}' changed unexpectedly."
            )));
        }
    }
    Ok(())
}

/// Checks whether a missing file sits beneath a real, symlink-free, accessible
/// root directory on a consistent device (`st_dev` matching `local_root`), so
/// mount loss or symlink escapes always fail closed while allowing `/downloads`
/// and `/media` to live on separate ZFS datasets.
#[cfg(unix)]
fn missing_file_under_safe_root(
    backend: &dyn TransferBackend,
    remote_root: &Path,
    path: &Path,
    local: Option<&(PathBuf, PathBuf)>,
) -> bool {
    use rustix::fs::{fstat, openat, Mode, OFlags, CWD};
    use rustix::io::Errno;
    let Ok(raw_local_root) = local_path(backend, remote_root) else {
        return false;
    };
    let local_root: PathBuf = raw_local_root.components().collect();
    if !local_root.is_absolute()
        || !path.is_absolute()
        || !is_normalized_path(path)
        || !path.starts_with(&local_root)
        || path == local_root
    {
        return false;
    }
    if let Some((cur, orig)) = local {
        if cur.starts_with(&local_root) || orig.starts_with(&local_root) {
            return false;
        }
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let Ok(mut dir) = openat(CWD, "/", flags, Mode::empty()) else {
        return false;
    };
    for part in local_root.components().skip(1) {
        let std::path::Component::Normal(name) = part else {
            return false;
        };
        let Ok(next) = openat(&dir, name, flags, Mode::empty()) else {
            return false;
        };
        dir = next;
    }
    #[allow(clippy::unnecessary_cast)]
    let Ok(root_stat) = fstat(&dir) else {
        return false;
    };
    #[allow(clippy::unnecessary_cast)]
    let root_dev = root_stat.st_dev as u64;
    let Ok(relative) = path.strip_prefix(&local_root) else {
        return false;
    };
    for part in relative.components() {
        let std::path::Component::Normal(name) = part else {
            return false;
        };
        #[allow(clippy::unnecessary_cast)]
        if !matches!(fstat(&dir), Ok(s) if s.st_dev as u64 == root_dev) {
            return false;
        }
        match openat(&dir, name, flags, Mode::empty()) {
            Ok(next) => dir = next,
            Err(Errno::NOENT) => return true,
            Err(_) => return false,
        }
    }
    false
}

#[cfg(not(unix))]
fn missing_file_under_safe_root(
    _backend: &dyn TransferBackend,
    _remote_root: &Path,
    _path: &Path,
    _local: Option<&(PathBuf, PathBuf)>,
) -> bool {
    false
}

static RECEIPT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Serialize)]
pub struct RemovalReport {
    pub ok: bool,
    pub dry_run: bool,
    pub delete_policy: DeletePolicy,
    pub affected_transfers: usize,
    pub hashes: Vec<String>,
    pub total_files_inspected: usize,
    pub unshared_files_to_delete: usize,
    pub deleted_files: usize,
    pub hardlinks_preserved: usize,
    pub crossseed_siblings_preserved: usize,
    pub missing_or_skipped: usize,
    pub review_digest: String,
    pub policy_digest: String,
    pub reviewed_at: String,
    pub decisions: Vec<SafetyDecision>,
    pub target_results: Vec<RemovalTargetOutcome>,
    pub file_results: Vec<RemovalFileOutcome>,
    pub holds: Vec<RemovalHoldRecord>,
    pub staging_receipts: Vec<StagingRestoreReceipt>,
    /// Internal handoff to Guardian quarantine, never part of an API response.
    #[serde(skip)]
    pub verified_files: Vec<(PathBuf, (u64, u64))>,
}

/// The router stages files locally *after* verifying the swarm and confirming
/// detach. A direct client purge would skip those checks and be irreversible.
pub(super) fn require_detach_only(policy: DeletePolicy) -> Result<()> {
    if policy == DeletePolicy::ForceDelete {
        return Err(MonarrError::Policy(
            "File removal requires a reviewed transfer removal and a live seeder check.".into(),
        ));
    }
    Ok(())
}

struct ScopedTransfer {
    backend: Arc<dyn TransferBackend>,
    info: TransferInfo,
}

impl ScopedTransfer {
    /// A reviewed detach of an incomplete queue entry leaves the payload alone.
    /// A completed seed can be retired by a subsequent Guardian step even when
    /// the immediate client command is torrent-only. Check it here too.
    async fn seed_routes(&self, policy: DeletePolicy) -> Result<Vec<String>> {
        let row = &self.info;
        let is_incomplete_non_seeder = row.progress.is_finite()
            && (0.0..0.9999).contains(&row.progress)
            && row.completed_at.is_none()
            && row.seed_time_secs == 0
            && !matches!(
                row.state,
                monarr_core::TransferState::Seeding | monarr_core::TransferState::Completed
            );
        if row.backend == monarr_core::TransferBackendKind::Usenet
            || (matches!(
                policy,
                DeletePolicy::TorrentOnly | DeletePolicy::SafeHardlink
            ) && is_incomplete_non_seeder)
        {
            return Ok(Vec::new());
        }
        let detail = self.backend.inspect_transfer(&row.info_hash).await?;
        let fresh = &detail.info;
        if fresh.backend != row.backend
            || !fresh.instance_id.eq_ignore_ascii_case(&row.instance_id)
            || !fresh.info_hash.eq_ignore_ascii_case(&row.info_hash)
            || fresh.id != row.id
            || fresh.added_at != row.added_at
            || fresh.is_private != row.is_private
            || fresh.tracker_domain != row.tracker_domain
            || fresh.save_path != row.save_path
            || fresh.total_bytes != row.total_bytes
            || row
                .info_hash_v2
                .as_ref()
                .is_some_and(|h| fresh.info_hash_v2.as_ref() != Some(h))
        {
            return Err(MonarrError::Policy(
                "Transfer changed during seeder check. Review again.".into(),
            ));
        }
        detail.verified_seed_routes().ok_or_else(|| MonarrError::Policy(format!(
            "Removal held. Each tracker must confirm at least {} other seeders. Missing or failed tracker counts are protected.",
            monarr_core::MIN_OTHER_SEEDERS
        )))
    }
}

fn local_path(backend: &dyn TransferBackend, remote: &Path) -> Result<PathBuf> {
    let path = backend.translate_remote_to_local(remote)?;
    if !path.is_absolute()
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(MonarrError::Policy(format!(
            "invalid download path on '{}': '{}'",
            backend.instance_id(),
            path.display()
        )));
    }
    Ok(path)
}

/// Where the client may keep a file now. Until the torrent completes, that can be
/// its separate download folder, and the file can carry the client's own suffix.
/// Finds existing sibling `.!qB` / `.part` files strictly confined under validated
/// save/download roots with symlink refusal at every component under the root.
fn confined_partial_candidates(
    save_root: &Path,
    dl_root: Option<&Path>,
    remote_save_path: &Path,
    remote_file_path: &Path,
    local_file_path: &Path,
    expected_dev: Option<u64>,
) -> Vec<(PathBuf, PathBuf, PathBuf)> {
    let mut base_pairs: Vec<(PathBuf, PathBuf)> =
        vec![(save_root.to_path_buf(), local_file_path.to_path_buf())];
    if let (Some(dr), Ok(rel)) = (dl_root, remote_file_path.strip_prefix(remote_save_path)) {
        if dr.is_absolute() && !rel.as_os_str().is_empty() {
            base_pairs.push((dr.to_path_buf(), dr.join(rel)));
        }
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (cand_root, base) in base_pairs {
        if !cand_root.is_absolute() || check_dir_nofollow(&cand_root).is_err() {
            continue;
        }
        let Ok(canon_root) = std::fs::canonicalize(&cand_root) else {
            continue;
        };
        for suffix in [".!qB", ".part"] {
            let mut os = base.clone().into_os_string();
            os.push(suffix);
            let cand = PathBuf::from(os);
            if !cand.starts_with(&cand_root) || cand == cand_root {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&cand) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let Some(parent) = cand.parent() else {
                continue;
            };
            if verify_no_symlink_components_under_root(&cand_root, parent).is_err() {
                continue;
            }
            let Ok(canon_parent) = std::fs::canonicalize(parent) else {
                continue;
            };
            if !canon_parent.starts_with(&canon_root) {
                continue;
            }
            let Some(fname) = cand.file_name() else {
                continue;
            };
            let canon_cand = canon_parent.join(fname);
            if let Some(mdev) = expected_dev {
                if let Ok(id) = StorageEngine::inspect_file(&cand) {
                    if id.dev != mdev {
                        continue;
                    }
                } else {
                    continue;
                }
            }
            if seen.insert(canon_cand.clone()) {
                out.push((cand_root.clone(), cand, canon_cand));
            }
        }
    }
    out
}

fn payload_locations(
    transfer: &ScopedTransfer,
    file: &monarr_core::TransferFile,
    path: &Path,
) -> Vec<PathBuf> {
    let row = &transfer.info;
    let mut places = vec![path.to_path_buf()];
    if row.progress >= 1.0 {
        return places;
    }
    if let (Some(dir), Ok(relative)) = (&row.download_path, file.path.strip_prefix(&row.save_path))
    {
        places.extend(local_path(transfer.backend.as_ref(), &dir.join(relative)).ok());
    }
    for place in places.clone() {
        for suffix in [".!qB", ".part"] {
            let mut name = place.clone().into_os_string();
            name.push(suffix);
            places.push(name.into());
        }
    }
    places
}

/// BitTorrent clients list planned file names before creating their directories.
/// ENOENT is meaningful only *beneath* an accessible, disjoint, symlink-free
/// download root (and optional separate `download_path`) with consistent `st_dev`.
/// Never follow symlinks, including dangling ones.
#[cfg(unix)]
fn missing_planned_file(
    transfer: &ScopedTransfer,
    file: &monarr_core::TransferFile,
    path: &Path,
    local: Option<&(PathBuf, PathBuf)>,
) -> bool {
    let row = &transfer.info;
    let state_ok = match row.backend {
        TransferBackendKind::Qbittorrent => matches!(
            (row.state, row.client_state.as_deref()),
            (TransferState::Queued, Some("queuedDL"))
                | (
                    TransferState::Downloading,
                    Some(
                        "stalledDL"
                            | "downloading"
                            | "forcedDL"
                            | "allocating"
                            | "checkingDL"
                            | "metaDL"
                    )
                )
                | (TransferState::Paused, Some("pausedDL" | "stoppedDL"))
        ),
        TransferBackendKind::Transmission => matches!(
            row.state,
            TransferState::Queued | TransferState::Downloading | TransferState::Paused
        ),
        TransferBackendKind::Usenet | TransferBackendKind::MonarrSwarm => false,
    };
    if transfer.backend.kind() != row.backend
        || !state_ok
        || row.completed_at.is_some()
        || row.seed_time_secs != 0
        || row.super_seeding == Some(true)
        || row.has_metadata == Some(false)
        || !(0.0..1.0).contains(&row.progress)
        || row
            .amount_left
            .is_none_or(|left| left == 0 || left > row.total_bytes)
        || file.size_bytes == 0
        || file.progress != 0.0
        || file.verified_bytes != 0
        || !is_normalized_path(&file.path)
        || !is_normalized_path(path)
    {
        return false;
    }
    if !missing_file_under_safe_root(transfer.backend.as_ref(), &row.save_path, path, local) {
        return false;
    }
    if let Some(dl_remote) = &row.download_path {
        let Ok(rel) = file.path.strip_prefix(&row.save_path) else {
            return false;
        };
        let Ok(dl_local) = local_path(transfer.backend.as_ref(), &dl_remote.join(rel)) else {
            return false;
        };
        if !missing_file_under_safe_root(transfer.backend.as_ref(), dl_remote, &dl_local, local) {
            return false;
        }
    }
    true
}

#[cfg(not(unix))]
fn missing_planned_file(
    _transfer: &ScopedTransfer,
    _file: &monarr_core::TransferFile,
    _path: &Path,
    _local: Option<&(PathBuf, PathBuf)>,
) -> bool {
    false
}

type MountAndIds = (u64, Option<u32>, Option<u32>, Option<u32>);
type QueuedFile = (
    PathBuf,
    PathBuf,
    FileIdentity,
    Option<u32>,
    Option<u32>,
    Option<u32>,
);
type ActiveReaderCheck = Arc<dyn Fn(&Path, u64, u64) -> bool + Send + Sync>;

fn stat_mount_and_ids(path: &Path) -> Option<MountAndIds> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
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

fn ensure_private_dir(path: &Path) -> Result<()> {
    // Walk existing components to reject symlinks before creating or chmod'ing.
    let mut cur = PathBuf::new();
    for comp in path.components() {
        cur.push(comp.as_os_str());
        if matches!(
            comp,
            std::path::Component::Prefix(_)
                | std::path::Component::RootDir
                | std::path::Component::CurDir
        ) {
            continue;
        }
        if matches!(comp, std::path::Component::ParentDir) {
            return Err(MonarrError::Policy(format!(
                "refusing parent-dir traversal in private directory '{}'",
                path.display()
            )));
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    #[cfg(target_os = "macos")]
                    let is_os_root_alias = matches!(
                        (cur.as_os_str().as_encoded_bytes(), std::fs::canonicalize(&cur).ok()),
                        (b"/var", Some(canon)) if canon == Path::new("/private/var")
                    ) || matches!(
                        (cur.as_os_str().as_encoded_bytes(), std::fs::canonicalize(&cur).ok()),
                        (b"/tmp", Some(canon)) if canon == Path::new("/private/tmp")
                    );
                    #[cfg(not(target_os = "macos"))]
                    let is_os_root_alias = false;
                    if !is_os_root_alias {
                        return Err(MonarrError::Policy(format!(
                            "refusing symlink in private directory path '{}'",
                            cur.display()
                        )));
                    }
                } else if !meta.is_dir() {
                    return Err(MonarrError::Policy(format!(
                        "expected directory at '{}'",
                        cur.display()
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    std::fs::DirBuilder::new().mode(0o700).create(&cur)?;
                }
                #[cfg(not(unix))]
                {
                    std::fs::create_dir(&cur)?;
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    check_dir_nofollow(path).map_err(MonarrError::Policy)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn ensure_private_dir_under_root(root: &Path, target: &Path) -> Result<PathBuf> {
    check_dir_nofollow(root).map_err(MonarrError::Policy)?;
    let canon_root = std::fs::canonicalize(root)?;
    let rel = target.strip_prefix(root).map_err(|_| {
        MonarrError::Policy(format!(
            "private directory '{}' is outside root '{}'",
            target.display(),
            root.display()
        ))
    })?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(part) => {
                cur.push(part);
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() || !meta.is_dir() {
                            return Err(MonarrError::Policy(format!(
                                "refusing symlink or non-directory '{}'",
                                cur.display()
                            )));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::DirBuilderExt;
                            std::fs::DirBuilder::new().mode(0o700).create(&cur)?;
                        }
                        #[cfg(not(unix))]
                        {
                            std::fs::create_dir(&cur)?;
                        }
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            _ => {
                return Err(MonarrError::Policy(format!(
                    "unsafe path component in '{}' under root '{}'",
                    target.display(),
                    root.display()
                )));
            }
        }
    }
    check_dir_nofollow(target).map_err(MonarrError::Policy)?;
    let canon_target = std::fs::canonicalize(target)?;
    if !canon_target.starts_with(&canon_root) {
        return Err(MonarrError::Policy(format!(
            "canonical directory '{}' escaped root '{}'",
            canon_target.display(),
            canon_root.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&canon_target, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(canon_target)
}

pub fn write_staging_receipt_atomic(path: &Path, receipt: &StagingRestoreReceipt) -> Result<()> {
    use ring::rand::{SecureRandom, SystemRandom};
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| MonarrError::Storage("receipt path missing parent".into()))?;
    ensure_private_dir(parent)?;
    let mut rand_bytes = [0u8; 8];
    SystemRandom::new().fill(&mut rand_bytes).map_err(|_| {
        MonarrError::Internal("CSPRNG failure generating staging receipt temp name".into())
    })?;
    let tmp = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("receipt"),
        std::process::id(),
        hex::encode(rand_bytes)
    ));
    let bytes = serde_json::to_vec_pretty(receipt)
        .map_err(|e| MonarrError::Internal(format!("serialize staging receipt: {e}")))?;
    let write_res: Result<()> = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res?;
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Returns true iff `raw` is a clean basename identifier without traversal or `.json` suffix.
pub fn is_valid_staging_receipt_id(raw: &str) -> bool {
    monarr_core::is_valid_staging_receipt_id(raw)
}

#[allow(clippy::type_complexity)]
fn check_dir_nofollow(
    path: &Path,
) -> std::result::Result<(u64, u64, Option<u32>, Option<u32>, Option<u32>), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("cannot stat '{}': {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "symlink directory not permitted: '{}'",
            path.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!("expected directory at '{}'", path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok((
            meta.dev(),
            meta.ino(),
            Some(meta.uid()),
            Some(meta.gid()),
            Some(meta.mode()),
        ))
    }
    #[cfg(not(unix))]
    {
        Ok((0, 0, None, None, None))
    }
}

fn verify_no_symlink_components_under_root(
    root: &Path,
    target_dir: &Path,
) -> std::result::Result<(), String> {
    let _ = check_dir_nofollow(root)?;
    let rel = target_dir.strip_prefix(root).map_err(|_| {
        format!(
            "target directory '{}' is outside mount root '{}'",
            target_dir.display(),
            root.display()
        )
    })?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(part) => {
                cur.push(part);
                let _ = check_dir_nofollow(&cur)?;
            }
            _ => {
                return Err(format!(
                    "unsafe path component under mount '{}'",
                    root.display()
                ))
            }
        }
    }
    Ok(())
}

type NoFollowFileObs = (FileIdentity, Option<u32>, Option<u32>, Option<u32>);

fn file_identity_from_meta(meta: &std::fs::Metadata) -> FileIdentity {
    let modified_at = meta
        .modified()
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(|_| DateTime::<Utc>::from(std::time::UNIX_EPOCH));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            nlink: meta.nlink(),
            size_bytes: meta.len(),
            modified_at,
        }
    }
    #[cfg(not(unix))]
    {
        FileIdentity {
            dev: 0,
            ino: 0,
            nlink: 1,
            size_bytes: meta.len(),
            modified_at,
        }
    }
}

fn inspect_file_nofollow(path: &Path) -> std::result::Result<Option<NoFollowFileObs>, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("failed to stat '{}': {e}", path.display())),
    };
    if meta.file_type().is_symlink() {
        return Err(format!("unexpected symlink at '{}'", path.display()));
    }
    if !meta.is_file() {
        return Err(format!("expected regular file at '{}'", path.display()));
    }
    let id = file_identity_from_meta(&meta);
    #[cfg(unix)]
    let (uid, gid, mode) = {
        use std::os::unix::fs::MetadataExt;
        (Some(meta.uid()), Some(meta.gid()), Some(meta.mode()))
    };
    #[cfg(not(unix))]
    let (uid, gid, mode) = (None, None, None);
    Ok(Some((id, uid, gid, mode)))
}

/// Computes SHA-256 over a verified non-symlink file after confirming identity matches `expected`.
pub fn compute_verified_file_sha256(path: &Path, expected: &FileIdentity) -> Result<String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let mut file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(MonarrError::Storage(format!(
            "cannot hash non-regular file '{}'",
            path.display()
        )));
    }
    let obs = file_identity_from_meta(&meta);
    if obs.dev != expected.dev
        || obs.ino != expected.ino
        || obs.nlink != expected.nlink
        || obs.size_bytes != expected.size_bytes
    {
        return Err(MonarrError::Storage(format!(
            "file identity drifted while computing sha256 for '{}'",
            path.display()
        )));
    }
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    if total != expected.size_bytes {
        return Err(MonarrError::Storage(format!(
            "file size drifted while hashing '{}'",
            path.display()
        )));
    }
    Ok(hex::encode(ctx.finish().as_ref()))
}

/// Captures canonical source/dest paths, stage-time parent identity/permissions, mount root, and SHA-256
/// before writing the durable `Pending` receipt.
#[allow(clippy::too_many_arguments)]
pub fn prepare_pending_staging_receipt(
    receipt_id: String,
    operation: &str,
    raw_src: &Path,
    canon_dest_dir: &Path,
    dest_file_name: &std::ffi::OsStr,
    root_hint: Option<&Path>,
    revision: Option<String>,
) -> Result<(StagingRestoreReceipt, PathBuf, FileIdentity)> {
    let raw_meta = std::fs::symlink_metadata(raw_src)?;
    if raw_meta.file_type().is_symlink() || !raw_meta.is_file() {
        return Err(MonarrError::Storage(format!(
            "source '{}' must be a regular non-symlink file",
            raw_src.display()
        )));
    }
    let raw_parent = raw_src
        .parent()
        .ok_or_else(|| MonarrError::Storage("source file missing parent directory".into()))?;
    check_dir_nofollow(raw_parent).map_err(MonarrError::Storage)?;
    let canon_src_parent = std::fs::canonicalize(raw_parent)?;
    let file_name = raw_src
        .file_name()
        .ok_or_else(|| MonarrError::Storage("source file missing filename".into()))?;
    let canon_src = canon_src_parent.join(file_name);
    let (id_now, file_uid, file_gid, file_mode) = inspect_file_nofollow(&canon_src)
        .map_err(MonarrError::Storage)?
        .ok_or_else(|| {
            MonarrError::Storage(format!(
                "source '{}' disappeared before staging",
                canon_src.display()
            ))
        })?;
    let (parent_dev, parent_ino, parent_uid, parent_gid, parent_mode) =
        check_dir_nofollow(&canon_src_parent).map_err(MonarrError::Storage)?;
    let canon_root = root_hint
        .and_then(|rh| std::fs::canonicalize(rh).ok())
        .filter(|cr| {
            canon_src_parent.starts_with(cr)
                && check_dir_nofollow(cr).is_ok_and(|(d, _, _, _, _)| d == id_now.dev)
        })
        .unwrap_or_else(|| canon_src_parent.clone());
    let sha256 = compute_verified_file_sha256(&canon_src, &id_now)?;
    let canon_dest = canon_dest_dir.join(dest_file_name);
    let receipt = StagingRestoreReceipt {
        receipt_id,
        operation: operation.to_string(),
        original_path: canon_src.to_string_lossy().into_owned(),
        staged_path: canon_dest.to_string_lossy().into_owned(),
        dev: id_now.dev,
        ino: id_now.ino,
        nlink: id_now.nlink,
        size_bytes: id_now.size_bytes,
        uid: file_uid,
        gid: file_gid,
        mode: file_mode,
        revision,
        root_path: Some(canon_root.to_string_lossy().into_owned()),
        parent_dev: Some(parent_dev),
        parent_ino: Some(parent_ino),
        parent_uid,
        parent_gid,
        parent_mode,
        sha256: Some(sha256),
        hold_reason: None,
        state: StagingReceiptState::Pending,
        created_at: Utc::now(),
    };
    Ok((receipt, canon_dest, id_now))
}

fn verify_file_integrity(
    path: &Path,
    obs: &NoFollowFileObs,
    receipt: &StagingRestoreReceipt,
) -> std::result::Result<(), String> {
    let (id, uid, gid, mode) = obs;
    if id.dev != receipt.dev
        || id.ino != receipt.ino
        || id.nlink != receipt.nlink
        || id.size_bytes != receipt.size_bytes
    {
        return Err(format!(
            "file identity mismatch for '{}': expected ({},{},nlink={},size={}), got ({},{},nlink={},size={})",
            path.display(),
            receipt.dev,
            receipt.ino,
            receipt.nlink,
            receipt.size_bytes,
            id.dev,
            id.ino,
            id.nlink,
            id.size_bytes
        ));
    }
    if (receipt.uid.is_some() && *uid != receipt.uid)
        || (receipt.gid.is_some() && *gid != receipt.gid)
        || (receipt.mode.is_some() && *mode != receipt.mode)
    {
        return Err(format!(
            "file ownership or permissions mismatch for '{}'",
            path.display()
        ));
    }
    if let Some(ref expected_sha) = receipt.sha256 {
        let actual_sha = compute_verified_file_sha256(path, id).map_err(|e| e.to_string())?;
        if actual_sha != *expected_sha {
            return Err(format!(
                "file sha256 mismatch for '{}' (expected {expected_sha}, got {actual_sha})",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Shared 4-boundary preflight/recovery routine for `StagingRestoreReceipt`.
/// When `dry_run == true`, validates without moving or modifying the receipt file (`Ok(true)` if restorable, `Ok(false)` if already `Restored`).
/// When `dry_run == false`, recovers across `Pending` pre-move, `Pending` post-move, `Staged`, and `Restored` (0 FS ops) and persists `Held` + `hold_reason` on mount/parent/content mismatches.
pub fn inspect_or_restore_staging_receipt(
    receipt: &mut StagingRestoreReceipt,
    receipt_path: Option<&Path>,
    dry_run: bool,
) -> Result<bool> {
    if receipt.state == StagingReceiptState::Restored {
        return Ok(false);
    }
    if receipt.state == StagingReceiptState::Failed {
        return Err(MonarrError::Storage(format!(
            "staging receipt '{}' failed before move and cannot be restored",
            receipt.receipt_id
        )));
    }
    let persist_hold =
        |receipt: &mut StagingRestoreReceipt, reason: String, dry: bool| -> MonarrError {
            if !dry {
                receipt.state = StagingReceiptState::Held;
                receipt.hold_reason = Some(reason.clone());
                if let Some(rp) = receipt_path {
                    let _ = write_staging_receipt_atomic(rp, receipt);
                }
            }
            MonarrError::Storage(format!("staging receipt held: {reason}"))
        };

    let original = Path::new(&receipt.original_path);
    let staged = Path::new(&receipt.staged_path);
    let orig_parent = match original.parent().filter(|p| p.is_absolute()) {
        Some(p) => p,
        None => {
            return Err(persist_hold(
                receipt,
                "original_path missing absolute parent".into(),
                dry_run,
            ))
        }
    };
    let staged_parent = match staged.parent().filter(|p| p.is_absolute()) {
        Some(p) => p,
        None => {
            return Err(persist_hold(
                receipt,
                "staged_path missing absolute parent".into(),
                dry_run,
            ))
        }
    };
    if original.file_name().is_none() || staged.file_name().is_none() {
        return Err(persist_hold(
            receipt,
            "original or staged path missing filename".into(),
            dry_run,
        ));
    }

    if let Some(ref root_s) = receipt.root_path {
        let root = Path::new(root_s);
        match check_dir_nofollow(root) {
            Ok((rdev, _, _, _, _)) => {
                if rdev != receipt.dev {
                    return Err(persist_hold(
                        receipt,
                        format!(
                            "target mount '{}' device {} does not match expected dev={}",
                            root.display(),
                            rdev,
                            receipt.dev
                        ),
                        dry_run,
                    ));
                }
                if let Err(err) = verify_no_symlink_components_under_root(root, orig_parent) {
                    return Err(persist_hold(receipt, err, dry_run));
                }
            }
            Err(err) => {
                return Err(persist_hold(
                    receipt,
                    format!(
                        "target mount '{}' missing or unavailable: {err}",
                        root.display()
                    ),
                    dry_run,
                ))
            }
        }
    }

    let (pdev, pino, puid, pgid, pmode) = match check_dir_nofollow(orig_parent) {
        Ok(p) => p,
        Err(err) => {
            return Err(persist_hold(
                receipt,
                format!(
                    "original parent '{}' missing or unverified: {err}",
                    orig_parent.display()
                ),
                dry_run,
            ))
        }
    };
    if pdev != receipt.dev
        || receipt.parent_dev.is_some_and(|d| d != pdev)
        || receipt.parent_ino.is_some_and(|i| i != pino)
        || (receipt.parent_uid.is_some() && receipt.parent_uid != puid)
        || (receipt.parent_gid.is_some() && receipt.parent_gid != pgid)
        || (receipt.parent_mode.is_some() && receipt.parent_mode != pmode)
    {
        return Err(persist_hold(
            receipt,
            format!(
                "original parent '{}' identity or permissions replaced since staging",
                orig_parent.display()
            ),
            dry_run,
        ));
    }

    if let Ok(true) = staged_parent.try_exists() {
        if let Err(err) = check_dir_nofollow(staged_parent) {
            return Err(persist_hold(receipt, err, dry_run));
        }
    }

    let orig_obs = match inspect_file_nofollow(original) {
        Ok(obs) => obs,
        Err(err) => return Err(persist_hold(receipt, err, dry_run)),
    };
    let staged_obs = match inspect_file_nofollow(staged) {
        Ok(obs) => obs,
        Err(err) => return Err(persist_hold(receipt, err, dry_run)),
    };

    match (orig_obs, staged_obs) {
        (Some(_), Some(_)) => Err(persist_hold(
            receipt,
            "ambiguous state: both original and staged files exist".into(),
            dry_run,
        )),
        (None, None) => Err(persist_hold(
            receipt,
            "both original and staged files are missing".into(),
            dry_run,
        )),
        (Some(obs), None) => {
            if let Err(err) = verify_file_integrity(original, &obs, receipt) {
                return Err(persist_hold(receipt, err, dry_run));
            }
            if !dry_run {
                receipt.state = StagingReceiptState::Restored;
                receipt.hold_reason = None;
                if let Some(rp) = receipt_path {
                    write_staging_receipt_atomic(rp, receipt)?;
                }
            }
            Ok(true)
        }
        (None, Some(obs)) => {
            if let Err(err) = verify_file_integrity(staged, &obs, receipt) {
                return Err(persist_hold(receipt, err, dry_run));
            }
            if dry_run {
                return Ok(true);
            }
            if let Err(err) = check_dir_nofollow(staged_parent) {
                return Err(persist_hold(receipt, err, dry_run));
            }
            let mut expected = obs.0.clone();
            expected.dev = receipt.dev;
            expected.ino = receipt.ino;
            expected.nlink = receipt.nlink;
            expected.size_bytes = receipt.size_bytes;
            let parent_id = receipt.parent_dev.zip(receipt.parent_ino);
            if let Err(err) =
                StorageEngine::restore_recycled_file(original, staged, &expected, parent_id)
            {
                return Err(persist_hold(receipt, err.to_string(), dry_run));
            }
            let post_obs = match inspect_file_nofollow(original) {
                Ok(Some(o)) => o,
                Ok(None) => {
                    return Err(persist_hold(
                        receipt,
                        format!("restored file missing at '{}'", original.display()),
                        dry_run,
                    ))
                }
                Err(err) => return Err(persist_hold(receipt, err, dry_run)),
            };
            if let Err(err) = verify_file_integrity(original, &post_obs, receipt) {
                return Err(persist_hold(receipt, err, dry_run));
            }
            receipt.state = StagingReceiptState::Restored;
            receipt.hold_reason = None;
            if let Some(rp) = receipt_path {
                write_staging_receipt_atomic(rp, receipt)?;
            }
            Ok(true)
        }
    }
}

fn write_receipt_atomic(path: &Path, receipt: &StagingRestoreReceipt) -> Result<()> {
    write_staging_receipt_atomic(path, receipt)
}

fn safe_stage_filename(receipt_id: &str, original: &Path) -> String {
    let base = original
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("payload");
    let sanitized: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{receipt_id}-{sanitized}")
}

fn rollback_staged_batch(staged: &mut [(StagingRestoreReceipt, PathBuf)]) {
    for (receipt, receipt_path) in staged.iter_mut().rev() {
        if let Err(err) = restore_single_receipt_inner(receipt, Some(receipt_path.as_path())) {
            warn!(
                receipt_id = %receipt.receipt_id,
                original = %receipt.original_path,
                error = %err,
                "failed to roll back staged file during interrupted batch"
            );
        }
    }
}

fn restore_single_receipt_inner(
    receipt: &mut StagingRestoreReceipt,
    receipt_path: Option<&Path>,
) -> Result<()> {
    inspect_or_restore_staging_receipt(receipt, receipt_path, false).map(|_| ())
}

struct PlannedTarget {
    hash: String,
    instance_id: String,
    decision: SafetyDecision,
    #[allow(dead_code)]
    root: PathBuf,
    mount_dev: Option<u64>,
    queued_files: Vec<QueuedFile>,
    seed_routes: Vec<String>,
}

// Client errors can contain full URLs, credentials and remote paths. Keep
// enough context to recover without echoing the client's response.
fn inventory_error(backend: &dyn TransferBackend, err: MonarrError) -> MonarrError {
    let kind = match backend.kind() {
        TransferBackendKind::Qbittorrent => "qBittorrent",
        TransferBackendKind::Transmission => "Transmission",
        TransferBackendKind::MonarrSwarm => "Mycelium",
        TransferBackendKind::Usenet => "Usenet",
    };
    let instance = backend.instance_id().trim();
    let label = if !instance.eq_ignore_ascii_case(kind)
        && instance != "monarr_swarm"
        && instance.len() <= 64
        && instance
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b" ._-".contains(&c))
    {
        format!("{kind} ({instance})")
    } else {
        kind.to_owned()
    };
    let msg=format!("{label} inventory unavailable. Check its connection and files, then refresh Transfers before trying again.");
    match err {
        MonarrError::Network(_) | MonarrError::Io(_) => MonarrError::Network(msg),
        _ => MonarrError::Policy(msg),
    }
}

impl TransferRouter {
    async fn scoped_inventory(&self, with_files: bool) -> Result<Vec<ScopedTransfer>> {
        Self::scoped_inventory_for(&self.active_backends().await, with_files).await
    }

    async fn scoped_inventory_for(
        backends: &[Arc<dyn TransferBackend>],
        with_files: bool,
    ) -> Result<Vec<ScopedTransfer>> {
        let mut inventory = Vec::new();
        let mut instances = HashSet::new();
        for backend in backends {
            let instance = backend.instance_id().trim();
            if instance.is_empty() || !instances.insert(instance.to_ascii_lowercase()) {
                return Err(MonarrError::Policy(format!(
                    "ambiguous transfer instance '{instance}'"
                )));
            }
            let rows = backend
                .removal_inventory(with_files)
                .await
                .map_err(|e| inventory_error(backend.as_ref(), e))?;
            for mut info in rows {
                // The backend which supplied this row owns its routing and path mapping.
                info.instance_id = instance.to_string();
                inventory.push(ScopedTransfer {
                    backend: Arc::clone(backend),
                    info,
                });
            }
        }
        Ok(inventory)
    }

    async fn scoped_inventory_for_hashes(
        &self,
        hashes: &[String],
        with_files: bool,
    ) -> Result<Vec<ScopedTransfer>> {
        let backends = self.active_backends().await;
        let mut inventory = Vec::new();
        let mut instances = HashSet::new();
        for backend in &backends {
            let instance = backend.instance_id().trim();
            if instance.is_empty() || !instances.insert(instance.to_ascii_lowercase()) {
                return Err(MonarrError::Policy(format!(
                    "ambiguous transfer instance '{instance}'"
                )));
            }
            let rows = backend
                .removal_inventory_for_hashes(hashes, with_files)
                .await
                .map_err(|e| inventory_error(backend.as_ref(), e))?;
            for mut info in rows {
                info.instance_id = instance.to_string();
                inventory.push(ScopedTransfer {
                    backend: Arc::clone(backend),
                    info,
                });
            }
        }
        Ok(inventory)
    }

    /// Fresh, all-or-error hash-scoped inventory for targeted removal/control checks.
    pub async fn list_transfers_fresh_for_hashes(
        &self,
        hashes: &[String],
        with_files: bool,
    ) -> Result<Vec<TransferInfo>> {
        Ok(self
            .scoped_inventory_for_hashes(hashes, with_files)
            .await?
            .into_iter()
            .map(|t| t.info)
            .collect())
    }

    /// Fresh, all-or-error inventory for Guardian decisions.
    pub async fn list_transfers_for_prune(&self, with_files: bool) -> Result<Vec<TransferInfo>> {
        self.list_transfers_fresh(with_files).await
    }

    /// Recovering an unconfirmed add requires the same complete, uncached
    /// view as removal. Discard a partial snapshot on any backend failure.
    pub async fn list_transfers_fresh(&self, with_files: bool) -> Result<Vec<TransferInfo>> {
        Ok(self
            .scoped_inventory(with_files)
            .await?
            .into_iter()
            .map(|t| t.info)
            .collect())
    }

    /// Recovery only observes the fleet. Run up to four independent reads
    /// together and discard the entire snapshot if any owner is unavailable.
    /// Destructive reviews continue to use their own pinned inventory.
    pub async fn recovery_inventory(&self) -> Result<Vec<TransferInfo>> {
        use futures::{stream, StreamExt};
        let backends = self.active_backends().await;
        let mut names = HashSet::new();
        for backend in &backends {
            let name = backend.instance_id().trim();
            if name.is_empty() || !names.insert(name.to_ascii_lowercase()) {
                return Err(MonarrError::Policy("Ambiguous recovery client".into()));
            }
        }
        let mut observations = Vec::with_capacity(backends.len());
        for backend in &backends {
            let backend = Arc::clone(backend);
            observations.push(async move {
                let instance = backend.instance_id().trim().to_owned();
                let mut rows =
                    tokio::time::timeout(Duration::from_secs(10), backend.removal_inventory(false))
                        .await
                        .map_err(|_| MonarrError::Network("Client inventory timed out".into()))??;
                for row in &mut rows {
                    row.instance_id.clone_from(&instance);
                }
                Ok::<_, MonarrError>(rows)
            });
        }
        let pages: Vec<_> = stream::iter(observations).buffered(4).collect().await;
        let failed_clients = pages.iter().filter(|p| p.is_err()).count();
        if failed_clients != 0 {
            warn!(failed_clients, "Incomplete transfer recovery inventory");
            return Err(MonarrError::Network("Incomplete recovery inventory".into()));
        }
        let current = self.active_backends().await;
        if current.len() != backends.len()
            || !current
                .iter()
                .zip(&backends)
                .all(|(a, b)| Arc::ptr_eq(a, b))
        {
            return Err(MonarrError::Policy(
                "Client routes changed during recovery".into(),
            ));
        }
        Ok(pages.into_iter().flatten().flatten().collect())
    }

    /// Torrent-only removal leaves the data in place. Before recycling it,
    /// account for clients using other mount names or symlinks to the same file.
    pub async fn verify_detached_payload(
        &self,
        original: &TransferInfo,
        expected: &FileIdentity,
    ) -> Result<()> {
        self.verify_absent_payload(Some(original), expected, None)
            .await
    }

    /// For independent catalog files, require a configured, reachable client
    /// fleet and a complete file inventory. No hash-based clearance is assumed.
    pub async fn verify_unseeded_payload(&self, expected: &FileIdentity) -> Result<()> {
        self.verify_absent_payload(None, expected, None).await
    }

    /// Only a path-bound, independent local file can be cleared in the
    /// presence of unrelated downloads that have yet to create a file.
    pub async fn verify_unseeded_payload_at(
        &self,
        expected: &FileIdentity,
        path: &Path,
    ) -> Result<()> {
        self.verify_unseeded_staged_payload(expected, path, path)
            .await
    }

    /// Keep both names protected after a local file moves into recovery.
    pub async fn verify_unseeded_staged_payload(
        &self,
        expected: &FileIdentity,
        current: &Path,
        original: &Path,
    ) -> Result<()> {
        self.verify_absent_payload(
            None,
            expected,
            Some((current.to_owned(), original.to_owned())),
        )
        .await
    }

    /// An archived torrent must be absent even if re-added paused, in another
    /// category, or under another path. Pin the client fleet and use the same
    /// fresh removal inventory for both the swarm and filesystem checks.
    pub async fn verify_archived_payload(
        &self,
        hash: &str,
        expected: &FileIdentity,
        current: &Path,
        original: &Path,
    ) -> Result<()> {
        self.verify_absent_transfer(hash, expected, (current, original), 1)
            .await
    }

    /// A reviewed detach leaves the library and download names in place. The
    /// caller owns the proof that these two are the only names of the file.
    pub async fn verify_released_payload(
        &self,
        hash: &str,
        expected: &FileIdentity,
        library: &Path,
    ) -> Result<()> {
        self.verify_absent_transfer(hash, expected, (library, library), 2)
            .await
    }

    async fn verify_absent_transfer(
        &self,
        hash: &str,
        expected: &FileIdentity,
        (current, original): (&Path, &Path),
        links: u64,
    ) -> Result<()> {
        let held = |msg: &str| MonarrError::Policy(msg.into());
        let clients = self.active_backends().await;
        if !valid_v1_hash(hash)
            || expected.nlink != links
            || !clients
                .iter()
                .any(|c| c.kind() != TransferBackendKind::Usenet)
            || clients.len() != self.backends.read().await.len()
        {
            return Err(held("Archived transfer absence is unverified"));
        }
        let rows = Self::scoped_inventory_for(&clients, true).await?;
        for transfer in &rows {
            let row = &transfer.info;
            if row.backend != transfer.backend.kind()
                || (row.backend != TransferBackendKind::Usenet && !valid_v1_hash(&row.info_hash))
                || [
                    Some(row.id.as_str()),
                    Some(row.info_hash.as_str()),
                    row.info_hash_v2.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(|id| id.trim().eq_ignore_ascii_case(hash))
            {
                return Err(held("Archived transfer absence is unverified"));
            }
        }
        Self::verify_payload_paths(
            rows,
            expected,
            Some((current.to_owned(), original.to_owned())),
        )
        .await
        .map_err(PayloadCheckFailure::into_monarr_error)?;
        let registered = self.backends.read().await;
        if registered.len() != clients.len()
            || registered.iter().zip(&clients).any(|(now, prior)| {
                !Arc::ptr_eq(now, prior) || !self.is_backend_enabled(now.kind())
            })
        {
            return Err(held("Archived transfer absence is unverified"));
        }
        Ok(())
    }

    async fn verify_absent_payload(
        &self,
        original: Option<&TransferInfo>,
        expected: &FileIdentity,
        local: Option<(PathBuf, PathBuf)>,
    ) -> Result<()> {
        if original.is_none() && (self.active_backends().await.is_empty() || expected.nlink != 1) {
            return Err(MonarrError::Policy(
                "Independent file ownership unverified".into(),
            ));
        }
        let rows = self.scoped_inventory(true).await?;
        if let Some(original) = original {
            if let Some(found) = rows.iter().find(|s| {
                let row = &s.info;
                (row.id == original.id && row.instance_id == original.instance_id)
                    || [Some(row.info_hash.as_str()), row.info_hash_v2.as_deref()]
                        .into_iter()
                        .flatten()
                        .any(|h| {
                            h.eq_ignore_ascii_case(&original.info_hash)
                                || original
                                    .info_hash_v2
                                    .as_ref()
                                    .is_some_and(|v| !v.is_empty() && v.eq_ignore_ascii_case(h))
                        })
            }) {
                let name = monarr_core::redact_embedded_urls(&found.info.name);
                return Err(MonarrError::Policy(format!(
                    "Torrent '{name}' on '{}' is still present in the download client.",
                    found.info.instance_id
                )));
            }
        }
        Self::verify_payload_paths(rows, expected, local)
            .await
            .map_err(PayloadCheckFailure::into_monarr_error)
    }

    async fn verify_payload_paths(
        rows: Vec<ScopedTransfer>,
        expected: &FileIdentity,
        local: Option<(PathBuf, PathBuf)>,
    ) -> std::result::Result<(), PayloadCheckFailure> {
        let (dev, ino) = (expected.dev, expected.ino);
        if ino == 0 {
            return Err(PayloadCheckFailure::TargetDrifted(
                "Target file has invalid inode metadata.".into(),
            ));
        }
        let expected = expected.clone();
        tokio::task::spawn_blocking(move || {
            if let Some((current, original)) = &local {
                check_local_target_state(&expected, current, original)?;
            }
            for sibling in rows {
                let meta = TorrentMeta::from_info(&sibling.info);
                if sibling.info.files.is_empty() {
                    if sibling.info.backend == TransferBackendKind::Usenet
                        || is_unfetched_magnet(&sibling.info)
                    {
                        continue;
                    }
                    return Err(PayloadCheckFailure::FleetBlocker(Box::new(make_blocker(
                        "empty_file_list",
                        &meta,
                        None,
                        format!(
                            "Torrent '{}' on '{}' ({}) returned no file list. Wait for metadata or check it in Downloads.",
                            meta.name, meta.instance_id, meta.state
                        ),
                    ))));
                }
                let is_usenet = sibling.info.backend == TransferBackendKind::Usenet;
                for file in &sibling.info.files {
                    let path = local_path(sibling.backend.as_ref(), &file.path)
                        .map_err(PayloadCheckFailure::Other)?;
                    let places = payload_locations(&sibling, file, &path);
                    let mut found = false;
                    for place in &places {
                        if let Some(names) = &local {
                            if *place == names.0 || *place == names.1 {
                                return Err(in_use_failure(&meta, place));
                            }
                        }
                        if is_usenet {
                            if let Ok(m) = std::fs::metadata(place) {
                                if m.is_file() {
                                    let id = file_identity_from_meta(&m);
                                    if id.ino == 0 || (id.dev, id.ino) == (dev, ino) {
                                        return Err(in_use_failure(&meta, place));
                                    }
                                    found = true;
                                }
                            }
                            continue;
                        }
                        if local.is_some() {
                            match std::fs::metadata(place) {
                                Ok(m) if m.is_file() => {
                                    let id = file_identity_from_meta(&m);
                                    if id.ino == 0 || (id.dev, id.ino) == (dev, ino) {
                                        return Err(in_use_failure(&meta, place));
                                    }
                                    found = true;
                                }
                                Ok(_) => {
                                    let fname = file_label(place);
                                    return Err(PayloadCheckFailure::FleetBlocker(Box::new(make_blocker(
                                        "unreadable_file",
                                        &meta,
                                        Some(place),
                                        format!(
                                            "Path '{fname}' for torrent '{}' on '{}' ({}) is not a regular file.",
                                            meta.name, meta.instance_id, meta.state
                                        ),
                                    ))));
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                                Err(e) => {
                                    let fname = file_label(place);
                                    return Err(PayloadCheckFailure::FleetBlocker(Box::new(make_blocker(
                                        "unreadable_file",
                                        &meta,
                                        Some(place),
                                        format!(
                                            "File '{fname}' for torrent '{}' on '{}' ({}) could not be read ({e}). Check mounts and permissions.",
                                            meta.name, meta.instance_id, meta.state
                                        ),
                                    ))));
                                }
                            }
                        } else {
                            let id = StorageEngine::inspect_file(place).map_err(|e| {
                                let fname = file_label(place);
                                PayloadCheckFailure::FleetBlocker(Box::new(make_blocker(
                                    "unreadable_file",
                                    &meta,
                                    Some(place),
                                    format!(
                                        "File '{fname}' for torrent '{}' on '{}' ({}) could not be checked ({e}).",
                                        meta.name, meta.instance_id, meta.state
                                    ),
                                )))
                            })?;
                            if id.ino == 0 || (id.dev, id.ino) == (dev, ino) {
                                return Err(in_use_failure(&meta, place));
                            }
                            found = true;
                        }
                    }
                    if is_usenet || found {
                        continue;
                    }
                    if let Some(dangling) =
                        places.iter().find(|p| std::fs::symlink_metadata(p).is_ok())
                    {
                        let fname = file_label(dangling);
                        return Err(PayloadCheckFailure::FleetBlocker(Box::new(make_blocker(
                            "symlink_path",
                            &meta,
                            Some(dangling),
                            format!(
                                "File '{fname}' for torrent '{}' on '{}' ({}) is a symlink or broken link.",
                                meta.name, meta.instance_id, meta.state
                            ),
                        ))));
                    }
                    if local.is_some()
                        && file.priority == TransferFilePriority::DoNotDownload
                        && missing_file_under_safe_root(
                            sibling.backend.as_ref(),
                            &sibling.info.save_path,
                            &path,
                            local.as_ref(),
                        )
                    {
                        continue;
                    }
                    if local.is_some() && missing_planned_file(&sibling, file, &path, local.as_ref())
                    {
                        continue;
                    }
                    let fname = file_label(&path);
                    return Err(PayloadCheckFailure::FleetBlocker(Box::new(make_blocker(
                        "missing_file",
                        &meta,
                        Some(&path),
                        format!(
                            "Torrent '{}' on '{}' ({}) is missing file '{fname}' on disk. Recheck, relocate, or remove it in Downloads.",
                            meta.name, meta.instance_id, meta.state
                        ),
                    ))));
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| PayloadCheckFailure::TargetDrifted("Payload verification task interrupted.".into()))?
    }

    fn build_fleet_snapshot(
        backends: Vec<Arc<dyn TransferBackend>>,
        rows: Vec<ScopedTransfer>,
        fingerprint: Vec<TransferFingerprint>,
    ) -> std::result::Result<FleetPayloadSnapshot, PayloadCheckFailure> {
        let now = Instant::now();
        let mut active_hashes = HashSet::new();
        let mut active_ids = HashSet::new();
        let mut invalid_released_reason = None;
        for s in &rows {
            let row = &s.info;
            active_ids.insert(row.id.trim().to_ascii_lowercase());
            active_hashes.insert(row.info_hash.trim().to_ascii_lowercase());
            if let Some(v2) = row.info_hash_v2.as_deref() {
                if !v2.trim().is_empty() {
                    active_hashes.insert(v2.trim().to_ascii_lowercase());
                }
            }
            if row.backend != s.backend.kind()
                || (row.backend != TransferBackendKind::Usenet && !valid_v1_hash(&row.info_hash))
            {
                invalid_released_reason =
                    Some("A download client returned an unverified transfer identity.".to_string());
            }
        }
        let mut active_paths = HashMap::new();
        let mut active_inodes = HashMap::new();
        let mut files_by_size: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut files_by_name: HashMap<std::ffi::OsString, Vec<usize>> = HashMap::new();
        let mut dynamic_files = Vec::new();
        let mut indexed_files = Vec::new();
        let mut missing_safe = Vec::new();
        let mut blocker = None;

        for sibling in rows {
            let meta = TorrentMeta::from_info(&sibling.info);
            if sibling.info.files.is_empty() {
                if sibling.info.backend == TransferBackendKind::Usenet
                    || is_unfetched_magnet(&sibling.info)
                {
                    continue;
                }
                if blocker.is_none() {
                    blocker = Some(make_blocker(
                        "empty_file_list",
                        &meta,
                        None,
                        format!(
                            "Torrent '{}' on '{}' ({}) returned no file list. Wait for metadata or check it in Downloads.",
                            meta.name, meta.instance_id, meta.state
                        ),
                    ));
                }
                continue;
            }
            let is_usenet = sibling.info.backend == TransferBackendKind::Usenet;
            for file in &sibling.info.files {
                let path = match local_path(sibling.backend.as_ref(), &file.path) {
                    Ok(p) => p,
                    Err(err) => {
                        if blocker.is_none() {
                            blocker = Some(make_blocker(
                                "unreadable_file",
                                &meta,
                                Some(&file.path),
                                format!(
                                    "Path for torrent '{}' on '{}' ({}) is invalid: {err}",
                                    meta.name, meta.instance_id, meta.state
                                ),
                            ));
                        }
                        continue;
                    }
                };
                let places = payload_locations(&sibling, file, &path);
                let mut found = false;
                for place in &places {
                    active_paths
                        .entry(place.clone())
                        .or_insert_with(|| meta.clone());
                    match std::fs::metadata(place) {
                        Ok(m) if m.is_file() => {
                            let id = file_identity_from_meta(&m);
                            if id.ino != 0 {
                                active_inodes
                                    .entry((id.dev, id.ino))
                                    .or_insert_with(|| meta.clone());
                            }
                            found = true;
                        }
                        Ok(_) if !is_usenet => {
                            if blocker.is_none() {
                                let fname = file_label(place);
                                blocker = Some(make_blocker(
                                    "unreadable_file",
                                    &meta,
                                    Some(place),
                                    format!(
                                        "Path '{fname}' for torrent '{}' on '{}' ({}) is not a regular file.",
                                        meta.name, meta.instance_id, meta.state
                                    ),
                                ));
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound || is_usenet => {}
                        Err(e) => {
                            if blocker.is_none() {
                                let fname = file_label(place);
                                blocker = Some(make_blocker(
                                    "unreadable_file",
                                    &meta,
                                    Some(place),
                                    format!(
                                        "File '{fname}' for torrent '{}' on '{}' ({}) could not be read ({e}). Check mounts and permissions.",
                                        meta.name, meta.instance_id, meta.state
                                    ),
                                ));
                            }
                        }
                        Ok(_) => {}
                    }
                }
                if !is_usenet && !found {
                    if let Some(dangling) =
                        places.iter().find(|p| std::fs::symlink_metadata(p).is_ok())
                    {
                        if blocker.is_none() {
                            let fname = file_label(dangling);
                            blocker = Some(make_blocker(
                                "symlink_path",
                                &meta,
                                Some(dangling),
                                format!(
                                    "File '{fname}' for torrent '{}' on '{}' ({}) is a symlink or broken link.",
                                    meta.name, meta.instance_id, meta.state
                                ),
                            ));
                        }
                    } else if (file.priority == TransferFilePriority::DoNotDownload
                        && missing_file_under_safe_root(
                            sibling.backend.as_ref(),
                            &sibling.info.save_path,
                            &path,
                            None,
                        ))
                        || missing_planned_file(&sibling, file, &path, None)
                    {
                        if let Ok(save_root) =
                            local_path(sibling.backend.as_ref(), &sibling.info.save_path)
                        {
                            let dl_root = sibling
                                .info
                                .download_path
                                .as_deref()
                                .and_then(|d| local_path(sibling.backend.as_ref(), d).ok());
                            missing_safe.push(MissingSafeEntry {
                                meta: meta.clone(),
                                save_root,
                                dl_root,
                                path: path.clone(),
                            });
                        }
                    } else if blocker.is_none() {
                        let fname = file_label(&path);
                        blocker = Some(make_blocker(
                            "missing_file",
                            &meta,
                            Some(&path),
                            format!(
                                "Torrent '{}' on '{}' ({}) is missing file '{fname}' on disk. Recheck, relocate, or remove it in Downloads.",
                                meta.name, meta.instance_id, meta.state
                            ),
                        ));
                    }
                }
                let idx = indexed_files.len();
                files_by_size.entry(file.size_bytes).or_default().push(idx);
                if let Some(name) = path.file_name() {
                    files_by_name
                        .entry(name.to_os_string())
                        .or_default()
                        .push(idx);
                }
                if file.size_bytes == 0 || file.progress < 1.0 {
                    dynamic_files.push(idx);
                }
                indexed_files.push(IndexedTorrentFile {
                    meta: meta.clone(),
                    places,
                    size_bytes: file.size_bytes,
                });
            }
        }
        Ok(FleetPayloadSnapshot {
            backend_ptrs: backends,
            captured_at: now,
            last_fingerprint_check: now,
            fingerprint,
            active_hashes,
            active_ids,
            active_paths,
            active_inodes,
            files_by_size,
            files_by_name,
            dynamic_files,
            indexed_files,
            missing_safe,
            invalid_released_reason,
            blocker,
        })
    }

    async fn refresh_snapshot_if_needed(
        &self,
        slot: &tokio::sync::Mutex<Option<FleetPayloadSnapshot>>,
        force_fingerprint: bool,
    ) -> std::result::Result<(), PayloadCheckFailure> {
        let backends = self.active_backends().await;
        if backends.is_empty() {
            return Err(PayloadCheckFailure::TargetDrifted(
                "Independent file ownership unverified: no download client is connected.".into(),
            ));
        }
        let mut guard = slot.lock().await;
        let same_backends = |snap: &FleetPayloadSnapshot| {
            snap.backend_ptrs.len() == backends.len()
                && snap
                    .backend_ptrs
                    .iter()
                    .zip(&backends)
                    .all(|(a, b)| Arc::ptr_eq(a, b))
        };
        let needs_rebuild = match guard.as_mut() {
            None => true,
            Some(snap)
                if !same_backends(snap) || snap.captured_at.elapsed() >= FLEET_SNAPSHOT_TTL =>
            {
                true
            }
            Some(snap)
                if force_fingerprint
                    || snap.last_fingerprint_check.elapsed() >= FLEET_FINGERPRINT_TTL =>
            {
                let quick = Self::scoped_inventory_for(&backends, false)
                    .await
                    .map_err(PayloadCheckFailure::Other)?;
                let mut fp: Vec<_> = quick
                    .iter()
                    .map(|s| TransferFingerprint::from_info(&s.info))
                    .collect();
                fp.sort();
                snap.last_fingerprint_check = Instant::now();
                fp != snap.fingerprint
            }
            Some(_) => false,
        };
        if needs_rebuild {
            let rows = Self::scoped_inventory_for(&backends, true)
                .await
                .map_err(PayloadCheckFailure::Other)?;
            let mut fp: Vec<_> = rows
                .iter()
                .map(|s| TransferFingerprint::from_info(&s.info))
                .collect();
            fp.sort();
            let snap =
                tokio::task::spawn_blocking(move || Self::build_fleet_snapshot(backends, rows, fp))
                    .await
                    .map_err(|_| {
                        PayloadCheckFailure::TargetDrifted(
                            "Fleet snapshot task interrupted.".into(),
                        )
                    })??;
            *guard = Some(snap);
        }
        Ok(())
    }

    /// Preflights the connected download-client fleet for any issue (such as a
    /// missing file on disk or empty file list) that would block every cleanup deletion.
    pub async fn preflight_fleet_payloads(&self) -> Result<Option<FleetPayloadBlocker>> {
        let backends = self.active_backends().await;
        if backends.is_empty() {
            return Ok(None);
        }
        let rows = Self::scoped_inventory_for(&backends, true).await?;
        let mut fp: Vec<_> = rows
            .iter()
            .map(|s| TransferFingerprint::from_info(&s.info))
            .collect();
        fp.sort();
        let snap =
            tokio::task::spawn_blocking(move || Self::build_fleet_snapshot(backends, rows, fp))
                .await
                .map_err(|e| MonarrError::Internal(format!("preflight snapshot task failed: {e}")))?
                .map_err(PayloadCheckFailure::into_monarr_error)?;
        Ok(snap.blocker)
    }

    /// Verifies a batch of candidate files (e.g. a video and its own subtitles)
    /// against a reusable, fingerprint-validated fleet snapshot while live-stat'ing
    /// every matching-size, matching-name, and incomplete/zero-size torrent file.
    pub async fn verify_batch_payloads_with_snapshot(
        &self,
        snapshot: &tokio::sync::Mutex<Option<FleetPayloadSnapshot>>,
        released_hash: Option<&str>,
        targets: &[(FileIdentity, PathBuf, PathBuf)],
    ) -> std::result::Result<(), PayloadCheckFailure> {
        if targets.is_empty() {
            return Ok(());
        }
        let backends_len = self.active_backends().await.len();
        if let Some(hash) = released_hash {
            let registered_len = self.backends.read().await.len();
            if !valid_v1_hash(hash) || backends_len == 0 || backends_len != registered_len {
                return Err(PayloadCheckFailure::TargetDrifted(
                    "Archived transfer absence is unverified.".into(),
                ));
            }
            if targets[0].0.nlink != 2 {
                return Err(PayloadCheckFailure::TargetDrifted(
                    "Released file link count changed after detach.".into(),
                ));
            }
            if targets[1..].iter().any(|(id, _, _)| id.nlink != 1) {
                return Err(PayloadCheckFailure::TargetDrifted(
                    "Companion subtitle link count changed.".into(),
                ));
            }
        } else if backends_len == 0 || targets.iter().any(|(id, _, _)| id.nlink != 1) {
            return Err(PayloadCheckFailure::TargetDrifted(
                "Independent file ownership unverified.".into(),
            ));
        }

        self.refresh_snapshot_if_needed(snapshot, released_hash.is_some())
            .await?;

        let (
            blocker,
            invalid_released_reason,
            released_present,
            backend_ptrs,
            candidate_files,
            missing_entries,
            path_hits,
            inode_hits,
        ) = {
            let guard = snapshot.lock().await;
            let snap = guard.as_ref().ok_or_else(|| {
                PayloadCheckFailure::TargetDrifted("Fleet snapshot unavailable.".into())
            })?;
            let released_present = released_hash.is_some_and(|h| {
                let norm = h.trim().to_ascii_lowercase();
                snap.active_hashes.contains(&norm) || snap.active_ids.contains(&norm)
            });
            let mut candidate_indices: HashSet<usize> =
                snap.dynamic_files.iter().copied().collect();
            let mut path_hits = Vec::new();
            let mut inode_hits = Vec::new();
            for (expected, current, original) in targets {
                if let Some(meta) = snap
                    .active_paths
                    .get(current)
                    .or_else(|| snap.active_paths.get(original))
                {
                    path_hits.push((meta.clone(), current.clone()));
                }
                if let Some(meta) = snap.active_inodes.get(&(expected.dev, expected.ino)) {
                    inode_hits.push((meta.clone(), current.clone()));
                }
                if let Some(list) = snap.files_by_size.get(&expected.size_bytes) {
                    candidate_indices.extend(list.iter().copied());
                }
                if let Some(name) = current.file_name() {
                    if let Some(list) = snap.files_by_name.get(name) {
                        candidate_indices.extend(list.iter().copied());
                    }
                }
                if let Some(name) = original.file_name() {
                    if let Some(list) = snap.files_by_name.get(name) {
                        candidate_indices.extend(list.iter().copied());
                    }
                }
            }
            let candidate_files: Vec<IndexedTorrentFile> = candidate_indices
                .into_iter()
                .map(|i| snap.indexed_files[i].clone())
                .collect();
            (
                snap.blocker.clone(),
                snap.invalid_released_reason.clone(),
                released_present,
                snap.backend_ptrs.clone(),
                candidate_files,
                snap.missing_safe.clone(),
                path_hits,
                inode_hits,
            )
        };

        if let Some(b) = blocker {
            return Err(PayloadCheckFailure::FleetBlocker(Box::new(b)));
        }
        if let Some(hash) = released_hash {
            if !backend_ptrs
                .iter()
                .any(|c| c.kind() != TransferBackendKind::Usenet)
            {
                return Err(PayloadCheckFailure::TargetDrifted(
                    "Archived transfer absence is unverified.".into(),
                ));
            }
            if let Some(reason) = invalid_released_reason {
                return Err(PayloadCheckFailure::TargetDrifted(reason));
            }
            if released_present {
                return Err(PayloadCheckFailure::InUse {
                    instance_id: String::new(),
                    torrent_name: hash.to_owned(),
                    info_hash: hash.to_owned(),
                    message: format!(
                        "Released torrent {hash} is still present in a download client."
                    ),
                });
            }
        }
        if let Some((meta, path)) = path_hits.into_iter().chain(inode_hits).next() {
            return Err(in_use_failure(&meta, &path));
        }

        let targets_owned = targets.to_vec();
        tokio::task::spawn_blocking(move || {
            let target_inodes: HashSet<(u64, u64)> = targets_owned
                .iter()
                .map(|(e, _, _)| (e.dev, e.ino))
                .collect();
            let target_sizes: HashSet<u64> =
                targets_owned.iter().map(|(e, _, _)| e.size_bytes).collect();
            for (expected, current, original) in &targets_owned {
                check_local_target_state(expected, current, original)?;
                for entry in &missing_entries {
                    if current.starts_with(&entry.save_root)
                        || original.starts_with(&entry.save_root)
                        || entry
                            .dl_root
                            .as_ref()
                            .is_some_and(|dr| current.starts_with(dr) || original.starts_with(dr))
                    {
                        let fname = file_label(&entry.path);
                        return Err(PayloadCheckFailure::FleetBlocker(Box::new(make_blocker(
                            "missing_file",
                            &entry.meta,
                            Some(&entry.path),
                            format!(
                                "Torrent '{}' on '{}' ({}) is missing file '{fname}' inside the library folder.",
                                entry.meta.name, entry.meta.instance_id, entry.meta.state
                            ),
                        ))));
                    }
                }
            }
            for cand in candidate_files {
                let is_usenet = cand.meta.backend_kind == TransferBackendKind::Usenet;
                for place in &cand.places {
                    if let Some((_, cur, _)) = targets_owned
                        .iter()
                        .find(|(_, cur, orig)| place == cur || place == orig)
                    {
                        return Err(in_use_failure(&cand.meta, cur));
                    }
                    match std::fs::metadata(place) {
                        Ok(m) if m.is_file() => {
                            let id = file_identity_from_meta(&m);
                            if id.ino == 0 || target_inodes.contains(&(id.dev, id.ino)) {
                                return Err(in_use_failure(&cand.meta, place));
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            if !is_usenet
                                && std::fs::symlink_metadata(place).is_ok()
                                && (cand.size_bytes == 0 || target_sizes.contains(&cand.size_bytes))
                            {
                                let fname = file_label(place);
                                return Err(PayloadCheckFailure::FleetBlocker(Box::new(make_blocker(
                                    "symlink_path",
                                    &cand.meta,
                                    Some(place),
                                    format!(
                                        "File '{fname}' for torrent '{}' on '{}' ({}) is a symlink or broken link.",
                                        cand.meta.name, cand.meta.instance_id, cand.meta.state
                                    ),
                                ))));
                            }
                        }
                        Err(e) if !is_usenet => {
                            let fname = file_label(place);
                            return Err(PayloadCheckFailure::FleetBlocker(Box::new(make_blocker(
                                "unreadable_file",
                                &cand.meta,
                                Some(place),
                                format!(
                                    "File '{fname}' for torrent '{}' on '{}' ({}) could not be read ({e}). Check mounts and permissions.",
                                    cand.meta.name, cand.meta.instance_id, cand.meta.state
                                ),
                            ))));
                        }
                        _ => {}
                    }
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| {
            PayloadCheckFailure::TargetDrifted("Payload verification task interrupted.".into())
        })??;

        if released_hash.is_some() {
            let registered = self.backends.read().await;
            if registered.len() != backend_ptrs.len()
                || registered.iter().zip(&backend_ptrs).any(|(now, prior)| {
                    !Arc::ptr_eq(now, prior) || !self.is_backend_enabled(now.kind())
                })
            {
                return Err(PayloadCheckFailure::TargetDrifted(
                    "Connected download clients changed during verification.".into(),
                ));
            }
        }
        Ok(())
    }

    /// Builds a timestamped `BatchReviewReceipt` from a preview `RemovalReport`.
    #[must_use]
    pub fn build_review_receipt(
        report: &RemovalReport,
        reviewed_at: DateTime<Utc>,
        max_review_age_secs: i64,
    ) -> BatchReviewReceipt {
        Self::build_review_receipt_for_principal(
            report,
            "local-default",
            reviewed_at,
            max_review_age_secs,
        )
    }

    /// Builds a timestamped, principal-scoped `BatchReviewReceipt` from a preview `RemovalReport`.
    #[must_use]
    pub fn build_review_receipt_for_principal(
        report: &RemovalReport,
        principal: &str,
        reviewed_at: DateTime<Utc>,
        max_review_age_secs: i64,
    ) -> BatchReviewReceipt {
        BatchReviewReceipt::from_decisions_for_principal(
            &report.policy_digest,
            principal,
            &report.decisions,
            reviewed_at,
            max_review_age_secs,
        )
    }

    /// Restores a reversibly staged payload from a durable receipt JSON file exactly once.
    pub fn restore_staged_from_receipt(receipt_path: &Path) -> Result<StagingRestoreReceipt> {
        let raw = std::fs::read(receipt_path)?;
        let mut receipt: StagingRestoreReceipt = serde_json::from_slice(&raw)
            .map_err(|e| MonarrError::Parse(format!("invalid staging receipt JSON: {e}")))?;
        restore_single_receipt_inner(&mut receipt, Some(receipt_path))?;
        Ok(receipt)
    }

    /// Atomically writes a durable `StagingRestoreReceipt` JSON file (private parent dir + fsync).
    pub fn write_staging_receipt_atomic(
        path: &Path,
        receipt: &StagingRestoreReceipt,
    ) -> Result<()> {
        write_staging_receipt_atomic(path, receipt)
    }

    /// Returns true iff `raw` is a clean basename identifier without traversal or `.json` suffix.
    #[must_use]
    pub fn is_valid_staging_receipt_id(raw: &str) -> bool {
        is_valid_staging_receipt_id(raw)
    }

    /// Captures canonical source/destination paths, stage-time parent identity/permissions,
    /// mount root, and SHA-256 before writing a durable `Pending` staging receipt.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_pending_staging_receipt(
        receipt_id: String,
        operation: &str,
        raw_src: &Path,
        canon_dest_dir: &Path,
        dest_file_name: &std::ffi::OsStr,
        root_hint: Option<&Path>,
        revision: Option<String>,
    ) -> Result<(StagingRestoreReceipt, PathBuf, FileIdentity)> {
        prepare_pending_staging_receipt(
            receipt_id,
            operation,
            raw_src,
            canon_dest_dir,
            dest_file_name,
            root_hint,
            revision,
        )
    }

    /// Shared 4-boundary preflight and crash-safe restore routine for `StagingRestoreReceipt`.
    pub fn inspect_or_restore_staging_receipt(
        receipt: &mut StagingRestoreReceipt,
        receipt_path: Option<&Path>,
        dry_run: bool,
    ) -> Result<bool> {
        inspect_or_restore_staging_receipt(receipt, receipt_path, dry_run)
    }

    /// Remove public transfers after file and sibling checks. Private transfers
    /// require explicit Guardian duty evidence via `remove_transfers_reviewed`.
    pub async fn remove_transfers_checked(
        &self,
        storage: &StorageEngine,
        instance_id: Option<&str>,
        hashes: &[String],
        policy: DeletePolicy,
        dry_run: bool,
        validate: impl Fn(&TransferInfo) -> Result<()> + Send + Sync,
    ) -> Result<RemovalReport> {
        self.remove_transfers_with_authority(
            storage,
            instance_id,
            hashes,
            policy,
            dry_run,
            validate,
            |_| async { Ok(()) },
        )
        .await
    }

    /// Remove public transfers, revalidating authority immediately before each
    /// backend removal after inventory and file checks complete.
    #[allow(clippy::too_many_arguments)]
    pub async fn remove_transfers_with_authority<F, Fut>(
        &self,
        storage: &StorageEngine,
        instance_id: Option<&str>,
        hashes: &[String],
        policy: DeletePolicy,
        dry_run: bool,
        validate: impl Fn(&TransferInfo) -> Result<()> + Send + Sync,
        authority: F,
    ) -> Result<RemovalReport>
    where
        F: Fn(TransferInfo) -> Fut + Send + Sync,
        Fut: std::future::Future<Output = Result<()>> + Send,
    {
        let auth = if dry_run {
            RemovalApplyAuth::Preview {
                principal: "local-default".into(),
            }
        } else {
            RemovalApplyAuth::AutomatedPolicy {
                scheduler_owner: "internal_verified_caller".into(),
                policy_digest: None,
            }
        };
        self.remove_transfers_inner(
            storage,
            instance_id,
            hashes,
            policy,
            auth,
            None,
            None,
            None,
            validate,
            authority,
        )
        .await
    }

    /// Preview (`dry_run = true`) or manual apply (`dry_run = false`) bound to an
    /// instance-scoped, single-use, principal-scoped preview receipt stored on `self.review_store`.
    #[allow(clippy::too_many_arguments)]
    pub async fn remove_transfers_for_principal<F, Fut>(
        &self,
        storage: &StorageEngine,
        instance_id: Option<&str>,
        hashes: &[String],
        policy: DeletePolicy,
        dry_run: bool,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
        target_facts: &HashMap<String, SafetyEvidenceFacts>,
        active_reader_check: Option<ActiveReaderCheck>,
        prefer_same_mount_staging: bool,
        fail_staging_after: Option<usize>,
        validate: impl Fn(&TransferInfo) -> Result<()> + Send + Sync,
        authority: F,
    ) -> Result<RemovalReport>
    where
        F: Fn(TransferInfo) -> Fut + Send + Sync,
        Fut: std::future::Future<Output = Result<()>> + Send,
    {
        let principal_norm = normalize_principal(principal);
        let auth = if dry_run {
            RemovalApplyAuth::Preview {
                principal: principal_norm,
            }
        } else {
            let rd = review_digest
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Policy(
                        "manual transfer removal requires review_digest from a current preview"
                            .into(),
                    )
                })?;
            let pd = policy_digest
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Policy(
                        "manual transfer removal requires policy_digest from a current preview"
                            .into(),
                    )
                })?;
            let receipt = self.review_store.peek_for_apply(
                ReviewScopeKind::TransferRemove,
                &principal_norm,
                rd,
                Utc::now(),
            )?;
            RemovalApplyAuth::ManualReviewed {
                principal: principal_norm,
                review_digest: rd.to_string(),
                policy_digest: pd.to_string(),
                receipt,
            }
        };
        self.remove_transfers_reviewed(
            storage,
            instance_id,
            hashes,
            policy,
            auth,
            target_facts,
            active_reader_check,
            prefer_same_mount_staging,
            fail_staging_after,
            validate,
            authority,
        )
        .await
    }

    /// Remove transfers using unified `SafetyDecision` preflight, typed `RemovalApplyAuth`
    /// verification against the instance-scoped `ReviewReceiptStore`, batch-atomic authority &
    /// detach checks, partial-failure reconciliation, and reversible same-mount staging.
    #[allow(clippy::too_many_arguments)]
    pub async fn remove_transfers_reviewed<F, Fut>(
        &self,
        storage: &StorageEngine,
        instance_id: Option<&str>,
        hashes: &[String],
        policy: DeletePolicy,
        auth: RemovalApplyAuth,
        target_facts: &HashMap<String, SafetyEvidenceFacts>,
        active_reader_check: Option<ActiveReaderCheck>,
        prefer_same_mount_staging: bool,
        fail_staging_after: Option<usize>,
        validate: impl Fn(&TransferInfo) -> Result<()> + Send + Sync,
        authority: F,
    ) -> Result<RemovalReport>
    where
        F: Fn(TransferInfo) -> Fut + Send + Sync,
        Fut: std::future::Future<Output = Result<()>> + Send,
    {
        if !prefer_same_mount_staging && policy != DeletePolicy::TorrentOnly {
            return Err(MonarrError::Policy(
                "transfer removal requires reversible same-mount staging".into(),
            ));
        }
        self.remove_transfers_inner(
            storage,
            instance_id,
            hashes,
            policy,
            auth,
            Some(target_facts),
            active_reader_check,
            fail_staging_after,
            validate,
            authority,
        )
        .await
    }

    // Callback-only entry points have no tracker evidence. They can only
    // handle public transfers and cannot mint a manual review receipt.
    #[allow(clippy::too_many_arguments)]
    async fn remove_transfers_inner<F, Fut>(
        &self,
        storage: &StorageEngine,
        instance_id: Option<&str>,
        hashes: &[String],
        policy: DeletePolicy,
        auth: RemovalApplyAuth,
        target_facts: Option<&HashMap<String, SafetyEvidenceFacts>>,
        active_reader_check: Option<ActiveReaderCheck>,
        fail_staging_after: Option<usize>,
        validate: impl Fn(&TransferInfo) -> Result<()> + Send + Sync,
        authority: F,
    ) -> Result<RemovalReport>
    where
        F: Fn(TransferInfo) -> Fut + Send + Sync,
        Fut: std::future::Future<Output = Result<()>> + Send,
    {
        let now = Utc::now();
        let dry_run = auth.is_preview();
        let mut requested = HashSet::new();
        let hashes: Vec<_> = hashes
            .iter()
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty() && requested.insert(h.clone()))
            .collect();
        if hashes.is_empty() {
            return Err(MonarrError::Parse("hashes cannot be empty".into()));
        }

        // Load only the requested hashes (and any mirrored copies on other backends) first.
        // Fleet-wide sibling scans happen below only when deleting real files present on disk.
        let mut targets = HashMap::new();
        let mut sibling_observations_by_hash: HashMap<String, Vec<SiblingObservation>> =
            HashMap::new();
        for transfer in self.scoped_inventory_for_hashes(&hashes, true).await? {
            let key = transfer.info.info_hash.trim().to_ascii_lowercase();
            if requested.contains(&key)
                && instance_id
                    .is_none_or(|id| transfer.info.instance_id.eq_ignore_ascii_case(id.trim()))
            {
                if targets.insert(key.clone(), transfer).is_some() {
                    return Err(MonarrError::Policy(format!(
                        "ambiguous transfer '{key}', specify a unique instance_id"
                    )));
                }
            } else {
                sibling_observations_by_hash
                    .entry(key)
                    .or_default()
                    .push(SiblingObservation {
                        instance_id: transfer.info.instance_id.clone(),
                        info_hash: transfer.info.info_hash.clone(),
                        online: true,
                        shares_payload: false,
                        state: format!("{:?}", transfer.info.state),
                    });
            }
        }
        for key in &hashes {
            let target = targets.get_mut(key).ok_or_else(|| {
                MonarrError::NotFound(format!("transfer '{key}' not found on selected instance"))
            })?;
            // qBittorrent omits the current tracker when all announces fail.
            // Reconstruct it only from live, unanimous routes for this exact
            // generation. Never copy a domain from the approval itself.
            if matches!(
                policy,
                DeletePolicy::TorrentOnly | DeletePolicy::SafeHardlink
            ) && target.info.tracker_domain.is_none()
                && target.info.backend == monarr_core::TransferBackendKind::Qbittorrent
                && target_facts
                    .and_then(|m| m.get(key))
                    .and_then(|f| f.tracker_rule.as_ref())
                    .is_some_and(|r| r.rule_verified && r.tracker_domain.is_some())
            {
                let detail = target.backend.inspect_transfer(key).await?;
                let live = &detail.info;
                let domain = detail
                    .trackers
                    .first()
                    .and_then(|r| super::extract_tracker_host(&r.url));
                if live.instance_id == target.info.instance_id
                    && live.id == target.info.id
                    && live.info_hash.eq_ignore_ascii_case(key)
                    && live.added_at == target.info.added_at
                    && live.is_private == target.info.is_private
                    && domain.is_some()
                    && live
                        .tracker_domain
                        .as_ref()
                        .is_none_or(|d| Some(d) == domain.as_ref())
                    && detail
                        .trackers
                        .iter()
                        .all(|r| super::extract_tracker_host(&r.url) == domain)
                {
                    target.info.tracker_domain = domain;
                }
            }
            target.backend.validate_removal(&target.info)?;
            validate(&target.info)?;
            if target_facts.is_none()
                && (target.info.is_private
                    || target
                        .info
                        .tracker_domain
                        .as_deref()
                        .is_some_and(monarr_core::is_strict_whitelist_tracker_domain))
            {
                return Err(MonarrError::Policy(format!(
                    "private transfer '{key}' requires verified Guardian tracker duty evidence"
                )));
            }
        }

        let mut report = RemovalReport {
            ok: true,
            dry_run,
            delete_policy: policy,
            affected_transfers: hashes.len(),
            hashes,
            total_files_inspected: 0,
            unshared_files_to_delete: 0,
            deleted_files: 0,
            hardlinks_preserved: 0,
            crossseed_siblings_preserved: 0,
            missing_or_skipped: 0,
            review_digest: String::new(),
            policy_digest: String::new(),
            reviewed_at: now.to_rfc3339(),
            decisions: Vec::new(),
            target_results: Vec::new(),
            file_results: Vec::new(),
            holds: Vec::new(),
            staging_receipts: Vec::new(),
            verified_files: Vec::new(),
        };

        let check_files = policy != DeletePolicy::TorrentOnly;
        for transfer in targets.values_mut() {
            let t = &mut transfer.info;
            if t.files.is_empty() && check_files {
                let detail = transfer.backend.inspect_transfer(&t.info_hash).await?.info;
                if !detail.info_hash.eq_ignore_ascii_case(&t.info_hash) || detail.files.is_empty() {
                    return Err(MonarrError::Policy(format!(
                        "incomplete file list for '{}' on '{}', refusing safe removal",
                        t.info_hash, t.instance_id
                    )));
                }
                if detail.id != t.id
                    || detail.added_at != t.added_at
                    || detail.is_private != t.is_private
                    || detail.tracker_domain != t.tracker_domain
                {
                    return Err(MonarrError::Policy(format!(
                        "transfer identity or tracker evidence changed during hydration for '{}'",
                        t.info_hash
                    )));
                }
                t.files = detail.files;
                t.save_path = detail.save_path;
            }
        }

        // Sizes/names of target files actually present on disk. When none exist
        // (e.g. unstarted 0% downloads), skip the full-fleet sibling scan entirely.
        let mut has_target_files_on_disk = false;
        let mut removable_sizes = HashSet::new();
        let mut target_disk_sizes = HashSet::new();
        let mut target_basenames: HashSet<std::ffi::OsString> = HashSet::new();
        let mut target_has_zero_nominal = false;
        if check_files {
            for target in targets.values() {
                let row = &target.info;
                let root = local_path(target.backend.as_ref(), &row.save_path)?;
                let mount_dev = stat_mount_and_ids(&root).map(|(d, _, _, _)| d);
                let is_never_completed =
                    row.completed_at.is_none() && row.progress < 0.9999 && row.seed_time_secs == 0;
                let dl_root = if is_never_completed {
                    row.download_path
                        .as_deref()
                        .and_then(|d| local_path(target.backend.as_ref(), d).ok())
                } else {
                    None
                };
                for file in &row.files {
                    let path = local_path(target.backend.as_ref(), &file.path)?;
                    match std::fs::metadata(&path) {
                        Ok(meta) => {
                            has_target_files_on_disk = true;
                            removable_sizes.insert(file.size_bytes);
                            target_disk_sizes.insert(meta.len());
                            if file.size_bytes == 0 {
                                target_has_zero_nominal = true;
                            }
                            if let Some(name) = path.file_name() {
                                target_basenames.insert(name.to_os_string());
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            if is_never_completed {
                                let partials = confined_partial_candidates(
                                    &root,
                                    dl_root.as_deref(),
                                    &row.save_path,
                                    &file.path,
                                    &path,
                                    mount_dev,
                                );
                                for (_, cand_path, _) in partials {
                                    if let Ok(meta) = std::fs::metadata(&cand_path) {
                                        has_target_files_on_disk = true;
                                        removable_sizes.insert(file.size_bytes);
                                        target_disk_sizes.insert(meta.len());
                                        if file.size_bytes == 0 {
                                            target_has_zero_nominal = true;
                                        }
                                        if let Some(name) = cand_path.file_name() {
                                            target_basenames.insert(name.to_os_string());
                                        }
                                        if let Some(name) = path.file_name() {
                                            target_basenames.insert(name.to_os_string());
                                        }
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            has_target_files_on_disk = true;
                            removable_sizes.insert(file.size_bytes);
                            if file.size_bytes == 0 {
                                target_has_zero_nominal = true;
                            }
                            if let Some(name) = path.file_name() {
                                target_basenames.insert(name.to_os_string());
                            }
                        }
                    }
                }
            }
        }
        let mut sibling_paths = HashSet::new();
        let mut sibling_inodes = HashSet::new();
        if check_files && has_target_files_on_disk {
            let mut siblings = Vec::new();
            for transfer in self.scoped_inventory(true).await? {
                let key = transfer.info.info_hash.trim().to_ascii_lowercase();
                let is_target = targets.get(&key).is_some_and(|t| {
                    t.info
                        .instance_id
                        .eq_ignore_ascii_case(&transfer.info.instance_id)
                });
                if !is_target {
                    siblings.push(transfer);
                }
            }
            for transfer in &mut siblings {
                let t = &mut transfer.info;
                if t.files.is_empty() {
                    let detail = transfer.backend.inspect_transfer(&t.info_hash).await?.info;
                    if !detail.info_hash.eq_ignore_ascii_case(&t.info_hash)
                        || detail.files.is_empty()
                    {
                        return Err(MonarrError::Policy(format!(
                            "incomplete file list for '{}' on '{}', refusing safe removal",
                            t.info_hash, t.instance_id
                        )));
                    }
                    if detail.id != t.id
                        || detail.added_at != t.added_at
                        || detail.is_private != t.is_private
                        || detail.tracker_domain != t.tracker_domain
                    {
                        return Err(MonarrError::Policy(format!(
                            "transfer identity or tracker evidence changed during hydration for '{}'",
                            t.info_hash
                        )));
                    }
                    t.files = detail.files;
                    t.save_path = detail.save_path;
                }
            }
            let mut candidates_for_stat = Vec::new();
            for other in &siblings {
                let sib_key = other.info.info_hash.trim().to_ascii_lowercase();
                let obs = sibling_observations_by_hash.entry(sib_key).or_default();
                if !obs
                    .iter()
                    .any(|o| o.instance_id.eq_ignore_ascii_case(&other.info.instance_id))
                {
                    obs.push(SiblingObservation {
                        instance_id: other.info.instance_id.clone(),
                        info_hash: other.info.info_hash.clone(),
                        online: true,
                        shares_payload: false,
                        state: format!("{:?}", other.info.state),
                    });
                }
                for file in &other.info.files {
                    let maybe_shared = file.size_bytes == 0
                        || file.progress < 1.0
                        || target_has_zero_nominal
                        || removable_sizes.contains(&file.size_bytes)
                        || target_disk_sizes.contains(&file.size_bytes)
                        || file
                            .path
                            .file_name()
                            .is_some_and(|n| target_basenames.contains(n));
                    if !maybe_shared {
                        continue;
                    }
                    let path = local_path(other.backend.as_ref(), &file.path)?;
                    let places = payload_locations(other, file, &path);
                    candidates_for_stat.push((
                        path,
                        places,
                        file.size_bytes,
                        file.progress,
                        file.verified_bytes,
                        file.priority,
                        other.info.name.clone(),
                        other.info.info_hash.clone(),
                        other.info.instance_id.clone(),
                    ));
                }
            }
            let rem_sizes_check = removable_sizes.clone();
            let (stat_paths, stat_inodes) = tokio::task::spawn_blocking(move || -> Result<_> {
                let mut paths = HashSet::new();
                let mut inodes = HashSet::new();
                for (path, places, size_bytes, progress, verified_bytes, priority, name, hash, inst) in
                    candidates_for_stat
                {
                    let mut found = false;
                    for place in places {
                        let Ok(id) = StorageEngine::inspect_file(&place) else {
                            continue;
                        };
                        found = true;
                        if id.ino != 0 {
                            inodes.insert((id.dev, id.ino));
                        }
                        paths.insert(std::fs::canonicalize(&place).unwrap_or(place));
                    }
                    // A bad mapping or lost mount hides a shared file. Without its identity the
                    // removal cannot tell that another torrent still seeds it.
                    if !found
                        && priority != monarr_core::TransferFilePriority::DoNotDownload
                        && (progress > 0.0 || verified_bytes > 0)
                        && rem_sizes_check.contains(&size_bytes)
                    {
                        return Err(MonarrError::Policy(format!(
                            "removal held: torrent '{}' ({}) on '{}' may use the same data, but its file '{}' cannot be checked",
                            name,
                            hash,
                            inst,
                            path.display()
                        )));
                    }
                    paths.insert(std::fs::canonicalize(&path).unwrap_or(path));
                }
                Ok((paths, inodes))
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("sibling scan task failed: {e}")))??;
            sibling_paths = stat_paths;
            sibling_inodes = stat_inodes;
        }

        let mut planned_paths = HashSet::new();
        let mut planned_targets: Vec<PlannedTarget> = Vec::with_capacity(report.hashes.len());
        let mut target_policy_digests = BTreeMap::new();

        // Preflight EVERY target in the batch before any authority side effect or remote detach.
        for hash in &report.hashes {
            let target = &targets[hash];
            let root = if check_files || !target.info.save_path.as_os_str().is_empty() {
                local_path(target.backend.as_ref(), &target.info.save_path)?
            } else {
                PathBuf::new()
            };
            let root_stat = if root.as_os_str().is_empty() {
                None
            } else {
                stat_mount_and_ids(&root)
            };
            let mount_dev = root_stat.map(|(d, _, _, _)| d);
            let mount_exists = mount_dev.is_some();

            let row = &target.info;
            let mut facts = if let Some(evidence) = target_facts {
                let facts = evidence.get(hash).ok_or_else(|| {
                    MonarrError::Policy(format!("missing safety evidence for transfer '{hash}'"))
                })?;
                if !facts.guardian_enabled || !facts.guardian_healthy {
                    return Err(MonarrError::Policy(
                        "guardian offline or disabled: safety status unknown".into(),
                    ));
                }
                if !facts.target_present
                    || !facts.info_hash.eq_ignore_ascii_case(hash)
                    || !facts
                        .instance_id
                        .as_deref()
                        .is_some_and(|id| id.eq_ignore_ascii_case(&row.instance_id))
                    || facts.delete_policy != Some(policy)
                    || facts.attempt_generation != facts.writer_lease.attempt_generation
                    || facts.attempt_generation.is_some_and(|g| g <= 0)
                    || (facts.writer_lease.owner_job_id.is_some()
                        && facts.attempt_generation.is_none())
                    || (check_files && !facts.file_list_present)
                    || facts.total_bytes != row.total_bytes
                    || facts.is_private_metainfo != Some(row.is_private)
                    || facts
                        .tracker_rule
                        .as_ref()
                        .is_none_or(|rule| rule.tracker_domain != row.tracker_domain)
                    || !facts.active_readers.check_available
                {
                    return Err(MonarrError::Policy(format!(
                        "stale or incomplete safety evidence for transfer '{hash}' on '{}'",
                        row.instance_id
                    )));
                }
                facts.clone()
            } else {
                // Only public transfers reach this path. A successful callback
                // is not a tracker duty evaluation.
                SafetyEvidenceFacts {
                    instance_id: Some(row.instance_id.clone()),
                    info_hash: row.info_hash.clone(),
                    delete_policy: Some(policy),
                    total_bytes: row.total_bytes,
                    is_private_metainfo: Some(row.is_private),
                    tracker_rule: None,
                    active_readers: ActiveReaderEvidence {
                        check_available: true,
                        ..Default::default()
                    },
                    guardian_enabled: true,
                    guardian_healthy: true,
                    target_present: true,
                    evidence_timestamp: Some(now),
                    policy_context: format!(
                        "checked policy={policy:?};instance={}",
                        row.instance_id
                    ),
                    ..Default::default()
                }
            };
            // Unmanaged transfers can lack a DB generation. Bind the receipt
            // to the observed client generation as well as the DB owner.
            let seed_routes = Box::pin(target.seed_routes(policy)).await?;
            if !seed_routes.is_empty() && sibling_observations_by_hash.contains_key(hash) {
                return Err(MonarrError::Policy(
                    "Another local client owns this torrent. The number of other seeders is uncertain.".into(),
                ));
            }
            let identity = serde_json::to_string(&(
                &seed_routes,
                row.backend,
                &row.id,
                row.added_at,
                &row.info_hash_v2,
                &facts.writer_lease.owner_job_id,
            ))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
            facts
                .policy_context
                .push_str(&monarr_core::compute_policy_digest(&identity, None));
            facts.file_list_present = !row.files.is_empty();

            let mut observed_files = Vec::new();
            let mut target_queued = Vec::new();
            let mut active_reader_hits = 0usize;
            let mut shared_sibling_hits = 0usize;

            if check_files {
                for file in &target.info.files {
                    report.total_files_inspected += 1;
                    let path = local_path(target.backend.as_ref(), &file.path)?;
                    if !path.starts_with(&root) || path == root {
                        return Err(MonarrError::Policy(format!(
                            "transfer file '{}' outside save root '{}'",
                            path.display(),
                            root.display()
                        )));
                    }
                    let canonical = match std::fs::canonicalize(&path) {
                        Ok(p) => p,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            let is_never_completed = row.completed_at.is_none()
                                && row.progress < 0.9999
                                && row.seed_time_secs == 0;
                            let dl_root = if is_never_completed {
                                row.download_path
                                    .as_deref()
                                    .and_then(|d| local_path(target.backend.as_ref(), d).ok())
                            } else {
                                None
                            };
                            let partials = if is_never_completed {
                                confined_partial_candidates(
                                    &root,
                                    dl_root.as_deref(),
                                    &row.save_path,
                                    &file.path,
                                    &path,
                                    mount_dev,
                                )
                            } else {
                                Vec::new()
                            };
                            if partials.is_empty() {
                                report.missing_or_skipped += 1;
                                observed_files.push(ObservedFileIdentity {
                                    path: path.to_string_lossy().into_owned(),
                                    dev: 0,
                                    ino: 0,
                                    nlink: 0,
                                    size_bytes: file.size_bytes,
                                    revision: None,
                                    stat_ok: false,
                                    library_owned: false,
                                    uid: None,
                                    gid: None,
                                    mode: None,
                                });
                            } else {
                                for (cand_root, cand_path, canon_cand) in partials {
                                    let Ok(id) = StorageEngine::inspect_file(&cand_path) else {
                                        continue;
                                    };
                                    let ownership = stat_mount_and_ids(&cand_path);
                                    let library_owned = facts.files.iter().any(|f| {
                                        f.library_owned
                                            && ((f.dev == id.dev && f.ino == id.ino)
                                                || f.path == cand_path.to_string_lossy())
                                    });
                                    observed_files.push(ObservedFileIdentity {
                                        path: cand_path.to_string_lossy().into_owned(),
                                        dev: id.dev,
                                        ino: id.ino,
                                        nlink: id.nlink,
                                        size_bytes: id.size_bytes,
                                        revision: None,
                                        stat_ok: true,
                                        library_owned,
                                        uid: ownership.and_then(|o| o.1),
                                        gid: ownership.and_then(|o| o.2),
                                        mode: ownership.and_then(|o| o.3),
                                    });
                                    if active_reader_check
                                        .as_ref()
                                        .is_some_and(|chk| chk(&cand_path, id.dev, id.ino))
                                    {
                                        active_reader_hits += 1;
                                        facts.active_readers.active_count =
                                            facts.active_readers.active_count.saturating_add(1);
                                        facts.active_readers.blocks_detach = true;
                                        facts
                                            .active_readers
                                            .sources
                                            .push(format!("local_reader:{}", cand_path.display()));
                                        continue;
                                    }
                                    if sibling_paths.contains(&canon_cand)
                                        || sibling_inodes.contains(&(id.dev, id.ino))
                                    {
                                        shared_sibling_hits += 1;
                                        report.crossseed_siblings_preserved += 1;
                                        continue;
                                    }
                                    if library_owned {
                                        report.hardlinks_preserved += 1;
                                        continue;
                                    }
                                    let outcome = storage
                                        .delete_with_policy_under_root(
                                            &cand_root,
                                            &cand_path,
                                            DeletePolicy::SafeHardlink,
                                            true,
                                        )
                                        .await?;
                                    if outcome.nlink_before == 1
                                        && outcome.reason.starts_with("dry_run: eligible")
                                    {
                                        if planned_paths.insert(canon_cand) {
                                            target_queued.push((
                                                cand_root,
                                                cand_path,
                                                id,
                                                ownership.and_then(|o| o.1),
                                                ownership.and_then(|o| o.2),
                                                ownership.and_then(|o| o.3),
                                            ));
                                        }
                                    } else if outcome.nlink_before > 1
                                        || outcome.reason.starts_with("protected")
                                    {
                                        report.hardlinks_preserved += 1;
                                    } else {
                                        report.missing_or_skipped += 1;
                                    }
                                }
                            }
                            continue;
                        }
                        Err(e) => return Err(e.into()),
                    };
                    let id = StorageEngine::inspect_file(&path)?;
                    let ownership = stat_mount_and_ids(&path);
                    let library_owned = facts.files.iter().any(|f| {
                        f.library_owned
                            && ((f.dev == id.dev && f.ino == id.ino)
                                || f.path == path.to_string_lossy())
                    });
                    observed_files.push(ObservedFileIdentity {
                        path: path.to_string_lossy().into_owned(),
                        dev: id.dev,
                        ino: id.ino,
                        nlink: id.nlink,
                        size_bytes: id.size_bytes,
                        revision: None,
                        stat_ok: true,
                        library_owned,
                        uid: ownership.and_then(|o| o.1),
                        gid: ownership.and_then(|o| o.2),
                        mode: ownership.and_then(|o| o.3),
                    });

                    if active_reader_check
                        .as_ref()
                        .is_some_and(|chk| chk(&path, id.dev, id.ino))
                    {
                        active_reader_hits += 1;
                        facts.active_readers.active_count =
                            facts.active_readers.active_count.saturating_add(1);
                        facts.active_readers.blocks_detach = true;
                        facts
                            .active_readers
                            .sources
                            .push(format!("local_reader:{}", path.display()));
                        continue;
                    }

                    if sibling_paths.contains(&canonical)
                        || sibling_inodes.contains(&(id.dev, id.ino))
                    {
                        shared_sibling_hits += 1;
                        report.crossseed_siblings_preserved += 1;
                        continue;
                    }

                    let outcome = storage
                        .delete_with_policy_under_root(
                            &root,
                            &path,
                            DeletePolicy::SafeHardlink,
                            true,
                        )
                        .await?;
                    if outcome.nlink_before == 1 && outcome.reason.starts_with("dry_run: eligible")
                    {
                        if planned_paths.insert(canonical) {
                            target_queued.push((
                                root.clone(),
                                path,
                                id,
                                ownership.and_then(|o| o.1),
                                ownership.and_then(|o| o.2),
                                ownership.and_then(|o| o.3),
                            ));
                        }
                    } else if outcome.nlink_before > 1 || outcome.reason.starts_with("protected") {
                        report.hardlinks_preserved += 1;
                    } else {
                        report.missing_or_skipped += 1;
                    }
                }
            } else {
                observed_files = facts.files.clone();
            }

            if !observed_files.is_empty() {
                facts.files = observed_files;
            }
            if shared_sibling_hits > 0 {
                let mut sibs = sibling_observations_by_hash
                    .get(hash)
                    .cloned()
                    .unwrap_or_default();
                if sibs.is_empty() {
                    sibs.push(SiblingObservation {
                        instance_id: "cross-seed".into(),
                        info_hash: hash.clone(),
                        online: true,
                        shares_payload: true,
                        state: "Seeding".into(),
                    });
                } else {
                    for s in &mut sibs {
                        s.shares_payload = true;
                    }
                }
                facts.siblings = sibs;
            }

            let same_mount_for_all_files = match mount_dev {
                Some(mdev) => facts
                    .files
                    .iter()
                    .filter(|f| f.stat_ok)
                    .all(|f| f.dev == mdev),
                None => !check_files && facts.files.is_empty(),
            };
            facts.mount = ObservedMountInfo {
                root_path: root.to_string_lossy().into_owned(),
                exists: mount_exists || (!check_files && root.as_os_str().is_empty()),
                dev: mount_dev,
                same_mount_for_all_files,
                staging_same_mount: mount_exists,
            };

            let decision = SafetyDecision::evaluate(facts, Utc::now());
            target_policy_digests.insert(hash.clone(), decision.policy_digest.clone());
            if !decision.permissions.detach.is_known_safe() {
                report.holds.push(RemovalHoldRecord {
                    scope: "preflight".into(),
                    target: hash.clone(),
                    reason: decision.reasons.join("; "),
                    reconciled_targets: Vec::new(),
                });
                return Err(MonarrError::Policy(format!(
                    "removal blocked for '{}' on '{}': {}",
                    hash,
                    target.info.instance_id,
                    decision.reasons.join("; ")
                )));
            }
            if !dry_run && check_files {
                if !mount_exists {
                    return Err(MonarrError::Policy(format!(
                        "target mount '{}' missing or unstatable before file operation on '{}'",
                        root.display(),
                        hash
                    )));
                }
                if active_reader_hits > 0 {
                    return Err(MonarrError::Policy(format!(
                        "active media reader/playback session blocks removal for '{hash}'",
                    )));
                }
                if policy == DeletePolicy::ForceDelete
                    && (!decision.permissions.unlink.is_known_safe()
                        || !decision.permissions.stage.is_known_safe())
                {
                    return Err(MonarrError::Policy(format!(
                        "force_delete blocked for '{}' on '{}': {}",
                        hash,
                        target.info.instance_id,
                        decision.reasons.join("; ")
                    )));
                }
            }
            let stage_unshared_allowed = if decision.permissions.stage.is_known_safe() {
                true
            } else if policy == DeletePolicy::SafeHardlink && !target_queued.is_empty() {
                let queued_paths: HashSet<String> = target_queued
                    .iter()
                    .map(|(_, p, _, _, _, _)| p.to_string_lossy().into_owned())
                    .collect();
                let mut subset_facts = decision.facts.clone();
                subset_facts
                    .files
                    .retain(|f| queued_paths.contains(&f.path));
                // Only clear `shares_payload` on router-verified siblings when we actually found
                // matching shared-sibling hits; never wipe caller-supplied external sibling protection.
                if shared_sibling_hits > 0 {
                    for sib in &mut subset_facts.siblings {
                        sib.shares_payload = false;
                    }
                }
                !subset_facts.files.is_empty()
                    && SafetyDecision::evaluate(subset_facts, now)
                        .permissions
                        .stage
                        .is_known_safe()
            } else {
                false
            };
            if !stage_unshared_allowed {
                target_queued.clear();
            } else {
                report.unshared_files_to_delete += target_queued.len();
            }

            planned_targets.push(PlannedTarget {
                hash: hash.clone(),
                instance_id: target.info.instance_id.clone(),
                decision: decision.clone(),
                root,
                mount_dev,
                queued_files: target_queued,
                seed_routes,
            });
            report.decisions.push(decision);
        }

        let batch_policy_digest = {
            let joined: Vec<String> = target_policy_digests
                .iter()
                .map(|(h, d)| format!("{h}:{d}"))
                .collect();
            monarr_core::compute_policy_digest(&joined.join("|"), None)
        };
        let principal_label = auth.principal();
        let current_receipt = BatchReviewReceipt::from_decisions_for_principal(
            &batch_policy_digest,
            &principal_label,
            &report.decisions,
            now,
            300,
        );
        report.policy_digest = current_receipt.policy_digest.clone();
        report.review_digest = current_receipt.review_digest.clone();

        match auth {
            RemovalApplyAuth::Preview { principal } => {
                if target_facts.is_some() {
                    let issued = self.review_store.issue(
                        ReviewScopeKind::TransferRemove,
                        &principal,
                        current_receipt,
                        now,
                    );
                    report.policy_digest = issued.policy_digest;
                    report.review_digest = issued.review_digest;
                }
                report.verified_files = planned_targets
                    .iter()
                    .flat_map(|pt| {
                        pt.queued_files
                            .iter()
                            .map(|(_, path, id, _, _, _)| (path.clone(), (id.dev, id.ino)))
                    })
                    .collect();
                report.target_results = planned_targets
                    .iter()
                    .map(|pt| RemovalTargetOutcome {
                        instance_id: pt.instance_id.clone(),
                        info_hash: pt.hash.clone(),
                        attempt_generation: pt.decision.facts.attempt_generation,
                        disposition: pt.decision.disposition,
                        permissions: pt.decision.permissions,
                        detach_outcome: "preview".into(),
                        reconciled_present: Some(true),
                        detail: (!pt.decision.reasons.is_empty())
                            .then(|| pt.decision.reasons.join("; ")),
                    })
                    .collect();
                return Ok(report);
            }
            RemovalApplyAuth::ManualReviewed {
                principal,
                review_digest,
                policy_digest,
                receipt,
            } => {
                let consumed = self.review_store.validate_and_consume(
                    ReviewScopeKind::TransferRemove,
                    &principal,
                    &review_digest,
                    &policy_digest,
                    &report.decisions,
                    &batch_policy_digest,
                    now,
                )?;
                if consumed != receipt {
                    return Err(MonarrError::Policy(
                        "review receipt mismatch; re-preview required".into(),
                    ));
                }
            }
            RemovalApplyAuth::AutomatedPolicy {
                scheduler_owner: _,
                policy_digest,
            } => {
                if let Some(expected_pd) = policy_digest {
                    if expected_pd.trim() != batch_policy_digest {
                        return Err(MonarrError::Policy(
                            "automated removal policy_digest mismatch; re-evaluation required"
                                .into(),
                        ));
                    }
                }
            }
        }

        // Recheck authority for ALL targets in the batch before detaching the first target,
        // then recheck authority again immediately before EACH remote detach call.
        let final_check = async |pt: &PlannedTarget| -> Result<()> {
            let target = &targets[&pt.hash];
            if Box::pin(target.seed_routes(policy)).await? != pt.seed_routes {
                return Err(MonarrError::Policy(
                    "Tracker routes changed. Review again.".into(),
                ));
            }
            authority(target.info.clone()).await
        };
        for pt in &planned_targets {
            final_check(pt).await?;
        }

        let mut remote_outcomes: Vec<RemovalTargetOutcome> =
            Vec::with_capacity(planned_targets.len());
        let mut partial_failure: Option<(String, String)> = None;

        for (idx, pt) in planned_targets.iter().enumerate() {
            let target = &targets[&pt.hash];
            if let Err(err) = final_check(pt).await {
                partial_failure = Some(("authority_revoked".into(), err.to_string()));
                for rem in &planned_targets[idx..] {
                    remote_outcomes.push(RemovalTargetOutcome {
                        instance_id: rem.instance_id.clone(),
                        info_hash: rem.hash.clone(),
                        attempt_generation: rem.decision.facts.attempt_generation,
                        disposition: rem.decision.disposition,
                        permissions: rem.decision.permissions,
                        detach_outcome: if rem.hash == pt.hash {
                            "authority_revoked".into()
                        } else {
                            "not_attempted".into()
                        },
                        reconciled_present: None,
                        detail: (rem.hash == pt.hash).then(|| err.to_string()),
                    });
                }
                break;
            }
            // A client-side purge cannot be reversed if a later detach fails.
            // All file operations wait for confirmed absence of the full batch.
            if let Err(err) = target
                .backend
                .remove_observed_transfer(&target.info, DeletePolicy::TorrentOnly)
                .await
            {
                partial_failure = Some(("remote_detach_failed".into(), err.to_string()));
                remote_outcomes.push(RemovalTargetOutcome {
                    instance_id: pt.instance_id.clone(),
                    info_hash: pt.hash.clone(),
                    attempt_generation: pt.decision.facts.attempt_generation,
                    disposition: pt.decision.disposition,
                    permissions: pt.decision.permissions,
                    detach_outcome: "remote_failed".into(),
                    reconciled_present: None,
                    detail: Some(err.to_string()),
                });
                for rem in &planned_targets[(idx + 1)..] {
                    remote_outcomes.push(RemovalTargetOutcome {
                        instance_id: rem.instance_id.clone(),
                        info_hash: rem.hash.clone(),
                        attempt_generation: rem.decision.facts.attempt_generation,
                        disposition: rem.decision.disposition,
                        permissions: rem.decision.permissions,
                        detach_outcome: "not_attempted".into(),
                        reconciled_present: None,
                        detail: None,
                    });
                }
                break;
            }
            remote_outcomes.push(RemovalTargetOutcome {
                instance_id: pt.instance_id.clone(),
                info_hash: pt.hash.clone(),
                attempt_generation: pt.decision.facts.attempt_generation,
                disposition: pt.decision.disposition,
                permissions: pt.decision.permissions,
                detach_outcome: "detach_requested".into(),
                reconciled_present: None,
                detail: None,
            });
        }

        if let Some((kind, reason)) = partial_failure {
            // Reconcile every selected backend so callers see which targets actually detached vs remain listed.
            let mut present_by_hash: HashMap<String, Option<bool>> = HashMap::new();
            let mut checked = HashSet::new();
            for pt in &planned_targets {
                let target = &targets[&pt.hash];
                if !checked.insert(target.info.instance_id.clone()) {
                    continue;
                }
                let backend_hashes: Vec<String> = planned_targets
                    .iter()
                    .filter(|sub| Arc::ptr_eq(&targets[&sub.hash].backend, &target.backend))
                    .map(|sub| sub.hash.clone())
                    .collect();
                match target
                    .backend
                    .removal_inventory_for_hashes(&backend_hashes, false)
                    .await
                {
                    Ok(rows) => {
                        let listed: HashSet<String> = rows
                            .into_iter()
                            .map(|r| r.info_hash.trim().to_ascii_lowercase())
                            .collect();
                        for sub in &planned_targets {
                            if Arc::ptr_eq(&targets[&sub.hash].backend, &target.backend) {
                                present_by_hash
                                    .insert(sub.hash.clone(), Some(listed.contains(&sub.hash)));
                            }
                        }
                    }
                    Err(_) => {
                        for sub in &planned_targets {
                            if Arc::ptr_eq(&targets[&sub.hash].backend, &target.backend) {
                                present_by_hash.insert(sub.hash.clone(), None);
                            }
                        }
                    }
                }
            }
            for outcome in &mut remote_outcomes {
                if let Some(pres) = present_by_hash.get(&outcome.info_hash).copied() {
                    outcome.reconciled_present = pres;
                }
            }
            let summary: Vec<String> = remote_outcomes
                .iter()
                .map(|o| {
                    format!(
                        "{}@{}:{} (present={:?})",
                        o.info_hash, o.instance_id, o.detach_outcome, o.reconciled_present
                    )
                })
                .collect();
            return Err(MonarrError::Policy(format!(
                "{kind}: {reason}; local file deletion held; reconciled=[{}]",
                summary.join(", ")
            )));
        }

        // An accepted command may still be pending. Confirm the entire batch on
        // its original clients before staging or unlinking even the first payload.
        let mut checked = HashSet::new();
        for target in targets.values() {
            if !checked.insert(&target.info.instance_id) {
                continue;
            }
            let backend_hashes: Vec<String> = targets
                .iter()
                .filter(|(_, selected)| Arc::ptr_eq(&selected.backend, &target.backend))
                .map(|(h, _)| h.clone())
                .collect();
            for row in target
                .backend
                .removal_inventory_for_hashes(&backend_hashes, false)
                .await?
            {
                let hash = row.info_hash.trim().to_ascii_lowercase();
                if targets
                    .get(&hash)
                    .is_some_and(|selected| Arc::ptr_eq(&selected.backend, &target.backend))
                {
                    return Err(MonarrError::Policy(format!(
                        "transfer '{hash}' still listed on '{}', preserving all local files",
                        target.info.instance_id
                    )));
                }
            }
        }
        for outcome in &mut remote_outcomes {
            outcome.detach_outcome = "detached_confirmed".into();
            outcome.reconciled_present = Some(false);
        }
        report.target_results = remote_outcomes;

        if !check_files {
            return Ok(report);
        }

        let mut staged_this_batch: Vec<(StagingRestoreReceipt, PathBuf)> = Vec::new();
        let mut staged_count = 0usize;

        for pt in &planned_targets {
            if pt.queued_files.is_empty() {
                continue;
            }
            let current_root_dev = stat_mount_and_ids(&pt.root).map(|(d, _, _, _)| d);
            if current_root_dev.is_none() || current_root_dev != pt.mount_dev {
                rollback_staged_batch(&mut staged_this_batch);
                return Err(MonarrError::Policy(format!(
                    "mount '{}' disappeared or changed device before local file operation; restored staged files",
                    pt.root.display()
                )));
            }

            for (root, path, expected, uid, gid, mode) in &pt.queued_files {
                // Re-check mount device immediately before EVERY file operation.
                let mount_now = stat_mount_and_ids(root).map(|(d, _, _, _)| d);
                if mount_now.is_none() || mount_now != pt.mount_dev {
                    rollback_staged_batch(&mut staged_this_batch);
                    return Err(MonarrError::Policy(format!(
                        "mount '{}' disappeared before local file operation '{}'; restored staged files",
                        root.display(),
                        path.display()
                    )));
                }

                // Re-check local (dev, ino), nlink == 1, and active readers immediately before file op.
                let ok_identity = StorageEngine::inspect_file(path)
                    .ok()
                    .filter(|id| id.dev == expected.dev && id.ino == expected.ino && id.nlink == 1);
                let Some(id_now) = ok_identity else {
                    report.missing_or_skipped += 1;
                    report.file_results.push(RemovalFileOutcome {
                        path: path.to_string_lossy().into_owned(),
                        dev: expected.dev,
                        ino: expected.ino,
                        action: "held_identity_or_link_changed".into(),
                        staged_path: None,
                        receipt_id: None,
                        detail: Some("local (dev, ino) or nlink!=1 changed before file op".into()),
                    });
                    report.holds.push(RemovalHoldRecord {
                        scope: "local_recheck".into(),
                        target: path.to_string_lossy().into_owned(),
                        reason: "local file identity changed or new hardlink appeared".into(),
                        reconciled_targets: Vec::new(),
                    });
                    continue;
                };
                if active_reader_check
                    .as_ref()
                    .is_some_and(|chk| chk(path, id_now.dev, id_now.ino))
                {
                    report.missing_or_skipped += 1;
                    report.file_results.push(RemovalFileOutcome {
                        path: path.to_string_lossy().into_owned(),
                        dev: id_now.dev,
                        ino: id_now.ino,
                        action: "held_active_reader".into(),
                        staged_path: None,
                        receipt_id: None,
                        detail: Some("active reader opened before local file op".into()),
                    });
                    report.holds.push(RemovalHoldRecord {
                        scope: "local_recheck".into(),
                        target: path.to_string_lossy().into_owned(),
                        reason: "active reader opened before local file op".into(),
                        reconciled_targets: Vec::new(),
                    });
                    continue;
                }

                if fail_staging_after.is_some_and(|limit| staged_count >= limit) {
                    let mut to_rollback = std::mem::take(&mut staged_this_batch);
                    let restored = tokio::task::spawn_blocking(move || {
                        rollback_staged_batch(&mut to_rollback);
                        to_rollback.len()
                    })
                    .await
                    .unwrap_or(0);
                    return Err(MonarrError::Storage(format!(
                        "interrupted while staging '{}'; restored {restored} staged file(s)",
                        path.display()
                    )));
                }

                let seq = RECEIPT_SEQ.fetch_add(1, Ordering::Relaxed);
                let receipt_id = format!("rm-{}-{seq}", now.timestamp_millis());
                let staged_name = safe_stage_filename(&receipt_id, path);
                let root_cl = root.clone();
                let path_cl = path.clone();
                let expected_cl = expected.clone();
                let expected_meta = (*uid, *gid, *mode);
                let receipt_id_cl = receipt_id.clone();
                let staged_name_cl = staged_name.clone();
                let batch_for_rollback = staged_this_batch.clone();

                let stage_res = tokio::task::spawn_blocking(move || -> Result<(StagingRestoreReceipt, PathBuf, FileIdentity, PathBuf)> {
                    let mut moved_pair: Option<(StagingRestoreReceipt, PathBuf)> = None;
                    let inner: Result<(StagingRestoreReceipt, PathBuf, FileIdentity, PathBuf)> = (|| {
                        let recycle_root = root_cl.join(".RecycleBin");
                        let stage_dir = recycle_root.join(".monarr-stage");
                        let receipts_dir = recycle_root.join(".monarr-receipts");
                        ensure_private_dir_under_root(&root_cl, &recycle_root)?;
                        let canon_stage_dir = ensure_private_dir_under_root(&root_cl, &stage_dir)?;
                        let canon_receipts_dir = ensure_private_dir_under_root(&root_cl, &receipts_dir)?;
                        let receipt_path = canon_receipts_dir.join(format!("{receipt_id_cl}.json"));
                        let (mut receipt, staged_path, verified_id) = prepare_pending_staging_receipt(
                            receipt_id_cl,
                            "safe_remove",
                            &path_cl,
                            &canon_stage_dir,
                            std::ffi::OsStr::new(&staged_name_cl),
                            Some(root_cl.as_path()),
                            None,
                        )?;
                        let canon_src = PathBuf::from(&receipt.original_path);
                        if verified_id != expected_cl
                            || (receipt.uid, receipt.gid, receipt.mode) != expected_meta
                        {
                            return Err(MonarrError::Policy(
                                "file identity changed before staging".into(),
                            ));
                        }
                        write_receipt_atomic(&receipt_path, &receipt)?;

                        let parent_id = receipt.parent_dev.zip(receipt.parent_ino);
                        if let Err(error) = StorageEngine::recycle_file_under_parent(
                            &canon_src,
                            &staged_path,
                            &verified_id,
                            parent_id,
                            true,
                        ) {
                            receipt.state = StagingReceiptState::Failed;
                            let _ = write_receipt_atomic(&receipt_path, &receipt);
                            return Err(MonarrError::Storage(format!(
                                "failed same-mount staging for '{}': {error}; restored prior staged files",
                                path_cl.display()
                            )));
                        }
                        receipt.state = StagingReceiptState::Staged;
                        moved_pair = Some((receipt.clone(), receipt_path.clone()));
                        write_receipt_atomic(&receipt_path, &receipt)?;
                        Ok((receipt, staged_path, verified_id, receipt_path))
                    })();
                    if inner.is_err() {
                        let mut rb = batch_for_rollback;
                        if let Some(pair) = moved_pair {
                            rb.push(pair);
                        }
                        rollback_staged_batch(&mut rb);
                    }
                    inner
                })
                .await
                .map_err(|e| MonarrError::Internal(format!("safe_remove staging task failed: {e}")));

                let (receipt, staged_path, verified_id, receipt_path) = match stage_res {
                    Ok(Ok(tuple)) => tuple,
                    Ok(Err(e)) => {
                        staged_this_batch.clear();
                        return Err(e);
                    }
                    Err(e) => {
                        let mut to_rb = std::mem::take(&mut staged_this_batch);
                        let _ =
                            tokio::task::spawn_blocking(move || rollback_staged_batch(&mut to_rb))
                                .await;
                        return Err(e);
                    }
                };
                staged_count += 1;
                staged_this_batch.push((receipt.clone(), receipt_path));
                report.deleted_files += 1;
                report.staging_receipts.push(receipt);
                report.file_results.push(RemovalFileOutcome {
                    path: path.to_string_lossy().into_owned(),
                    dev: verified_id.dev,
                    ino: verified_id.ino,
                    action: "staged".into(),
                    staged_path: Some(staged_path.to_string_lossy().into_owned()),
                    receipt_id: Some(receipt_id),
                    detail: None,
                });
                // Preserve original parent directories on reversible staging so
                // restore never needs to recreate unverified directories.
            }
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{
        AddTransferRequest, TrackerRuleEvidence, TransferAction, TransferBackendKind, TransferFile,
        WriterLeaseEvidence,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Clone, Copy)]
    enum AfterRemove {
        Absent,
        Listed,
        Unavailable,
    }

    struct RemovalClient {
        row: TransferInfo,
        replaced: AtomicBool,
        seeders: AtomicUsize,
        acknowledged: AtomicBool,
        after_remove: AfterRemove,
        link_on_detach: Option<(PathBuf, PathBuf)>,
    }

    impl RemovalClient {
        fn current(&self) -> TransferInfo {
            let mut info = self.row.clone();
            if self.replaced.load(Ordering::SeqCst) {
                info.added_at += chrono::Duration::seconds(1);
            }
            info
        }
    }

    #[async_trait::async_trait]
    impl TransferBackend for RemovalClient {
        fn kind(&self) -> TransferBackendKind {
            self.row.backend
        }
        #[allow(clippy::misnamed_getters)]
        fn name(&self) -> &str {
            &self.row.instance_id
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            if self.acknowledged.load(Ordering::SeqCst) {
                match self.after_remove {
                    AfterRemove::Absent => return Ok(vec![]),
                    AfterRemove::Listed => {}
                    AfterRemove::Unavailable => {
                        return Err(MonarrError::Policy("inventory unavailable".into()))
                    }
                }
            }
            Ok(vec![self.current()])
        }
        async fn inspect_transfer(&self, _: &str) -> Result<monarr_core::TransferDetailView> {
            let info = self.current();
            let host = info.tracker_domain.as_deref().unwrap_or("tracker.example");
            let tracker = monarr_core::TransferTrackerInfo {
                url: format!("https://{host}/announce"),
                num_seeds: i64::try_from(self.seeders.load(Ordering::SeqCst)).ok(),
                status: "working".into(),
                ..Default::default()
            };
            Ok(monarr_core::TransferDetailView {
                info,
                trackers: vec![tracker],
                ..Default::default()
            })
        }
        async fn remove_observed_transfer(
            &self,
            observed: &TransferInfo,
            delete_policy: DeletePolicy,
        ) -> Result<()> {
            if observed.added_at != self.current().added_at {
                return Err(MonarrError::Policy("generation changed".into()));
            }
            self.control_transfer(&observed.info_hash, TransferAction::Remove, delete_policy)
                .await
        }
        async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
            unreachable!()
        }
        async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
            unreachable!()
        }
        async fn control_transfer(
            &self,
            hash: &str,
            action: TransferAction,
            policy: DeletePolicy,
        ) -> Result<()> {
            assert_eq!(hash, self.row.info_hash);
            assert_eq!(action, TransferAction::Remove);
            assert_eq!(policy, DeletePolicy::TorrentOnly);
            assert!(!self.acknowledged.swap(true, Ordering::SeqCst));
            if let Some((src, dst)) = &self.link_on_detach {
                std::fs::hard_link(src, dst)?;
            }
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn mixed_clients_hold_the_whole_review_and_name_the_missing_inventory() {
        let router = TransferRouter::new(Default::default());
        for (kind, id, unavailable) in [
            (TransferBackendKind::Qbittorrent, "primary", false),
            (TransferBackendKind::MonarrSwarm, "monarr_swarm", false),
            (TransferBackendKind::Transmission, "archive", true),
        ] {
            router
                .register_backend(Arc::new(RemovalClient {
                    row: TransferInfo {
                        backend: kind,
                        instance_id: id.into(),
                        files: vec![TransferFile::default()],
                        ..Default::default()
                    },
                    replaced: AtomicBool::new(false),
                    seeders: AtomicUsize::new(8),
                    acknowledged: AtomicBool::new(unavailable),
                    after_remove: AfterRemove::Unavailable,
                    link_on_detach: None,
                }))
                .await;
        }
        for err in [
            router.list_transfers_fresh(true).await.unwrap_err(),
            router
                .list_transfers_fresh_for_hashes(&["a".repeat(40)], true)
                .await
                .unwrap_err(),
        ] {
            assert!(err.to_string().contains("Transmission (archive)"), "{err}");
            assert!(err.to_string().contains("refresh Transfers"));
        }
    }

    #[test]
    fn seeder_floor_rejects_untrusted_mirrors_and_ignores_aggregate_counts() {
        let tracker = monarr_core::TransferTrackerInfo {
            url: "https://tracker.example/announce".into(),
            num_seeds: Some(6),
            status: "working".into(),
            ..Default::default()
        };
        let mut detail = monarr_core::TransferDetailView {
            info: TransferInfo {
                tracker_domain: Some("tracker.example".into()),
                num_complete: Some(100),
                num_seeds: Some(100),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(detail.verified_seed_routes().is_none());
        detail.trackers.push(tracker.clone());
        assert!(detail.verified_seed_routes().is_some());
        detail.trackers.push(tracker);
        for count in [None, Some(0), Some(-1), Some(5), Some(i64::MAX)] {
            detail.trackers[1].num_seeds = count;
            assert!(detail.verified_seed_routes().is_none());
        }
        detail.trackers[1].num_seeds = Some(50);
        detail.trackers[1].status = "error".into();
        assert!(detail.verified_seed_routes().is_none());
        detail.trackers.pop();
        detail.info.has_tracker_error = Some(true);
        assert!(detail.verified_seed_routes().is_none());
        detail.info.has_tracker_error = Some(false);
        detail.info.tracker_domain = Some("different.example".into());
        assert!(detail.verified_seed_routes().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn standalone_cleanup_distinguishes_uncreated_files_from_missing_payloads() -> Result<()>
    {
        use monarr_core::TransferState;
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let library = root.join("library");
        let downloads = root.join("downloads");
        std::fs::create_dir(&library)?;
        std::fs::create_dir(&downloads)?;
        let old = library.join("old.mkv");
        std::fs::write(&old, b"keep")?;
        let id = StorageEngine::inspect_file(&old)?;
        let row = TransferInfo {
            info_hash: "e".repeat(40),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "qb".into(),
            client_state: Some("queuedDL".into()),
            state: TransferState::Queued,
            save_path: downloads.clone(),
            total_bytes: 100,
            amount_left: Some(100),
            files: vec![TransferFile {
                path: downloads.join("pack/other.mkv"),
                size_bytes: 100,
                ..Default::default()
            }],
            ..Default::default()
        };
        async fn router(row: TransferInfo) -> TransferRouter {
            let r = TransferRouter::new(Default::default());
            r.register_backend(Arc::new(RemovalClient {
                row,
                replaced: AtomicBool::new(false),
                seeders: AtomicUsize::new(0),
                acknowledged: AtomicBool::new(false),
                after_remove: AfterRemove::Absent,
                link_on_detach: None,
            }))
            .await;
            r
        }
        let r = router(row.clone()).await;
        r.verify_unseeded_payload_at(&id, &old).await?;
        let archived = "a".repeat(40);
        r.verify_archived_payload(&archived, &id, &old, &old)
            .await?;
        // A re-added torrent can point at a different, still uncreated path.
        // Neither the path exception nor a case difference can clear its hash.
        assert!(r
            .verify_archived_payload(&row.info_hash.to_uppercase(), &id, &old, &old)
            .await
            .is_err());
        assert!(r
            .verify_archived_payload("", &id, &old, &old)
            .await
            .is_err());
        assert!(r.verify_unseeded_payload(&id).await.is_err());
        assert!(r
            .verify_detached_payload(&TransferInfo::default(), &id)
            .await
            .is_err());
        let mut stalled = row.clone();
        stalled.state = TransferState::Downloading;
        stalled.client_state = Some("stalledDL".into());
        stalled.progress = 0.2;
        stalled.amount_left = Some(80);
        router(stalled)
            .await
            .verify_unseeded_payload_at(&id, &old)
            .await?;

        for change in [
            (|r: &mut TransferInfo| r.completed_at = Some(Utc::now())) as fn(&mut TransferInfo),
            |r| r.seed_time_secs = 1,
            |r| r.state = TransferState::Seeding,
            |r| r.client_state = Some("stalledUP".into()),
            |r| r.progress = 1.,
            |r| r.amount_left = None,
            |r| r.amount_left = Some(0),
            |r| r.files[0].progress = f64::NAN,
            |r| r.files[0].progress = 0.5,
            |r| r.files[0].verified_bytes = 1,
            |r| r.files[0].size_bytes = 0,
            |r| r.files[0].path = r.save_path.join("../other.mkv"),
            |r| r.files[0].path = r.save_path.join("pack/other.mkv/"),
            |r| r.files[0].path = r.save_path.with_file_name("outside.mkv"),
            |r| r.save_path = r.save_path.join("pack"),
            |r| r.download_path = Some(r.save_path.join("partial")),
        ] {
            let mut held = row.clone();
            change(&mut held);
            assert!(router(held)
                .await
                .verify_unseeded_payload_at(&id, &old)
                .await
                .is_err());
        }
        symlink(&library, downloads.join("pack"))?;
        assert!(r.verify_unseeded_payload_at(&id, &old).await.is_err());
        std::fs::remove_file(downloads.join("pack"))?;
        std::fs::create_dir(downloads.join("pack"))?;
        let path = &row.files[0].path;
        symlink(library.join("absent"), path)?;
        assert!(r.verify_unseeded_payload_at(&id, &old).await.is_err());
        std::fs::remove_file(path)?;
        symlink(&old, path)?;
        assert!(r.verify_unseeded_payload_at(&id, &old).await.is_err());
        std::fs::remove_file(path)?;
        std::fs::hard_link(&old, path)?;
        assert!(r.verify_unseeded_payload_at(&id, &old).await.is_err());
        std::fs::remove_file(path)?;
        let recycle = library.join(".monarr-recycle");
        std::fs::create_dir(&recycle)?;
        let dest = recycle.join("token");
        std::fs::rename(&old, &dest)?;
        assert!(r.verify_unseeded_payload_at(&id, &old).await.is_err());
        r.verify_unseeded_staged_payload(&id, &dest, &old).await?;
        r.verify_archived_payload(&archived, &id, &dest, &old)
            .await?;
        let mut bound = row;
        bound.save_path = library;
        bound.files[0].path = old.clone();
        let rebound = router(bound).await;
        assert!(rebound
            .verify_unseeded_staged_payload(&id, &dest, &old)
            .await
            .is_err());
        assert!(rebound
            .verify_archived_payload(&archived, &id, &dest, &old)
            .await
            .is_err());
        assert_eq!(std::fs::read(dest)?, b"keep");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cleanup_allows_benign_fleet_states_and_reports_specific_blockers() -> Result<()> {
        use std::os::unix::fs::symlink;
        struct MappedClient {
            rows: Arc<tokio::sync::Mutex<Vec<TransferInfo>>>,
            remote_prefix: PathBuf,
            local_prefix: PathBuf,
            instance: String,
        }
        #[async_trait::async_trait]
        impl TransferBackend for MappedClient {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                &self.instance
            }
            fn translate_remote_to_local(&self, remote: &Path) -> Result<PathBuf> {
                if let Ok(rel) = remote.strip_prefix(&self.remote_prefix) {
                    Ok(self.local_prefix.join(rel))
                } else {
                    Ok(remote.to_path_buf())
                }
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.rows.lock().await.clone())
            }
            async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
                unreachable!()
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                unreachable!()
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let library = root.join("library");
        let downloads = root.join("downloads");
        let incomplete = root.join("incomplete");
        std::fs::create_dir(&library)?;
        std::fs::create_dir(&downloads)?;
        std::fs::create_dir(&incomplete)?;
        let old = library.join("old.mkv");
        std::fs::write(&old, b"keep-data")?;
        let id = StorageEngine::inspect_file(&old)?;
        let remote_dl = PathBuf::from("/remote-dl");
        let remote_inc = PathBuf::from("/remote-inc");

        // Local partial file exists in incomplete/ with .!qB suffix.
        std::fs::write(incomplete.join("partial.mkv.!qB"), b"partial")?;

        let rows = Arc::new(tokio::sync::Mutex::new(vec![
            // Unselected DoNotDownload file missing on disk.
            TransferInfo {
                id: "t1".into(),
                info_hash: "1".repeat(40),
                name: "SelectivePack".into(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "qb-map".into(),
                state: TransferState::Seeding,
                client_state: Some("stalledUP".into()),
                progress: 1.0,
                save_path: remote_dl.clone(),
                total_bytes: 200,
                files: vec![TransferFile {
                    path: remote_dl.join("pack/skipped.mkv"),
                    size_bytes: 200,
                    priority: TransferFilePriority::DoNotDownload,
                    ..Default::default()
                }],
                ..Default::default()
            },
            // Incomplete download with separate download_path and .!qB suffix (mapped).
            TransferInfo {
                id: "t2".into(),
                info_hash: "2".repeat(40),
                name: "ActivePartial".into(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "qb-map".into(),
                state: TransferState::Downloading,
                client_state: Some("downloading".into()),
                progress: 0.4,
                save_path: remote_dl.clone(),
                download_path: Some(remote_inc.clone()),
                total_bytes: 100,
                amount_left: Some(60),
                files: vec![TransferFile {
                    path: remote_dl.join("partial.mkv"),
                    size_bytes: 100,
                    progress: 0.4,
                    ..Default::default()
                }],
                ..Default::default()
            },
            // Paused incomplete uncreated file using remote-to-local path mapping.
            TransferInfo {
                id: "t3".into(),
                info_hash: "3".repeat(40),
                name: "PausedDL".into(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "qb-map".into(),
                state: TransferState::Paused,
                client_state: Some("pausedDL".into()),
                progress: 0.0,
                save_path: remote_dl.clone(),
                total_bytes: 500,
                amount_left: Some(500),
                files: vec![TransferFile {
                    path: remote_dl.join("paused/ep.mkv"),
                    size_bytes: 500,
                    ..Default::default()
                }],
                ..Default::default()
            },
            // Unfetched magnet with empty file list.
            TransferInfo {
                id: "t4".into(),
                info_hash: "4".repeat(40),
                name: "MagnetPending".into(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "qb-map".into(),
                state: TransferState::FetchingMetadata,
                client_state: Some("metaDL".into()),
                has_metadata: Some(false),
                progress: 0.0,
                total_bytes: 0,
                files: vec![],
                ..Default::default()
            },
            // Usenet item with empty file list.
            TransferInfo {
                id: "t5".into(),
                info_hash: "5".repeat(40),
                name: "UsenetJob".into(),
                backend: TransferBackendKind::Usenet,
                instance_id: "qb-map".into(),
                state: TransferState::Downloading,
                files: vec![],
                ..Default::default()
            },
        ]));

        struct DualPrefixMappedClient {
            inner: MappedClient,
            extra_remote: PathBuf,
            extra_local: PathBuf,
        }
        #[async_trait::async_trait]
        impl TransferBackend for DualPrefixMappedClient {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                self.inner.name()
            }
            fn translate_remote_to_local(&self, remote: &Path) -> Result<PathBuf> {
                if let Ok(rel) = remote.strip_prefix(&self.extra_remote) {
                    Ok(self.extra_local.join(rel))
                } else {
                    self.inner.translate_remote_to_local(remote)
                }
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                self.inner.list_transfers().await
            }
            async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
                unreachable!()
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                unreachable!()
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let router = TransferRouter::new(Default::default());
        router
            .register_backend(Arc::new(DualPrefixMappedClient {
                inner: MappedClient {
                    rows: Arc::clone(&rows),
                    remote_prefix: remote_dl.clone(),
                    local_prefix: downloads.clone(),
                    instance: "qb-map".into(),
                },
                extra_remote: remote_inc,
                extra_local: incomplete.clone(),
            }))
            .await;

        assert_eq!(router.preflight_fleet_payloads().await?, None);
        let snap = tokio::sync::Mutex::new(None);
        let targets = vec![(id.clone(), old.clone(), old.clone())];
        router
            .verify_batch_payloads_with_snapshot(&snap, None, &targets)
            .await
            .expect("benign fleet states must pass");

        // Mid-batch symlink swap on a same-size candidate must be caught even with fresh snapshot.
        let alias = downloads.join("partial.mkv");
        symlink(&old, &alias)?;
        let err = router
            .verify_batch_payloads_with_snapshot(&snap, None, &targets)
            .await
            .unwrap_err();
        assert!(matches!(err, PayloadCheckFailure::InUse { .. }), "{err:?}");
        std::fs::remove_file(&alias)?;

        // Missing file on a completed torrent produces a specific FleetBlocker naming torrent/client/file.
        rows.lock().await.push(TransferInfo {
            id: "t6".into(),
            info_hash: "6".repeat(40),
            name: "BrokenSeed".into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "qb-map".into(),
            state: TransferState::Seeding,
            client_state: Some("missingFiles".into()),
            progress: 1.0,
            save_path: remote_dl.clone(),
            total_bytes: 999,
            files: vec![TransferFile {
                path: remote_dl.join("gone/episode.mkv"),
                size_bytes: 999,
                progress: 1.0,
                ..Default::default()
            }],
            ..Default::default()
        });
        let blocker = router
            .preflight_fleet_payloads()
            .await?
            .expect("missingFiles torrent must block");
        assert_eq!(blocker.code, "missing_file");
        assert_eq!(blocker.torrent_name, "BrokenSeed");
        assert_eq!(blocker.instance_id, "qb-map");
        assert_eq!(blocker.path.as_deref(), Some("episode.mkv"));
        assert!(blocker.message.contains("BrokenSeed"));
        assert!(blocker.message.contains("qb-map"));
        assert!(blocker.message.contains("episode.mkv"));

        // Snapshot immediately refreshes when fingerprint changes (new torrent added).
        let snap2 = tokio::sync::Mutex::new(None);
        rows.lock().await.pop();
        router
            .verify_batch_payloads_with_snapshot(&snap2, None, &targets)
            .await
            .expect("clean snapshot");
        rows.lock().await.push(TransferInfo {
            id: "t7".into(),
            info_hash: "7".repeat(40),
            name: "NewSeedUsingOld".into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "qb-map".into(),
            state: TransferState::Seeding,
            client_state: Some("stalledUP".into()),
            progress: 1.0,
            save_path: library.clone(),
            total_bytes: id.size_bytes,
            files: vec![TransferFile {
                path: old.clone(),
                size_bytes: id.size_bytes,
                progress: 1.0,
                ..Default::default()
            }],
            ..Default::default()
        });
        // Force fingerprint TTL expiry check.
        if let Some(s) = snap2.lock().await.as_mut() {
            s.last_fingerprint_check = Instant::now() - Duration::from_secs(5);
        }
        let err = router
            .verify_batch_payloads_with_snapshot(&snap2, None, &targets)
            .await
            .unwrap_err();
        assert!(
            matches!(err, PayloadCheckFailure::InUse { ref torrent_name, .. } if torrent_name == "NewSeedUsingOld"),
            "{err:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_unreadable_sibling_of_the_same_size_holds_the_removal() -> Result<()> {
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let path = root.join("movie.mkv");
        std::fs::write(&path, b"keep")?;
        let row = |hash: &str, instance: &str, file: PathBuf, size_bytes| TransferInfo {
            info_hash: hash.repeat(40),
            name: format!("{instance}-torrent"),
            instance_id: instance.into(),
            state: monarr_core::TransferState::Seeding,
            progress: 1.,
            save_path: file.parent().unwrap().into(),
            files: vec![TransferFile {
                path: file,
                size_bytes,
                progress: 1.,
                ..Default::default()
            }],
            ..Default::default()
        };
        let target = row("d", "main", path.clone(), 4);
        let lost = root.join("unmounted/movie.mkv");
        let preview = |sibling: TransferInfo| {
            let (storage, target) = (&storage, target.clone());
            async move {
                let router = TransferRouter::new(Default::default());
                for row in [target.clone(), sibling] {
                    router
                        .register_backend(Arc::new(RemovalClient {
                            row,
                            replaced: AtomicBool::new(false),
                            seeders: AtomicUsize::new(6),
                            acknowledged: AtomicBool::new(false),
                            after_remove: AfterRemove::Absent,
                            link_on_detach: None,
                        }))
                        .await;
                }
                router
                    .remove_transfers_checked(
                        storage,
                        Some("main"),
                        std::slice::from_ref(&target.info_hash),
                        DeletePolicy::SafeHardlink,
                        true,
                        |_| Ok(()),
                    )
                    .await
            }
        };

        let err = preview(row("e", "other", lost.clone(), 4))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("other-torrent"), "{err}");
        assert!(err.contains(&lost.display().to_string()), "{err}");

        // A dead torrent that cannot share this data must not block every removal.
        let mut unwanted = row("e", "other", lost.clone(), 4);
        unwanted.files[0].priority = monarr_core::TransferFilePriority::DoNotDownload;
        let mut unstarted = row("e", "other", lost.clone(), 4);
        unstarted.files[0].progress = 0.;
        // An unfinished torrent keeps its data in the download folder.
        let mut partial = row("e", "other", lost, 4);
        partial.progress = 0.5;
        partial.files[0].progress = 0.5;
        partial.download_path = Some(root.join("incomplete"));
        std::fs::create_dir(root.join("incomplete"))?;
        std::fs::write(root.join("incomplete/movie.mkv.!qB"), b"part")?;
        for sibling in [
            row("e", "other", root.join("unmounted/movie.mkv"), 5),
            unwanted,
            unstarted,
            partial,
        ] {
            assert_eq!(preview(sibling).await?.unshared_files_to_delete, 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn removal_rechecks_other_seeders_before_detach_even_with_force() -> Result<()> {
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let path = root.join("episode.mkv");
        std::fs::write(&path, b"keep")?;
        let router = TransferRouter::new(Default::default());
        let client = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "d".repeat(40),
                instance_id: "test".into(),
                state: monarr_core::TransferState::Seeding,
                progress: 1.,
                save_path: root,
                files: vec![TransferFile {
                    path: path.clone(),
                    size_bytes: 4,
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        router.register_backend(client.clone()).await;
        let hashes = std::slice::from_ref(&client.row.info_hash);
        for policy in [
            DeletePolicy::ForceDelete,
            DeletePolicy::SafeHardlink,
            DeletePolicy::TorrentOnly,
        ] {
            client.seeders.store(6, Ordering::SeqCst);
            router
                .remove_transfers_checked(&storage, None, hashes, policy, true, |_| Ok(()))
                .await?;
            let err = router
                .remove_transfers_with_authority(
                    &storage,
                    None,
                    hashes,
                    policy,
                    false,
                    |_| Ok(()),
                    |_| async {
                        client.seeders.store(5, Ordering::SeqCst);
                        Ok(())
                    },
                )
                .await
                .unwrap_err();
            assert!(err.to_string().contains("5 other seeders"), "{err}");
            assert!(router
                .remove_transfers_checked(&storage, None, hashes, policy, true, |_| Ok(()))
                .await
                .is_err());
            assert!(!client.acknowledged.load(Ordering::SeqCst));
            assert_eq!(std::fs::read(&path)?, b"keep");
        }
        Ok(())
    }

    #[tokio::test]
    async fn removal_keeps_the_generation_selected_before_a_redownload() -> Result<()> {
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let path = root.join("episode.mkv");
        std::fs::write(&path, b"payload")?;
        let router = TransferRouter::new(Default::default());
        let client = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "a".repeat(40),
                instance_id: "usenet".into(),
                backend: TransferBackendKind::Usenet,
                save_path: root,
                files: vec![TransferFile {
                    path: path.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        router.register_backend(client.clone()).await;
        for policy in [DeletePolicy::TorrentOnly, DeletePolicy::SafeHardlink] {
            client.replaced.store(false, Ordering::SeqCst);
            let result = router
                .remove_transfers_checked(
                    &storage,
                    None,
                    std::slice::from_ref(&client.row.info_hash),
                    policy,
                    false,
                    |_| {
                        client.replaced.store(true, Ordering::SeqCst);
                        Ok(())
                    },
                )
                .await;
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("generation changed"));
            assert!(!client.acknowledged.load(Ordering::SeqCst));
            assert_eq!(std::fs::read(&path)?, b"payload");
        }
        Ok(())
    }

    #[tokio::test]
    async fn safe_removal_requires_confirmed_absence_for_entire_batch() -> Result<()> {
        use AfterRemove::*;
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        for second in [Listed, Unavailable, Absent] {
            let dir = tempfile::tempdir()?;
            let root = dir.path().canonicalize()?;
            let router = TransferRouter::new(Default::default());
            let mut clients = Vec::new();
            let mut hashes = Vec::new();
            for (id, after_remove) in [("a", Absent), ("b", second)] {
                let path = root.join(format!("{id}.mkv"));
                std::fs::write(&path, b"payload")?;
                hashes.push(id.repeat(40));
                let client = Arc::new(RemovalClient {
                    row: TransferInfo {
                        info_hash: id.to_ascii_uppercase().repeat(40),
                        instance_id: id.into(),
                        backend: TransferBackendKind::Qbittorrent,
                        save_path: root.clone(),
                        files: vec![TransferFile {
                            path,
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    replaced: AtomicBool::new(false),
                    seeders: AtomicUsize::new(6),
                    acknowledged: AtomicBool::new(false),
                    after_remove,
                    link_on_detach: None,
                });
                router.register_backend(client.clone()).await;
                clients.push(client);
            }
            let result = router
                .remove_transfers_checked(
                    &storage,
                    None,
                    &hashes,
                    DeletePolicy::SafeHardlink,
                    false,
                    |_| Ok(()),
                )
                .await;
            assert!(clients
                .iter()
                .all(|c| c.acknowledged.load(Ordering::SeqCst)));
            match second {
                Absent => assert_eq!(result?.deleted_files, 2),
                Listed => assert!(result.unwrap_err().to_string().contains("still listed")),
                Unavailable => assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("inventory unavailable")),
            }
            for client in clients {
                let path = &client.row.files[0].path;
                if matches!(second, Absent) {
                    assert!(!path.exists());
                } else {
                    assert_eq!(std::fs::read(path)?, b"payload");
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn removal_preview_preserves_protected_hardlink_seed_across_repeats() -> Result<()> {
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let save_root = base.join("downloads");
        let library_root = base.join("library");
        std::fs::create_dir_all(&save_root)?;
        std::fs::create_dir_all(&library_root)?;

        let seed_path = save_root.join("seed.mkv");
        let library_path = library_root.join("seed.mkv");
        let bytes = b"protected-seed-bytes";
        std::fs::write(&seed_path, bytes)?;
        std::fs::hard_link(&seed_path, &library_path)?;

        let seed_id_before = StorageEngine::inspect_file(&seed_path)?;
        let library_id_before = StorageEngine::inspect_file(&library_path)?;
        assert_eq!(seed_id_before.nlink, 2);
        assert_eq!(library_id_before.nlink, 2);

        let router = TransferRouter::new(Default::default());
        let client = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "c".repeat(40),
                instance_id: "qbit-main".into(),
                backend: TransferBackendKind::Qbittorrent,
                tracker_domain: Some("example.tracker".into()),
                save_path: save_root,
                files: vec![TransferFile {
                    path: seed_path.clone(),
                    size_bytes: bytes.len() as u64,
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        router.register_backend(client.clone()).await;

        let inventory_before = router.list_transfers_fresh(true).await?;
        for policy in [DeletePolicy::SafeHardlink, DeletePolicy::ForceDelete] {
            for _ in 0..2 {
                let report = router
                    .remove_transfers_checked(
                        &storage,
                        Some("qbit-main"),
                        std::slice::from_ref(&client.row.info_hash),
                        policy,
                        true,
                        |_| Ok(()),
                    )
                    .await?;
                assert!(report.ok);
                assert!(report.dry_run);
                assert_eq!(report.delete_policy, policy);
                assert_eq!(report.affected_transfers, 1);
                assert_eq!(report.deleted_files, 0);
                assert_eq!(report.unshared_files_to_delete, 0);
                assert!(report.verified_files.is_empty());
                if policy == DeletePolicy::SafeHardlink {
                    assert_eq!(report.total_files_inspected, 1);
                    assert_eq!(report.hardlinks_preserved, 1);
                }
                assert!(!client.acknowledged.load(Ordering::SeqCst));
                assert_eq!(std::fs::read(&seed_path)?, bytes);
                assert_eq!(std::fs::read(&library_path)?, bytes);
                assert_eq!(StorageEngine::inspect_file(&seed_path)?, seed_id_before);
                assert_eq!(
                    StorageEngine::inspect_file(&library_path)?,
                    library_id_before
                );
            }
        }
        let inventory_after = router.list_transfers_fresh(true).await?;
        assert_eq!(inventory_after.len(), inventory_before.len());
        assert_eq!(inventory_after[0].info_hash, inventory_before[0].info_hash);
        Ok(())
    }

    #[tokio::test]
    async fn removal_preview_skips_missing_mount_without_remote_or_local_action() -> Result<()> {
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let missing_mount = base.join("missing-mount");
        let missing_file = missing_mount.join("episode.mkv");

        let router = TransferRouter::new(Default::default());
        let client = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "d".repeat(40),
                instance_id: "qbit-mount".into(),
                backend: TransferBackendKind::Qbittorrent,
                save_path: missing_mount.clone(),
                files: vec![TransferFile {
                    path: missing_file.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        router.register_backend(client.clone()).await;

        for policy in [DeletePolicy::SafeHardlink, DeletePolicy::ForceDelete] {
            for _ in 0..2 {
                let report = router
                    .remove_transfers_checked(
                        &storage,
                        Some("qbit-mount"),
                        std::slice::from_ref(&client.row.info_hash),
                        policy,
                        true,
                        |_| Ok(()),
                    )
                    .await?;
                assert!(report.ok);
                assert!(report.dry_run);
                assert_eq!(report.delete_policy, policy);
                assert_eq!(report.affected_transfers, 1);
                assert_eq!(report.deleted_files, 0);
                assert_eq!(report.unshared_files_to_delete, 0);
                assert!(report.verified_files.is_empty());
                if policy == DeletePolicy::SafeHardlink {
                    assert_eq!(report.total_files_inspected, 1);
                    assert_eq!(report.missing_or_skipped, 1);
                }
                assert!(!client.acknowledged.load(Ordering::SeqCst));
                assert!(!missing_mount.exists());
                assert!(!missing_file.exists());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn removal_preview_aborts_on_rejected_tracker_guard_without_side_effects() -> Result<()> {
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let path = root.join("guarded.mkv");
        let bytes = b"guarded-seed-bytes";
        std::fs::write(&path, bytes)?;
        let id_before = StorageEngine::inspect_file(&path)?;

        let router = TransferRouter::new(Default::default());
        let client = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "e".repeat(40),
                instance_id: "qbit-guard".into(),
                backend: TransferBackendKind::Qbittorrent,
                tracker_domain: Some("passthepopcorn.me".into()),
                save_path: root,
                files: vec![TransferFile {
                    path: path.clone(),
                    size_bytes: bytes.len() as u64,
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        router.register_backend(client.clone()).await;

        // This backend did not set the private flag. The known tracker
        // still requires explicit duty evidence, even with both callbacks.
        let err = router
            .remove_transfers_with_authority(
                &storage,
                None,
                std::slice::from_ref(&client.row.info_hash),
                DeletePolicy::TorrentOnly,
                false,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("requires verified Guardian tracker duty evidence"),
            "{err}"
        );

        for policy in [DeletePolicy::SafeHardlink, DeletePolicy::ForceDelete] {
            for _ in 0..2 {
                let err = router
                    .remove_transfers_checked(
                        &storage,
                        Some("qbit-guard"),
                        std::slice::from_ref(&client.row.info_hash),
                        policy,
                        true,
                        |info| {
                            if info.tracker_domain.as_deref() == Some("passthepopcorn.me") {
                                return Err(MonarrError::Policy("tracker rule revoked".into()));
                            }
                            Ok(())
                        },
                    )
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains("tracker rule revoked"));
                assert!(!client.acknowledged.load(Ordering::SeqCst));
                assert_eq!(std::fs::read(&path)?, bytes);
                assert_eq!(StorageEngine::inspect_file(&path)?, id_before);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn safe_removal_skips_unlink_when_hardlink_appears_between_detach_and_unlink(
    ) -> Result<()> {
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let save_root = base.join("downloads");
        let library_root = base.join("library");
        std::fs::create_dir_all(&save_root)?;
        std::fs::create_dir_all(&library_root)?;

        let seed_path = save_root.join("seed.mkv");
        let library_path = library_root.join("seed.mkv");
        let bytes = b"late-hardlink-protected-seed";
        std::fs::write(&seed_path, bytes)?;

        let router = TransferRouter::new(Default::default());
        let client = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "f".repeat(40),
                instance_id: "qbit-race".into(),
                backend: TransferBackendKind::Qbittorrent,
                save_path: save_root,
                files: vec![TransferFile {
                    path: seed_path.clone(),
                    size_bytes: bytes.len() as u64,
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: Some((seed_path.clone(), library_path.clone())),
        });
        router.register_backend(client.clone()).await;

        let report = router
            .remove_transfers_with_authority(
                &storage,
                Some("qbit-race"),
                std::slice::from_ref(&client.row.info_hash),
                DeletePolicy::SafeHardlink,
                false,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await?;

        assert!(client.acknowledged.load(Ordering::SeqCst));
        assert_eq!(report.deleted_files, 0);
        assert_eq!(report.missing_or_skipped, 1);
        assert_eq!(std::fs::read(&seed_path)?, bytes);
        assert_eq!(std::fs::read(&library_path)?, bytes);
        assert_eq!(StorageEngine::inspect_file(&seed_path)?.nlink, 2);
        assert_eq!(StorageEngine::inspect_file(&library_path)?.nlink, 2);
        Ok(())
    }

    #[tokio::test]
    async fn removal_with_authority_aborts_before_client_removal_on_late_revocation() -> Result<()>
    {
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let path = root.join("protected-seed.mkv");
        let bytes = b"authority-protected-seed";
        std::fs::write(&path, bytes)?;
        let id_before = StorageEngine::inspect_file(&path)?;

        let router = TransferRouter::new(Default::default());
        let client = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "1".repeat(40),
                instance_id: "qbit-auth".into(),
                backend: TransferBackendKind::Qbittorrent,
                save_path: root,
                files: vec![TransferFile {
                    path: path.clone(),
                    size_bytes: bytes.len() as u64,
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        router.register_backend(client.clone()).await;

        for policy in [
            DeletePolicy::TorrentOnly,
            DeletePolicy::SafeHardlink,
            DeletePolicy::ForceDelete,
        ] {
            let authority_calls = AtomicUsize::new(0);
            let preview = router
                .remove_transfers_with_authority(
                    &storage,
                    Some("qbit-auth"),
                    std::slice::from_ref(&client.row.info_hash),
                    policy,
                    true,
                    |_| Ok(()),
                    |_| {
                        authority_calls.fetch_add(1, Ordering::SeqCst);
                        async { Err(MonarrError::Policy("unexpected dry-run call".into())) }
                    },
                )
                .await?;
            assert!(preview.dry_run);
            assert_eq!(authority_calls.load(Ordering::SeqCst), 0);
            assert!(!client.acknowledged.load(Ordering::SeqCst));

            let revoked = AtomicBool::new(false);
            let err = router
                .remove_transfers_with_authority(
                    &storage,
                    Some("qbit-auth"),
                    std::slice::from_ref(&client.row.info_hash),
                    policy,
                    false,
                    |_| {
                        revoked.store(true, Ordering::SeqCst);
                        Ok(())
                    },
                    |info| {
                        let is_revoked = revoked.load(Ordering::SeqCst);
                        let hash = info.info_hash;
                        async move {
                            if is_revoked {
                                return Err(MonarrError::Policy(format!(
                                    "authority revoked for {hash}"
                                )));
                            }
                            Ok(())
                        }
                    },
                )
                .await
                .unwrap_err();
            assert!(err.to_string().contains("authority revoked"));
            assert!(!client.acknowledged.load(Ordering::SeqCst));
            assert_eq!(std::fs::read(&path)?, bytes);
            assert_eq!(StorageEngine::inspect_file(&path)?, id_before);
        }
        Ok(())
    }

    fn base_safe_facts(
        t: &TransferInfo,
        now: DateTime<Utc>,
        duty_satisfied: bool,
    ) -> SafetyEvidenceFacts {
        SafetyEvidenceFacts {
            instance_id: Some(t.instance_id.clone()),
            info_hash: t.info_hash.clone(),
            attempt_generation: Some(1),
            delete_policy: Some(DeletePolicy::SafeHardlink),
            policy_revision: Some("rev-1".into()),
            files: Vec::new(),
            file_list_present: !t.files.is_empty(),
            total_bytes: t.total_bytes,
            is_private_metainfo: Some(t.is_private),
            legacy_hnr_protected: false,
            tracker_rule: Some(TrackerRuleEvidence {
                tracker_domain: t.tracker_domain.clone(),
                matched_rule: Some("test-rule".into()),
                rule_verified: true,
                duty_satisfied,
                remaining_seed_secs: if duty_satisfied { 0 } else { 3600 },
                bonus_point_keep: false,
                min_seed_hours: 24.0,
                min_ratio: 1.0,
                max_seed_days: None,
            }),
            protected_tag_or_category: false,
            active_transfer_busy: false,
            siblings: Vec::new(),
            offline_siblings: 0,
            mirrored_instance_ambiguous: false,
            mount: ObservedMountInfo::default(),
            active_readers: ActiveReaderEvidence {
                check_available: true,
                active_count: 0,
                blocks_detach: false,
                sources: Vec::new(),
            },
            writer_lease: WriterLeaseEvidence {
                attempt_generation: Some(1),
                ..Default::default()
            },
            guardian_enabled: true,
            guardian_healthy: true,
            caller_owns_catalog_item: false,
            target_present: true,
            evidence_timestamp: Some(now),
            observation_max_age_secs: 300,
            policy_context: "policy=test".into(),
        }
    }

    #[tokio::test]
    async fn batch_remove_aborts_before_first_detach_when_second_target_blocked() -> Result<()> {
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let p1 = root.join("one.mkv");
        let p2 = root.join("two.mkv");
        std::fs::write(&p1, b"first-bytes")?;
        std::fs::write(&p2, b"second-bytes")?;

        let c1 = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "1".repeat(40),
                instance_id: "qbit-1".into(),
                backend: TransferBackendKind::Qbittorrent,
                save_path: root.clone(),
                files: vec![TransferFile {
                    path: p1.clone(),
                    size_bytes: 11,
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        let c2 = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "2".repeat(40),
                instance_id: "qbit-2".into(),
                backend: TransferBackendKind::Qbittorrent,
                tracker_domain: Some("tracker.example".into()),
                is_private: true,
                save_path: root.clone(),
                files: vec![TransferFile {
                    path: p2.clone(),
                    size_bytes: 12,
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        let router = TransferRouter::new(Default::default());
        router.register_backend(c1.clone()).await;
        router.register_backend(c2.clone()).await;

        let now = Utc::now();
        let mut facts = HashMap::new();
        facts.insert(
            c1.row.info_hash.clone(),
            base_safe_facts(&c1.row, now, true),
        );
        facts.insert(
            c2.row.info_hash.clone(),
            base_safe_facts(&c2.row, now, false),
        );

        for policy in [
            DeletePolicy::TorrentOnly,
            DeletePolicy::SafeHardlink,
            DeletePolicy::ForceDelete,
        ] {
            let targets = [c1.row.info_hash.clone(), c2.row.info_hash.clone()];
            for dry_run in [true, false] {
                let err = router
                    .remove_transfers_checked(&storage, None, &targets, policy, dry_run, |_| Ok(()))
                    .await
                    .unwrap_err();
                assert!(
                    err.to_string()
                        .contains("requires verified Guardian tracker duty evidence"),
                    "{err}"
                );
                assert!(!c1.acknowledged.load(Ordering::SeqCst));
                assert!(!c2.acknowledged.load(Ordering::SeqCst));
            }
            for facts in facts.values_mut() {
                facts.delete_policy = Some(policy);
            }
            let err = router
                .remove_transfers_reviewed(
                    &storage,
                    None,
                    &targets,
                    policy,
                    RemovalApplyAuth::AutomatedPolicy {
                        scheduler_owner: "test".into(),
                        policy_digest: None,
                    },
                    &facts,
                    None,
                    true,
                    None,
                    |_| Ok(()),
                    |_| async { Ok(()) },
                )
                .await
                .unwrap_err();
            assert!(err.to_string().contains("HnR obligation active"), "{err}");
            assert!(!c1.acknowledged.load(Ordering::SeqCst));
            assert!(!c2.acknowledged.load(Ordering::SeqCst));
            assert_eq!(std::fs::read(&p1)?, b"first-bytes");
            assert_eq!(std::fs::read(&p2)?, b"second-bytes");
        }
        Ok(())
    }

    async fn reviewed_force(
        router: &TransferRouter,
        storage: &StorageEngine,
        hashes: &[String],
        facts: &HashMap<String, SafetyEvidenceFacts>,
        preview: Option<&RemovalReport>,
    ) -> Result<RemovalReport> {
        router
            .remove_transfers_for_principal(
                storage,
                None,
                hashes,
                DeletePolicy::ForceDelete,
                preview.is_none(),
                "bearer:alice",
                preview.map(|p| p.review_digest.as_str()),
                preview.map(|p| p.policy_digest.as_str()),
                facts,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
    }

    #[tokio::test]
    async fn reviewed_force_requires_matching_evidence_then_stages_and_restores() -> Result<()> {
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let path = root.join("movie.mkv");
        std::fs::write(&path, b"movie")?;
        let client = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "8".repeat(40),
                instance_id: "qbit-main".into(),
                backend: TransferBackendKind::Qbittorrent,
                save_path: root.clone(),
                files: vec![TransferFile {
                    path: path.clone(),
                    size_bytes: 5,
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        let router = TransferRouter::new(Default::default());
        router.register_backend(client.clone()).await;
        let hashes = std::slice::from_ref(&client.row.info_hash);
        let mut facts = base_safe_facts(&client.row, Utc::now(), true);
        facts.delete_policy = Some(DeletePolicy::ForceDelete);
        let evidence = HashMap::from([(hashes[0].clone(), facts.clone())]);
        assert!(
            reviewed_force(&router, &storage, hashes, &HashMap::new(), None)
                .await
                .is_err()
        );
        let preview = reviewed_force(&router, &storage, hashes, &evidence, None).await?;
        assert_eq!(preview.unshared_files_to_delete, 1);
        assert_eq!(preview.verified_files.len(), 1);
        assert!(
            reviewed_force(&router, &storage, hashes, &HashMap::new(), Some(&preview))
                .await
                .is_err()
        );
        for stale in [
            SafetyEvidenceFacts {
                instance_id: Some("other".into()),
                ..facts.clone()
            },
            SafetyEvidenceFacts {
                attempt_generation: Some(2),
                ..facts.clone()
            },
            SafetyEvidenceFacts {
                file_list_present: false,
                ..facts.clone()
            },
            SafetyEvidenceFacts {
                target_present: false,
                ..facts.clone()
            },
            SafetyEvidenceFacts {
                guardian_healthy: false,
                ..facts.clone()
            },
            SafetyEvidenceFacts {
                tracker_rule: None,
                ..facts.clone()
            },
            SafetyEvidenceFacts {
                evidence_timestamp: Some(Utc::now() - chrono::Duration::minutes(6)),
                ..facts.clone()
            },
        ] {
            let stale = HashMap::from([(hashes[0].clone(), stale)]);
            assert!(
                reviewed_force(&router, &storage, hashes, &stale, Some(&preview))
                    .await
                    .is_err()
            );
        }
        client.replaced.store(true, Ordering::SeqCst);
        assert!(
            reviewed_force(&router, &storage, hashes, &evidence, Some(&preview))
                .await
                .is_err()
        );
        assert!(!client.acknowledged.load(Ordering::SeqCst));
        assert_eq!(std::fs::read(&path)?, b"movie");
        assert!(!root.join(".RecycleBin").exists());

        let preview = reviewed_force(&router, &storage, hashes, &evidence, None).await?;
        let applied = reviewed_force(&router, &storage, hashes, &evidence, Some(&preview)).await?;
        assert!(client.acknowledged.load(Ordering::SeqCst));
        assert_eq!(applied.deleted_files, 1);
        assert_eq!(applied.file_results[0].action, "staged");
        assert_eq!(applied.staging_receipts.len(), 1);
        let receipt = &applied.staging_receipts[0];
        assert_eq!(std::fs::read(&receipt.staged_path)?, b"movie");
        assert!(!path.exists());
        let receipt_path = root
            .join(".RecycleBin/.monarr-receipts")
            .join(format!("{}.json", receipt.receipt_id));
        let restored = TransferRouter::restore_staged_from_receipt(&receipt_path)?;
        assert_eq!(restored.state, StagingReceiptState::Restored);
        assert_eq!(std::fs::read(&path)?, b"movie");
        Ok(())
    }

    #[tokio::test]
    async fn batch_partial_remote_failure_stops_local_staging_and_reconciles_hold() -> Result<()> {
        struct FailRemoveSecond {
            inner: RemovalClient,
        }
        #[async_trait::async_trait]
        impl TransferBackend for FailRemoveSecond {
            fn kind(&self) -> TransferBackendKind {
                self.inner.row.backend
            }
            #[allow(clippy::misnamed_getters)]
            fn name(&self) -> &str {
                &self.inner.row.instance_id
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                self.inner.list_transfers().await
            }
            async fn inspect_transfer(
                &self,
                hash: &str,
            ) -> Result<monarr_core::TransferDetailView> {
                self.inner.inspect_transfer(hash).await
            }
            async fn remove_observed_transfer(
                &self,
                _observed: &TransferInfo,
                delete_policy: DeletePolicy,
            ) -> Result<()> {
                assert_eq!(delete_policy, DeletePolicy::TorrentOnly);
                Err(MonarrError::Network(
                    "second backend unreachable on remove".into(),
                ))
            }
            async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
                unreachable!()
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                unreachable!()
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let p1 = root.join("ok-remote.mkv");
        let p2 = root.join("fail-remote.mkv");
        std::fs::write(&p1, b"keep-local-1")?;
        std::fs::write(&p2, b"keep-local-2")?;

        let c1 = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "3".repeat(40),
                instance_id: "qbit-a".into(),
                backend: TransferBackendKind::Qbittorrent,
                save_path: root.clone(),
                files: vec![TransferFile {
                    path: p1.clone(),
                    size_bytes: 12,
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        let c2 = Arc::new(FailRemoveSecond {
            inner: RemovalClient {
                row: TransferInfo {
                    info_hash: "4".repeat(40),
                    instance_id: "qbit-b".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    save_path: root.clone(),
                    files: vec![TransferFile {
                        path: p2.clone(),
                        size_bytes: 12,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                replaced: AtomicBool::new(false),
                seeders: AtomicUsize::new(6),
                acknowledged: AtomicBool::new(false),
                after_remove: AfterRemove::Listed,
                link_on_detach: None,
            },
        });
        let router = TransferRouter::new(Default::default());
        let hashes = [c1.row.info_hash.clone(), c2.inner.row.info_hash.clone()];
        let evidence = [&c1.row, &c2.inner.row]
            .into_iter()
            .map(|row| {
                let mut facts = base_safe_facts(row, Utc::now(), true);
                facts.delete_policy = Some(DeletePolicy::ForceDelete);
                (row.info_hash.clone(), facts)
            })
            .collect();
        router.register_backend(c1.clone()).await;
        router.register_backend(c2).await;

        for policy in [DeletePolicy::SafeHardlink, DeletePolicy::ForceDelete] {
            c1.acknowledged.store(false, Ordering::SeqCst);
            let err = match policy {
                DeletePolicy::SafeHardlink => router
                    .remove_transfers_checked(&storage, None, &hashes, policy, false, |_| Ok(()))
                    .await
                    .unwrap_err(),
                _ => {
                    let preview =
                        reviewed_force(&router, &storage, &hashes, &evidence, None).await?;
                    assert_eq!(preview.unshared_files_to_delete, 2);
                    reviewed_force(&router, &storage, &hashes, &evidence, Some(&preview))
                        .await
                        .unwrap_err()
                }
            };
            let msg = err.to_string();
            assert!(msg.contains("remote_detach_failed"), "{msg}");
            assert!(msg.contains("local file deletion held"), "{msg}");
            assert!(msg.contains("reconciled="), "{msg}");
            assert!(msg.contains("present=Some(false)"), "{msg}");
            assert!(msg.contains("present=Some(true)"), "{msg}");
            assert!(c1.acknowledged.load(Ordering::SeqCst));
            assert_eq!(std::fs::read(&p1)?, b"keep-local-1");
            assert_eq!(std::fs::read(&p2)?, b"keep-local-2");
            assert!(!root.join(".RecycleBin").exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn review_digest_and_active_reader_and_force_delete_checks() -> Result<()> {
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let dl = root.join("downloads");
        let lib = root.join("library");
        std::fs::create_dir_all(&dl)?;
        std::fs::create_dir_all(&lib)?;
        let f = dl.join("movie.mkv");
        std::fs::write(&f, b"movie-payload")?;
        let id_orig = StorageEngine::inspect_file(&f)?;

        let client = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "5".repeat(40),
                instance_id: "qbit-main".into(),
                backend: TransferBackendKind::Qbittorrent,
                save_path: dl.clone(),
                files: vec![TransferFile {
                    path: f.clone(),
                    size_bytes: 13,
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        let router = TransferRouter::new(Default::default());
        router.register_backend(client.clone()).await;

        let mut facts = base_safe_facts(&client.row, Utc::now(), true);
        facts.delete_policy = Some(DeletePolicy::ForceDelete);
        let mut evidence = HashMap::from([(client.row.info_hash.clone(), facts)]);
        // 1. Active reader blocks even ForceDelete before detach.
        let reader: super::ActiveReaderCheck = Arc::new(|_, _, _| true);
        let reader_err = router
            .remove_transfers_reviewed(
                &storage,
                Some("qbit-main"),
                std::slice::from_ref(&client.row.info_hash),
                DeletePolicy::ForceDelete,
                RemovalApplyAuth::AutomatedPolicy {
                    scheduler_owner: "test".into(),
                    policy_digest: None,
                },
                &evidence,
                Some(reader),
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap_err();
        assert!(
            reader_err.to_string().contains("active reader"),
            "{reader_err}"
        );
        assert!(!client.acknowledged.load(Ordering::SeqCst));

        evidence
            .get_mut(&client.row.info_hash)
            .unwrap()
            .delete_policy = Some(DeletePolicy::SafeHardlink);
        // 2. Preview captures principal-bound review_digest & policy_digest; new hardlink invalidates digest before detach.
        let preview = router
            .remove_transfers_for_principal(
                &storage,
                Some("qbit-main"),
                std::slice::from_ref(&client.row.info_hash),
                DeletePolicy::SafeHardlink,
                true,
                "bearer:alice",
                None,
                None,
                &evidence,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await?;
        assert!(preview.dry_run);
        assert!(!preview.review_digest.is_empty());

        // Missing digest or wrong principal fails closed without consuming Alice's receipt.
        assert!(router
            .remove_transfers_for_principal(
                &storage,
                Some("qbit-main"),
                std::slice::from_ref(&client.row.info_hash),
                DeletePolicy::SafeHardlink,
                false,
                "bearer:alice",
                None,
                None,
                &evidence,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .is_err());
        let wrong_p = router
            .remove_transfers_for_principal(
                &storage,
                Some("qbit-main"),
                std::slice::from_ref(&client.row.info_hash),
                DeletePolicy::SafeHardlink,
                false,
                "bearer:bob",
                Some(&preview.review_digest),
                Some(&preview.policy_digest),
                &evidence,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap_err();
        assert!(wrong_p.to_string().contains("principal"), "{wrong_p}");
        assert!(!client.acknowledged.load(Ordering::SeqCst));

        let hardlink = lib.join("movie.mkv");
        std::fs::hard_link(&f, &hardlink)?;
        let stale_err = router
            .remove_transfers_for_principal(
                &storage,
                Some("qbit-main"),
                std::slice::from_ref(&client.row.info_hash),
                DeletePolicy::SafeHardlink,
                false,
                "bearer:alice",
                Some(&preview.review_digest),
                Some(&preview.policy_digest),
                &evidence,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap_err();
        assert!(
            stale_err.to_string().contains("drifted")
                || stale_err.to_string().contains("review_digest"),
            "{stale_err}"
        );
        assert!(!client.acknowledged.load(Ordering::SeqCst));

        // 3. Stale/expired review timestamp is rejected even without file changes.
        std::fs::remove_file(&hardlink)?;
        let past = Utc::now() - chrono::Duration::seconds(600);
        let expired_receipt =
            TransferRouter::build_review_receipt_for_principal(&preview, "bearer:alice", past, 60);
        let _ = router.review_store.issue(
            ReviewScopeKind::TransferRemove,
            "bearer:alice",
            expired_receipt.clone(),
            past,
        );
        let exp_err = router
            .remove_transfers_for_principal(
                &storage,
                Some("qbit-main"),
                std::slice::from_ref(&client.row.info_hash),
                DeletePolicy::SafeHardlink,
                false,
                "bearer:alice",
                Some(&expired_receipt.review_digest),
                Some(&expired_receipt.policy_digest),
                &evidence,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap_err();
        assert!(exp_err.to_string().contains("expired"), "{exp_err}");
        assert!(!client.acknowledged.load(Ordering::SeqCst));

        // 4. Re-preview -> valid fresh review_digest applies cleanly once, then rejects replay.
        let preview2 = router
            .remove_transfers_for_principal(
                &storage,
                Some("qbit-main"),
                std::slice::from_ref(&client.row.info_hash),
                DeletePolicy::SafeHardlink,
                true,
                "bearer:alice",
                None,
                None,
                &evidence,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await?;
        let applied = router
            .remove_transfers_for_principal(
                &storage,
                Some("qbit-main"),
                std::slice::from_ref(&client.row.info_hash),
                DeletePolicy::SafeHardlink,
                false,
                "bearer:alice",
                Some(&preview2.review_digest),
                Some(&preview2.policy_digest),
                &evidence,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await?;
        assert_eq!(applied.deleted_files, 1);
        assert!(!f.exists());
        assert_eq!(applied.staging_receipts.len(), 1);
        assert_eq!(
            StorageEngine::inspect_file(Path::new(&applied.staging_receipts[0].staged_path))?.ino,
            id_orig.ino
        );
        let replay_err = router
            .remove_transfers_for_principal(
                &storage,
                Some("qbit-main"),
                std::slice::from_ref(&client.row.info_hash),
                DeletePolicy::SafeHardlink,
                false,
                "bearer:alice",
                Some(&preview2.review_digest),
                Some(&preview2.policy_digest),
                &evidence,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap_err();
        assert!(replay_err.to_string().contains("consumed"), "{replay_err}");
        Ok(())
    }

    #[tokio::test]
    async fn mount_disappearing_and_interrupted_staging_restore_exactly_once() -> Result<()> {
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let f1 = root.join("ep1.mkv");
        let f2 = root.join("ep2.mkv");
        std::fs::write(&f1, b"episode-one-bytes")?;
        std::fs::write(&f2, b"episode-two-bytes")?;
        let id1_before = StorageEngine::inspect_file(&f1)?;
        let meta1_before = std::fs::symlink_metadata(&f1)?;

        let client = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "6".repeat(40),
                instance_id: "qbit-stage".into(),
                backend: TransferBackendKind::Qbittorrent,
                save_path: root.clone(),
                files: vec![
                    TransferFile {
                        path: f1.clone(),
                        size_bytes: 17,
                        ..Default::default()
                    },
                    TransferFile {
                        path: f2.clone(),
                        size_bytes: 17,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        let router = TransferRouter::new(Default::default());
        router.register_backend(client.clone()).await;

        // Interrupt staging immediately after staging file 1 -> rollback restores f1 matching bytes, links, ownership.
        let err = router
            .remove_transfers_reviewed(
                &storage,
                Some("qbit-stage"),
                std::slice::from_ref(&client.row.info_hash),
                DeletePolicy::SafeHardlink,
                RemovalApplyAuth::AutomatedPolicy {
                    scheduler_owner: "test".into(),
                    policy_digest: None,
                },
                &HashMap::from([(
                    client.row.info_hash.clone(),
                    base_safe_facts(&client.row, Utc::now(), true),
                )]),
                None,
                true,
                Some(1),
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("interrupted while staging"),
            "{err}"
        );
        assert_eq!(std::fs::read(&f1)?, b"episode-one-bytes");
        assert_eq!(std::fs::read(&f2)?, b"episode-two-bytes");
        let id1_after = StorageEngine::inspect_file(&f1)?;
        assert_eq!(
            (id1_after.dev, id1_after.ino, id1_after.nlink),
            (id1_before.dev, id1_before.ino, id1_before.nlink)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta1_after = std::fs::symlink_metadata(&f1)?;
            assert_eq!(meta1_after.uid(), meta1_before.uid());
            assert_eq!(meta1_after.gid(), meta1_before.gid());
            assert_eq!(meta1_after.mode(), meta1_before.mode());
        }

        // Exact-once idempotency on explicit receipt restore.
        let receipt_dir = root.join(".RecycleBin/.monarr-receipts");
        let receipt_path = std::fs::read_dir(&receipt_dir)?
            .next()
            .expect("receipt file")?
            .path();
        let r1 = TransferRouter::restore_staged_from_receipt(&receipt_path)?;
        assert_eq!(r1.state, StagingReceiptState::Restored);
        let r2 = TransferRouter::restore_staged_from_receipt(&receipt_path)?;
        assert_eq!(r2.state, StagingReceiptState::Restored);
        assert_eq!(std::fs::read(&f1)?, b"episode-one-bytes");

        // Mount disappearing before file op on dry_run=false is blocked before detach.
        let ghost_root = dir.path().join("unmounted-drive");
        let ghost_file = ghost_root.join("ghost.mkv");
        let ghost_client = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "7".repeat(40),
                instance_id: "qbit-ghost".into(),
                backend: TransferBackendKind::Qbittorrent,
                save_path: ghost_root,
                files: vec![TransferFile {
                    path: ghost_file,
                    size_bytes: 10,
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        let router2 = TransferRouter::new(Default::default());
        router2.register_backend(ghost_client.clone()).await;
        let mount_err = router2
            .remove_transfers_checked(
                &storage,
                Some("qbit-ghost"),
                std::slice::from_ref(&ghost_client.row.info_hash),
                DeletePolicy::ForceDelete,
                false,
                |_| Ok(()),
            )
            .await
            .unwrap_err();
        assert!(mount_err.to_string().contains("mount"), "{mount_err}");
        assert!(!ghost_client.acknowledged.load(Ordering::SeqCst));
        Ok(())
    }

    #[tokio::test]
    async fn w02_staging_parent_preservation_4_boundary_recovery_and_holds() -> Result<()> {
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory()?);
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;

        // (a) Nested last-file stage preserves release folders with matching (dev, ino, uid, gid, mode) and sha256.
        let nested_dir = root.join("Release.Folder/Sub.Dir");
        std::fs::create_dir_all(&nested_dir)?;
        let only_file = nested_dir.join("only.mkv");
        std::fs::write(&only_file, b"nested-payload-bytes")?;
        let only_id_before = StorageEngine::inspect_file(&only_file)?;
        let parent_id_before = StorageEngine::inspect_file(&nested_dir)?;
        #[cfg(unix)]
        let (only_meta_before, parent_meta_before) = (
            std::fs::symlink_metadata(&only_file)?,
            std::fs::symlink_metadata(&nested_dir)?,
        );

        let c_nested = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "8".repeat(40),
                instance_id: "qbit-nested".into(),
                backend: TransferBackendKind::Qbittorrent,
                save_path: root.clone(),
                files: vec![TransferFile {
                    path: only_file.clone(),
                    size_bytes: 20,
                    ..Default::default()
                }],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        let router = TransferRouter::new(Default::default());
        router.register_backend(c_nested.clone()).await;

        let report = router
            .remove_transfers_reviewed(
                &storage,
                Some("qbit-nested"),
                std::slice::from_ref(&c_nested.row.info_hash),
                DeletePolicy::SafeHardlink,
                RemovalApplyAuth::AutomatedPolicy {
                    scheduler_owner: "test".into(),
                    policy_digest: None,
                },
                &HashMap::from([(
                    c_nested.row.info_hash.clone(),
                    base_safe_facts(&c_nested.row, Utc::now(), true),
                )]),
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await?;
        assert_eq!(report.deleted_files, 1);
        assert!(!only_file.exists());
        assert!(nested_dir.is_dir(), "empty parent dir must stay preserved");
        assert_eq!(
            (
                StorageEngine::inspect_file(&nested_dir)?.dev,
                StorageEngine::inspect_file(&nested_dir)?.ino
            ),
            (parent_id_before.dev, parent_id_before.ino)
        );
        let sr = &report.staging_receipts[0];
        assert!(sr.sha256.as_ref().is_some_and(|s| s.len() == 64));
        assert_eq!(sr.parent_dev, Some(parent_id_before.dev));
        assert_eq!(sr.parent_ino, Some(parent_id_before.ino));
        assert_eq!(
            sr.root_path.as_deref(),
            Some(root.to_string_lossy().as_ref())
        );
        let receipt_path = root
            .join(".RecycleBin/.monarr-receipts")
            .join(format!("{}.json", sr.receipt_id));

        // Restore once -> Restored (0 moves on repeat).
        let r_once = TransferRouter::restore_staged_from_receipt(&receipt_path)?;
        assert_eq!(r_once.state, StagingReceiptState::Restored);
        let r_twice = TransferRouter::restore_staged_from_receipt(&receipt_path)?;
        assert_eq!(r_twice.state, StagingReceiptState::Restored);
        assert_eq!(std::fs::read(&only_file)?, b"nested-payload-bytes");
        let only_id_after = StorageEngine::inspect_file(&only_file)?;
        assert_eq!(
            (only_id_after.dev, only_id_after.ino, only_id_after.nlink),
            (only_id_before.dev, only_id_before.ino, only_id_before.nlink)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let only_meta_after = std::fs::symlink_metadata(&only_file)?;
            let parent_meta_after = std::fs::symlink_metadata(&nested_dir)?;
            assert_eq!(only_meta_after.uid(), only_meta_before.uid());
            assert_eq!(only_meta_after.gid(), only_meta_before.gid());
            assert_eq!(only_meta_after.mode(), only_meta_before.mode());
            assert_eq!(parent_meta_after.uid(), parent_meta_before.uid());
            assert_eq!(parent_meta_after.gid(), parent_meta_before.gid());
            assert_eq!(parent_meta_after.mode(), parent_meta_before.mode());
        }

        // (b) Multi-file batch interruption after 1st subfolder empties rolls back cleanly.
        let batch_sub1 = root.join("Multi/Sub1");
        let batch_sub2 = root.join("Multi/Sub2");
        std::fs::create_dir_all(&batch_sub1)?;
        std::fs::create_dir_all(&batch_sub2)?;
        let mf1 = batch_sub1.join("ep1.mkv");
        let mf2 = batch_sub2.join("ep2.mkv");
        std::fs::write(&mf1, b"multi-ep-1")?;
        std::fs::write(&mf2, b"multi-ep-2")?;
        let mf1_id = StorageEngine::inspect_file(&mf1)?;
        let c_multi = Arc::new(RemovalClient {
            row: TransferInfo {
                info_hash: "9".repeat(40),
                instance_id: "qbit-multi".into(),
                backend: TransferBackendKind::Qbittorrent,
                save_path: root.clone(),
                files: vec![
                    TransferFile {
                        index: 0,
                        path: mf1.clone(),
                        size_bytes: 10,
                        ..Default::default()
                    },
                    TransferFile {
                        index: 1,
                        path: mf2.clone(),
                        size_bytes: 10,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(6),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        let router_multi = TransferRouter::new(Default::default());
        router_multi.register_backend(c_multi.clone()).await;
        let err_multi = router_multi
            .remove_transfers_reviewed(
                &storage,
                Some("qbit-multi"),
                std::slice::from_ref(&c_multi.row.info_hash),
                DeletePolicy::SafeHardlink,
                RemovalApplyAuth::AutomatedPolicy {
                    scheduler_owner: "test".into(),
                    policy_digest: None,
                },
                &HashMap::from([(
                    c_multi.row.info_hash.clone(),
                    base_safe_facts(&c_multi.row, Utc::now(), true),
                )]),
                None,
                true,
                Some(1),
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap_err();
        assert!(err_multi.to_string().contains("interrupted"), "{err_multi}");
        assert_eq!(std::fs::read(&mf1)?, b"multi-ep-1");
        assert_eq!(std::fs::read(&mf2)?, b"multi-ep-2");
        assert_eq!(
            (
                StorageEngine::inspect_file(&mf1)?.dev,
                StorageEngine::inspect_file(&mf1)?.ino
            ),
            (mf1_id.dev, mf1_id.ino)
        );

        // (c) 4-boundary crash recovery: Pending pre-move, Pending post-move, Staged post-move, Restored.
        let stage_dir = root.join(".RecycleBin/.monarr-stage");
        let rdir = root.join(".RecycleBin/.monarr-receipts");
        ensure_private_dir(&stage_dir)?;
        ensure_private_dir(&rdir)?;
        let canon_stage = std::fs::canonicalize(&stage_dir)?;

        // Boundary 1: Pending pre-move (original still at original_path, staged absent)
        let f_pre = nested_dir.join("crash-pre.mkv");
        std::fs::write(&f_pre, b"crash-pre-bytes")?;
        let (rec_pre, _, _) = prepare_pending_staging_receipt(
            "rm-crash-pre".into(),
            "safe_remove",
            &f_pre,
            &canon_stage,
            std::ffi::OsStr::new("rm-crash-pre-crash-pre.mkv"),
            Some(&root),
            None,
        )?;
        let rp_pre = rdir.join("rm-crash-pre.json");
        write_receipt_atomic(&rp_pre, &rec_pre)?;
        let res_pre = TransferRouter::restore_staged_from_receipt(&rp_pre)?;
        assert_eq!(res_pre.state, StagingReceiptState::Restored);
        assert_eq!(std::fs::read(&f_pre)?, b"crash-pre-bytes");
        assert_eq!(
            TransferRouter::restore_staged_from_receipt(&rp_pre)?.state,
            StagingReceiptState::Restored
        );

        // Boundary 2: Pending post-move (moved to staged_path, receipt still Pending)
        let f_post = nested_dir.join("crash-post.mkv");
        std::fs::write(&f_post, b"crash-post-bytes")?;
        let (rec_post, dest_post, id_post) = prepare_pending_staging_receipt(
            "rm-crash-post".into(),
            "safe_remove",
            &f_post,
            &canon_stage,
            std::ffi::OsStr::new("rm-crash-post-crash-post.mkv"),
            Some(&root),
            None,
        )?;
        let rp_post = rdir.join("rm-crash-post.json");
        write_receipt_atomic(&rp_post, &rec_post)?;
        StorageEngine::recycle_file_under_parent(
            Path::new(&rec_post.original_path),
            &dest_post,
            &id_post,
            rec_post.parent_dev.zip(rec_post.parent_ino),
            true,
        )?;
        assert!(!f_post.exists() && dest_post.exists());
        let res_post = TransferRouter::restore_staged_from_receipt(&rp_post)?;
        assert_eq!(res_post.state, StagingReceiptState::Restored);
        assert_eq!(std::fs::read(&f_post)?, b"crash-post-bytes");
        assert!(!dest_post.exists());

        // Boundary 3: Staged post-restore-move (already back at original_path, receipt still Staged)
        let f_back = nested_dir.join("crash-back.mkv");
        std::fs::write(&f_back, b"crash-back-bytes")?;
        let (mut rec_back, _, _) = prepare_pending_staging_receipt(
            "rm-crash-back".into(),
            "safe_remove",
            &f_back,
            &canon_stage,
            std::ffi::OsStr::new("rm-crash-back-crash-back.mkv"),
            Some(&root),
            None,
        )?;
        rec_back.state = StagingReceiptState::Staged;
        let rp_back = rdir.join("rm-crash-back.json");
        write_receipt_atomic(&rp_back, &rec_back)?;
        let res_back = TransferRouter::restore_staged_from_receipt(&rp_back)?;
        assert_eq!(res_back.state, StagingReceiptState::Restored);
        assert_eq!(std::fs::read(&f_back)?, b"crash-back-bytes");

        // (d) Holds: simulated mount loss & replaced parent persist StagingReceiptState::Held and never move.
        let hold_parent = root.join("Hold.Parent");
        std::fs::create_dir_all(&hold_parent)?;
        let f_hold = hold_parent.join("hold.mkv");
        std::fs::write(&f_hold, b"hold-bytes")?;
        let (mut rec_hold, dest_hold, id_hold) = prepare_pending_staging_receipt(
            "rm-hold-test".into(),
            "safe_remove",
            &f_hold,
            &canon_stage,
            std::ffi::OsStr::new("rm-hold-test-hold.mkv"),
            Some(&root),
            None,
        )?;
        StorageEngine::recycle_file_under_parent(
            Path::new(&rec_hold.original_path),
            &dest_hold,
            &id_hold,
            rec_hold.parent_dev.zip(rec_hold.parent_ino),
            true,
        )?;
        rec_hold.state = StagingReceiptState::Staged;
        let rp_hold = rdir.join("rm-hold-test.json");
        write_receipt_atomic(&rp_hold, &rec_hold)?;

        // Simulate missing mount root -> Held persisted
        let mut rec_mount_loss = rec_hold.clone();
        rec_mount_loss.root_path = Some(
            root.join("missing-mount-point")
                .to_string_lossy()
                .into_owned(),
        );
        let rp_mount = rdir.join("rm-hold-mount.json");
        write_receipt_atomic(&rp_mount, &rec_mount_loss)?;
        let mount_hold_err = TransferRouter::restore_staged_from_receipt(&rp_mount).unwrap_err();
        assert!(
            mount_hold_err.to_string().contains("held"),
            "{mount_hold_err}"
        );
        let held_mount: StagingRestoreReceipt =
            serde_json::from_slice(&std::fs::read(&rp_mount)?).unwrap();
        assert_eq!(held_mount.state, StagingReceiptState::Held);
        assert!(held_mount.hold_reason.is_some());
        assert!(dest_hold.exists());

        // Simulate replaced parent dir (new ino) -> Held persisted & staged file untouched.
        // Rename rather than remove so ext4 cannot immediately recycle the freed inode.
        std::fs::rename(&hold_parent, root.join("Hold.Parent.old"))?;
        std::fs::create_dir_all(&hold_parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_ne!(
                Some(std::fs::symlink_metadata(&hold_parent)?.ino()),
                rec_hold.parent_ino
            );
        }
        let parent_hold_err = TransferRouter::restore_staged_from_receipt(&rp_hold).unwrap_err();
        assert!(
            parent_hold_err.to_string().contains("held"),
            "{parent_hold_err}"
        );
        let held_parent: StagingRestoreReceipt =
            serde_json::from_slice(&std::fs::read(&rp_hold)?).unwrap();
        assert_eq!(held_parent.state, StagingReceiptState::Held);
        assert!(held_parent
            .hold_reason
            .as_deref()
            .unwrap_or_default()
            .contains("replaced"));
        assert!(!f_hold.exists() && dest_hold.exists());

        Ok(())
    }

    #[test]
    fn cli11_symlink_dir_and_outside_root_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        #[cfg(unix)]
        {
            let link = root.join(".RecycleBin");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(ensure_private_dir(&link).is_err());
            assert!(ensure_private_dir_under_root(&root, &link).is_err());
        }
        assert!(verify_no_symlink_components_under_root(&root, &other).is_err());
    }

    #[tokio::test]
    async fn incomplete_safe_hardlink_cleans_confined_partial_preserves_hardlink_and_handles_unallocated(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("dl");
        let lib = tmp.path().join("lib");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let partial = root.join("ep1.mkv.!qB");
        std::fs::write(&partial, b"partial-bytes").unwrap();
        let shared = root.join("shared.mkv");
        let lib_file = lib.join("shared.mkv");
        std::fs::write(&lib_file, b"shared-bytes").unwrap();
        std::fs::hard_link(&lib_file, &shared).unwrap();
        #[cfg(unix)]
        let sym_target = outside.join("victim.mkv");
        #[cfg(unix)]
        {
            std::fs::write(&sym_target, b"keep-me").unwrap();
            std::os::unix::fs::symlink(&sym_target, root.join("evil.mkv.!qB")).unwrap();
        }

        let hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let now = Utc::now();
        let files = vec![
            TransferFile {
                index: 0,
                path: root.join("ep1.mkv"), // NotFound -> sibling ep1.mkv.!qB
                size_bytes: 13,
                ..Default::default()
            },
            TransferFile {
                index: 1,
                path: shared.clone(), // nlink == 2 -> preserved
                size_bytes: 12,
                ..Default::default()
            },
            TransferFile {
                index: 2,
                path: root.join("unalloc.mkv"), // NotFound, no partial
                size_bytes: 100,
                ..Default::default()
            },
            #[cfg(unix)]
            TransferFile {
                index: 3,
                path: root.join("evil.mkv"), // NotFound, symlinked .!qB refused
                size_bytes: 7,
                ..Default::default()
            },
        ];
        let row = TransferInfo {
            id: hash.into(),
            info_hash: hash.into(),
            instance_id: "qb".into(),
            backend: TransferBackendKind::Qbittorrent,
            name: "Incomplete.Pack".into(),
            state: monarr_core::TransferState::Paused,
            client_state: Some("pausedDL".into()),
            is_private: true,
            tracker_domain: Some("broadcasthe.net".into()),
            save_path: root.clone(),
            total_bytes: 132,
            progress: 0.05,
            completed_at: None,
            seed_time_secs: 0,
            added_at: now,
            files,
            ..Default::default()
        };
        let backend = Arc::new(RemovalClient {
            row: row.clone(),
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(10),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        let router = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        router.register_backend(backend).await;
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory().unwrap());

        let facts = SafetyEvidenceFacts {
            instance_id: Some("qb".into()),
            info_hash: hash.into(),
            delete_policy: Some(DeletePolicy::SafeHardlink),
            file_list_present: true,
            total_bytes: row.total_bytes,
            is_private_metainfo: Some(true),
            tracker_rule: Some(TrackerRuleEvidence {
                tracker_domain: Some("broadcasthe.net".into()),
                matched_rule: Some("btn".into()),
                rule_verified: true,
                duty_satisfied: true,
                remaining_seed_secs: 0,
                bonus_point_keep: false,
                min_seed_hours: 120.0,
                min_ratio: 1.0,
                max_seed_days: None,
            }),
            active_readers: ActiveReaderEvidence {
                check_available: true,
                ..Default::default()
            },
            writer_lease: WriterLeaseEvidence::default(),
            guardian_enabled: true,
            guardian_healthy: true,
            target_present: true,
            evidence_timestamp: Some(now),
            ..Default::default()
        };
        let mut target_facts = HashMap::new();
        target_facts.insert(hash.to_string(), facts);

        let preview = router
            .remove_transfers_for_principal(
                &storage,
                Some("qb"),
                &[hash.to_string()],
                DeletePolicy::SafeHardlink,
                true,
                "admin",
                None,
                None,
                &target_facts,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap();
        assert_eq!(preview.unshared_files_to_delete, 1);
        assert_eq!(preview.hardlinks_preserved, 1);
        assert_eq!(preview.verified_files.len(), 1);
        assert_eq!(preview.verified_files[0].0, partial);

        let applied = router
            .remove_transfers_for_principal(
                &storage,
                Some("qb"),
                &[hash.to_string()],
                DeletePolicy::SafeHardlink,
                false,
                "admin",
                Some(&preview.review_digest),
                Some(&preview.policy_digest),
                &target_facts,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap();
        assert_eq!(applied.deleted_files, 1);
        assert!(!partial.exists(), ".!qB partial must be staged/removed");
        assert!(shared.exists(), "nlink > 1 file must be preserved");
        assert!(lib_file.exists(), "library file must be preserved");
        #[cfg(unix)]
        assert!(sym_target.exists(), "symlink target must never be touched");

        // Completely unallocated incomplete transfer detaches cleanly with 0 files to delete.
        let hash2 = "cccccccccccccccccccccccccccccccccccccccc";
        let row2 = TransferInfo {
            id: hash2.into(),
            info_hash: hash2.into(),
            files: vec![TransferFile {
                index: 0,
                path: root.join("never_allocated.mkv"),
                size_bytes: 50,
                ..Default::default()
            }],
            total_bytes: 50,
            progress: 0.0,
            ..row
        };
        let backend2 = Arc::new(RemovalClient {
            row: row2.clone(),
            replaced: AtomicBool::new(false),
            seeders: AtomicUsize::new(10),
            acknowledged: AtomicBool::new(false),
            after_remove: AfterRemove::Absent,
            link_on_detach: None,
        });
        let router2 = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        router2.register_backend(backend2).await;
        let mut tf2 = HashMap::new();
        tf2.insert(
            hash2.to_string(),
            SafetyEvidenceFacts {
                info_hash: hash2.into(),
                total_bytes: 50,
                ..target_facts.remove(hash).unwrap()
            },
        );
        let p2 = router2
            .remove_transfers_for_principal(
                &storage,
                Some("qb"),
                &[hash2.to_string()],
                DeletePolicy::SafeHardlink,
                true,
                "admin",
                None,
                None,
                &tf2,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap();
        assert_eq!(p2.unshared_files_to_delete, 0);
        let a2 = router2
            .remove_transfers_for_principal(
                &storage,
                Some("qb"),
                &[hash2.to_string()],
                DeletePolicy::SafeHardlink,
                false,
                "admin",
                Some(&p2.review_digest),
                Some(&p2.policy_digest),
                &tf2,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap();
        assert_eq!(a2.deleted_files, 0);
        assert_eq!(a2.target_results[0].detach_outcome, "detached_confirmed");
    }

    #[tokio::test]
    async fn incomplete_stalled_zero_seeder_safe_hardlink_preview_and_apply_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("dl");
        let lib = tmp.path().join("lib");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&lib).unwrap();

        let partial = root.join("ep1.mkv.!qB");
        std::fs::write(&partial, b"partial-bytes").unwrap();
        let shared = root.join("shared.mkv");
        let lib_file = lib.join("shared.mkv");
        std::fs::write(&lib_file, b"shared-bytes").unwrap();
        std::fs::hard_link(&lib_file, &shared).unwrap();

        let now = Utc::now();
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory().unwrap());

        let base_facts = |hash: &str, total_bytes: u64| SafetyEvidenceFacts {
            instance_id: Some("qb".into()),
            info_hash: hash.into(),
            delete_policy: Some(DeletePolicy::SafeHardlink),
            file_list_present: true,
            total_bytes,
            is_private_metainfo: Some(true),
            tracker_rule: Some(TrackerRuleEvidence {
                tracker_domain: Some("landof.tv".into()),
                matched_rule: Some("btn".into()),
                rule_verified: true,
                duty_satisfied: true,
                remaining_seed_secs: 0,
                bonus_point_keep: false,
                min_seed_hours: 120.0,
                min_ratio: 1.0,
                max_seed_days: None,
            }),
            active_readers: ActiveReaderEvidence {
                check_available: true,
                ..Default::default()
            },
            writer_lease: WriterLeaseEvidence::default(),
            guardian_enabled: true,
            guardian_healthy: true,
            target_present: true,
            evidence_timestamp: Some(now),
            ..Default::default()
        };

        // (a) 0% unallocated paused BTN transfer with 0 seeders.
        let hash_a = "1111111111111111111111111111111111111111";
        let row_a = TransferInfo {
            id: hash_a.into(),
            info_hash: hash_a.into(),
            instance_id: "qb".into(),
            backend: TransferBackendKind::Qbittorrent,
            name: "Love.Undercover.S01.1080p".into(),
            state: monarr_core::TransferState::Paused,
            client_state: Some("stoppedDL".into()),
            is_private: true,
            tracker_domain: Some("landof.tv".into()),
            save_path: root.clone(),
            total_bytes: 500,
            progress: 0.0,
            completed_at: None,
            seed_time_secs: 0,
            added_at: now,
            files: vec![TransferFile {
                index: 0,
                path: root.join("unalloc.mkv"),
                size_bytes: 500,
                ..Default::default()
            }],
            ..Default::default()
        };
        let router_a = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        router_a
            .register_backend(Arc::new(RemovalClient {
                row: row_a,
                replaced: AtomicBool::new(false),
                seeders: AtomicUsize::new(0),
                acknowledged: AtomicBool::new(false),
                after_remove: AfterRemove::Absent,
                link_on_detach: None,
            }))
            .await;
        let mut tf_a = HashMap::new();
        tf_a.insert(hash_a.to_string(), base_facts(hash_a, 500));
        let p_a = router_a
            .remove_transfers_for_principal(
                &storage,
                Some("qb"),
                &[hash_a.to_string()],
                DeletePolicy::SafeHardlink,
                true,
                "admin",
                None,
                None,
                &tf_a,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap();
        assert_eq!(p_a.unshared_files_to_delete, 0);
        let a_a = router_a
            .remove_transfers_for_principal(
                &storage,
                Some("qb"),
                &[hash_a.to_string()],
                DeletePolicy::SafeHardlink,
                false,
                "admin",
                Some(&p_a.review_digest),
                Some(&p_a.policy_digest),
                &tf_a,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap();
        assert_eq!(a_a.deleted_files, 0);
        assert_eq!(a_a.target_results[0].detach_outcome, "detached_confirmed");

        // (b) 4% paused BTN transfer with .!qB partial and nlink==2 hardlink, 0 seeders.
        let hash_b = "2222222222222222222222222222222222222222";
        let row_b = TransferInfo {
            id: hash_b.into(),
            info_hash: hash_b.into(),
            instance_id: "qb".into(),
            backend: TransferBackendKind::Qbittorrent,
            name: "Partial.S01.1080p".into(),
            state: monarr_core::TransferState::Paused,
            client_state: Some("pausedDL".into()),
            is_private: true,
            tracker_domain: Some("landof.tv".into()),
            save_path: root.clone(),
            total_bytes: 25,
            progress: 0.04,
            completed_at: None,
            seed_time_secs: 0,
            added_at: now,
            files: vec![
                TransferFile {
                    index: 0,
                    path: root.join("ep1.mkv"),
                    size_bytes: 13,
                    ..Default::default()
                },
                TransferFile {
                    index: 1,
                    path: shared.clone(),
                    size_bytes: 12,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let router_b = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        router_b
            .register_backend(Arc::new(RemovalClient {
                row: row_b,
                replaced: AtomicBool::new(false),
                seeders: AtomicUsize::new(0),
                acknowledged: AtomicBool::new(false),
                after_remove: AfterRemove::Absent,
                link_on_detach: None,
            }))
            .await;
        let mut tf_b = HashMap::new();
        tf_b.insert(hash_b.to_string(), base_facts(hash_b, 25));
        let p_b = router_b
            .remove_transfers_for_principal(
                &storage,
                Some("qb"),
                &[hash_b.to_string()],
                DeletePolicy::SafeHardlink,
                true,
                "admin",
                None,
                None,
                &tf_b,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap();
        assert_eq!(p_b.unshared_files_to_delete, 1);
        assert_eq!(p_b.hardlinks_preserved, 1);
        let a_b = router_b
            .remove_transfers_for_principal(
                &storage,
                Some("qb"),
                &[hash_b.to_string()],
                DeletePolicy::SafeHardlink,
                false,
                "admin",
                Some(&p_b.review_digest),
                Some(&p_b.policy_digest),
                &tf_b,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap();
        assert_eq!(a_b.deleted_files, 1);
        assert!(!partial.exists(), ".!qB partial must be deleted");
        assert!(shared.exists(), "shared hardlink must be preserved");
        assert!(lib_file.exists(), "library file must be preserved");
    }

    #[tokio::test]
    async fn completed_zero_seeder_safe_hardlink_still_blocked_by_seeder_floor() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("dl");
        std::fs::create_dir_all(&root).unwrap();
        let ep = root.join("ep.mkv");
        std::fs::write(&ep, b"done").unwrap();

        let hash = "3333333333333333333333333333333333333333";
        let now = Utc::now();
        let row = TransferInfo {
            id: hash.into(),
            info_hash: hash.into(),
            instance_id: "qb".into(),
            backend: TransferBackendKind::Qbittorrent,
            name: "Completed.S01.1080p".into(),
            state: monarr_core::TransferState::Seeding,
            client_state: Some("stalledUP".into()),
            is_private: true,
            tracker_domain: Some("landof.tv".into()),
            save_path: root,
            total_bytes: 4,
            progress: 1.0,
            completed_at: Some(now),
            seed_time_secs: 3600,
            added_at: now,
            files: vec![TransferFile {
                index: 0,
                path: ep.clone(),
                size_bytes: 4,
                ..Default::default()
            }],
            ..Default::default()
        };
        let router = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(RemovalClient {
                row,
                replaced: AtomicBool::new(false),
                seeders: AtomicUsize::new(0),
                acknowledged: AtomicBool::new(false),
                after_remove: AfterRemove::Absent,
                link_on_detach: None,
            }))
            .await;
        let storage = StorageEngine::new(monarr_db::Database::open_in_memory().unwrap());
        let mut tf = HashMap::new();
        tf.insert(
            hash.to_string(),
            SafetyEvidenceFacts {
                instance_id: Some("qb".into()),
                info_hash: hash.into(),
                delete_policy: Some(DeletePolicy::SafeHardlink),
                file_list_present: true,
                total_bytes: 4,
                is_private_metainfo: Some(true),
                tracker_rule: Some(TrackerRuleEvidence {
                    tracker_domain: Some("landof.tv".into()),
                    matched_rule: Some("btn".into()),
                    rule_verified: true,
                    duty_satisfied: true,
                    remaining_seed_secs: 0,
                    bonus_point_keep: false,
                    min_seed_hours: 120.0,
                    min_ratio: 1.0,
                    max_seed_days: None,
                }),
                active_readers: ActiveReaderEvidence {
                    check_available: true,
                    ..Default::default()
                },
                writer_lease: WriterLeaseEvidence::default(),
                guardian_enabled: true,
                guardian_healthy: true,
                target_present: true,
                evidence_timestamp: Some(now),
                ..Default::default()
            },
        );
        let err = router
            .remove_transfers_for_principal(
                &storage,
                Some("qb"),
                &[hash.to_string()],
                DeletePolicy::SafeHardlink,
                true,
                "admin",
                None,
                None,
                &tf,
                None,
                true,
                None,
                |_| Ok(()),
                |_| async { Ok(()) },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("5 other seeders"), "{err}");
        assert!(ep.exists());
    }

    #[tokio::test]
    async fn removal_skips_full_fleet_scan_for_torrent_only_and_empty_targets_but_checks_real_siblings(
    ) {
        struct CountingBackend {
            rows: Vec<TransferInfo>,
            full_calls: AtomicUsize,
            hash_calls: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl TransferBackend for CountingBackend {
            fn kind(&self) -> monarr_core::TransferBackendKind {
                monarr_core::TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "qb"
            }
            fn instance_id(&self) -> &str {
                "qb"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.rows.clone())
            }
            async fn removal_inventory(&self, _: bool) -> Result<Vec<TransferInfo>> {
                self.full_calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.rows.clone())
            }
            async fn removal_inventory_for_hashes(
                &self,
                hashes: &[String],
                _: bool,
            ) -> Result<Vec<TransferInfo>> {
                self.hash_calls.fetch_add(1, Ordering::SeqCst);
                let wanted: HashSet<String> =
                    hashes.iter().map(|h| h.to_ascii_lowercase()).collect();
                Ok(self
                    .rows
                    .iter()
                    .filter(|r| wanted.contains(&r.info_hash.to_ascii_lowercase()))
                    .cloned()
                    .collect())
            }
            async fn inspect_transfer(
                &self,
                hash: &str,
            ) -> Result<monarr_core::TransferDetailView> {
                let info = self
                    .get_transfer(hash)
                    .await?
                    .ok_or_else(|| MonarrError::NotFound(hash.into()))?;
                Ok(monarr_core::TransferDetailView {
                    info,
                    trackers: vec![monarr_core::TransferTrackerInfo {
                        url: "https://public.example/announce".into(),
                        num_seeds: Some(10),
                        status: "working".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
            }
            async fn get_transfer(&self, hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .rows
                    .iter()
                    .find(|r| r.info_hash.eq_ignore_ascii_case(hash))
                    .cloned())
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let now = Utc::now();
        let ep_missing = root.join("missing.mkv");
        let ep_real = root.join("real.mkv");
        std::fs::write(&ep_real, b"hello-shared").unwrap();
        let ep_link = root.join("sibling_link.mkv");
        std::fs::hard_link(&ep_real, &ep_link).unwrap();
        let ep_unreadable_same_size = root.join("unreadable.mkv");
        let ep_unrelated = root.join("unrelated.mkv");
        std::fs::write(&ep_unrelated, b"unrelated-longer-bytes").unwrap();

        let mk_row = |hash: &str, progress: f64, file: PathBuf, size: u64| TransferInfo {
            instance_id: "qb".into(),
            backend: monarr_core::TransferBackendKind::Qbittorrent,
            id: hash.into(),
            info_hash: hash.into(),
            name: hash.into(),
            state: monarr_core::TransferState::Paused,
            progress,
            total_bytes: size,
            save_path: root.clone(),
            is_private: false,
            tracker_domain: Some("public.example".into()),
            added_at: now,
            files: vec![monarr_core::TransferFile {
                index: 0,
                path: file,
                size_bytes: size,
                verified_bytes: if progress >= 1.0 { size } else { 0 },
                progress,
                priority: monarr_core::TransferFilePriority::Normal,
            }],
            ..Default::default()
        };

        let storage = StorageEngine::new(monarr_db::Database::open_in_memory().unwrap());

        // 1. TorrentOnly and 0%-unallocated SafeHardlink must NEVER call full removal_inventory.
        let b1 = Arc::new(CountingBackend {
            rows: vec![
                mk_row("h_empty", 0.0, ep_missing, 100),
                mk_row("h_sib", 1.0, ep_unrelated, 22),
            ],
            full_calls: AtomicUsize::new(0),
            hash_calls: AtomicUsize::new(0),
        });
        let r1 = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        r1.register_backend(Arc::clone(&b1) as Arc<dyn TransferBackend>)
            .await;
        for pol in [DeletePolicy::TorrentOnly, DeletePolicy::SafeHardlink] {
            let rep = r1
                .remove_transfers_checked(
                    &storage,
                    Some("qb"),
                    &["h_empty".into()],
                    pol,
                    true,
                    |_| Ok(()),
                )
                .await
                .unwrap();
            assert_eq!(rep.unshared_files_to_delete, 0);
        }
        assert_eq!(b1.full_calls.load(Ordering::SeqCst), 0);
        assert_eq!(b1.hash_calls.load(Ordering::SeqCst), 2);

        // 2. SafeHardlink with real file on disk detects sibling hardlink cleanly.
        let b2 = Arc::new(CountingBackend {
            rows: vec![
                mk_row("h_real", 1.0, ep_real.clone(), 12),
                mk_row("h_link", 1.0, ep_link, 12),
                mk_row("h_other", 1.0, root.join("unrelated.mkv"), 22),
            ],
            full_calls: AtomicUsize::new(0),
            hash_calls: AtomicUsize::new(0),
        });
        let r2 = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        r2.register_backend(Arc::clone(&b2) as Arc<dyn TransferBackend>)
            .await;
        let rep = r2
            .remove_transfers_checked(
                &storage,
                Some("qb"),
                &["h_real".into()],
                DeletePolicy::SafeHardlink,
                true,
                |_| Ok(()),
            )
            .await
            .unwrap();
        assert_eq!(b2.full_calls.load(Ordering::SeqCst), 1);
        assert_eq!(rep.crossseed_siblings_preserved, 1);
        assert_eq!(rep.unshared_files_to_delete, 0);

        // 3. Unreadable same-size sibling still holds removal.
        let b3 = Arc::new(CountingBackend {
            rows: vec![
                mk_row("h_real", 1.0, ep_real, 12),
                mk_row("h_missing_sib", 1.0, ep_unreadable_same_size, 12),
            ],
            full_calls: AtomicUsize::new(0),
            hash_calls: AtomicUsize::new(0),
        });
        let r3 = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        r3.register_backend(Arc::clone(&b3) as Arc<dyn TransferBackend>)
            .await;
        let err = r3
            .remove_transfers_checked(
                &storage,
                Some("qb"),
                &["h_real".into()],
                DeletePolicy::SafeHardlink,
                true,
                |_| Ok(()),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cannot be checked"), "{err}");
    }
}
