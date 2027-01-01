pub mod artwork;
pub mod payload;
pub mod poster_sheet;
mod publication;
mod superseded;

pub use artwork::ArtworkStore;
pub use publication::{
    PreparedFile, PublicationMode, PublicationReceipt, VerifiedCompanion, VerifiedPlacement,
};

use chrono::{DateTime, Utc};
use monarr_core::{
    CrossSeedLinkType, DeletePolicy, DiskSpaceInfo, ImportMode, InodeRecord, InodeStats,
    MonarrError, Result,
};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;
use tracing::warn;

#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

#[cfg(test)]
static TEST_EXDEV_SOURCES: std::sync::LazyLock<Mutex<HashSet<PathBuf>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub size_bytes: u64,
    pub modified_at: DateTime<Utc>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum RecycleLocation {
    Original,
    Staged,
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

/// Root confinement and directory-sync policy for [`StorageEngine::import_file_under_roots`].
/// Both `allowed_source_roots` and `allowed_dest_roots` must be non-empty (fail-closed).
#[derive(Debug, Clone, Copy)]
pub struct ImportRootPolicy<'a> {
    pub allowed_source_roots: &'a [PathBuf],
    pub allowed_dest_roots: &'a [PathBuf],
    pub sync_parent_dir: bool,
}

struct TempFileGuard {
    path: Option<PathBuf>,
    identity: Option<(u64, u64)>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        let identity = fs::symlink_metadata(&path).ok().map(|m| {
            let id = StorageEngine::identity_from_metadata(&m);
            (id.dev, id.ino)
        });
        Self {
            path: Some(path),
            identity,
        }
    }

    fn disarm(&mut self) {
        self.path = None;
    }

    fn publish_replacing(mut self, dest: &Path) -> Result<()> {
        let path = self.path.as_deref().expect("armed staging guard");
        payload::guard_legacy_path(path)?;
        payload::guard_legacy_path(dest)?;
        fs::rename(path, dest)?;
        // Another import may have published the same inode. POSIX rename then
        // succeeds without consuming the staging link. Check its identity before
        // unlinking, and propagate cleanup errors before syncing or indexing.
        #[cfg(unix)]
        match fs::symlink_metadata(path) {
            Ok(meta) if self.identity == Some((meta.dev(), meta.ino())) => fs::remove_file(path)?,
            Ok(_) => return Err(MonarrError::Storage("staging file identity changed".into())),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.disarm();
        Ok(())
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let (Some(p), Some(expected)) = (self.path.take(), self.identity) {
            if payload::guard_legacy_path(&p).is_err() {
                return;
            }
            if fs::symlink_metadata(&p).is_ok_and(|m| {
                let id = StorageEngine::identity_from_metadata(&m);
                expected == (id.dev, id.ino)
            }) {
                let _ = fs::remove_file(p);
            }
        }
    }
}

enum DeleteTarget {
    #[cfg(unix)]
    Unix {
        parent_dirfd: OwnedFd,
        leaf: OsString,
    },
    #[cfg(not(unix))]
    Path { save_root: Option<PathBuf> },
}

struct ValidatedRootPath {
    matched_root: PathBuf,
    rel_components: Vec<OsString>,
}

struct UsenetRecoveryJob {
    instance_id: String,
    generation: Option<String>,
    removed: i64,
    has_checkpoint: bool,
    has_manifest: bool,
}

/// A legacy import with transfer provenance may only stage a hardlink unless
/// the source is a verified Usenet output. A missing or ambiguous
/// torrent backend must never authorize a copy fallback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImportOrigin {
    Ordinary,
    Torrent,
    VerifiedUsenet,
}

impl ImportOrigin {
    pub fn staging_mode(self, mode: ImportMode) -> Result<ImportMode> {
        self.staging_mode_with_cross_mount(mode, false)
    }

    pub fn staging_mode_with_cross_mount(
        self,
        mode: ImportMode,
        allow_cross_mount_torrent_copy: bool,
    ) -> Result<ImportMode> {
        match (self, mode) {
            (
                Self::Torrent,
                ImportMode::Hardlink | ImportMode::HardlinkOrCopy | ImportMode::Move,
            ) => Ok(ImportMode::Hardlink),
            (Self::Torrent, ImportMode::Copy | ImportMode::Reflink)
                if allow_cross_mount_torrent_copy =>
            {
                Ok(ImportMode::Hardlink)
            }
            (Self::Torrent, _) => Err(MonarrError::Policy(
                "torrent import requires a same-filesystem hardlink".into(),
            )),
            _ => Ok(mode),
        }
    }
}

fn should_skip_component_name(os_name: &OsStr) -> bool {
    let Some(name) = os_name.to_str() else {
        return false;
    };
    if monarr_core::types::is_restricted_catalog_component(name) {
        return true;
    }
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

const SCAN_WORKERS_MIN: usize = 4;
const SCAN_WORKERS_MAX: usize = 6;
const SCAN_FILE_CHUNK_SPLIT: usize = 128;
const SCAN_FILE_CHUNK_SIZE: usize = 256;

fn scan_worker_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(SCAN_WORKERS_MIN, SCAN_WORKERS_MAX))
        .unwrap_or(SCAN_WORKERS_MIN)
}

enum ScanWorkItem {
    Dir {
        root_idx: usize,
        path: PathBuf,
    },
    FileChunk {
        root_idx: usize,
        entries: Vec<fs::DirEntry>,
    },
}

struct ScanWorkQueue {
    tasks: VecDeque<ScanWorkItem>,
    active_workers: usize,
    aborted: bool,
}

fn restricted_scan_error() -> MonarrError {
    MonarrError::Policy("restricted catalog path cannot be scanned".into())
}

fn restricted_path_error() -> MonarrError {
    MonarrError::Policy("restricted catalog path cannot be accessed".into())
}

fn absolutize_for_lexical(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(restricted_scan_error());
    }
    if path.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|_| restricted_scan_error())
    } else {
        Ok(path.to_path_buf())
    }
}

fn normalize_lexical_path(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && out.as_os_str().is_empty() {
                    return None;
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn canonicalize_existing_prefix(path: &Path) -> Result<(PathBuf, bool)> {
    let mut best_canonical: Option<(PathBuf, PathBuf)> = None;
    for anc in path.ancestors() {
        if anc.as_os_str().is_empty() {
            continue;
        }
        match fs::canonicalize(anc) {
            Ok(canon) => {
                best_canonical = Some((anc.to_path_buf(), canon));
                break;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => return Err(restricted_scan_error()),
        }
    }

    let (anc, mut resolved) = best_canonical.ok_or_else(restricted_scan_error)?;
    let tail = path
        .strip_prefix(&anc)
        .map_err(|_| restricted_scan_error())?;

    let mut had_parent_dir = false;
    for comp in tail.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                had_parent_dir = true;
                resolved.pop();
            }
            Component::Normal(part) => resolved.push(part),
            Component::RootDir | Component::Prefix(_) => return Err(restricted_scan_error()),
        }
    }

    Ok((resolved, had_parent_dir))
}

fn resolve_path_for_restriction_check(path: &Path) -> Result<PathBuf> {
    let abs = absolutize_for_lexical(path)?;
    let (resolved, had_parent_dir) = canonicalize_existing_prefix(&abs)?;
    if had_parent_dir {
        let (re_resolved, _) = canonicalize_existing_prefix(&resolved)?;
        Ok(re_resolved)
    } else {
        Ok(resolved)
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

struct ResolvedRestrictedPath {
    lexical: Option<PathBuf>,
    resolved: PathBuf,
    resolved_ancestors: Vec<PathBuf>,
}

struct RestrictedScanGates {
    paths: Vec<ResolvedRestrictedPath>,
    inodes: HashSet<(u64, u64)>,
}

fn record_restricted_inode(path: &Path, inodes: &mut HashSet<(u64, u64)>) {
    if let Ok(meta) = fs::metadata(path) {
        if meta.is_file() {
            let id = StorageEngine::identity_from_metadata(&meta);
            if id.ino != 0 {
                inodes.insert((id.dev, id.ino));
            }
        }
    }
}

fn is_safe_dedup_descendant(
    clean_path: &Path,
    ancestor: &Path,
    inodes: &mut HashSet<(u64, u64)>,
) -> bool {
    let Ok(tail) = clean_path.strip_prefix(ancestor) else {
        return false;
    };
    if tail.as_os_str().is_empty() {
        return true;
    }
    let mut cur = ancestor.to_path_buf();
    let mut comps = tail.components().peekable();
    while let Some(comp) = comps.next() {
        let Component::Normal(part) = comp else {
            return false;
        };
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return false;
                }
                if comps.peek().is_none() && meta.is_file() {
                    let id = StorageEngine::identity_from_metadata(&meta);
                    if id.ino != 0 {
                        inodes.insert((id.dev, id.ino));
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return true,
            Err(_) => return false,
        }
    }
    true
}

fn collect_resolved_ancestors(abs_path: &Path, resolved_leaf: &Path) -> Result<Vec<PathBuf>> {
    let mut ancestors = Vec::new();
    for anc in abs_path.ancestors().skip(1) {
        if anc.as_os_str().is_empty() {
            continue;
        }
        let resolved_anc = resolve_path_for_restriction_check(anc)?;
        if !resolved_leaf.starts_with(&resolved_anc)
            && !ancestors
                .iter()
                .any(|existing: &PathBuf| existing == &resolved_anc)
        {
            ancestors.push(resolved_anc);
        }
    }
    Ok(ancestors)
}

fn build_restricted_scan_gates(restricted_paths: Vec<PathBuf>) -> Result<RestrictedScanGates> {
    let mut seen_raw = HashSet::with_capacity(restricted_paths.len());
    let mut candidates = Vec::with_capacity(restricted_paths.len());
    for path in restricted_paths {
        if !seen_raw.insert(path.clone()) {
            continue;
        }
        let abs = absolutize_for_lexical(&path)?;
        let has_parent_dir = abs.components().any(|c| matches!(c, Component::ParentDir));
        let clean = if has_parent_dir {
            None
        } else {
            normalize_lexical_path(&abs)
        };
        let comp_count = abs.components().count();
        candidates.push((has_parent_dir, comp_count, path, abs, clean));
    }
    candidates.sort_by_key(|(has_parent_dir, comp_count, _, _, _)| (*has_parent_dir, *comp_count));

    let mut kept_clean = HashSet::new();
    let mut resolved_entries = Vec::with_capacity(candidates.len());
    let mut inodes = HashSet::new();

    for (has_parent_dir, _, path, abs, clean) in candidates {
        if !has_parent_dir {
            if let Some(ref clean_path) = clean {
                let nearest_kept = clean_path
                    .ancestors()
                    .find(|anc| !anc.as_os_str().is_empty() && kept_clean.contains(*anc));
                if let Some(ancestor) = nearest_kept {
                    if is_safe_dedup_descendant(clean_path, ancestor, &mut inodes) {
                        continue;
                    }
                }
            }
        }

        let lexical = normalize_lexical_path(&abs);
        let resolved = resolve_path_for_restriction_check(&path)?;
        let resolved_ancestors = collect_resolved_ancestors(&abs, &resolved)?;
        record_restricted_inode(&resolved, &mut inodes);

        if !has_parent_dir {
            if let Some(clean_path) = clean {
                kept_clean.insert(clean_path);
            }
        }
        resolved_entries.push(ResolvedRestrictedPath {
            lexical,
            resolved,
            resolved_ancestors,
        });
    }

    Ok(RestrictedScanGates {
        paths: resolved_entries,
        inodes,
    })
}

fn validate_paths_against_restricted_gates(
    paths: &[PathBuf],
    restricted_paths: Vec<PathBuf>,
) -> Result<RestrictedScanGates> {
    let gates = build_restricted_scan_gates(restricted_paths)?;

    for path in paths {
        if monarr_core::types::is_restricted_catalog_path(path) {
            return Err(restricted_scan_error());
        }
        let abs_path = absolutize_for_lexical(path)?;
        let lexical_path = normalize_lexical_path(&abs_path);
        let resolved_path = resolve_path_for_restriction_check(path)?;
        if monarr_core::types::is_restricted_catalog_path(&resolved_path) {
            return Err(restricted_scan_error());
        }
        if let Ok(meta) = fs::metadata(&resolved_path) {
            if meta.is_file() {
                let id = StorageEngine::identity_from_metadata(&meta);
                if id.ino != 0 && gates.inodes.contains(&(id.dev, id.ino)) {
                    return Err(restricted_scan_error());
                }
            }
        }
        for entry in &gates.paths {
            if paths_overlap(&resolved_path, &entry.resolved)
                || entry
                    .resolved_ancestors
                    .iter()
                    .any(|anc| anc.starts_with(&resolved_path))
                || lexical_path
                    .as_ref()
                    .zip(entry.lexical.as_ref())
                    .is_some_and(|(lp, lres)| paths_overlap(lp, lres))
            {
                return Err(restricted_scan_error());
            }
        }
    }

    Ok(gates)
}

type ScanRootsPrep = (Vec<PathBuf>, HashSet<(u64, u64)>);

fn validate_and_filter_scan_roots(
    roots: Vec<PathBuf>,
    restricted_paths: Vec<PathBuf>,
) -> Result<ScanRootsPrep> {
    let gates = validate_paths_against_restricted_gates(&roots, restricted_paths)?;

    let mut seen = HashSet::new();
    let existing_roots: Vec<PathBuf> = roots
        .into_iter()
        .filter(|r| r.exists() && seen.insert(r.clone()))
        .collect();

    Ok((existing_roots, gates.inodes))
}

#[derive(Clone)]
pub struct StorageEngine {
    db: Database,
    allow_cross_mount_torrent_copy: Arc<std::sync::atomic::AtomicBool>,
}

impl StorageEngine {
    pub fn new(db: Database) -> Self {
        Self {
            db,
            allow_cross_mount_torrent_copy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub fn set_allow_cross_mount_torrent_copy(&self, allow: bool) {
        self.allow_cross_mount_torrent_copy
            .store(allow, std::sync::atomic::Ordering::Release);
    }

    #[must_use]
    pub fn allow_cross_mount_torrent_copy(&self) -> bool {
        self.allow_cross_mount_torrent_copy
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn is_cross_device_error(err: &io::Error) -> bool {
        if err.kind() == ErrorKind::CrossesDevices {
            return true;
        }
        #[cfg(unix)]
        {
            if rustix::io::Errno::from_io_error(err) == Some(rustix::io::Errno::XDEV) {
                return true;
            }
        }
        false
    }

    pub(crate) fn try_hard_link(src: &Path, dst: &Path) -> io::Result<()> {
        if Self::should_inject_test_exdev(src) {
            #[cfg(unix)]
            return Err(io::Error::from_raw_os_error(
                rustix::io::Errno::XDEV.raw_os_error(),
            ));
            #[cfg(not(unix))]
            return Err(io::Error::new(
                ErrorKind::CrossesDevices,
                "simulated cross-device link",
            ));
        }
        fs::hard_link(src, dst)
    }

    fn should_inject_test_exdev(src: &Path) -> bool {
        #[cfg(test)]
        {
            if TEST_EXDEV_SOURCES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(src)
            {
                return true;
            }
        }
        let _ = src;
        false
    }

    /// Fail closed if any actual path (including uncreated targets, translated
    /// symlinks, symlinked ancestors, or hardlink aliases) overlaps a lexical
    /// or database-restricted catalog path/inode.
    pub async fn ensure_public_paths(&self, paths: &[&Path]) -> Result<()> {
        self.ensure_public_mapping(paths, None).await
    }

    /// Include the existing source inode when a proposed alias is still absent.
    pub async fn ensure_public_mapping(
        &self,
        paths: &[&Path],
        source: Option<(u64, u64)>,
    ) -> Result<()> {
        if source.is_some_and(|(_, ino)| ino == 0) {
            return Err(restricted_path_error());
        }
        if paths.is_empty() && source.is_none() {
            return Ok(());
        }
        for path in paths {
            if monarr_core::types::is_restricted_catalog_path(path) {
                return Err(restricted_path_error());
            }
        }
        let restricted_paths = self.db.restricted_catalog_paths().await?;
        let paths_owned: Vec<PathBuf> = paths.iter().map(|p| p.to_path_buf()).collect();
        tokio::task::spawn_blocking(move || {
            let gates = validate_paths_against_restricted_gates(&paths_owned, restricted_paths)?;
            if source.is_some_and(|id| gates.inodes.contains(&id)) {
                return Err(restricted_path_error());
            }
            Ok(gates)
        })
        .await
        .map_err(|e| MonarrError::Storage(format!("public path preflight failed: {e}")))?
        .map(|_| ())
        .map_err(|e| match e {
            MonarrError::Policy(_) => restricted_path_error(),
            other => other,
        })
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

    /// Check both names against the recorded identity. Only a persisted intent
    /// may call this with `stage` set. A retry after rename also syncs both
    /// directories before allowing the caller to commit its database changes.
    pub fn recycle_file(
        source: &Path,
        destination: &Path,
        expected: &FileIdentity,
        stage: bool,
    ) -> Result<RecycleLocation> {
        Self::recycle_file_under_parent(source, destination, expected, None, stage)
    }

    /// Validate the original parent through the same descriptor used for
    /// both the no-follow lookup and the exclusive move.
    pub fn recycle_file_under_parent(
        source: &Path,
        destination: &Path,
        expected: &FileIdentity,
        parent: Option<(u64, u64)>,
        stage: bool,
    ) -> Result<RecycleLocation> {
        Self::recycle_step(
            source,
            destination,
            expected,
            parent,
            stage.then_some(RecycleLocation::Staged),
        )
    }

    /// Reverse a recorded recycle operation without creating library parents.
    /// The private directory check always applies to the recycle side.
    pub fn restore_recycled_file(
        original: &Path,
        recycled: &Path,
        expected: &FileIdentity,
        parent: Option<(u64, u64)>,
    ) -> Result<RecycleLocation> {
        Self::recycle_step(
            original,
            recycled,
            expected,
            parent,
            Some(RecycleLocation::Original),
        )
    }

    /// Cooperating stagers and restorers lock the same first inode across
    /// renames. Closing the descriptor on process exit releases the lock.
    pub fn lock_recycle_pair(
        original: &Path,
        recycled: &Path,
        expected: &FileIdentity,
    ) -> Result<File> {
        let path = match Self::recycle_file(original, recycled, expected, false)? {
            RecycleLocation::Original => original,
            RecycleLocation::Staged => recycled,
        };
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
        let file = options.open(path)?;
        #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
        rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).map_err(
            |_| MonarrError::Storage("recycle operation busy or locking unavailable".into()),
        )?;
        let meta = file.metadata()?;
        if !meta.is_file() || Self::identity_from_metadata(&meta) != *expected {
            return Err(MonarrError::Storage(
                "recycle identity changed before lock".into(),
            ));
        }
        Ok(file)
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
    fn recycle_step(
        source: &Path,
        destination: &Path,
        expected: &FileIdentity,
        parent: Option<(u64, u64)>,
        action: Option<RecycleLocation>,
    ) -> Result<RecycleLocation> {
        payload::guard_legacy_path(source)?;
        payload::guard_legacy_path(destination)?;
        use rustix::fs::{
            fstat, fsync, mkdirat, openat, renameat_with, statat, AtFlags, FileType, Mode, OFlags,
            RawMode, RenameFlags, CWD,
        };
        use rustix::io::Errno;
        let io = std::io::Error::from;
        let hold = |reason: &str| MonarrError::Storage(format!("recycle hold: {reason}"));
        if expected.nlink != 1 || expected.ino == 0 || source == destination {
            return Err(hold("unsafe file identity or duplicate path"));
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let open_parent = |path: &Path, recycle: bool| -> Result<Option<OwnedFd>> {
            let parent = path
                .parent()
                .filter(|p| p.is_absolute())
                .ok_or_else(|| hold("an absolute path is required"))?;
            let mut fd = openat(CWD, "/", flags, Mode::empty()).map_err(io)?;
            for component in parent.components() {
                let name = match component {
                    Component::RootDir => continue,
                    Component::Normal(name) => name,
                    _ => return Err(hold("path traversal")),
                };
                fd = match openat(&fd, name, flags, Mode::empty()) {
                    Ok(child) => child,
                    Err(Errno::NOENT) if recycle => {
                        if fstat(&fd).map_err(io)?.st_dev as u64 != expected.dev {
                            return Err(hold("recycle directory is on a different device"));
                        }
                        if action != Some(RecycleLocation::Staged) {
                            return Ok(None);
                        }
                        mkdirat(&fd, name, Mode::RWXU).map_err(io)?;
                        fsync(&fd).map_err(io)?;
                        openat(&fd, name, flags, Mode::empty()).map_err(io)?
                    }
                    Err(err) => return Err(io(err).into()),
                };
            }
            if recycle {
                let directory = fstat(&fd).map_err(io)?;
                if directory.st_dev as u64 != expected.dev || directory.st_mode & 0o077 != 0 {
                    return Err(hold(
                        "operation directory must be private and on the same device",
                    ));
                }
            }
            Ok(Some(fd))
        };
        let present = |parent: &OwnedFd, leaf: &OsStr| -> Result<bool> {
            let st = match statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => st,
                Err(Errno::NOENT) => return Ok(false),
                Err(err) => return Err(io(err).into()),
            };
            #[allow(clippy::unnecessary_cast)]
            if FileType::from_raw_mode(st.st_mode as RawMode) != FileType::RegularFile
                || Self::identity_from_stat(&st) != *expected
            {
                return Err(hold("file type, identity or link count changed"));
            }
            Ok(true)
        };
        let src = source
            .file_name()
            .ok_or_else(|| hold("missing source name"))?;
        let dst = destination
            .file_name()
            .ok_or_else(|| hold("missing destination name"))?;
        let from = open_parent(source, false)?.ok_or_else(|| hold("source directory missing"))?;
        let directory = fstat(&from).map_err(io)?;
        #[allow(clippy::unnecessary_cast)]
        let observed_parent = (directory.st_dev as u64, directory.st_ino as u64);
        if observed_parent.0 != expected.dev || parent.is_some_and(|id| id != observed_parent) {
            return Err(hold("original directory changed"));
        }
        let original = present(&from, src)?;
        let Some(to) = open_parent(destination, true)? else {
            return if original {
                Ok(RecycleLocation::Original)
            } else {
                Err(hold("both names missing"))
            };
        };
        let staged = present(&to, dst)?;
        if original == staged {
            return Err(hold("ambiguous source and recycle names"));
        }
        let Some(action) = action else {
            return Ok(if original {
                RecycleLocation::Original
            } else {
                RecycleLocation::Staged
            });
        };
        if action == RecycleLocation::Original {
            if staged {
                if !present(&to, dst)? {
                    return Err(hold("recycled file changed before restore"));
                }
                renameat_with(&to, dst, &from, src, RenameFlags::NOREPLACE).map_err(io)?;
            }
            fsync(&from).map_err(io)?;
            fsync(&to).map_err(io)?;
            if present(&to, dst)? || !present(&from, src)? {
                return Err(hold("could not verify exclusive restoration"));
            }
            return Ok(RecycleLocation::Original);
        }
        if original {
            if !present(&from, src)? {
                return Err(hold("source changed before rename"));
            }
            // Never emulate NOREPLACE using unlink or a check-then-rename pair.
            renameat_with(&from, src, &to, dst, RenameFlags::NOREPLACE).map_err(io)?;
        }
        fsync(&to).map_err(io)?;
        fsync(&from).map_err(io)?;
        if present(&from, src)? || !present(&to, dst)? {
            return Err(hold("could not verify exclusive staging"));
        }
        Ok(RecycleLocation::Staged)
    }

    #[cfg(not(any(target_os = "linux", target_vendor = "apple", target_os = "android")))]
    fn recycle_step(
        _source: &Path,
        _destination: &Path,
        _expected: &FileIdentity,
        _parent: Option<(u64, u64)>,
        _action: Option<RecycleLocation>,
    ) -> Result<RecycleLocation> {
        Err(MonarrError::Storage(
            "exclusive recycle rename unsupported".into(),
        ))
    }

    #[cfg(not(unix))]
    fn inspect_file_nofollow(path: &Path) -> Result<Option<FileIdentity>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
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

    #[cfg(not(unix))]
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
                Err(e) if e.kind() == ErrorKind::NotFound => {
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
                Component::Normal(part) => {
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
                            Err(e) if e.kind() == ErrorKind::NotFound => {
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
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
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

    #[cfg(unix)]
    fn identity_from_stat(st: &rustix::fs::Stat) -> FileIdentity {
        #[allow(clippy::unnecessary_cast)]
        let secs = st.st_mtime as i64;
        let nsec = u32::try_from(st.st_mtime_nsec)
            .unwrap_or(0)
            .min(999_999_999);
        let modified_at = DateTime::from_timestamp(secs, nsec).unwrap_or_else(Utc::now);
        #[allow(clippy::unnecessary_cast)]
        FileIdentity {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
            nlink: st.st_nlink as u64,
            size_bytes: st.st_size.max(0) as u64,
            modified_at,
        }
    }

    #[cfg(unix)]
    fn open_parent_dirfd_under_root(
        save_root: &Path,
        path: &Path,
    ) -> Result<Option<(OwnedFd, OsString, FileIdentity)>> {
        Ok(
            Self::open_parent_dirfd_under_root_inner(save_root, path, false)?
                .map(|(fd, leaf, id, _)| (fd, leaf, id)),
        )
    }

    #[cfg(unix)]
    fn open_parent_dirfd_under_root_inner(
        save_root: &Path,
        path: &Path,
        nofollow_root: bool,
    ) -> Result<Option<(OwnedFd, OsString, FileIdentity, rustix::fs::FileType)>> {
        use rustix::fs::{openat, statat, AtFlags, FileType, Mode, OFlags, RawMode, CWD};
        use rustix::io::Errno;

        if nofollow_root
            && (save_root.as_os_str().is_empty()
                || save_root.as_os_str().as_encoded_bytes().contains(&0)
                || save_root
                    .components()
                    .any(|c| matches!(c, Component::ParentDir)))
        {
            return Err(MonarrError::Storage(format!(
                "symlink escape blocked during delete: unsafe root '{}'",
                save_root.display()
            )));
        }

        let rel = path.strip_prefix(save_root).map_err(|_| {
            MonarrError::Storage(format!(
                "symlink escape blocked during delete: '{}' is outside save_root '{}'",
                path.display(),
                save_root.display()
            ))
        })?;

        let mut parts: Vec<OsString> = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(part) => {
                    if part.is_empty() || part.as_encoded_bytes().contains(&0) {
                        return Err(MonarrError::Storage(format!(
                            "symlink escape blocked during delete: unsafe path component in '{}' relative to '{}'",
                            path.display(),
                            save_root.display()
                        )));
                    }
                    parts.push(part.to_os_string());
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(MonarrError::Storage(format!(
                        "symlink escape blocked during delete: unsafe path component in '{}' relative to '{}'",
                        path.display(),
                        save_root.display()
                    )));
                }
            }
        }

        if parts.is_empty() {
            return Err(MonarrError::Storage(format!(
                "symlink escape blocked during delete: '{}' does not name a child under save_root '{}'",
                path.display(),
                save_root.display()
            )));
        }

        let clean_root: PathBuf;
        let root_probe = if nofollow_root {
            clean_root = save_root.components().collect();
            clean_root.as_path()
        } else if save_root.as_os_str().is_empty() {
            Path::new(".")
        } else {
            save_root
        };
        let root_flags = if nofollow_root {
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
        } else {
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC
        };
        let mut cur_fd = match openat(CWD, root_probe, root_flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(e) if e == Errno::NOENT => return Ok(None),
            Err(e) if nofollow_root && (e == Errno::LOOP || e == Errno::NOTDIR) => {
                return Err(MonarrError::Storage(format!(
                    "symlink escape blocked during delete: refusing symlink or non-directory root '{}'",
                    save_root.display()
                )));
            }
            Err(e) => {
                return Err(MonarrError::Storage(format!(
                    "open failed for save_root '{}': {e}",
                    save_root.display()
                )));
            }
        };

        let (intermediates, leaf) = (&parts[..parts.len() - 1], &parts[parts.len() - 1]);
        for part in intermediates {
            cur_fd = match openat(
                &cur_fd,
                part,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(e) if e == Errno::NOENT => return Ok(None),
                Err(e) if e == Errno::LOOP || e == Errno::NOTDIR => {
                    return Err(MonarrError::Storage(format!(
                        "symlink escape blocked during delete at '{}' inside save_root '{}'",
                        Path::new(part).display(),
                        save_root.display()
                    )));
                }
                Err(e) => {
                    return Err(MonarrError::Storage(format!(
                        "open failed for '{}' inside '{}': {e}",
                        Path::new(part).display(),
                        save_root.display()
                    )));
                }
            };
        }

        let st = match statat(&cur_fd, leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(e) if e == Errno::NOENT => return Ok(None),
            Err(e) => {
                return Err(MonarrError::Storage(format!(
                    "stat failed for '{}': {e}",
                    path.display()
                )));
            }
        };
        #[allow(clippy::unnecessary_cast)]
        let file_type = FileType::from_raw_mode(st.st_mode as RawMode);
        if file_type == FileType::Symlink {
            return Err(MonarrError::Storage(format!(
                "symlink escape blocked during delete: refusing symlink '{}'",
                path.display()
            )));
        }

        Ok(Some((
            cur_fd,
            leaf.clone(),
            Self::identity_from_stat(&st),
            file_type,
        )))
    }

    /// Remove a single strictly descendant empty directory under `root` without
    /// following symlinks at `root` or any descendant component.
    ///
    /// Returns `Ok(false)` when the target is absent, non-empty, or when the
    /// platform lacks a dirfd-based `unlinkat(..., REMOVEDIR)` primitive.
    #[cfg(unix)]
    pub fn remove_empty_directory_under_root(root: &Path, folder: &Path) -> Result<bool> {
        payload::guard_legacy_path(folder)?;
        use rustix::fs::{unlinkat, AtFlags, FileType};
        use rustix::io::Errno;

        let Some((parent_dirfd, leaf, _id, file_type)) =
            Self::open_parent_dirfd_under_root_inner(root, folder, true)?
        else {
            return Ok(false);
        };
        if file_type != FileType::Directory {
            return Err(MonarrError::Storage(format!(
                "refusing to remove non-directory '{}'",
                folder.display()
            )));
        }
        match unlinkat(&parent_dirfd, &leaf, AtFlags::REMOVEDIR) {
            Ok(()) => Ok(true),
            Err(e) if e == Errno::NOENT || e == Errno::NOTEMPTY || e == Errno::EXIST => Ok(false),
            Err(e) => Err(std::io::Error::from_raw_os_error(e.raw_os_error()).into()),
        }
    }

    /// Remove a single strictly descendant empty directory under `root`.
    /// Returns `Ok(false)` on platforms without a safe dirfd `REMOVEDIR` primitive.
    #[cfg(not(unix))]
    pub fn remove_empty_directory_under_root(_root: &Path, _folder: &Path) -> Result<bool> {
        Ok(false)
    }

    #[cfg(unix)]
    fn open_parent_dirfd_unscoped(
        path: &Path,
    ) -> Result<Option<(OwnedFd, OsString, FileIdentity)>> {
        use rustix::fs::{openat, statat, AtFlags, FileType, Mode, OFlags, RawMode, CWD};
        use rustix::io::Errno;

        let leaf = path
            .file_name()
            .filter(|n| !n.is_empty() && !n.as_encoded_bytes().contains(&0))
            .ok_or_else(|| {
                MonarrError::Storage(format!(
                    "invalid delete path '{}': missing file name",
                    path.display()
                ))
            })?
            .to_os_string();
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };

        let parent_fd = match openat(
            CWD,
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(e) if e == Errno::NOENT => return Ok(None),
            Err(e) => {
                return Err(MonarrError::Storage(format!(
                    "open failed for delete parent '{}': {e}",
                    parent.display()
                )));
            }
        };

        let st = match statat(&parent_fd, &leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(e) if e == Errno::NOENT => return Ok(None),
            Err(e) => {
                return Err(MonarrError::Storage(format!(
                    "stat failed for '{}': {e}",
                    path.display()
                )));
            }
        };
        #[allow(clippy::unnecessary_cast)]
        if FileType::from_raw_mode(st.st_mode as RawMode) == FileType::Symlink {
            return Err(MonarrError::Storage(format!(
                "symlink escape blocked during delete: refusing symlink '{}'",
                path.display()
            )));
        }

        Ok(Some((parent_fd, leaf, Self::identity_from_stat(&st))))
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

    fn normalize_abs_no_traversal(path: &Path, role: &str) -> Result<PathBuf> {
        let raw_bytes = path.as_os_str().as_encoded_bytes();
        if raw_bytes.is_empty() || raw_bytes.iter().any(|&b| b < 0x20 || b == 0x7f) {
            return Err(MonarrError::Storage(format!(
                "invalid {role} path '{}'",
                path.display()
            )));
        }
        for comp in path.components() {
            if matches!(comp, Component::ParentDir) {
                return Err(MonarrError::Storage(format!(
                    "symlink escape blocked during import ({role}): parent traversal '..' not permitted in '{}'",
                    path.display()
                )));
            }
        }
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        let mut clean = PathBuf::new();
        for comp in joined.components() {
            match comp {
                Component::CurDir => {}
                other => clean.push(other),
            }
        }
        Ok(clean)
    }

    fn resolve_canonical_with_missing_suffix(abs_path: &Path) -> Result<PathBuf> {
        let mut cur = abs_path.to_path_buf();
        let mut suffix: Vec<OsString> = Vec::new();
        loop {
            match fs::symlink_metadata(&cur) {
                Ok(_) => break,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    let Some(name) = cur.file_name().map(OsStr::to_os_string) else {
                        return Err(MonarrError::Storage(format!(
                            "path '{}' has no existing ancestor",
                            abs_path.display()
                        )));
                    };
                    suffix.push(name);
                    if !cur.pop() {
                        return Err(MonarrError::Storage(format!(
                            "path '{}' has no existing ancestor",
                            abs_path.display()
                        )));
                    }
                }
                Err(e) => {
                    return Err(MonarrError::Storage(format!(
                        "stat failed for '{}': {e}",
                        cur.display()
                    )));
                }
            }
        }
        let mut resolved = fs::canonicalize(&cur).map_err(|e| {
            MonarrError::Storage(format!(
                "symlink escape blocked during import: failed to canonicalize '{}': {e}",
                cur.display()
            ))
        })?;
        for seg in suffix.into_iter().rev() {
            resolved.push(seg);
        }
        Ok(resolved)
    }

    fn validate_path_under_roots(
        path: &Path,
        roots: &[PathBuf],
        role: &str,
    ) -> Result<ValidatedRootPath> {
        if roots.is_empty() {
            return Err(MonarrError::Storage(format!(
                "import ({role}) blocked: no allowed {role} roots configured"
            )));
        }
        let abs_path = Self::normalize_abs_no_traversal(path, role)?;
        if abs_path.file_name().is_none_or(|n| n.is_empty()) {
            return Err(MonarrError::Storage(format!(
                "import ({role}) path '{}' must name a file",
                path.display()
            )));
        }
        let path_comps: Vec<Component<'_>> = abs_path.components().collect();

        for root in roots {
            let Ok(abs_root) = Self::normalize_abs_no_traversal(root, role) else {
                continue;
            };
            let Ok(resolved_root) = Self::resolve_canonical_with_missing_suffix(&abs_root) else {
                continue;
            };
            if let Ok(meta) = fs::metadata(&resolved_root) {
                if !meta.is_dir() {
                    continue;
                }
            }

            let mut prefix_match_idx: Option<usize> = None;
            let mut prefix = PathBuf::new();
            for (idx, comp) in path_comps.iter().enumerate() {
                prefix.push(comp);
                if let Ok(resolved_prefix) = Self::resolve_canonical_with_missing_suffix(&prefix) {
                    if resolved_prefix == resolved_root {
                        prefix_match_idx = Some(idx);
                        break;
                    }
                }
            }
            let Some(match_idx) = prefix_match_idx else {
                if let Ok(resolved_path) = Self::resolve_canonical_with_missing_suffix(&abs_path) {
                    if resolved_path.starts_with(&resolved_root) {
                        return Err(MonarrError::Storage(format!(
                            "symlink escape blocked during import ({role}): '{}' bypasses root '{}'",
                            path.display(),
                            root.display()
                        )));
                    }
                }
                continue;
            };

            if !fs::metadata(&abs_root).is_ok_and(|m| m.is_dir()) {
                return Err(MonarrError::Storage(format!(
                    "configured {role} root '{}' is unavailable",
                    root.display()
                )));
            }
            let mut cur = PathBuf::new();
            for comp in &path_comps[..=match_idx] {
                cur.push(comp);
            }
            let matched_root = cur.clone();
            let mut rel_components = Vec::new();
            let mut missing = false;
            let mut deepest_existing: Option<PathBuf> = match fs::symlink_metadata(&matched_root) {
                Ok(_) => Some(matched_root.clone()),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    missing = true;
                    None
                }
                Err(e) => {
                    return Err(MonarrError::Storage(format!(
                        "stat failed for '{}': {e}",
                        matched_root.display()
                    )));
                }
            };

            for comp in &path_comps[match_idx + 1..] {
                let Component::Normal(part) = comp else {
                    return Err(MonarrError::Storage(format!(
                        "symlink escape blocked during import ({role}): unsafe path component in '{}'",
                        path.display()
                    )));
                };
                rel_components.push(part.to_os_string());
                cur.push(part);
                if !missing {
                    match fs::symlink_metadata(&cur) {
                        Ok(meta) => {
                            if meta.file_type().is_symlink() {
                                return Err(MonarrError::Storage(format!(
                                    "symlink escape blocked during import ({role}) at '{}' inside root '{}'",
                                    cur.display(),
                                    root.display()
                                )));
                            }
                            deepest_existing = Some(cur.clone());
                        }
                        Err(e) if e.kind() == ErrorKind::NotFound => {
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

            if rel_components.is_empty() {
                return Err(MonarrError::Storage(format!(
                    "symlink escape blocked during import ({role}): '{}' does not name a child under root '{}'",
                    path.display(),
                    root.display()
                )));
            }

            if let Some(existing) = deepest_existing {
                let canon_existing = fs::canonicalize(&existing).map_err(|e| {
                    MonarrError::Storage(format!(
                        "symlink escape blocked during import ({role}): canonicalize failed for '{}': {e}",
                        existing.display()
                    ))
                })?;
                if !canon_existing.starts_with(&resolved_root) {
                    return Err(MonarrError::Storage(format!(
                        "symlink escape blocked during import ({role}): canonical path '{}' escapes root '{}'",
                        canon_existing.display(),
                        resolved_root.display()
                    )));
                }
            }

            return Ok(ValidatedRootPath {
                matched_root,
                rel_components,
            });
        }

        Err(MonarrError::Storage(format!(
            "import ({role}) path '{}' is outside allowed roots",
            path.display()
        )))
    }

    #[cfg(unix)]
    fn create_dest_parent_under_root(validated: &ValidatedRootPath) -> Result<()> {
        use rustix::fs::{mkdirat, openat, Mode, OFlags, CWD};
        use rustix::io::Errno;

        let mut cur_fd = openat(
            CWD,
            &validated.matched_root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| {
            MonarrError::Storage(format!(
                "open failed for destination root '{}': {e}",
                validated.matched_root.display()
            ))
        })?;

        for comp in &validated.rel_components[..validated.rel_components.len() - 1] {
            cur_fd = match openat(
                &cur_fd,
                comp,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(e) if e == Errno::NOENT => {
                    match mkdirat(&cur_fd, comp, Mode::from_raw_mode(0o755)) {
                        Ok(()) => {}
                        Err(err) if err == Errno::EXIST => {}
                        Err(err) => {
                            return Err(
                                std::io::Error::from_raw_os_error(err.raw_os_error()).into()
                            );
                        }
                    }
                    openat(
                        &cur_fd,
                        comp,
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .map_err(|err| {
                        if err == Errno::LOOP || err == Errno::NOTDIR {
                            MonarrError::Storage(format!(
                                "symlink escape blocked during import (dest) at '{}'",
                                Path::new(comp).display()
                            ))
                        } else {
                            MonarrError::Io(std::io::Error::from_raw_os_error(err.raw_os_error()))
                        }
                    })?
                }
                Err(e) if e == Errno::LOOP || e == Errno::NOTDIR => {
                    return Err(MonarrError::Storage(format!(
                        "symlink escape blocked during import (dest) at '{}'",
                        Path::new(comp).display()
                    )));
                }
                Err(e) => {
                    return Err(std::io::Error::from_raw_os_error(e.raw_os_error()).into());
                }
            };
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn create_dest_parent_under_root(validated: &ValidatedRootPath) -> Result<()> {
        let mut parent = validated.matched_root.clone();
        for comp in &validated.rel_components[..validated.rel_components.len().saturating_sub(1)] {
            parent.push(comp);
        }
        fs::create_dir_all(parent)?;
        Ok(())
    }

    fn open_nofollow_opts(read: bool, write: bool, create_new: bool) -> fs::OpenOptions {
        let mut opts = fs::OpenOptions::new();
        opts.read(read).write(write).create_new(create_new);
        #[cfg(unix)]
        {
            #[allow(clippy::unnecessary_cast)]
            opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        opts
    }

    fn open_source_for_read(src: &Path, nofollow: bool) -> Result<File> {
        let opts = if nofollow {
            Self::open_nofollow_opts(true, false, false)
        } else {
            let mut o = fs::OpenOptions::new();
            o.read(true);
            o
        };

        match opts.open(src) {
            Ok(f) => {
                let meta = f.metadata()?;
                if !meta.is_file() {
                    return Err(MonarrError::Storage(format!(
                        "source '{}' is not a regular file",
                        src.display()
                    )));
                }
                Ok(f)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Err(MonarrError::NotFound(format!(
                "source file '{}' does not exist",
                src.display()
            ))),
            #[cfg(unix)]
            Err(e)
                if nofollow && e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) =>
            {
                Err(MonarrError::Storage(format!(
                    "symlink escape blocked during import (source): refusing symlink '{}'",
                    src.display()
                )))
            }
            Err(e) => Err(e.into()),
        }
    }

    fn check_copy_disk_headroom(
        free_bytes: u64,
        total_bytes: u64,
        required_bytes: u64,
        dest: &Path,
    ) -> Result<()> {
        if required_bytes == 0 || total_bytes == 0 {
            return Ok(());
        }
        if free_bytes < required_bytes {
            return Err(MonarrError::Storage(format!(
                "insufficient disk space for copy to '{}': need {} bytes, only {} bytes available",
                dest.display(),
                required_bytes,
                free_bytes
            )));
        }
        Ok(())
    }

    fn ensure_copy_disk_headroom(dest: &Path, required_bytes: u64) -> Result<()> {
        if required_bytes == 0 {
            return Ok(());
        }
        let probe_dir = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let space = Self::disk_space(probe_dir);
        Self::check_copy_disk_headroom(
            space.free_space_bytes,
            space.total_space_bytes,
            required_bytes,
            dest,
        )
    }

    fn copy_to_new_temp_and_sync(
        src: &Path,
        tmp_dest: &Path,
        nofollow_src: bool,
    ) -> Result<TempFileGuard> {
        Self::copy_to_new_temp_and_sync_with_source_digest(src, tmp_dest, nofollow_src)
            .map(|(guard, _)| guard)
    }

    fn copy_to_new_temp_and_sync_with_source_digest(
        src: &Path,
        tmp_dest: &Path,
        nofollow_src: bool,
    ) -> Result<(TempFileGuard, Option<String>)> {
        payload::guard_legacy_path(src)?;
        payload::guard_legacy_path(tmp_dest)?;
        let mut src_file = Self::open_source_for_read(src, nofollow_src)?;
        #[cfg(target_os = "linux")]
        let _ = rustix::fs::fadvise(&src_file, 0, None, rustix::fs::Advice::DontNeed);
        let src_watch = monarr_db::InodeWatch::start(&src_file);
        let src_meta = src_file.metadata()?;
        let src_id = Self::identity_from_metadata(&src_meta);
        #[cfg(unix)]
        let before_stamp = (
            src_meta.dev(),
            src_meta.ino(),
            src_meta.len(),
            src_meta.mtime(),
            src_meta.mtime_nsec(),
            src_meta.ctime(),
            src_meta.ctime_nsec(),
        );
        use std::io::Write;
        Self::ensure_copy_disk_headroom(tmp_dest, src_meta.len())?;
        let mut dst_file = Self::open_nofollow_opts(false, true, true).open(tmp_dest)?;
        let guard = TempFileGuard::new(tmp_dest.to_path_buf());
        let progress = monarr_core::ByteVerifyProgressGuard::start(
            "staging_hash",
            src_id.dev,
            src_id.ino,
            src_meta.len(),
            None,
        );
        let mut hasher = Sha256::new();
        let mut buf = vec![0_u8; 1024 * 1024];
        loop {
            match src_file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    dst_file.write_all(&buf[..n])?;
                    hasher.update(&buf[..n]);
                    progress.advance(n as u64);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        #[cfg(target_os = "linux")]
        let _ = rustix::fs::fadvise(&src_file, 0, None, rustix::fs::Advice::DontNeed);
        drop(progress);
        let _ = dst_file.set_permissions(src_meta.permissions());
        dst_file.sync_data()?;
        drop(dst_file);

        let inline_digest = {
            #[cfg(unix)]
            {
                let after_fd = src_file.metadata()?;
                let after_path = fs::symlink_metadata(src)?;
                let stamp_of = |m: &fs::Metadata| {
                    (
                        m.dev(),
                        m.ino(),
                        m.len(),
                        m.mtime(),
                        m.mtime_nsec(),
                        m.ctime(),
                        m.ctime_nsec(),
                    )
                };
                let stable = after_path.is_file()
                    && stamp_of(&after_fd) == before_stamp
                    && stamp_of(&after_path) == before_stamp
                    && before_stamp.5 > 0
                    && (1..1_000_000_000).contains(&before_stamp.6)
                    && src_watch.as_ref().is_none_or(monarr_db::InodeWatch::clean);
                stable.then(|| hex::encode(hasher.finalize()))
            }
            #[cfg(not(unix))]
            {
                let _ = src_watch;
                None
            }
        };
        Ok((guard, inline_digest))
    }

    fn sync_existing_temp_file(tmp_dest: &Path) -> Result<()> {
        let file = match Self::open_nofollow_opts(false, true, false).open(tmp_dest) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                Self::open_nofollow_opts(true, false, false).open(tmp_dest)?
            }
            Err(e) => return Err(e.into()),
        };
        file.sync_data()?;
        Ok(())
    }

    pub(crate) fn reflink_or_copy_to_new_temp_and_sync_with_source_digest(
        src: &Path,
        dst: &Path,
        tmp_dest: &Path,
        nofollow_src: bool,
    ) -> Result<(TempFileGuard, Option<String>)> {
        payload::guard_legacy_path(src)?;
        payload::guard_legacy_path(dst)?;
        payload::guard_legacy_path(tmp_dest)?;
        let src_file = Self::open_source_for_read(src, nofollow_src)?;
        match reflink_copy::reflink_file_to_path(&src_file, tmp_dest) {
            Ok(()) => {
                let guard = TempFileGuard::new(tmp_dest.to_path_buf());
                Self::sync_existing_temp_file(tmp_dest)?;
                Ok((guard, None))
            }
            Err(e) => {
                let _ = fs::remove_file(tmp_dest);
                let errno = rustix::io::Errno::from_io_error(&e);
                let fallback_allowed = matches!(
                    e.kind(),
                    ErrorKind::Unsupported | ErrorKind::CrossesDevices | ErrorKind::InvalidInput
                ) || matches!(
                    errno,
                    Some(
                        rustix::io::Errno::OPNOTSUPP
                            | rustix::io::Errno::XDEV
                            | rustix::io::Errno::INVAL
                            | rustix::io::Errno::NOSYS
                            | rustix::io::Errno::PERM
                    )
                );
                if fallback_allowed {
                    Self::copy_to_new_temp_and_sync_with_source_digest(src, tmp_dest, nofollow_src)
                } else {
                    Err(MonarrError::Storage(format!(
                        "reflink '{}' -> '{}' failed: {e}",
                        src.display(),
                        dst.display()
                    )))
                }
            }
        }
    }

    fn sync_parent_dir(parent: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            use rustix::fs::{openat, Mode, OFlags, CWD};
            use rustix::io::Errno;
            let dir_path = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            let fd = openat(
                CWD,
                dir_path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| std::io::Error::from_raw_os_error(e.raw_os_error()))?;
            let dir_file = File::from(fd);
            if let Err(err) = dir_file.sync_all() {
                let raw = err.raw_os_error();
                if raw != Some(Errno::INVAL.raw_os_error())
                    && raw != Some(Errno::ROFS.raw_os_error())
                {
                    return Err(err.into());
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = parent;
        }
        Ok(())
    }

    /// An existence check followed by rename would let a concurrent writer lose
    /// its file. Publish the staged sibling only if the destination is still free.
    fn publish_exclusive(tmp: &Path, dest: &Path) -> Result<()> {
        payload::guard_legacy_path(tmp)?;
        payload::guard_legacy_path(dest)?;
        #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
        {
            use rustix::fs::{renameat_with, RenameFlags, CWD};
            use rustix::io::Errno;
            match renameat_with(CWD, tmp, CWD, dest, RenameFlags::NOREPLACE) {
                Ok(()) => return Ok(()),
                // Some NAS filesystems implement rename but reject its flags.
                Err(Errno::INVAL | Errno::OPNOTSUPP | Errno::NOSYS) => {}
                Err(err) => return Err(std::io::Error::from(err).into()),
            }
        }
        // The staged file is already in the destination directory. link(2)
        // publishes this inode atomically and fails if the name exists.
        fs::hard_link(tmp, dest)?;
        fs::remove_file(tmp)?;
        Ok(())
    }

    /// Move a private staged output without replacing a competing writer.
    /// If the mounts differ, create and sync a sibling before publishing it.
    pub fn move_staged_exclusive(src: &Path, dest: &Path) -> Result<()> {
        payload::guard_legacy_path(src)?;
        payload::guard_legacy_path(dest)?;
        let source = fs::symlink_metadata(src)?;
        if !source.is_file() {
            return Err(MonarrError::Storage(
                "expected a staged regular file".into(),
            ));
        }
        match Self::publish_exclusive(src, dest) {
            Err(MonarrError::Io(e)) if e.kind() == ErrorKind::CrossesDevices => {}
            result => return result,
        }
        let parent = dest.parent().unwrap_or_else(|| Path::new("."));
        let temp = Self::make_unique_tmp_dest(parent, dest)?;
        let mut guard = Self::copy_to_new_temp_and_sync(src, &temp, true)?;
        let original = Self::identity_from_metadata(&source);
        let unchanged = || -> Result<()> {
            let live = fs::symlink_metadata(src)?;
            if !live.is_file() || Self::identity_from_metadata(&live) != original {
                return Err(MonarrError::Storage(
                    "staged output changed during copy".into(),
                ));
            }
            Ok(())
        };
        unchanged()?;
        if fs::metadata(&temp)?.len() != original.size_bytes {
            return Err(MonarrError::Storage("incomplete staged output".into()));
        }
        Self::publish_exclusive(&temp, dest)?;
        guard.disarm();
        Self::sync_parent_dir(parent)?;
        unchanged()?;
        fs::remove_file(src)?;
        Ok(())
    }

    /// Recovery can find a completed publish without its media_files row. An
    /// inode match proves a hardlink. For copies compare every byte, never a
    /// partial fingerprint, file name or length alone.
    fn recover_usenet_destination(src: &Path, dst: &Path, mode: ImportMode) -> Result<bool> {
        let conflict = || {
            MonarrError::Storage(format!(
                "refusing to replace another file at '{}'",
                dst.display()
            ))
        };
        let source = fs::symlink_metadata(src)?;
        let target = fs::symlink_metadata(dst)?;
        if !source.is_file() || !target.is_file() || source.len() != target.len() {
            return Err(conflict());
        }
        #[cfg(unix)]
        if source.dev() == target.dev() && source.ino() == target.ino() {
            return Ok(true);
        }
        if !matches!(
            mode,
            ImportMode::Copy | ImportMode::HardlinkOrCopy | ImportMode::Reflink
        ) {
            return Err(conflict());
        }
        let mut original = Self::open_source_for_read(src, true)?;
        let mut existing = Self::open_source_for_read(dst, true)?;
        let mut a = vec![0; 64 * 1024];
        let mut b = vec![0; a.len()];
        let mut remaining = source.len();
        while remaining > 0 {
            let chunk = remaining.min(a.len() as u64) as usize;
            original.read_exact(&mut a[..chunk])?;
            existing.read_exact(&mut b[..chunk])?;
            if a[..chunk] != b[..chunk] {
                return Err(conflict());
            }
            remaining -= chunk as u64;
        }
        for (path, before) in [(src, source), (dst, target)] {
            let after = fs::symlink_metadata(path)?;
            if !after.is_file()
                || before.len() != after.len()
                || before.modified()? != after.modified()?
            {
                return Err(conflict());
            }
            #[cfg(unix)]
            if before.dev() != after.dev() || before.ino() != after.ino() {
                return Err(conflict());
            }
        }
        Ok(false)
    }

    fn make_unique_tmp_dest(parent: &Path, dst: &Path) -> Result<PathBuf> {
        let raw_name = dst
            .file_name()
            .map(|n| n.to_string_lossy())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Storage(format!(
                    "destination path '{}' must name a file",
                    dst.display()
                ))
            })?;
        // Keep unique sibling temp name within common 255-byte NAME_MAX limits.
        let file_name = if raw_name.len() > 190 {
            let mut end = 190;
            while end > 0 && !raw_name.is_char_boundary(end) {
                end -= 1;
            }
            &raw_name[..end]
        } else {
            raw_name.as_ref()
        };
        Ok(parent.join(format!(
            ".{file_name}.monarr-tmp-{}",
            uuid::Uuid::new_v4().simple()
        )))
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
        self.import_file_inner(source, dest, mode, source_transfer_hash, None, false)
            .await
    }

    /// Atomically import `source` to `dest`, strictly confining both paths inside
    /// `policy.allowed_source_roots` and `policy.allowed_dest_roots` (rejecting `..`,
    /// symlinks, and canonical escapes before touching disk).
    pub async fn import_file_under_roots(
        &self,
        source: &Path,
        dest: &Path,
        mode: ImportMode,
        source_transfer_hash: Option<String>,
        policy: ImportRootPolicy<'_>,
    ) -> Result<ImportOutcome> {
        self.import_file_inner(
            source,
            dest,
            mode,
            source_transfer_hash,
            Some(policy),
            false,
        )
        .await
    }

    /// Catalog replacements need a distinct destination until the old
    /// version's obligations have been checked and safely retired.
    pub async fn import_catalog_file(
        &self,
        source: &Path,
        dest: &Path,
        mode: ImportMode,
        source_transfer_hash: Option<String>,
        policy: Option<ImportRootPolicy<'_>>,
    ) -> Result<ImportOutcome> {
        self.import_file_inner(source, dest, mode, source_transfer_hash, policy, true)
            .await
    }

    async fn usenet_recovery_job(&self, hash: &str) -> Result<Option<UsenetRecoveryJob>> {
        use monarr_db::rusqlite::OptionalExtension;
        let hash = hash.to_ascii_lowercase();
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT instance_id, generation, removed, checkpoint IS NOT NULL, manifest IS NOT NULL
                     FROM usenet_jobs WHERE info_hash=?1",
                    [hash],
                    |row| {
                        Ok(UsenetRecoveryJob {
                            instance_id: row.get(0)?,
                            generation: row.get(1)?,
                            removed: row.get(2)?,
                            has_checkpoint: row.get(3)?,
                            has_manifest: row.get(4)?,
                        })
                    },
                )
                .optional()
                .map_err(|err| MonarrError::Database(err.to_string()))
            })
            .await
    }

    /// Resolve transfer provenance before creating a staging name. Check
    /// indexed aliases as well, so a manual import of a known seed cannot
    /// bypass the torrent policy by omitting the hash.
    pub async fn import_origin(&self, source: &Path, hash: Option<&str>) -> Result<ImportOrigin> {
        // The media manager can also hold a validated external Usenet handoff.
        // Direct legacy storage recovery remains restricted to native jobs.
        self.classify_import(source, hash, true).await
    }

    /// Query the identity that will actually be staged. An ordinary video's
    /// subtitle may be an alias of a file belonging to a different transfer.
    pub async fn is_transfer_inode(&self, dev: u64, ino: u64) -> Result<bool> {
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM inode_index WHERE dev=?1 AND ino=?2 AND source_transfer_hash IS NOT NULL)
                     OR EXISTS(SELECT 1 FROM transfer_file_bindings WHERE dev=?1 AND ino=?2)",
                    [dev as i64, ino as i64], |row| row.get::<_, bool>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    async fn classify_import(
        &self,
        source: &Path,
        hash: Option<&str>,
        allow_external_usenet: bool,
    ) -> Result<ImportOrigin> {
        payload::guard_legacy_path(source)?;
        let Some(hash) = hash else {
            #[cfg(unix)]
            {
                let metadata = match tokio::fs::metadata(source).await {
                    Ok(metadata) => metadata,
                    Err(e) if e.kind() == ErrorKind::NotFound => return Ok(ImportOrigin::Ordinary),
                    Err(e) => return Err(e.into()),
                };
                if self
                    .is_transfer_inode(metadata.dev(), metadata.ino())
                    .await?
                {
                    return Ok(ImportOrigin::Torrent);
                }
            }
            return Ok(ImportOrigin::Ordinary);
        };
        let Some(job) = self.usenet_recovery_job(hash).await? else {
            return Ok(ImportOrigin::Torrent);
        };
        let generation = job
            .generation
            .as_deref()
            .and_then(|g| DateTime::parse_from_rfc3339(g).ok())
            .map(|dt| dt.with_timezone(&Utc));
        if (!allow_external_usenet && job.instance_id != "usenet")
            || job.instance_id.trim().is_empty()
            || job.removed != 0
            || !job.has_checkpoint
            || !job.has_manifest
            || generation.is_none()
            || !matches!(self.db.usenet_import(hash).await?,
                monarr_db::UsenetImport::Ready(info)
                    if info.backend == monarr_core::TransferBackendKind::Usenet
                        && info.instance_id == job.instance_id
                        && info.info_hash.eq_ignore_ascii_case(hash)
                        && Some(info.added_at) == generation
                        && info.files.iter().any(|file| file.path == source)
            )
        {
            return Err(MonarrError::Policy(
                "unverified Usenet recovery source".into(),
            ));
        }
        Ok(ImportOrigin::VerifiedUsenet)
    }

    async fn import_file_inner(
        &self,
        source: &Path,
        dest: &Path,
        mode: ImportMode,
        source_transfer_hash: Option<String>,
        policy: Option<ImportRootPolicy<'_>>,
        catalog: bool,
    ) -> Result<ImportOutcome> {
        payload::guard_legacy_path(source)?;
        payload::guard_legacy_path(dest)?;
        self.ensure_public_paths(&[source, dest]).await?;

        let root_policy = policy.map(|p| {
            (
                p.allowed_source_roots.to_vec(),
                p.allowed_dest_roots.to_vec(),
                p.sync_parent_dir,
            )
        });
        let src_owned = source.to_path_buf();
        let dst_owned = dest.to_path_buf();
        let origin = self
            .classify_import(source, source_transfer_hash.as_deref(), false)
            .await?;
        let allow_cross_mount =
            origin == ImportOrigin::Torrent && self.allow_cross_mount_torrent_copy();
        let mode = origin.staging_mode_with_cross_mount(mode, allow_cross_mount)?;
        let usenet = origin == ImportOrigin::VerifiedUsenet;
        let recover = usenet && tokio::fs::try_exists(dest).await?;
        if recover {
            let hash = source_transfer_hash.as_deref().expect("Usenet transfer ID");
            let hash = hash.to_ascii_lowercase();
            let source = source.to_string_lossy().into_owned();
            let dest = dest.to_string_lossy().into_owned();
            let eligible: bool = self
                .db
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT EXISTS (
                       SELECT 1 FROM transfer_bindings b
                       LEFT JOIN media_files f ON f.path=?2
                       LEFT JOIN media_file_details d ON d.media_file_id=f.id
                       WHERE lower(b.info_hash)=?1 AND b.state='ready_to_import' AND b.blocklisted=0
                       AND (f.id IS NULL OR (f.catalog_item_id=b.catalog_item_id
                            AND lower(f.source_info_hash)=lower(b.info_hash) AND f.superseded=0
                            AND (d.original_file_path IS NULL OR d.original_file_path=?3))))",
                        [hash, dest, source],
                        |row| row.get(0),
                    )
                    .map_err(|err| MonarrError::Database(err.to_string()))
                })
                .await?;
            if !eligible {
                return Err(MonarrError::Policy(
                    "conflicting Usenet destination provenance".into(),
                ));
            }
        }

        let (hardlinked, copied, moved, identity, fp, src_identity_opt) =
            tokio::task::spawn_blocking(move || -> Result<_> {
                // Enrollment may have happened while the database checks ran.
                payload::guard_legacy_path(&src_owned)?;
                payload::guard_legacy_path(&dst_owned)?;
                let (strict_roots, sync_parent, validated_dest) =
                    if let Some((src_roots, dst_roots, sync_dir)) = root_policy {
                        let _ = Self::validate_path_under_roots(&src_owned, &src_roots, "source")?;
                        let v_dst =
                            Self::validate_path_under_roots(&dst_owned, &dst_roots, "dest")?;
                        (true, sync_dir, Some(v_dst))
                    } else {
                        (false, false, None)
                    };

                if strict_roots {
                    let src_meta = match fs::symlink_metadata(&src_owned) {
                        Ok(m) => m,
                        Err(e) if e.kind() == ErrorKind::NotFound => {
                            return Err(MonarrError::NotFound(format!(
                                "source file '{}' does not exist",
                                src_owned.display()
                            )));
                        }
                        Err(e) => return Err(e.into()),
                    };
                    if src_meta.file_type().is_symlink() {
                        return Err(MonarrError::Storage(format!(
                            "symlink escape blocked during import (source): refusing symlink '{}'",
                            src_owned.display()
                        )));
                    }
                    if !src_meta.is_file() {
                        return Err(MonarrError::Storage(format!(
                            "source '{}' is not a regular file",
                            src_owned.display()
                        )));
                    }
                } else if !src_owned.exists() {
                    return Err(MonarrError::NotFound(format!(
                        "source file '{}' does not exist",
                        src_owned.display()
                    )));
                }

                let parent = match dst_owned.parent() {
                    Some(p) if !p.as_os_str().is_empty() => p,
                    _ => Path::new("."),
                };
                if let Some(ref v_dst) = validated_dest {
                    Self::create_dest_parent_under_root(v_dst)?;
                } else if !parent.as_os_str().is_empty() && parent != Path::new(".") {
                    fs::create_dir_all(parent)?;
                }

                let tmp_dest = Self::make_unique_tmp_dest(parent, &dst_owned)?;

                let effective_mode = if mode == ImportMode::Move && usenet {
                    warn!(
                        source = %src_owned.display(),
                        dest = %dst_owned.display(),
                        "preserving native Usenet transfer source during import"
                    );
                    ImportMode::HardlinkOrCopy
                } else {
                    mode
                };

                if recover {
                    let hardlinked = Self::recover_usenet_destination(&src_owned, &dst_owned, effective_mode)?;
                    let identity = Self::inspect_file(&dst_owned)?;
                    let fp = Self::partial_fingerprint(&dst_owned).ok();
                    return Ok((hardlinked, !hardlinked, false, identity, fp, Some(Self::inspect_file(&src_owned)?)));
                }

                let mut staged = None;
                let mut publish = |mut guard: TempFileGuard| -> Result<()> {
                    if catalog || origin != ImportOrigin::Ordinary {
                        // A racing path swap must never grant the new occupant
                        // a catalog receipt or make it eligible for rollback.
                        staged = Some(Self::inspect_file(&tmp_dest)?);
                        Self::publish_exclusive(&tmp_dest, &dst_owned)?;
                        guard.disarm();
                    } else {
                        guard.publish_replacing(&dst_owned)?;
                    }
                    if sync_parent {
                        Self::sync_parent_dir(parent)?;
                    }
                    Ok(())
                };
                let (mut hardlinked, mut copied, mut moved) = (false, false, false);
                match effective_mode {
                    // A retry must not change a verified file's ctime by briefly
                    // adding a third link. Exclusive publications still conflict.
                    #[cfg(unix)]
                    ImportMode::Hardlink | ImportMode::HardlinkOrCopy
                        if !catalog && !usenet && fs::symlink_metadata(&dst_owned).is_ok_and(|dst| {
                            dst.is_file() && fs::symlink_metadata(&src_owned).is_ok_and(|src| {
                                src.is_file() && (src.dev(), src.ino()) == (dst.dev(), dst.ino())
                            })
                        }) =>
                    {
                        staged = Some(Self::inspect_file(&src_owned)?);
                        hardlinked = true;
                    }
                    ImportMode::Hardlink => {
                        match Self::try_hard_link(&src_owned, &tmp_dest) {
                            Ok(()) => {
                                let guard = TempFileGuard::new(tmp_dest.clone());
                                publish(guard)?;
                                hardlinked = true;
                            }
                            Err(e) if allow_cross_mount && Self::is_cross_device_error(&e) => {
                                let (guard, inline_src_sha) =
                                    Self::copy_to_new_temp_and_sync_with_source_digest(
                                        &src_owned,
                                        &tmp_dest,
                                        strict_roots,
                                    )?;
                                let src_sha = match inline_src_sha {
                                    Some(sha) => sha,
                                    None => Self::catalog_source_sha256(&src_owned, &[])?,
                                };
                                let copied_sha = Self::catalog_source_sha256(&tmp_dest, &[])?;
                                if copied_sha != src_sha {
                                    return Err(MonarrError::Storage(format!(
                                        "cross-mount torrent copy digest mismatch for '{}'",
                                        dst_owned.display()
                                    )));
                                }
                                publish(guard)?;
                                copied = true;
                            }
                            Err(e) => {
                                return Err(MonarrError::Storage(format!(
                                    "hardlink '{}' -> '{}' failed (ensure same filesystem): {e}",
                                    src_owned.display(),
                                    dst_owned.display()
                                )));
                            }
                        }
                    }
                    ImportMode::HardlinkOrCopy => match fs::hard_link(&src_owned, &tmp_dest) {
                        Ok(()) => {
                            let guard = TempFileGuard::new(tmp_dest.clone());
                            publish(guard)?;
                            hardlinked = true;
                        }
                        Err(_) => {
                            let (guard, _) =
                                Self::reflink_or_copy_to_new_temp_and_sync_with_source_digest(
                                    &src_owned,
                                    &dst_owned,
                                    &tmp_dest,
                                    strict_roots,
                                )?;
                            publish(guard)?;
                            copied = true;
                        }
                    },
                    ImportMode::Copy => {
                        let guard =
                            Self::copy_to_new_temp_and_sync(&src_owned, &tmp_dest, strict_roots)?;
                        publish(guard)?;
                        copied = true;
                    }
                    ImportMode::Move if catalog => {
                        Self::move_staged_exclusive(&src_owned, &dst_owned)?;
                        if sync_parent {
                            Self::sync_parent_dir(parent)?;
                        }
                        moved = true;
                    }
                    ImportMode::Move => match fs::rename(&src_owned, &dst_owned) {
                        Ok(()) => {
                            if sync_parent {
                                Self::sync_parent_dir(parent)?;
                            }
                            moved = true;
                        }
                        Err(e) if e.kind() == ErrorKind::CrossesDevices => {
                            let src_meta = fs::symlink_metadata(&src_owned)?;
                            if !src_meta.is_file() {
                                return Err(MonarrError::Storage(format!(
                                    "move source '{}' is not a regular file",
                                    src_owned.display()
                                )));
                            }
                            let original = Self::identity_from_metadata(&src_meta);
                            if let Ok(dst_meta) = fs::symlink_metadata(&dst_owned) {
                                if dst_meta.is_file()
                                    && Self::identity_from_metadata(&dst_meta) == original
                                {
                                    return Err(MonarrError::Storage(format!(
                                        "refusing cross-device move fallback: source '{}' and dest '{}' refer to the same file",
                                        src_owned.display(),
                                        dst_owned.display()
                                    )));
                                }
                            }
                            let guard = Self::copy_to_new_temp_and_sync(
                                &src_owned,
                                &tmp_dest,
                                strict_roots,
                            )?;
                            let live_before = fs::symlink_metadata(&src_owned)?;
                            if !live_before.is_file()
                                || Self::identity_from_metadata(&live_before) != original
                            {
                                return Err(MonarrError::Storage(
                                    "move source changed during cross-device copy".into(),
                                ));
                            }
                            publish(guard)?;
                            let live_after = fs::symlink_metadata(&src_owned)?;
                            if !live_after.is_file()
                                || Self::identity_from_metadata(&live_after) != original
                            {
                                return Err(MonarrError::Storage(
                                    "move source changed before unlink; leaving new source intact"
                                        .into(),
                                ));
                            }
                            fs::remove_file(&src_owned)?;
                            moved = true;
                        }
                        Err(e) => return Err(e.into()),
                    },
                    ImportMode::Reflink => {
                        let (guard, _) =
                            Self::reflink_or_copy_to_new_temp_and_sync_with_source_digest(
                                &src_owned,
                                &dst_owned,
                                &tmp_dest,
                                strict_roots,
                            )?;
                        publish(guard)?;
                        copied = true;
                    }
                    ImportMode::Symlink => {
                        #[cfg(unix)]
                        {
                            std::os::unix::fs::symlink(&src_owned, &tmp_dest)?;
                            let guard = TempFileGuard::new(tmp_dest.clone());
                            publish(guard)?;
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
                if let Some(before) = staged {
                    if (before.dev, before.ino, before.size_bytes, before.modified_at)
                        != (identity.dev, identity.ino, identity.size_bytes, identity.modified_at)
                        || (effective_mode != ImportMode::Symlink && dst_owned.is_symlink())
                    {
                        return Err(MonarrError::Storage("published file identity changed".into()));
                    }
                }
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
    /// or are referenced by multiple DB records. Inspects the leaf with `SYMLINK_NOFOLLOW`
    /// and holds the parent dirfd across the DB check before re-verifying and unlinking.
    pub async fn delete_with_policy(
        &self,
        path: &Path,
        policy: DeletePolicy,
        dry_run: bool,
    ) -> Result<DeleteOutcome> {
        self.delete_with_policy_inner(None, path, policy, dry_run, None)
            .await
    }

    /// Evaluate and execute file deletion confined strictly inside `save_root`.
    /// Rejects any path outside `save_root`, any `..` traversal (even after missing segments),
    /// and any symlinked parent directory or symlinked leaf inside `save_root` via FD-relative
    /// `openat(O_NOFOLLOW)` + `statat(SYMLINK_NOFOLLOW)` + `unlinkat`.
    pub async fn delete_with_policy_under_root(
        &self,
        save_root: &Path,
        path: &Path,
        policy: DeletePolicy,
        dry_run: bool,
    ) -> Result<DeleteOutcome> {
        self.delete_with_policy_inner(Some(save_root), path, policy, dry_run, None)
            .await
    }

    /// Bind a catalog owner's authorization to the file opened beneath the
    /// configured root. A newer occupant of the same path must survive.
    pub async fn delete_catalog_file_under_root(
        &self,
        save_root: &Path,
        file: &monarr_db::MediaFileEntry,
        policy: DeletePolicy,
        dry_run: bool,
    ) -> Result<DeleteOutcome> {
        self.delete_with_policy_inner(
            Some(save_root),
            &file.path,
            policy,
            dry_run,
            Some((file.dev, file.ino, file.size_bytes)),
        )
        .await
    }

    async fn unlink_verified(
        &self,
        target: DeleteTarget,
        path: &Path,
        expected: &FileIdentity,
        policy: DeletePolicy,
    ) -> Result<DeleteOutcome> {
        payload::guard_legacy_path(path)?;
        let path_owned = path.to_path_buf();
        let expected_identity = (expected.dev, expected.ino, expected.size_bytes);
        enum Verdict {
            Deleted,
            AlreadyAbsent,
            Aborted { reason: String, nlink_before: u64 },
        }

        let verdict = tokio::task::spawn_blocking(move || -> Result<Verdict> {
            payload::guard_legacy_path(&path_owned)?;
            match target {
                #[cfg(unix)]
                DeleteTarget::Unix { parent_dirfd, leaf } => {
                    use rustix::fs::{statat, unlinkat, AtFlags, FileType, RawMode};
                    use rustix::io::Errno;

                    let st = match statat(&parent_dirfd, &leaf, AtFlags::SYMLINK_NOFOLLOW) {
                        Ok(st) => st,
                        Err(e) if e == Errno::NOENT => return Ok(Verdict::AlreadyAbsent),
                        Err(e) => {
                            return Err(MonarrError::Storage(format!(
                                "stat failed for '{}': {e}",
                                path_owned.display()
                            )));
                        }
                    };

                    #[allow(clippy::unnecessary_cast)]
                    if FileType::from_raw_mode(st.st_mode as RawMode) == FileType::Symlink {
                        return Err(MonarrError::Storage(format!(
                            "symlink escape blocked during delete: refusing symlink '{}'",
                            path_owned.display()
                        )));
                    }

                    let live = Self::identity_from_stat(&st);
                    if (live.dev, live.ino, live.size_bytes) != expected_identity {
                        return Ok(Verdict::Aborted {
                            reason: "concurrent link/inode change detected".into(),
                            nlink_before: live.nlink,
                        });
                    }
                    if policy == DeletePolicy::SafeHardlink && live.nlink != 1 {
                        return Ok(Verdict::Aborted {
                            reason: format!(
                                "concurrent link/inode change detected (nlink={})",
                                live.nlink
                            ),
                            nlink_before: live.nlink,
                        });
                    }

                    match unlinkat(&parent_dirfd, &leaf, AtFlags::empty()) {
                        Ok(()) => Ok(Verdict::Deleted),
                        Err(e) if e == Errno::NOENT => Ok(Verdict::AlreadyAbsent),
                        Err(e) => Err(std::io::Error::from_raw_os_error(e.raw_os_error()).into()),
                    }
                }
                #[cfg(not(unix))]
                DeleteTarget::Path { save_root } => {
                    if let Some(ref root) = save_root {
                        Self::ensure_delete_path_under_root(root, &path_owned)?;
                    }
                    let Some(live) = Self::inspect_file_nofollow(&path_owned)? else {
                        return Ok(Verdict::AlreadyAbsent);
                    };
                    if (live.dev, live.ino, live.size_bytes) != expected_identity {
                        return Ok(Verdict::Aborted {
                            reason: "concurrent file change detected".into(),
                            nlink_before: live.nlink,
                        });
                    }
                    if policy == DeletePolicy::SafeHardlink && live.nlink != 1 {
                        return Ok(Verdict::Aborted {
                            reason: format!(
                                "concurrent link/inode change detected (nlink={})",
                                live.nlink
                            ),
                            nlink_before: live.nlink,
                        });
                    }
                    match fs::remove_file(&path_owned) {
                        Ok(()) => Ok(Verdict::Deleted),
                        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Verdict::AlreadyAbsent),
                        Err(e) => Err(e.into()),
                    }
                }
            }
        })
        .await
        .map_err(|e| {
            MonarrError::Storage(format!("delete_with_policy remove task failed: {e}"))
        })??;

        match verdict {
            Verdict::AlreadyAbsent => {
                let _ = self.db.remove_inode(path).await;
                Ok(DeleteOutcome {
                    path: path.to_path_buf(),
                    deleted: false,
                    policy_applied: policy,
                    reason: "file already absent".into(),
                    nlink_before: 0,
                })
            }
            Verdict::Aborted {
                reason,
                nlink_before,
            } => Ok(DeleteOutcome {
                path: path.to_path_buf(),
                deleted: false,
                policy_applied: policy,
                reason,
                nlink_before,
            }),
            Verdict::Deleted => {
                self.db.remove_inode(path).await?;
                let reason = match policy {
                    DeletePolicy::SafeHardlink => "deleted unshared file (nlink=1)".to_string(),
                    DeletePolicy::ForceDelete => {
                        format!("force_delete unlinked path (nlink was {})", expected.nlink)
                    }
                    DeletePolicy::TorrentOnly => {
                        "policy=torrent_only preserves file on disk".into()
                    }
                };
                Ok(DeleteOutcome {
                    path: path.to_path_buf(),
                    deleted: true,
                    policy_applied: policy,
                    reason,
                    nlink_before: expected.nlink,
                })
            }
        }
    }

    /// Split off index rows whose path is gone or now names another file. Any
    /// other lstat failure keeps the row, since the link may still exist.
    async fn split_stale_siblings(
        target: &Path,
        rows: Vec<InodeRecord>,
    ) -> Result<(Vec<InodeRecord>, Vec<InodeRecord>)> {
        let target = target.to_path_buf();
        tokio::task::spawn_blocking(move || {
            rows.into_iter().partition(|row| {
                row.path == target
                    || match fs::symlink_metadata(&row.path) {
                        Ok(meta) => {
                            let live = Self::identity_from_metadata(&meta);
                            (live.dev, live.ino) == (row.dev, row.ino)
                        }
                        Err(e) => e.kind() != ErrorKind::NotFound,
                    }
            })
        })
        .await
        .map_err(|e| MonarrError::Storage(format!("indexed link check failed: {e}")))
    }

    async fn delete_with_policy_inner(
        &self,
        save_root: Option<&Path>,
        path: &Path,
        policy: DeletePolicy,
        dry_run: bool,
        expected: Option<(u64, u64, u64)>,
    ) -> Result<DeleteOutcome> {
        payload::guard_legacy_path(path)?;
        self.ensure_public_paths(&[path]).await?;

        let path_owned = path.to_path_buf();
        let save_root_owned = save_root.map(Path::to_path_buf);
        let opened =
            tokio::task::spawn_blocking(move || -> Result<Option<(DeleteTarget, FileIdentity)>> {
                #[cfg(unix)]
                {
                    let res = if let Some(ref root) = save_root_owned {
                        Self::open_parent_dirfd_under_root(root, &path_owned)?
                    } else {
                        Self::open_parent_dirfd_unscoped(&path_owned)?
                    };
                    Ok(res.map(|(parent_dirfd, leaf, id)| {
                        (DeleteTarget::Unix { parent_dirfd, leaf }, id)
                    }))
                }
                #[cfg(not(unix))]
                {
                    if let Some(ref root) = save_root_owned {
                        Self::ensure_delete_path_under_root(root, &path_owned)?;
                    }
                    Ok(Self::inspect_file_nofollow(&path_owned)?.map(|id| {
                        (
                            DeleteTarget::Path {
                                save_root: save_root_owned,
                            },
                            id,
                        )
                    }))
                }
            })
            .await
            .map_err(|e| {
                MonarrError::Storage(format!("delete_with_policy stat task failed: {e}"))
            })??;

        let Some((target, id)) = opened else {
            if !dry_run {
                let _ = self.db.remove_inode(path).await;
            }
            return Ok(DeleteOutcome {
                path: path.to_path_buf(),
                deleted: false,
                policy_applied: policy,
                reason: "file already absent".into(),
                nlink_before: 0,
            });
        };

        if expected
            .is_some_and(|recorded| id.ino == 0 || recorded != (id.dev, id.ino, id.size_bytes))
        {
            return Err(MonarrError::Policy(
                "catalog file identity changed or unavailable".into(),
            ));
        }

        match policy {
            DeletePolicy::TorrentOnly => Ok(DeleteOutcome {
                path: path.to_path_buf(),
                deleted: false,
                policy_applied: policy,
                reason: "policy=torrent_only preserves file on disk".into(),
                nlink_before: id.nlink,
            }),
            DeletePolicy::SafeHardlink => {
                let (db_siblings, stale) = if id.ino != 0 {
                    let rows = self.db.find_inodes_by_dev_ino(id.dev, id.ino).await?;
                    Self::split_stale_siblings(path, rows).await?
                } else {
                    (Vec::new(), Vec::new())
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
                let outcome = self.unlink_verified(target, path, &id, policy).await?;
                // Until the last link is gone these rows still tie the inode to its torrent.
                if outcome.deleted {
                    for row in stale {
                        let _ = self
                            .db
                            .remove_inode_if_unchanged(&row.path, row.dev, row.ino)
                            .await;
                    }
                }
                Ok(outcome)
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
                self.unlink_verified(target, path, &id, policy).await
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

        for root in roots {
            if monarr_core::types::is_restricted_catalog_path(root) {
                return Err(restricted_scan_error());
            }
        }

        let restricted_paths = self.db.restricted_catalog_paths().await?;
        let roots_owned = roots.to_vec();
        let (existing_roots, restricted_inodes) = tokio::task::spawn_blocking(move || {
            validate_and_filter_scan_roots(roots_owned, restricted_paths)
        })
        .await
        .map_err(|e| MonarrError::Storage(format!("scan preflight failed: {e}")))??;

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

        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<InodeRecord>>(12);
        let skipped_entries = Arc::new(AtomicUsize::new(0));
        let skipped_clone = Arc::clone(&skipped_entries);
        let walk_roots = existing_roots.clone();

        let walk_handle = tokio::task::spawn_blocking(move || {
            let count_skip = |p: &Path, root: &Path| {
                let rel = p.strip_prefix(root).unwrap_or(p);
                if !monarr_core::types::is_restricted_catalog_relative_path(rel) {
                    skipped_clone.fetch_add(1, Ordering::Relaxed);
                }
            };
            let build_record = |p: PathBuf, meta: &fs::Metadata| -> Option<InodeRecord> {
                if !meta.file_type().is_file() {
                    return None;
                }
                let id = Self::identity_from_metadata(meta);
                if id.ino != 0 && restricted_inodes.contains(&(id.dev, id.ino)) {
                    return None;
                }
                let partial_hash = if compute_fingerprints {
                    Self::partial_fingerprint(&p).ok()
                } else {
                    None
                };
                Some(InodeRecord {
                    path: p,
                    dev: id.dev,
                    ino: id.ino,
                    nlink: id.nlink,
                    size_bytes: id.size_bytes,
                    partial_hash,
                    modified_at: id.modified_at,
                    source_transfer_hash: None,
                })
            };

            let mut initial_tasks = VecDeque::with_capacity(walk_roots.len());
            let mut root_files = Vec::new();
            for (root_idx, root) in walk_roots.iter().enumerate() {
                // Never follow symlinks at root or during walk (follow_links = false).
                let meta = match fs::symlink_metadata(root) {
                    Ok(m) => m,
                    Err(_) => {
                        count_skip(root, root);
                        continue;
                    }
                };
                let ft = meta.file_type();
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    initial_tasks.push_back(ScanWorkItem::Dir {
                        root_idx,
                        path: root.clone(),
                    });
                } else if ft.is_file() {
                    if let Some(rec) = build_record(root.clone(), &meta) {
                        root_files.push(rec);
                    }
                }
            }

            if !root_files.is_empty() && tx.blocking_send(root_files).is_err() {
                return;
            }
            if initial_tasks.is_empty() {
                return;
            }

            let worker_count = scan_worker_count();
            let shared = (
                Mutex::new(ScanWorkQueue {
                    tasks: initial_tasks,
                    active_workers: 0,
                    aborted: false,
                }),
                Condvar::new(),
            );
            let roots_ref = &walk_roots;
            let tx_ref = &tx;
            let shared_ref = &shared;
            let count_skip_ref = &count_skip;
            let build_record_ref = &build_record;

            std::thread::scope(|scope| {
                for _ in 0..worker_count {
                    scope.spawn(move || {
                        let (lock, cvar) = shared_ref;
                        let mut batch = Vec::with_capacity(BATCH_SIZE);
                        let mut current: Option<ScanWorkItem> = None;
                        let mut has_active_slot = false;
                        let mut local_aborted = false;

                        let mut push_record = |rec: InodeRecord| -> bool {
                            batch.push(rec);
                            if batch.len() >= BATCH_SIZE {
                                let full =
                                    std::mem::replace(&mut batch, Vec::with_capacity(BATCH_SIZE));
                                if tx_ref.blocking_send(full).is_err() {
                                    return false;
                                }
                            }
                            true
                        };

                        loop {
                            let task = if let Some(next) = current.take() {
                                next
                            } else {
                                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                                loop {
                                    if guard.aborted {
                                        if has_active_slot {
                                            guard.active_workers -= 1;
                                        }
                                        return;
                                    }
                                    // Idle workers steal coarse subtrees from the front of the deque.
                                    if let Some(stolen) = guard.tasks.pop_front() {
                                        if !has_active_slot {
                                            guard.active_workers += 1;
                                            has_active_slot = true;
                                        }
                                        break stolen;
                                    }
                                    if has_active_slot {
                                        guard.active_workers -= 1;
                                        has_active_slot = false;
                                    }
                                    if guard.active_workers == 0 {
                                        cvar.notify_all();
                                        if !batch.is_empty() {
                                            let _ =
                                                tx_ref.blocking_send(std::mem::take(&mut batch));
                                        }
                                        return;
                                    }
                                    guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                                }
                            };

                            let mut spawned = Vec::new();
                            match task {
                                ScanWorkItem::Dir { root_idx, path } => {
                                    let root = &roots_ref[root_idx];
                                    match fs::read_dir(&path) {
                                        Ok(rd) => {
                                            let mut sub_dirs = Vec::new();
                                            let mut reg_files = Vec::new();
                                            for entry_res in rd {
                                                let entry = match entry_res {
                                                    Ok(e) => e,
                                                    Err(_) => {
                                                        count_skip_ref(&path, root);
                                                        continue;
                                                    }
                                                };
                                                let name = entry.file_name();
                                                if should_skip_component_name(&name) {
                                                    continue;
                                                }
                                                // DirEntry::file_type() does not follow symlinks and
                                                // uses dirent.d_type on Unix without an extra syscall.
                                                let ft = match entry.file_type() {
                                                    Ok(ft) => ft,
                                                    Err(_) => {
                                                        count_skip_ref(&entry.path(), root);
                                                        continue;
                                                    }
                                                };
                                                if ft.is_symlink() {
                                                    continue;
                                                }
                                                if ft.is_dir() {
                                                    sub_dirs.push(entry.path());
                                                } else if ft.is_file() {
                                                    reg_files.push(entry);
                                                }
                                            }
                                            // Deterministic ascending order within each directory keeps
                                            // worker batches clustered by path prefix for SQLite range scans.
                                            sub_dirs.sort_unstable();
                                            reg_files.sort_unstable_by_key(|e| e.file_name());

                                            while reg_files.len()
                                                > SCAN_FILE_CHUNK_SPLIT + SCAN_FILE_CHUNK_SIZE
                                            {
                                                let split_at =
                                                    reg_files.len() - SCAN_FILE_CHUNK_SIZE;
                                                let chunk = reg_files.split_off(split_at);
                                                spawned.push(ScanWorkItem::FileChunk {
                                                    root_idx,
                                                    entries: chunk,
                                                });
                                            }

                                            for entry in reg_files {
                                                let entry_path = entry.path();
                                                // DirEntry::metadata() uses lstat (no symlink traversal).
                                                let meta = match entry.metadata() {
                                                    Ok(m) => m,
                                                    Err(_) => {
                                                        count_skip_ref(&entry_path, root);
                                                        continue;
                                                    }
                                                };
                                                if let Some(rec) =
                                                    build_record_ref(entry_path, &meta)
                                                {
                                                    if !push_record(rec) {
                                                        local_aborted = true;
                                                        break;
                                                    }
                                                }
                                            }

                                            if !local_aborted {
                                                // Push in reverse so LIFO pop_back visits directories in ascending order.
                                                for sub in sub_dirs.into_iter().rev() {
                                                    spawned.push(ScanWorkItem::Dir {
                                                        root_idx,
                                                        path: sub,
                                                    });
                                                }
                                            }
                                        }
                                        Err(_) => {
                                            count_skip_ref(&path, root);
                                        }
                                    }
                                }
                                ScanWorkItem::FileChunk { root_idx, entries } => {
                                    let root = &roots_ref[root_idx];
                                    for entry in entries {
                                        let entry_path = entry.path();
                                        let meta = match entry.metadata() {
                                            Ok(m) => m,
                                            Err(_) => {
                                                count_skip_ref(&entry_path, root);
                                                continue;
                                            }
                                        };
                                        if let Some(rec) = build_record_ref(entry_path, &meta) {
                                            if !push_record(rec) {
                                                local_aborted = true;
                                                break;
                                            }
                                        }
                                    }
                                }
                            }

                            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                            if local_aborted || guard.aborted {
                                guard.aborted = true;
                                if has_active_slot {
                                    guard.active_workers -= 1;
                                }
                                cvar.notify_all();
                                return;
                            }
                            if !spawned.is_empty() {
                                guard.tasks.extend(spawned);
                            }
                            // Active worker pops from back (DFS locality); idle workers steal from front.
                            if let Some(next) = guard.tasks.pop_back() {
                                if !guard.tasks.is_empty() {
                                    cvar.notify_all();
                                }
                                current = Some(next);
                            } else {
                                guard.active_workers -= 1;
                                has_active_slot = false;
                                if guard.active_workers == 0 {
                                    cvar.notify_all();
                                    drop(guard);
                                    if !batch.is_empty() {
                                        let _ = tx_ref.blocking_send(std::mem::take(&mut batch));
                                    }
                                    return;
                                }
                            }
                        }
                    });
                }
            });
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

    fn cross_seed_reflink_error() -> MonarrError {
        MonarrError::Policy("cross-seeding cannot create a separate reflink inode".into())
    }

    /// Strictly link `source` -> `dest` using the requested `CrossSeedLinkType` (fail-closed, zero silent copy fallback).
    /// Rejects empty/NUL/control-char paths, `..` traversal, symlink/non-regular sources for
    /// hardlinks, and a symlinked destination or immediate parent directory.
    /// Reflinks are rejected even on copy-on-write filesystems.
    /// Callers with configured roots should prefer [`Self::link_file_strict_under_roots`] so
    /// every component below the canonical root is checked with `O_NOFOLLOW`.
    pub fn link_file_strict(
        source: &Path,
        dest: &Path,
        link_type: CrossSeedLinkType,
    ) -> Result<()> {
        payload::guard_legacy_path(source)?;
        payload::guard_legacy_path(dest)?;
        let src_clean = Self::normalize_abs_no_traversal(source, "link source")?;
        let dst_clean = Self::normalize_abs_no_traversal(dest, "link dest")?;
        if link_type == CrossSeedLinkType::Reflink {
            return Err(Self::cross_seed_reflink_error());
        }
        if link_type == CrossSeedLinkType::HardlinkStrict {
            let src_meta = fs::symlink_metadata(&src_clean)?;
            if src_meta.file_type().is_symlink() || !src_meta.is_file() {
                return Err(MonarrError::Storage(format!(
                    "strict link source '{}' must be a regular non-symlink file",
                    source.display()
                )));
            }
        }
        if let Ok(dst_meta) = fs::symlink_metadata(&dst_clean) {
            if dst_meta.file_type().is_symlink() {
                return Err(MonarrError::Storage(format!(
                    "symlink escape blocked at destination '{}'",
                    dest.display()
                )));
            }
        }
        if let Some(parent) = dst_clean.parent() {
            if !parent.as_os_str().is_empty() {
                if let Ok(p_meta) = fs::symlink_metadata(parent) {
                    if p_meta.file_type().is_symlink() {
                        return Err(MonarrError::Storage(format!(
                            "symlink escape blocked at destination parent '{}'",
                            parent.display()
                        )));
                    }
                }
                fs::create_dir_all(parent)?;
            }
        }
        Self::link_file_strict_raw(&src_clean, &dst_clean, source, dest, link_type)
    }

    /// Strictly link `source` -> `dest` while confining both paths inside `policy` roots
    /// and creating missing destination directories via `O_NOFOLLOW` traversal below the root.
    pub fn link_file_strict_under_roots(
        source: &Path,
        dest: &Path,
        link_type: CrossSeedLinkType,
        policy: ImportRootPolicy<'_>,
    ) -> Result<()> {
        payload::guard_legacy_path(source)?;
        payload::guard_legacy_path(dest)?;
        let _ = Self::validate_path_under_roots(source, policy.allowed_source_roots, "source")?;
        let v_dst = Self::validate_path_under_roots(dest, policy.allowed_dest_roots, "dest")?;
        let src_clean = Self::normalize_abs_no_traversal(source, "link source")?;
        let dst_clean = Self::normalize_abs_no_traversal(dest, "link dest")?;
        if link_type == CrossSeedLinkType::Reflink {
            return Err(Self::cross_seed_reflink_error());
        }
        if link_type == CrossSeedLinkType::HardlinkStrict {
            let src_meta = fs::symlink_metadata(&src_clean)?;
            if src_meta.file_type().is_symlink() || !src_meta.is_file() {
                return Err(MonarrError::Storage(format!(
                    "strict link source '{}' must be a regular non-symlink file",
                    source.display()
                )));
            }
        }
        Self::create_dest_parent_under_root(&v_dst)?;
        Self::link_file_strict_raw(&src_clean, &dst_clean, source, dest, link_type)?;
        if policy.sync_parent_dir {
            if let Some(parent) = dst_clean.parent() {
                Self::sync_parent_dir(parent)?;
            }
        }
        Ok(())
    }

    fn link_file_strict_raw(
        src_clean: &Path,
        dst_clean: &Path,
        source: &Path,
        dest: &Path,
        link_type: CrossSeedLinkType,
    ) -> Result<()> {
        payload::guard_legacy_path(src_clean)?;
        payload::guard_legacy_path(dst_clean)?;
        match link_type {
            CrossSeedLinkType::HardlinkStrict => fs::hard_link(src_clean, dst_clean).map_err(|e| {
                MonarrError::Storage(format!(
                    "strict hardlink '{}' -> '{}' failed: {e}",
                    source.display(),
                    dest.display()
                ))
            }),
            CrossSeedLinkType::Reflink => Err(Self::cross_seed_reflink_error()),
            CrossSeedLinkType::Symlink => {
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(src_clean, dst_clean).map_err(|e| {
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

    #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
    #[test]
    fn recycle_file_checks_both_names_and_recovers_without_overwriting() -> Result<()> {
        use std::os::unix::fs::{symlink, DirBuilderExt};
        let dir = tempdir()?;
        let root = dir.path().canonicalize()?;
        let source = root.join("movie");
        let operation = root.join("operation");
        let destination = operation.join("file-id");
        fs::write(&source, b"video")?;
        let identity = StorageEngine::inspect_file(&source)?;
        let run = |stage| StorageEngine::recycle_file(&source, &destination, &identity, stage);
        assert_eq!(run(false)?, RecycleLocation::Original);
        assert!(!operation.exists());
        symlink(&root, &operation)?;
        assert!(run(true).is_err());
        fs::remove_file(&operation)?;
        fs::DirBuilder::new().mode(0o700).create(&operation)?;
        fs::write(&destination, b"other")?;
        assert!(run(true).is_err());
        assert_eq!(fs::read(&destination)?, b"other");
        assert_eq!(fs::read(&source)?, b"video");
        fs::remove_file(&destination)?;
        fs::hard_link(&source, &destination)?;
        assert!(run(true).is_err());
        fs::remove_file(&destination)?;
        assert_eq!(run(true)?, RecycleLocation::Staged);
        assert_eq!(run(true)?, RecycleLocation::Staged);
        assert!(!source.exists());
        assert_eq!(fs::read(&destination)?, b"video");
        fs::remove_file(&destination)?;
        assert!(run(true).is_err());
        Ok(())
    }

    #[test]
    fn exclusive_import_publication_never_replaces_a_racing_writer() -> Result<()> {
        let dir = tempdir()?;
        let tmp = dir.path().join("staged");
        let dest = dir.path().join("episode.mkv");
        fs::write(&tmp, b"new")?;
        fs::write(&dest, b"old")?;
        assert!(StorageEngine::publish_exclusive(&tmp, &dest).is_err());
        assert_eq!(fs::read(&dest)?, b"old");
        fs::remove_file(&dest)?;
        StorageEngine::publish_exclusive(&tmp, &dest)?;
        assert_eq!(fs::read(&dest)?, b"new");
        assert!(!tmp.exists());
        Ok(())
    }

    #[tokio::test]
    async fn catalog_publication_preserves_both_sources_on_conflict() -> Result<()> {
        let dir = tempdir()?;
        let engine = StorageEngine::new(Database::open_in_memory()?);
        let source = dir.path().join("download.mkv");
        let dest = dir.path().join("library.mkv");
        fs::write(&source, b"new")?;
        fs::write(&dest, b"old")?;
        let original = StorageEngine::inspect_file(&dest)?;
        let staged = StorageEngine::inspect_file(&source)?;
        for mode in [ImportMode::Hardlink, ImportMode::Copy, ImportMode::Move] {
            let result = engine
                .import_catalog_file(&source, &dest, mode, None, None)
                .await;
            assert!(
                matches!(result, Err(MonarrError::Io(ref e)) if e.kind()==ErrorKind::AlreadyExists)
            );
            assert_eq!(StorageEngine::inspect_file(&dest)?, original);
            assert_eq!(StorageEngine::inspect_file(&source)?, staged);
            assert_eq!(fs::read(&dest)?, b"old");
            assert_eq!(fs::read(&source)?, b"new");
            assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        }
        fs::remove_file(&dest)?;
        let done = engine
            .import_catalog_file(&source, &dest, ImportMode::Move, None, None)
            .await?;
        assert!(done.moved && !source.exists());
        assert_eq!(fs::read(dest)?, b"new");
        Ok(())
    }

    #[tokio::test]
    async fn absent_file_dry_run_preserves_inode_index_until_commit() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let file = dir.path().join("missing.mkv");
        fs::write(&file, b"video").unwrap();
        storage.scan_root(dir.path(), false).await.unwrap();
        fs::remove_file(&file).unwrap();
        for dry_run in [true, false] {
            let outcome = storage
                .delete_with_policy_under_root(
                    dir.path(),
                    &file,
                    DeletePolicy::SafeHardlink,
                    dry_run,
                )
                .await
                .unwrap();
            assert!(!outcome.deleted);
            assert_eq!(db.count_inodes().await.unwrap(), u64::from(dry_run));
        }
    }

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

    #[tokio::test]
    async fn safe_hardlink_ignores_index_rows_whose_link_is_gone() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let dl_dir = dir.path().join("downloads");
        let library = dir.path().join("media/movie.mkv");
        fs::create_dir_all(&dl_dir).unwrap();
        let (gone, reused) = (dl_dir.join("gone.mkv"), dl_dir.join("reused.mkv"));
        fs::write(&gone, b"video").unwrap();
        fs::hard_link(&gone, &reused).unwrap();
        storage
            .import_file(&gone, &library, ImportMode::Hardlink, Some("abc123".into()))
            .await
            .unwrap();
        storage.scan_root(&dl_dir, false).await.unwrap();
        assert_eq!(db.count_inodes().await.unwrap(), 3);

        // The client removes one link and replaces the other outside Monarr.
        fs::remove_file(&gone).unwrap();
        fs::remove_file(&reused).unwrap();
        fs::write(&reused, b"another file").unwrap();

        let preview = storage
            .delete_with_policy(&library, DeletePolicy::SafeHardlink, true)
            .await
            .unwrap();
        assert!(preview.reason.contains("eligible"), "{}", preview.reason);
        assert_eq!(db.count_inodes().await.unwrap(), 3);

        let done = storage
            .delete_with_policy(&library, DeletePolicy::SafeHardlink, false)
            .await
            .unwrap();
        assert!(done.deleted, "{}", done.reason);
        assert!(!library.exists() && reused.exists());
        assert_eq!(db.count_inodes().await.unwrap(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn safe_hardlink_keeps_protection_when_a_link_cannot_be_checked() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let file = dir.path().join("movie.mkv");
        fs::write(&file, b"video").unwrap();
        storage.scan_root(dir.path(), false).await.unwrap();
        let mut row = db
            .find_inodes_by_dev_ino(
                file.metadata().unwrap().dev(),
                file.metadata().unwrap().ino(),
            )
            .await
            .unwrap()
            .remove(0);
        // lstat below a regular file fails with ENOTDIR, not NotFound.
        row.path = file.join("unreadable.mkv");
        db.upsert_inode(&row).await.unwrap();

        let kept = storage
            .delete_with_policy(&file, DeletePolicy::SafeHardlink, false)
            .await
            .unwrap();
        assert!(!kept.deleted && file.exists());
        assert_eq!(db.count_inodes().await.unwrap(), 2);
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

    #[cfg(unix)]
    #[test]
    fn racing_hardlink_import_consumes_only_its_staging_name() -> Result<()> {
        let dir = tempdir()?;
        let src = dir.path().join("source");
        let tmp = dir.path().join("staged");
        let dest = dir.path().join("destination");
        fs::write(&src, b"payload")?;
        fs::hard_link(&src, &tmp)?;
        let guard = TempFileGuard::new(tmp.clone());
        fs::hard_link(&src, &dest)?;
        guard.publish_replacing(&dest)?;
        assert!(!tmp.exists());
        assert_eq!(fs::metadata(&src)?.nlink(), 2);
        assert_eq!(fs::metadata(&src)?.ino(), fs::metadata(&dest)?.ino());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[cfg(unix)]
    async fn enrolled_paths_are_off_limits_to_legacy_mutations() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempdir()?;
        let root = dir.path().canonicalize()?;
        let storage = StorageEngine::new(Database::open_in_memory()?);
        let pool = root.join("managed");
        let nested = pool.join("tracker/episode");
        let marker = pool.join(".monarr-storage-pool");
        fs::create_dir_all(nested.parent().unwrap())?;
        fs::write(&nested, b"in use")?;
        fs::write(&marker, b"enrolled")?;
        let outside = root.join("outside");
        let source = root.join("legacy-source");
        fs::write(&source, b"legacy")?;
        let alias = root.join("pool-alias");
        symlink(pool.join("tracker"), &alias)?;
        let alias_file = root.join("alias-file");
        symlink(&nested, &alias_file)?;
        let missing = alias.join("not/yet/created");
        payload::guard_legacy_path(&outside)?;
        assert!(payload::guard_legacy_path(root.join("new/../managed/other")).is_err());
        for path in [&missing, &marker, &alias, &nested, &alias_file] {
            assert_eq!(
                payload::guard_legacy_path(path).unwrap_err().kind(),
                ErrorKind::PermissionDenied
            );
        }
        for (src, dest) in [(&nested, &outside), (&source, &missing)] {
            for mode in [
                ImportMode::Copy,
                ImportMode::HardlinkOrCopy,
                ImportMode::Move,
            ] {
                assert!(storage.import_file(src, dest, mode, None).await.is_err());
            }
            assert!(StorageEngine::move_staged_exclusive(src, dest).is_err());
            assert!(
                StorageEngine::link_file_strict(src, dest, CrossSeedLinkType::HardlinkStrict)
                    .is_err()
            );
            assert!(
                StorageEngine::link_file_strict(src, dest, CrossSeedLinkType::Reflink).is_err()
            );
            let expected = StorageEngine::inspect_file(src)?;
            assert!(StorageEngine::recycle_file(src, dest, &expected, true).is_err());
            assert!(PreparedFile::prepare(
                src,
                dest,
                &expected,
                ImportMode::Copy,
                std::slice::from_ref(&root),
                std::slice::from_ref(&root)
            )
            .is_err());
        }
        assert!(storage
            .delete_with_policy(&nested, DeletePolicy::ForceDelete, false)
            .await
            .is_err());
        assert_eq!(fs::read(&nested)?, b"in use");
        assert_eq!(fs::read(&source)?, b"legacy");
        assert!(!outside.exists());
        assert!(!alias.join("not").exists());
        Ok(())
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn transfer_policy_rejects_independent_files_before_staging_or_creating_parents(
    ) -> Result<()> {
        let dir = tempdir()?;
        let storage = StorageEngine::new(Database::open_in_memory()?);
        let src = dir.path().join("seed");
        let dest = dir.path().join("library/copy");
        fs::write(&src, b"immutable torrent")?;
        let root = [dir.path().to_path_buf()];
        let policy = ImportRootPolicy {
            allowed_source_roots: &root,
            allowed_dest_roots: &root,
            sync_parent_dir: false,
        };
        let hash = Some("test-transfer".to_owned());
        for mode in [ImportMode::Copy, ImportMode::Reflink, ImportMode::Symlink] {
            assert!(matches!(
                storage.import_file(&src, &dest, mode, hash.clone()).await,
                Err(MonarrError::Policy(_))
            ));
            assert!(matches!(
                storage
                    .import_catalog_file(&src, &dest, mode, hash.clone(), Some(policy))
                    .await,
                Err(MonarrError::Policy(_))
            ));
        }
        assert!(StorageEngine::link_file_strict(&src, &dest, CrossSeedLinkType::Reflink).is_err());
        assert!(StorageEngine::link_file_strict_under_roots(
            &src,
            &dest,
            CrossSeedLinkType::Reflink,
            policy
        )
        .is_err());
        assert!(!dest.parent().unwrap().exists());
        let first = dir.path().join("alias");
        storage
            .import_file(&src, &first, ImportMode::HardlinkOrCopy, hash)
            .await?;
        let other = dir.path().join("another");
        fs::hard_link(&first, &other)?;
        assert!(storage
            .import_file(&other, &dest, ImportMode::Copy, None)
            .await
            .is_err());
        assert!(!dest.parent().unwrap().exists());
        assert_eq!(src.metadata()?.nlink(), 3);
        let occupied = dir.path().join("occupied");
        fs::write(&occupied, b"another seed")?;
        assert!(storage
            .import_file(&other, &occupied, ImportMode::Move, None)
            .await
            .is_err());
        assert_eq!(fs::read(&occupied)?, b"another seed");
        assert_eq!(src.metadata()?.nlink(), 3);
        assert_eq!(fs::read_dir(dir.path())?.count(), 4);
        Ok(())
    }

    #[tokio::test]
    async fn repeated_hardlink_import_keeps_only_the_source_and_destination() {
        let dir = tempdir().unwrap();
        let storage = StorageEngine::new(Database::open_in_memory().unwrap());
        let src = dir.path().join("seed.mkv");
        let dest = dir.path().join("library/movie.mkv");
        fs::write(&src, b"seeding-payload").unwrap();
        let original = StorageEngine::inspect_file(&src).unwrap();

        for mode in [
            ImportMode::Hardlink,
            ImportMode::Hardlink,
            ImportMode::HardlinkOrCopy,
            ImportMode::Move,
        ] {
            let outcome = storage
                .import_file(&src, &dest, mode, Some("0123456789abcdef".into()))
                .await
                .unwrap();
            assert!(outcome.hardlinked && !outcome.copied && !outcome.moved);
            assert_eq!(outcome.identity.ino, original.ino);
            assert_eq!(outcome.identity.nlink, 2);
            assert_eq!(StorageEngine::inspect_file(&src).unwrap(), outcome.identity);
            assert_eq!(
                StorageEngine::inspect_file(&dest).unwrap(),
                outcome.identity
            );
            assert_eq!(fs::read_dir(dest.parent().unwrap()).unwrap().count(), 1);
        }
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
        assert!(outcome.hardlinked && !outcome.copied);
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

    #[tokio::test]
    async fn concurrent_import_file_same_target_uses_unique_tmp_without_race() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db);

        let src_dir = dir.path().join("downloads");
        let dest_dir = dir.path().join("media/Movie (2024)");
        fs::create_dir_all(&src_dir).unwrap();
        let dest = dest_dir.join("Movie (2024).mkv");

        let mut sources = Vec::with_capacity(8);
        for idx in 0..8usize {
            let p = src_dir.join(format!("source_{idx}.mkv"));
            let payload = vec![b'A' + idx as u8; 128 * 1024];
            fs::write(&p, &payload).unwrap();
            sources.push((p, payload));
        }

        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let mut handles = Vec::with_capacity(8);
        for (src, _) in &sources {
            let st = storage.clone();
            let src_p = src.clone();
            let dst_p = dest.clone();
            let b = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                b.wait().await;
                st.import_file(&src_p, &dst_p, ImportMode::Copy, None).await
            }));
        }

        for h in handles {
            let res = h.await.unwrap();
            assert!(res.is_ok(), "concurrent import_file failed: {res:?}");
        }

        assert!(dest.exists());
        let final_bytes = fs::read(&dest).unwrap();
        assert!(
            sources.iter().any(|(_, expected)| *expected == final_bytes),
            "destination bytes corrupted by concurrent import race"
        );

        let leftover_tmps: Vec<_> = fs::read_dir(&dest_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("monarr-tmp"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "leftover temp files found: {leftover_tmps:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn import_file_under_roots_blocks_escape_and_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db);

        let src_root = dir.path().join("downloads");
        let dst_root = dir.path().join("library");
        let outside = dir.path().join("outside");
        let prefix_trap_dst = dir.path().join("library_other");
        let prefix_trap_src = dir.path().join("downloads_other");
        fs::create_dir_all(&src_root).unwrap();
        fs::create_dir_all(&dst_root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&prefix_trap_src).unwrap();

        let valid_src = src_root.join("Movie.2024.mkv");
        let valid_payload = b"valid-movie-payload";
        fs::write(&valid_src, valid_payload).unwrap();

        let outside_src = outside.join("secret.txt");
        fs::write(&outside_src, b"top-secret").unwrap();
        let prefix_src = prefix_trap_src.join("trap.mkv");
        fs::write(&prefix_src, b"trap").unwrap();

        let policy = ImportRootPolicy {
            allowed_source_roots: std::slice::from_ref(&src_root),
            allowed_dest_roots: std::slice::from_ref(&dst_root),
            sync_parent_dir: true,
        };

        // 1. Empty root slices must fail closed without creating destination directories.
        let uncreated_dest = dst_root.join("EmptyRootsShouldNotCreate/movie.mkv");
        assert!(storage
            .import_file_under_roots(
                &valid_src,
                &uncreated_dest,
                ImportMode::Copy,
                None,
                ImportRootPolicy {
                    allowed_source_roots: &[],
                    allowed_dest_roots: std::slice::from_ref(&dst_root),
                    sync_parent_dir: false,
                },
            )
            .await
            .is_err());
        assert!(!uncreated_dest.parent().unwrap().exists());

        assert!(storage
            .import_file_under_roots(
                &valid_src,
                &uncreated_dest,
                ImportMode::Copy,
                None,
                ImportRootPolicy {
                    allowed_source_roots: std::slice::from_ref(&src_root),
                    allowed_dest_roots: &[],
                    sync_parent_dir: false,
                },
            )
            .await
            .is_err());
        assert!(!uncreated_dest.parent().unwrap().exists());

        // 2. Source outside roots (including prefix-trap sibling dir) rejected before creating dest.
        let untouched_sub = dst_root.join("ShouldNotExist/movie.mkv");
        assert!(storage
            .import_file_under_roots(&outside_src, &untouched_sub, ImportMode::Copy, None, policy)
            .await
            .is_err());
        assert!(!untouched_sub.parent().unwrap().exists());

        assert!(storage
            .import_file_under_roots(&prefix_src, &untouched_sub, ImportMode::Copy, None, policy)
            .await
            .is_err());
        assert!(!untouched_sub.parent().unwrap().exists());

        // 3. Dest outside roots (including prefix-trap sibling dir) rejected before disk mutation.
        let outside_dst = outside.join("NewDir/evil.mkv");
        assert!(storage
            .import_file_under_roots(&valid_src, &outside_dst, ImportMode::Copy, None, policy)
            .await
            .is_err());
        assert!(!outside_dst.parent().unwrap().exists());

        let prefix_dst = prefix_trap_dst.join("Show/ep.mkv");
        assert!(storage
            .import_file_under_roots(&valid_src, &prefix_dst, ImportMode::Copy, None, policy)
            .await
            .is_err());
        assert!(!prefix_trap_dst.exists());

        // 4. `..` traversal in source or dest (even after missing segments) rejected before touching disk.
        let trav_src = src_root.join("missing/../../outside/secret.txt");
        let err_trav_src = storage
            .import_file_under_roots(&trav_src, &untouched_sub, ImportMode::Copy, None, policy)
            .await
            .unwrap_err();
        assert!(err_trav_src.to_string().contains("symlink escape blocked"));
        assert!(!untouched_sub.parent().unwrap().exists());

        let trav_dst = dst_root.join("NewFolder/../../outside/stolen.mkv");
        let err_trav_dst = storage
            .import_file_under_roots(&valid_src, &trav_dst, ImportMode::Copy, None, policy)
            .await
            .unwrap_err();
        assert!(err_trav_dst.to_string().contains("symlink escape blocked"));
        assert!(!dst_root.join("NewFolder").exists());
        assert!(!outside.join("stolen.mkv").exists());

        // 5. Symlinked directory inside dest root pointing outside must be blocked.
        let sym_dst_dir = dst_root.join("EvilLinkDir");
        symlink(&outside, &sym_dst_dir).unwrap();
        let err_sym_dst = storage
            .import_file_under_roots(
                &valid_src,
                &sym_dst_dir.join("Nested/escaped.mkv"),
                ImportMode::Copy,
                None,
                policy,
            )
            .await
            .unwrap_err();
        assert!(err_sym_dst.to_string().contains("symlink escape blocked"));
        assert!(!outside.join("Nested").exists());

        // 6. Live, broken, and internal symlinks inside source root must be blocked.
        let live_sym_src = src_root.join("live_secret.mkv");
        let broken_sym_src = src_root.join("broken_secret.mkv");
        let internal_sym_dir = src_root.join("alias_dir");
        let real_src_sub = src_root.join("real_sub");
        fs::create_dir_all(&real_src_sub).unwrap();
        fs::write(real_src_sub.join("inner.mkv"), b"inner").unwrap();
        symlink(&outside_src, &live_sym_src).unwrap();
        symlink(outside.join("does_not_exist.mkv"), &broken_sym_src).unwrap();
        symlink(&real_src_sub, &internal_sym_dir).unwrap();

        for bad_src in [
            live_sym_src,
            broken_sym_src,
            internal_sym_dir.join("inner.mkv"),
        ] {
            let err = storage
                .import_file_under_roots(&bad_src, &untouched_sub, ImportMode::Copy, None, policy)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("symlink escape blocked"),
                "expected symlink escape error for '{}', got: {err}",
                bad_src.display()
            );
            assert!(!untouched_sub.parent().unwrap().exists());
        }

        // 7. Missing regular source inside root returns NotFound without creating dest dir.
        let err_missing = storage
            .import_file_under_roots(
                &src_root.join("missing.mkv"),
                &untouched_sub,
                ImportMode::Copy,
                None,
                policy,
            )
            .await
            .unwrap_err();
        assert!(matches!(err_missing, MonarrError::NotFound(_)));
        assert!(!untouched_sub.parent().unwrap().exists());

        // 8. Valid confined import creates missing nested dirs and succeeds with zero temp leftovers.
        let valid_dst = dst_root.join("Movie (2024)/Movie (2024).mkv");
        let outcome = storage
            .import_file_under_roots(&valid_src, &valid_dst, ImportMode::Copy, None, policy)
            .await
            .unwrap();
        assert!(outcome.copied);
        assert_eq!(fs::read(&valid_dst).unwrap(), valid_payload);
        let leftovers: Vec<_> = fs::read_dir(valid_dst.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("monarr-tmp"))
            .collect();
        assert!(leftovers.is_empty());

        // Also exercise Move under roots without transfer hash.
        let move_src = src_root.join("MoveMe.mkv");
        let move_dst = dst_root.join("Moved (2024)/Moved (2024).mkv");
        fs::write(&move_src, b"move-bytes").unwrap();
        let moved = storage
            .import_file_under_roots(&move_src, &move_dst, ImportMode::Move, None, policy)
            .await
            .unwrap();
        assert!(moved.moved);
        assert!(!move_src.exists());
        assert_eq!(fs::read(&move_dst).unwrap(), b"move-bytes");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_with_policy_under_root_rechecks_nlink_and_blocks_fd_swap() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db);

        let save_root = dir.path().join("downloads");
        let outside = dir.path().join("outside");
        let sub_dir = save_root.join("ReleaseOne");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let outside_secret = outside.join("secret.mkv");
        fs::write(&outside_secret, b"must-not-touch").unwrap();

        // 1. Concurrent hardlink added after initial openat/statat must abort SafeHardlink unlink.
        let target = sub_dir.join("movie.mkv");
        fs::write(&target, b"original-payload").unwrap();
        let entry = monarr_db::MediaFileEntry::discovered(
            "recording",
            target.clone(),
            &fs::metadata(&target).unwrap(),
        );
        let old = sub_dir.join("old.mkv");
        fs::rename(&target, &old).unwrap();
        fs::write(&target, b"competing-writer").unwrap();
        assert!(storage
            .delete_catalog_file_under_root(&save_root, &entry, DeletePolicy::ForceDelete, false)
            .await
            .is_err());
        assert_eq!(fs::read(&target).unwrap(), b"competing-writer");
        fs::rename(&old, &target).unwrap();
        let (parent_dirfd, leaf, id) =
            StorageEngine::open_parent_dirfd_under_root(&save_root, &target)
                .unwrap()
                .expect("target must open");
        assert_eq!(id.nlink, 1);

        let race_link = outside.join("concurrent_hardlink.mkv");
        fs::hard_link(&target, &race_link).unwrap();

        let aborted_nlink = storage
            .unlink_verified(
                DeleteTarget::Unix { parent_dirfd, leaf },
                &target,
                &id,
                DeletePolicy::SafeHardlink,
            )
            .await
            .unwrap();
        assert!(!aborted_nlink.deleted);
        assert_eq!(aborted_nlink.nlink_before, 2);
        assert!(
            aborted_nlink
                .reason
                .contains("concurrent link/inode change detected"),
            "unexpected abort reason: {}",
            aborted_nlink.reason
        );
        assert!(target.exists());
        fs::remove_file(&race_link).unwrap();

        // 2. Concurrent inode replacement at the same path must abort unlink.
        let (parent_dirfd, leaf, id) =
            StorageEngine::open_parent_dirfd_under_root(&save_root, &target)
                .unwrap()
                .expect("target must open");
        fs::remove_file(&target).unwrap();
        fs::write(&target, b"replacement-different-inode").unwrap();

        let aborted_ino = storage
            .unlink_verified(
                DeleteTarget::Unix { parent_dirfd, leaf },
                &target,
                &id,
                DeletePolicy::ForceDelete,
            )
            .await
            .unwrap();
        assert!(!aborted_ino.deleted);
        assert!(aborted_ino
            .reason
            .contains("concurrent link/inode change detected"));
        assert_eq!(fs::read(&target).unwrap(), b"replacement-different-inode");

        // 3. Concurrent leaf symlink swap must fail closed without touching outside target.
        let (parent_dirfd, leaf, id) =
            StorageEngine::open_parent_dirfd_under_root(&save_root, &target)
                .unwrap()
                .expect("target must open");
        fs::remove_file(&target).unwrap();
        symlink(&outside_secret, &target).unwrap();

        let err_leaf_swap = storage
            .unlink_verified(
                DeleteTarget::Unix { parent_dirfd, leaf },
                &target,
                &id,
                DeletePolicy::ForceDelete,
            )
            .await
            .unwrap_err();
        assert!(err_leaf_swap.to_string().contains("symlink escape blocked"));
        assert_eq!(fs::read(&outside_secret).unwrap(), b"must-not-touch");
        fs::remove_file(&target).unwrap();

        // 4. Directory symlink swap between open and unlink stays pinned to original dirfd,
        //    never traversing the attacker's newly swapped symlink pointing outside save_root.
        let swap_dir = save_root.join("SwapDir");
        let moved_dir = save_root.join("MovedDir");
        let outside_swap_dir = outside.join("victim_dir");
        fs::create_dir_all(&swap_dir).unwrap();
        fs::create_dir_all(&outside_swap_dir).unwrap();
        let swap_target = swap_dir.join("ep.mkv");
        let outside_victim = outside_swap_dir.join("ep.mkv");
        fs::write(&swap_target, b"legit-to-delete").unwrap();
        fs::write(&outside_victim, b"precious-outside-data").unwrap();

        let (parent_dirfd, leaf, id) =
            StorageEngine::open_parent_dirfd_under_root(&save_root, &swap_target)
                .unwrap()
                .expect("swap_target must open");
        fs::rename(&swap_dir, &moved_dir).unwrap();
        symlink(&outside_swap_dir, &swap_dir).unwrap();

        let pinned_res = storage
            .unlink_verified(
                DeleteTarget::Unix { parent_dirfd, leaf },
                &swap_target,
                &id,
                DeletePolicy::ForceDelete,
            )
            .await
            .unwrap();
        assert!(pinned_res.deleted);
        assert!(!moved_dir.join("ep.mkv").exists());
        assert_eq!(fs::read(&outside_victim).unwrap(), b"precious-outside-data");

        // 5. Unscoped delete_with_policy also uses dirfd + statat recheck and aborts on nlink race.
        let unscoped = sub_dir.join("unscoped.mkv");
        fs::write(&unscoped, b"unscoped-bytes").unwrap();
        let (parent_dirfd, leaf, id) = StorageEngine::open_parent_dirfd_unscoped(&unscoped)
            .unwrap()
            .expect("unscoped must open");
        let unscoped_link = outside.join("unscoped_link.mkv");
        fs::hard_link(&unscoped, &unscoped_link).unwrap();

        let unscoped_abort = storage
            .unlink_verified(
                DeleteTarget::Unix { parent_dirfd, leaf },
                &unscoped,
                &id,
                DeletePolicy::SafeHardlink,
            )
            .await
            .unwrap();
        assert!(!unscoped_abort.deleted);
        assert_eq!(unscoped_abort.nlink_before, 2);
        assert!(unscoped.exists());
    }

    #[test]
    fn copy_disk_headroom_precheck_rejects_insufficient_free_space() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("movie.mkv");

        assert!(StorageEngine::check_copy_disk_headroom(0, 1024, 0, &target).is_ok());
        assert!(StorageEngine::check_copy_disk_headroom(1024, 2048, 1024, &target).is_ok());
        assert!(StorageEngine::check_copy_disk_headroom(0, 0, 4096, &target).is_ok());

        let err = StorageEngine::check_copy_disk_headroom(512, 2048, 1024, &target).unwrap_err();
        assert!(
            err.to_string().contains("insufficient disk space"),
            "unexpected headroom error: {err}"
        );

        #[cfg(unix)]
        {
            let real_err = StorageEngine::ensure_copy_disk_headroom(&target, u64::MAX).unwrap_err();
            assert!(real_err.to_string().contains("insufficient disk space"));
            assert!(!target.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn remove_empty_directory_under_root_enforces_confinement_and_emptiness() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let root = dir.path().join("library");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();

        // 1. Empty vs nonempty (including nested empty dir) and absent.
        let parent = root.join("Show");
        let empty_child = parent.join("Season 01");
        fs::create_dir_all(&empty_child).unwrap();
        assert!(!StorageEngine::remove_empty_directory_under_root(&root, &parent).unwrap());
        assert!(parent.exists());

        assert!(StorageEngine::remove_empty_directory_under_root(&root, &empty_child).unwrap());
        assert!(!empty_child.exists());
        assert!(parent.exists());

        assert!(!StorageEngine::remove_empty_directory_under_root(&root, &empty_child).unwrap());

        let nonempty_file_dir = root.join("Movie");
        let keep_file = nonempty_file_dir.join("movie.mkv");
        fs::create_dir_all(&nonempty_file_dir).unwrap();
        fs::write(&keep_file, b"video").unwrap();
        assert!(
            !StorageEngine::remove_empty_directory_under_root(&root, &nonempty_file_dir).unwrap()
        );
        assert!(keep_file.exists());

        // Never remove regular files.
        assert!(StorageEngine::remove_empty_directory_under_root(&root, &keep_file).is_err());
        assert!(keep_file.exists());

        // 2. Outside symlink (nested and root).
        let outside_empty = outside.join("empty_victim");
        fs::create_dir_all(&outside_empty).unwrap();

        let sym_nested_parent = root.join("sym_parent");
        symlink(&outside, &sym_nested_parent).unwrap();
        assert!(StorageEngine::remove_empty_directory_under_root(
            &root,
            &sym_nested_parent.join("empty_victim")
        )
        .is_err());
        assert!(outside_empty.exists());

        let sym_leaf = root.join("sym_leaf");
        symlink(&outside_empty, &sym_leaf).unwrap();
        assert!(StorageEngine::remove_empty_directory_under_root(&root, &sym_leaf).is_err());
        assert!(sym_leaf.symlink_metadata().is_ok());
        assert!(outside_empty.exists());

        let sym_root = dir.path().join("sym_root");
        symlink(&outside, &sym_root).unwrap();
        assert!(StorageEngine::remove_empty_directory_under_root(
            &sym_root,
            &sym_root.join("empty_victim")
        )
        .is_err());
        assert!(outside_empty.exists());

        // 3. Traversal and same-root rejection.
        assert!(StorageEngine::remove_empty_directory_under_root(
            &root,
            &root.join("missing/../../outside/empty_victim")
        )
        .is_err());
        assert!(outside_empty.exists());

        assert!(StorageEngine::remove_empty_directory_under_root(&root, &root).is_err());
        assert!(root.exists());
    }

    #[tokio::test]
    async fn scan_roots_rejects_restricted_parent_child_and_mixed_without_partial_scan() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());

        let normal_root = dir.path().join("library");
        let normal_file = normal_root.join("Movie (2024)/Movie (2024).mkv");
        fs::create_dir_all(normal_file.parent().unwrap()).unwrap();
        fs::write(&normal_file, b"normal-video").unwrap();

        // Near-matching normal sibling of "adult" and of DB-restricted "secret".
        let adult_sibling_root = dir.path().join("adult_safe");
        let adult_sibling_file = adult_sibling_root.join("Safe.mkv");
        fs::create_dir_all(&adult_sibling_root).unwrap();
        fs::write(&adult_sibling_file, b"safe-video").unwrap();

        let secret_root = dir.path().join("vault/secret");
        let secret_child = secret_root.join("nested");
        let secret_file = dir.path().join("other_parent/private_file.mkv");
        fs::create_dir_all(&secret_child).unwrap();
        fs::create_dir_all(secret_file.parent().unwrap()).unwrap();
        fs::write(secret_child.join("hidden.mkv"), b"hidden").unwrap();
        fs::write(&secret_file, b"hidden-file").unwrap();

        let secret_sibling = dir.path().join("vault/secret_sibling");
        fs::create_dir_all(&secret_sibling).unwrap();
        fs::write(secret_sibling.join("ok.mkv"), b"sibling-ok").unwrap();

        let secret_root_str = secret_root.to_string_lossy().into_owned();
        let secret_file_str = secret_file.to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('restricted-1', 'adult', 'Hidden', ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [secret_root_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, imported_at)
                 VALUES ('restricted-file-1', 'restricted-1', ?1, 11, '2026-01-01T00:00:00Z')",
                [secret_file_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        // 1. Lexical restricted paths (including nonexistent and mixed with normal_root) fail closed with no partial scan.
        for bad_lexical in [
            dir.path().join("Adult"),
            dir.path().join("sub/XXX/missing"),
            dir.path().join("Whisparr"),
        ] {
            let err = storage
                .scan_roots(&[normal_root.clone(), bad_lexical], false)
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
            let msg = err.to_string().to_ascii_lowercase();
            assert!(!msg.contains("adult") && !msg.contains("xxx") && !msg.contains("whisparr"));
            assert_eq!(db.count_inodes().await.unwrap(), 0);
        }

        // 2. DB-restricted equal, child (existing & missing ancestor), and containing parent roots fail closed.
        for bad_db in [
            secret_root.clone(),
            secret_child.clone(),
            secret_root.join("missing_descendant"),
            dir.path().join("vault"),
            secret_file.parent().unwrap().to_path_buf(),
            secret_file.clone(),
        ] {
            let err = storage
                .scan_roots(&[normal_root.clone(), bad_db], false)
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
            assert_eq!(db.count_inodes().await.unwrap(), 0);
        }

        // 3. Near-matching normal siblings are allowed and scanned normally.
        let report = storage
            .scan_roots(&[adult_sibling_root, secret_sibling], false)
            .await
            .unwrap();
        assert_eq!(report.files_indexed, 2);
        assert_eq!(report.skipped_entries, 0);

        // 4. OS user-home ancestor matching restricted component (e.g. /home/adult/media/movies
        //    or equivalent macOS user-home media root) is allowed as a root while <root>/xxx
        //    and explicit restricted subdirs remain blocked.
        let os_home_root = PathBuf::from(["/", "Users", "/", "adult", "/media/movies"].concat());
        let (filtered_roots, _) =
            validate_and_filter_scan_roots(vec![os_home_root.clone()], Vec::new())
                .expect("OS user-home media root must not be rejected as a restricted root");
        assert!(filtered_roots.len() <= 1);
        let os_home_public = os_home_root.join("Inception (2010)/Inception.mkv");
        assert!(
            validate_paths_against_restricted_gates(&[os_home_public], Vec::new()).is_ok(),
            "public file under OS user-home media root must be allowed"
        );
        for blocked_under_home in [
            os_home_root.join("xxx"),
            os_home_root.join("xxx/secret.mkv"),
            os_home_root.join("adult"),
            os_home_root.join("whisparr"),
            PathBuf::from(["/", "Users", "/", "adult", "/adult/movies"].concat()),
            PathBuf::from("/home/adult/adult/movies"),
        ] {
            let err = storage
                .scan_roots(std::slice::from_ref(&blocked_under_home), false)
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy rejection for {}",
                blocked_under_home.display()
            );
            let public_err = storage
                .ensure_public_paths(&[blocked_under_home.as_path()])
                .await
                .unwrap_err();
            assert!(matches!(public_err, MonarrError::Policy(_)));
        }
    }

    #[tokio::test]
    async fn scan_roots_skips_restricted_walk_components_without_counting_skipped() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db);

        let lib = dir.path().join("library");
        let ok_file = lib.join("Show (2024)/Season 01/Show.S01E01.mkv");
        let ok_sibling = lib.join("adult_safe/Safe.mkv");
        let hidden_dir_file = lib.join("Adult/secret.mkv");
        let hidden_nested_file = lib.join("Movies/xxx/secret2.mkv");
        let hidden_leaf_file = lib.join("Whisparr");
        let nas_trash = lib.join(".RecycleBin/trashed.mkv");

        for p in [
            &ok_file,
            &ok_sibling,
            &hidden_dir_file,
            &hidden_nested_file,
            &hidden_leaf_file,
            &nas_trash,
        ] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"data").unwrap();
        }

        let report = storage.scan_roots(&[lib], false).await.unwrap();
        assert_eq!(report.files_indexed, 2);
        assert_eq!(report.skipped_entries, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scan_roots_blocks_symlink_aliases_and_does_not_follow_symlinks_during_walk() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());

        let lexical_target = dir.path().join("storage/adult");
        let db_target = dir.path().join("storage/private_vault");
        let normal_root = dir.path().join("library");
        fs::create_dir_all(&lexical_target).unwrap();
        fs::create_dir_all(&db_target).unwrap();
        fs::create_dir_all(&normal_root).unwrap();

        fs::write(lexical_target.join("a.mkv"), b"hidden-a").unwrap();
        fs::write(db_target.join("b.mkv"), b"hidden-b").unwrap();
        fs::write(normal_root.join("normal.mkv"), b"visible").unwrap();

        let db_target_str = db_target.to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('restricted-sym', 'adult', 'Vault', ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [db_target_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let alias_to_lexical = dir.path().join("alias_lexical");
        let alias_to_db = dir.path().join("alias_db");
        symlink(&lexical_target, &alias_to_lexical).unwrap();
        symlink(&db_target, &alias_to_db).unwrap();

        for bad_alias in [
            alias_to_lexical.clone(),
            alias_to_db.clone(),
            alias_to_db.join("missing_child"),
        ] {
            let err = storage
                .scan_roots(&[normal_root.clone(), bad_alias], false)
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
            assert_eq!(db.count_inodes().await.unwrap(), 0);
        }

        // Symlink inside normal_root pointing to restricted dir/file must not be followed during walk.
        symlink(&db_target, normal_root.join("innocent_dir_link")).unwrap();
        symlink(
            lexical_target.join("a.mkv"),
            normal_root.join("innocent_file_link.mkv"),
        )
        .unwrap();

        let report = storage.scan_roots(&[normal_root], false).await.unwrap();
        assert_eq!(report.files_indexed, 1);
        assert_eq!(report.skipped_entries, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scan_roots_blocks_symlinked_ancestors_and_hardlinks_while_preserving_visible_siblings()
    {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());

        let real_vault = dir.path().join("real_vault");
        let vault2 = dir.path().join("vault2");
        let visible_sibling = real_vault.join("visible_sibling");
        let outside = dir.path().join("outside");
        let library = dir.path().join("library");
        fs::create_dir_all(&visible_sibling).unwrap();
        fs::create_dir_all(&vault2).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&library).unwrap();

        let link_vault = dir.path().join("link_vault");
        symlink(&real_vault, &link_vault).unwrap();

        let sym_out = real_vault.join("sym_out");
        symlink(&outside, &sym_out).unwrap();

        let restricted_via_symlinked_ancestors = link_vault.join("sym_out/secret_dir");
        let escaped_file = outside.join("secret_dir/escaped.mkv");
        fs::create_dir_all(escaped_file.parent().unwrap()).unwrap();
        fs::write(&escaped_file, b"hidden-escaped").unwrap();

        let restricted_file = vault2.join("restricted_file.mkv");
        fs::write(&restricted_file, b"hidden-hardlink").unwrap();
        let visible_hardlink = library.join("hardlinked_secret.mkv");
        fs::hard_link(&restricted_file, &visible_hardlink).unwrap();

        let visible_normal = library.join("normal_movie.mkv");
        fs::write(&visible_normal, b"visible-movie").unwrap();
        let sibling_file = visible_sibling.join("sibling.mkv");
        fs::write(&sibling_file, b"visible-sibling").unwrap();

        let restricted_dir_str = restricted_via_symlinked_ancestors
            .to_string_lossy()
            .into_owned();
        let restricted_file_str = restricted_file.to_string_lossy().into_owned();
        let vault2_str = vault2.to_string_lossy().into_owned();
        let nested_ok_str = vault2.join("nested_ok.mkv").to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('restricted-anc', 'adult', 'Vault', ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [restricted_dir_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('restricted-parent', 'adult', 'Vault2', ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [vault2_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, imported_at)
                 VALUES ('restricted-f1', 'restricted-parent', ?1, 15, '2026-01-01T00:00:00Z')",
                [restricted_file_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, imported_at)
                 VALUES ('restricted-f2', 'restricted-parent', ?1, 10, '2026-01-01T00:00:00Z')",
                [nested_ok_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        // 1. Parent via symlinked ancestor, symlinked ancestor itself, resolved target, and hardlink root all fail closed.
        for bad_root in [
            real_vault.clone(),
            link_vault.clone(),
            outside.clone(),
            vault2.clone(),
            visible_hardlink.clone(),
        ] {
            let err = storage
                .scan_roots(&[library.clone(), bad_root], false)
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
            let msg = err.to_string().to_ascii_lowercase();
            assert!(
                !msg.contains("real_vault") && !msg.contains("outside") && !msg.contains("vault2")
            );
            assert_eq!(db.count_inodes().await.unwrap(), 0);
        }

        // 2. Visible library skips the hardlink to a restricted file without counting skipped_entries,
        //    and visible sibling of sym_out remains scannable.
        let report = storage
            .scan_roots(&[library, visible_sibling], false)
            .await
            .unwrap();
        assert_eq!(report.files_indexed, 2);
        assert_eq!(report.skipped_entries, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restricted_path_mutations_block_translated_hardlink_and_symlink_ancestor_preserving_siblings(
    ) {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());

        let public_dl = dir.path().join("downloads/public");
        let public_lib = dir.path().join("library/public");
        let real_vault = dir.path().join("real_vault");
        let visible_sibling = real_vault.join("visible_sibling");
        let outside = dir.path().join("outside");
        let vault2 = dir.path().join("vault2");
        let translated_real = dir.path().join("translated_real");
        let translated_secret = translated_real.join("secret_show");
        fs::create_dir_all(&public_dl).unwrap();
        fs::create_dir_all(&public_lib).unwrap();
        fs::create_dir_all(&visible_sibling).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&vault2).unwrap();
        fs::create_dir_all(&translated_secret).unwrap();

        let link_vault = dir.path().join("link_vault");
        symlink(&real_vault, &link_vault).unwrap();
        let sym_out = real_vault.join("sym_out");
        symlink(&outside, &sym_out).unwrap();
        let translated_alias = dir.path().join("translated_alias");
        symlink(&translated_real, &translated_alias).unwrap();

        let outside_secret_dir = outside.join("secret_dir");
        fs::create_dir_all(&outside_secret_dir).unwrap();
        let outside_existing = outside_secret_dir.join("existing.mkv");
        fs::write(&outside_existing, b"secret-existing").unwrap();

        let restricted_file = vault2.join("restricted_file.mkv");
        fs::write(&restricted_file, b"secret-hardlink").unwrap();
        let hardlink_alias = public_dl.join("hardlinked_secret.mkv");
        fs::hard_link(&restricted_file, &hardlink_alias).unwrap();

        let translated_existing = translated_secret.join("ep.mkv");
        fs::write(&translated_existing, b"secret-translated").unwrap();

        let public_src = public_dl.join("public_movie.mkv");
        fs::write(&public_src, b"public-payload").unwrap();
        let sibling_src = visible_sibling.join("sib_src.mkv");
        fs::write(&sibling_src, b"sibling-payload").unwrap();

        let anc_str = link_vault
            .join("sym_out/secret_dir")
            .to_string_lossy()
            .into_owned();
        let vault2_str = vault2.to_string_lossy().into_owned();
        let rf_str = restricted_file.to_string_lossy().into_owned();
        let trans_alias_str = translated_alias
            .join("secret_show")
            .to_string_lossy()
            .into_owned();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('restricted-anc', 'adult', 'Vault', ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [anc_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('restricted-v2', 'adult', 'Vault2', ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [vault2_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, imported_at)
                 VALUES ('restricted-f1', 'restricted-v2', ?1, 15, '2026-01-01T00:00:00Z')",
                [rf_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('restricted-trans', 'adult', 'Trans', ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [trans_alias_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        // A public name alone is insufficient when a broker will link an
        // already-restricted inode. Verify before exposing even a temporary name.
        let absent = public_lib.join("uncreated.mkv");
        let source = StorageEngine::inspect_file(&restricted_file).unwrap();
        storage.ensure_public_paths(&[&absent]).await.unwrap();
        assert!(storage
            .ensure_public_mapping(&[&absent], Some((source.dev, source.ino)))
            .await
            .is_err());
        assert!(!absent.exists());

        // 1. Translated path blocked (canonical and alias, including uncreated destinations).
        let uncreated_trans = translated_secret.join("new_dir/ep.mkv");
        let uncreated_trans_alias = translated_alias.join("secret_show/new_alias_dir/ep.mkv");
        for bad in [
            translated_existing.as_path(),
            uncreated_trans.as_path(),
            uncreated_trans_alias.as_path(),
        ] {
            let err = storage.ensure_public_paths(&[bad]).await.unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
            let msg = err.to_string().to_ascii_lowercase();
            assert!(!msg.contains("translated") && !msg.contains("secret_show"));
        }
        assert!(matches!(
            storage
                .import_file(&public_src, &uncreated_trans, ImportMode::Copy, None)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(!uncreated_trans.parent().unwrap().exists());
        assert!(matches!(
            storage
                .import_catalog_file(
                    &translated_existing,
                    &public_lib.join("from_trans.mkv"),
                    ImportMode::Copy,
                    None,
                    None,
                )
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(!public_lib.join("from_trans.mkv").exists());
        assert!(matches!(
            storage
                .delete_with_policy(&translated_existing, DeletePolicy::ForceDelete, false)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(translated_existing.exists());

        // 2. Hardlink alias blocked across import, catalog import, and delete.
        assert!(matches!(
            storage
                .ensure_public_paths(&[hardlink_alias.as_path()])
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            storage
                .import_file(
                    &hardlink_alias,
                    &public_lib.join("from_hl.mkv"),
                    ImportMode::Copy,
                    None,
                )
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(!public_lib.join("from_hl.mkv").exists());
        assert!(matches!(
            storage
                .import_catalog_file(
                    &hardlink_alias,
                    &public_lib.join("from_hl_cat.mkv"),
                    ImportMode::Copy,
                    None,
                    None,
                )
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(!public_lib.join("from_hl_cat.mkv").exists());
        assert!(matches!(
            storage
                .delete_with_policy(&hardlink_alias, DeletePolicy::ForceDelete, false)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(hardlink_alias.exists());

        // 3. Symlink ancestor and resolved target blocked without creating uncreated dest dirs.
        let uncreated_anc_dest = outside_secret_dir.join("new_sub/uncreated.mkv");
        for bad in [
            real_vault.as_path(),
            link_vault.as_path(),
            outside.as_path(),
            uncreated_anc_dest.as_path(),
            link_vault.join("sym_out/secret_dir/existing.mkv").as_path(),
        ] {
            let err = storage.ensure_public_paths(&[bad]).await.unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
            let msg = err.to_string().to_ascii_lowercase();
            assert!(
                !msg.contains("real_vault")
                    && !msg.contains("outside")
                    && !msg.contains("secret_dir")
            );
        }
        assert!(matches!(
            storage
                .import_file(&public_src, &uncreated_anc_dest, ImportMode::Copy, None)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(!uncreated_anc_dest.parent().unwrap().exists());
        assert!(matches!(
            storage
                .delete_with_policy(&outside_existing, DeletePolicy::ForceDelete, false)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(outside_existing.exists());

        // 4. Visible siblings remain untouched even under broad allowed roots / save_root.
        let broad_roots = vec![dir.path().to_path_buf()];
        let broad_policy = ImportRootPolicy {
            allowed_source_roots: &broad_roots,
            allowed_dest_roots: &broad_roots,
            sync_parent_dir: false,
        };
        let sib_dst = visible_sibling.join("imported/sib_dst.mkv");
        let sib_outcome = storage
            .import_file_under_roots(&sibling_src, &sib_dst, ImportMode::Copy, None, broad_policy)
            .await
            .unwrap();
        assert!(sib_outcome.copied);
        assert!(sib_dst.exists());

        let pub_cat_dst = public_lib.join("public_cat.mkv");
        storage
            .import_catalog_file(
                &public_src,
                &pub_cat_dst,
                ImportMode::Copy,
                None,
                Some(broad_policy),
            )
            .await
            .unwrap();
        assert!(pub_cat_dst.exists());

        let del_sib = storage
            .delete_with_policy_under_root(dir.path(), &sib_dst, DeletePolicy::ForceDelete, false)
            .await
            .unwrap();
        assert!(del_sib.deleted);
        assert!(!sib_dst.exists());

        let cat_entry = monarr_db::MediaFileEntry::discovered(
            "public-item",
            pub_cat_dst.clone(),
            &fs::metadata(&pub_cat_dst).unwrap(),
        );
        let del_cat = storage
            .delete_catalog_file_under_root(
                dir.path(),
                &cat_entry,
                DeletePolicy::ForceDelete,
                false,
            )
            .await
            .unwrap();
        assert!(del_cat.deleted);
        assert!(!pub_cat_dst.exists());
    }

    #[tokio::test]
    async fn restricted_path_mutations_handle_disabled_visible_and_access_revoked() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());

        let src = dir.path().join("downloads/ep.mkv");
        let vault = dir.path().join("vault_item");
        let dst = vault.join("Season 01/ep.mkv");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, b"episode-bytes").unwrap();

        // 1. Disabled / non-restricted catalog item keeps paths visible and mutable.
        let vault_str = vault.to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('item-1', 'movie', 'Visible', ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [vault_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        storage
            .ensure_public_paths(&[src.as_path(), dst.as_path()])
            .await
            .unwrap();
        let imported = storage
            .import_file(&src, &dst, ImportMode::Copy, None)
            .await
            .unwrap();
        assert!(imported.copied);
        assert!(dst.exists());

        // 2. Access revoked (catalog item becomes restricted): all mutations fail closed before any effect.
        let dst_str = dst.to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'adult' WHERE id = 'item-1'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, imported_at)
                 VALUES ('mf-1', 'item-1', ?1, 13, '2026-01-01T00:00:00Z')",
                [dst_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        assert!(matches!(
            storage.ensure_public_paths(&[dst.as_path()]).await,
            Err(MonarrError::Policy(_))
        ));
        let revoked_uncreated = vault.join("Season 02/new.mkv");
        assert!(matches!(
            storage
                .import_file(&src, &revoked_uncreated, ImportMode::Copy, None)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(!revoked_uncreated.parent().unwrap().exists());

        let cat_out = dir.path().join("library/out.mkv");
        assert!(matches!(
            storage
                .import_catalog_file(&dst, &cat_out, ImportMode::Copy, None, None)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(!cat_out.exists());

        assert!(matches!(
            storage
                .delete_with_policy(&dst, DeletePolicy::ForceDelete, false)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(dst.exists());

        // Lexical restricted path is always rejected even for uncreated destinations.
        let lexical_bad = dir.path().join("Adult/new.mkv");
        assert!(matches!(
            storage
                .import_file(&src, &lexical_bad, ImportMode::Copy, None)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(!lexical_bad.parent().unwrap().exists());
    }

    #[tokio::test]
    async fn usenet_recovery_requires_native_owner_generation_and_verified_manifest() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());

        let dl_dir = root.join("downloads/release");
        let lib_dir = root.join("library/Movie (2026)");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&lib_dir).unwrap();

        let src = dl_dir.join("movie.mkv");
        let dest = lib_dir.join("Movie (2026).mkv");
        let payload = b"usenet-recovery-payload";
        fs::write(&src, payload).unwrap();
        fs::write(&dest, payload).unwrap();

        let meta = fs::symlink_metadata(&src).unwrap();
        #[cfg(unix)]
        let (device, inode) = (meta.dev(), meta.ino());
        #[cfg(not(unix))]
        let (device, inode) = (0u64, 0u64);
        let modified_ns = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        let json_escape = |p: &Path| {
            p.to_string_lossy()
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
        };
        let make_manifest = |hash: &str,
                             instance_id: &str,
                             added_at: &str,
                             save_path: &Path,
                             file_path: &Path| {
            format!(
                r#"{{"info":{{"id":"{hash}","info_hash":"{hash}","name":"Movie","backend":"usenet","instance_id":"{instance_id}","state":"completed","is_private":false,"tracker_domain":null,"tracker_status":null,"category":null,"tags":[],"save_path":"{save}","total_bytes":{size},"downloaded_bytes":{size},"uploaded_bytes":0,"download_rate_bps":0,"upload_rate_bps":0,"progress":1.0,"ratio":0.0,"seed_time_secs":0,"added_at":"{added_at}","completed_at":null,"files":[{{"path":"{file}","size_bytes":{size},"progress":1.0}}]}},"stamps":[{{"device":{device},"inode":{inode},"modified_ns":{modified_ns}}}],"mount":null}}"#,
                save = json_escape(save_path),
                file = json_escape(file_path),
                size = payload.len(),
            )
        };

        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('item-usenet', 'movie', 'Movie', '/library', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        // 1. Non-native queue (retired external SABnzbd) fails closed before touching remote paths
        //    and leaves the historical usenet_jobs row intact.
        let nonnative_hash = "deadbeef00000001";
        let unmounted_save = root.join("unmounted_remote/sab");
        let unmounted_file = unmounted_save.join("missing.mkv");
        let nonnative_manifest = make_manifest(
            nonnative_hash,
            "sabnzbd-1",
            "2026-01-01T00:00:00Z",
            &unmounted_save,
            &unmounted_file,
        );
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO transfer_bindings (id, catalog_item_id, node_ids_json, info_hash, release_title, state, blocklisted, created_at, updated_at)
                 VALUES ('nzb-nonnative', 'item-usenet', '[\"n1\"]', ?1, 'Movie', 'ready_to_import', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [nonnative_hash],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO usenet_jobs (info_hash, instance_id, checkpoint, generation, manifest, removed, updated_at)
                 VALUES (?1, 'sabnzbd-1', '{}', '2026-01-01T00:00:00Z', ?2, 0, '2026-01-01T00:00:00Z')",
                monarr_db::rusqlite::params![nonnative_hash, nonnative_manifest],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let err = storage
            .import_file(
                &unmounted_file,
                &dest,
                ImportMode::HardlinkOrCopy,
                Some(nonnative_hash.to_string()),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(
            db.usenet_job_instance(nonnative_hash)
                .await
                .unwrap()
                .as_deref(),
            Some("sabnzbd-1")
        );

        // 2. Native job with stale generation, removed=1, or mismatched manifest hash fails closed.
        let native_hash = "deadbeef00000002";
        let gen_cur = "2026-01-02T00:00:00Z";
        let gen_old = "2026-01-01T00:00:00Z";
        let stale_manifest = make_manifest(native_hash, "usenet", gen_old, &dl_dir, &src);
        let wrong_hash_manifest =
            make_manifest("deadbeef00000099", "usenet", gen_cur, &dl_dir, &src);
        let valid_manifest = make_manifest(native_hash, "usenet", gen_cur, &dl_dir, &src);

        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO transfer_bindings (id, catalog_item_id, node_ids_json, info_hash, release_title, state, blocklisted, created_at, updated_at)
                 VALUES ('nzb-native', 'item-usenet', '[\"n1\"]', ?1, 'Movie', 'ready_to_import', 0, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z')",
                [native_hash],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO usenet_jobs (info_hash, instance_id, checkpoint, generation, manifest, removed, updated_at)
                 VALUES (?1, 'usenet', '{}', ?2, ?3, 0, '2026-01-02T00:00:00Z')",
                monarr_db::rusqlite::params![native_hash, gen_cur, stale_manifest],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        assert!(matches!(
            storage
                .import_file(
                    &src,
                    &dest,
                    ImportMode::HardlinkOrCopy,
                    Some(native_hash.to_string())
                )
                .await,
            Err(MonarrError::Policy(_))
        ));

        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE usenet_jobs SET manifest=?2 WHERE info_hash=?1",
                monarr_db::rusqlite::params![native_hash, wrong_hash_manifest],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        assert!(matches!(
            storage
                .import_file(
                    &src,
                    &dest,
                    ImportMode::HardlinkOrCopy,
                    Some(native_hash.to_string())
                )
                .await,
            Err(MonarrError::Policy(_))
        ));

        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE usenet_jobs SET manifest=?2, removed=1 WHERE info_hash=?1",
                monarr_db::rusqlite::params![native_hash, valid_manifest],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        assert!(matches!(
            storage
                .import_file(
                    &src,
                    &dest,
                    ImportMode::HardlinkOrCopy,
                    Some(native_hash.to_string())
                )
                .await,
            Err(MonarrError::Policy(_))
        ));

        // 3. Active native job with matching owner, hash, generation, and manifest recovers cleanly.
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE usenet_jobs SET removed=0 WHERE info_hash=?1",
                [native_hash],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let outcome = storage
            .import_file(
                &src,
                &dest,
                ImportMode::HardlinkOrCopy,
                Some(native_hash.to_string()),
            )
            .await
            .unwrap();
        assert!(outcome.copied);
        assert_eq!(fs::read(&dest).unwrap(), payload);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scan_roots_parallel_workers_preserve_state_rescan_zero_writes_mutations_and_reject_symlinks(
    ) {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());

        let lib_root = dir.path().join("library");
        let flat_dl_root = dir.path().join("downloads_flat");
        let outside_dir = dir.path().join("outside_secret");
        fs::create_dir_all(&lib_root).unwrap();
        fs::create_dir_all(&flat_dl_root).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let outside_target = outside_dir.join("outside.mkv");
        fs::write(&outside_target, b"outside-bytes").unwrap();

        // Populate nested library tree (600 files across 12 subtrees) + flat downloads dir (600 files)
        // so both ScanWorkItem::Dir work-stealing and ScanWorkItem::FileChunk splitting execute across
        // all 4-6 worker threads and multiple 1,000-row batches.
        let mut expected_paths = Vec::with_capacity(1200);
        for s in 0..12usize {
            let show_dir = lib_root.join(format!("Show_{s:02}/Season_01"));
            fs::create_dir_all(&show_dir).unwrap();
            for ep in 0..50usize {
                let p = show_dir.join(format!("ep_{ep:03}.mkv"));
                fs::write(&p, format!("show-{s}-ep-{ep}").as_bytes()).unwrap();
                expected_paths.push(p);
            }
        }
        for idx in 0..600usize {
            let p = flat_dl_root.join(format!("release_{idx:04}.mkv"));
            fs::write(&p, format!("flat-{idx}").as_bytes()).unwrap();
            expected_paths.push(p);
        }
        expected_paths.sort();

        // Add trash/hidden files and both file & directory symlinks that must never be followed or indexed.
        let trash = lib_root.join(".RecycleBin");
        fs::create_dir_all(&trash).unwrap();
        fs::write(trash.join("trashed.mkv"), b"trash").unwrap();
        fs::write(lib_root.join(".DS_Store"), b"ds").unwrap();
        symlink(&outside_dir, lib_root.join("symlink_dir")).unwrap();
        symlink(&outside_target, flat_dl_root.join("symlink_file.mkv")).unwrap();
        symlink(
            outside_dir.join("dangling.mkv"),
            flat_dl_root.join("dangling_symlink.mkv"),
        )
        .unwrap();

        let rep1 = storage
            .scan_roots(&[lib_root.clone(), flat_dl_root.clone()], false)
            .await
            .unwrap();
        assert_eq!(rep1.files_indexed, 1200);
        assert_eq!(rep1.skipped_entries, 0);
        assert_eq!(db.count_inodes().await.unwrap(), 1200);

        let snapshot_rows = |db: &Database| {
            let db = db.clone();
            async move {
                db.with_conn(|conn| {
                    let mut stmt = conn
                        .prepare(
                            "SELECT path, dev, ino, nlink, size_bytes, modified_at
                             FROM inode_index ORDER BY path ASC",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                                r.get::<_, i64>(3)?,
                                r.get::<_, i64>(4)?,
                                r.get::<_, String>(5)?,
                            ))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?
                        .collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok((rows, conn.total_changes()))
                })
                .await
                .unwrap()
            }
        };

        let (rows1, changes_before_rescan) = snapshot_rows(&db).await;
        assert_eq!(rows1.len(), 1200);
        let indexed_paths: Vec<PathBuf> = rows1.iter().map(|r| PathBuf::from(&r.0)).collect();
        assert_eq!(indexed_paths, expected_paths);

        // Unchanged re-scan across parallel workers must perform 0 SQLite row writes.
        let rep2 = storage
            .scan_roots(&[lib_root.clone(), flat_dl_root.clone()], false)
            .await
            .unwrap();
        assert_eq!(rep2.files_indexed, 1200);
        assert_eq!(rep2.skipped_entries, 0);
        let (rows2, changes_after_rescan) = snapshot_rows(&db).await;
        assert_eq!(rows1, rows2);
        assert_eq!(
            changes_after_rescan, changes_before_rescan,
            "unchanged parallel re-scan must produce 0 spurious SQLite writes"
        );

        // Mutate one file's size/mtime in place and replace another file with a new inode.
        let mutated_size_path = expected_paths[10].clone();
        fs::write(&mutated_size_path, b"updated-larger-payload-bytes-12345").unwrap();
        let replaced_ino_path = expected_paths[900].clone();
        let old_ino = StorageEngine::inspect_file(&replaced_ino_path).unwrap().ino;
        let replacement_tmp = dir.path().join("replacement_new_ino.mkv");
        fs::write(&replacement_tmp, b"fresh-inode-bytes").unwrap();
        fs::remove_file(&replaced_ino_path).unwrap();
        fs::rename(&replacement_tmp, &replaced_ino_path).unwrap();
        let new_ino = StorageEngine::inspect_file(&replaced_ino_path).unwrap().ino;
        assert_ne!(old_ino, new_ino);

        let rep3 = storage
            .scan_roots(&[lib_root, flat_dl_root], false)
            .await
            .unwrap();
        assert_eq!(rep3.files_indexed, 1200);
        let (rows3, changes_after_mut) = snapshot_rows(&db).await;
        assert_eq!(rows3.len(), 1200);
        // Exact SQLite change count: 2 mutated inode_index rows + 1 AFTER UPDATE trigger setting
        // temp._monarr_inode_stats_state dirty=1 + 1 inode_stats() reset setting dirty=0 = 4.
        assert_eq!(
            changes_after_mut - changes_after_rescan,
            4,
            "expected 2 inode_index row updates + 2 temp stats dirty-flag transitions (0 spurious file writes)"
        );
        assert_eq!(rows3[10].4, 34);
        assert_eq!(rows3[900].2, new_ino as i64);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn link_file_strict_and_move_enforce_confinement_and_exdev_only() {
        let dir = tempdir().unwrap();
        let src_root = dir.path().join("src");
        let dst_root = dir.path().join("dst");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&src_root).unwrap();
        fs::create_dir_all(&dst_root).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let real_src = src_root.join("movie.mkv");
        fs::write(&real_src, b"payload").unwrap();

        // Reject control chars and `..` traversal in link_file_strict.
        assert!(StorageEngine::link_file_strict(
            &src_root.join("bad\nname.mkv"),
            &dst_root.join("out.mkv"),
            CrossSeedLinkType::HardlinkStrict,
        )
        .is_err());
        assert!(StorageEngine::link_file_strict(
            &src_root.join("../outside/x.mkv"),
            &dst_root.join("out.mkv"),
            CrossSeedLinkType::HardlinkStrict,
        )
        .is_err());

        // Reject symlink source for HardlinkStrict.
        let sym_src = src_root.join("sym.mkv");
        std::os::unix::fs::symlink(&real_src, &sym_src).unwrap();
        assert!(StorageEngine::link_file_strict(
            &sym_src,
            &dst_root.join("from_sym.mkv"),
            CrossSeedLinkType::HardlinkStrict,
        )
        .is_err());

        // Reject symlink ancestor in dest.
        let sym_dir = dst_root.join("escape");
        std::os::unix::fs::symlink(&outside, &sym_dir).unwrap();
        assert!(StorageEngine::link_file_strict(
            &real_src,
            &sym_dir.join("out.mkv"),
            CrossSeedLinkType::HardlinkStrict,
        )
        .is_err());

        // link_file_strict_under_roots succeeds within roots and rejects escapes.
        let good_dst = dst_root.join("Movie/movie.mkv");
        StorageEngine::link_file_strict_under_roots(
            &real_src,
            &good_dst,
            CrossSeedLinkType::HardlinkStrict,
            ImportRootPolicy {
                allowed_source_roots: std::slice::from_ref(&src_root),
                allowed_dest_roots: std::slice::from_ref(&dst_root),
                sync_parent_dir: false,
            },
        )
        .unwrap();
        assert!(good_dst.exists());
        assert!(StorageEngine::link_file_strict_under_roots(
            &real_src,
            &sym_dir.join("nested/escape.mkv"),
            CrossSeedLinkType::HardlinkStrict,
            ImportRootPolicy {
                allowed_source_roots: std::slice::from_ref(&src_root),
                allowed_dest_roots: std::slice::from_ref(&dst_root),
                sync_parent_dir: false,
            },
        )
        .is_err());
        assert!(StorageEngine::link_file_strict_under_roots(
            &real_src,
            &outside.join("escape.mkv"),
            CrossSeedLinkType::HardlinkStrict,
            ImportRootPolicy {
                allowed_source_roots: std::slice::from_ref(&src_root),
                allowed_dest_roots: std::slice::from_ref(&dst_root),
                sync_parent_dir: false,
            },
        )
        .is_err());

        // CDS-22: non-EXDEV ImportMode::Move failure (renaming a file onto a non-empty dir)
        // must fail WITHOUT deleting the source file.
        let db = monarr_db::Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db);
        let dest_dir = dst_root.join("occupied_dir");
        fs::create_dir_all(&dest_dir).unwrap();
        fs::write(dest_dir.join("keep"), b"x").unwrap();
        let move_src = src_root.join("keep_me.mkv");
        fs::write(&move_src, b"keep-data").unwrap();
        assert!(storage
            .import_file(&move_src, &dest_dir, ImportMode::Move, None)
            .await
            .is_err());
        assert_eq!(fs::read(&move_src).unwrap(), b"keep-data");
    }

    #[tokio::test]
    async fn allow_cross_mount_torrent_copy_defaults_false_and_permits_verified_copy_on_exdev() {
        let tmp = tempfile::tempdir().unwrap();
        let dl_root = tmp.path().join("downloads");
        let media_root = tmp.path().join("media");
        fs::create_dir_all(&dl_root).unwrap();
        fs::create_dir_all(&media_root).unwrap();

        let src = dl_root.join("Seed.Movie.2026.mkv");
        let payload = b"split-mount-torrent-verified-payload-bytes";
        fs::write(&src, payload).unwrap();

        let db = monarr_db::Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db);
        assert!(
            !storage.allow_cross_mount_torrent_copy(),
            "allow_cross_mount_torrent_copy must default to false"
        );

        // Simulate cross-mount EXDEV between /downloads and /media for `src`.
        TEST_EXDEV_SOURCES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(src.clone());

        struct ClearExdevGuard(PathBuf);
        impl Drop for ClearExdevGuard {
            fn drop(&mut self) {
                TEST_EXDEV_SOURCES
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.0);
            }
        }
        let _clear = ClearExdevGuard(src.clone());

        let policy = ImportRootPolicy {
            allowed_source_roots: std::slice::from_ref(&dl_root),
            allowed_dest_roots: std::slice::from_ref(&media_root),
            sync_parent_dir: true,
        };
        let dst = media_root.join("Film (2026)/Film.2026.mkv");
        let hash = Some("0123456789abcdef0123456789abcdef01234567".to_string());

        // Default (false): torrent import across mounts MUST fail closed on EXDEV.
        let err = storage
            .import_catalog_file(
                &src,
                &dst,
                ImportMode::HardlinkOrCopy,
                hash.clone(),
                Some(policy),
            )
            .await
            .expect_err("default false must reject cross-mount torrent copy");
        assert!(
            err.to_string().contains("hardlink"),
            "unexpected err: {err}"
        );
        assert!(!dst.exists());

        // Opt-in (true): EXDEV falls back to verified copy while preserving the torrent seed.
        storage.set_allow_cross_mount_torrent_copy(true);
        let outcome = storage
            .import_catalog_file(&src, &dst, ImportMode::Move, hash.clone(), Some(policy))
            .await
            .expect("opted-in cross-mount torrent copy must succeed on EXDEV");
        assert!(!outcome.hardlinked);
        assert!(outcome.copied);
        assert!(!outcome.moved, "torrent seed must never be moved/deleted");
        assert_eq!(fs::read(&dst).unwrap(), payload);
        assert_eq!(
            fs::read(&src).unwrap(),
            payload,
            "seeded source file must remain intact"
        );

        // Same-filesystem torrent (without EXDEV) still zero-copy hardlinks even when opted in!
        let same_fs_src = dl_root.join("SameMount.Movie.2026.mkv");
        let same_fs_dst = media_root.join("SameMount (2026)/SameMount.2026.mkv");
        fs::write(&same_fs_src, payload).unwrap();
        let same_outcome = storage
            .import_catalog_file(
                &same_fs_src,
                &same_fs_dst,
                ImportMode::Copy,
                hash,
                Some(policy),
            )
            .await
            .expect("same-mount torrent must still hardlink");
        assert!(same_outcome.hardlinked);
        assert!(!same_outcome.copied);
    }
}
