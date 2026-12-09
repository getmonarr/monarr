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
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tracing::warn;
use walkdir::{DirEntry, WalkDir};

#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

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
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_file(p);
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
        use rustix::fs::{openat, statat, AtFlags, FileType, Mode, OFlags, RawMode, CWD};
        use rustix::io::Errno;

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

        let root_probe = if save_root.as_os_str().is_empty() {
            Path::new(".")
        } else {
            save_root
        };
        let mut cur_fd = match openat(
            CWD,
            root_probe,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(e) if e == Errno::NOENT => return Ok(None),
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
        if FileType::from_raw_mode(st.st_mode as RawMode) == FileType::Symlink {
            return Err(MonarrError::Storage(format!(
                "symlink escape blocked during delete: refusing symlink '{}'",
                path.display()
            )));
        }

        Ok(Some((cur_fd, leaf.clone(), Self::identity_from_stat(&st))))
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
        if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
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

        if validated.rel_components.len() <= 1 {
            fs::create_dir_all(&validated.matched_root)?;
            return Ok(());
        }
        fs::create_dir_all(&validated.matched_root)?;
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
        let mut src_file = Self::open_source_for_read(src, nofollow_src)?;
        let src_meta = src_file.metadata()?;
        Self::ensure_copy_disk_headroom(tmp_dest, src_meta.len())?;
        let mut dst_file = Self::open_nofollow_opts(false, true, true).open(tmp_dest)?;
        let guard = TempFileGuard::new(tmp_dest.to_path_buf());
        std::io::copy(&mut src_file, &mut dst_file)?;
        let _ = dst_file.set_permissions(src_meta.permissions());
        dst_file.sync_data()?;
        Ok(guard)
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

    fn reflink_to_new_temp_and_sync(
        src: &Path,
        dst: &Path,
        tmp_dest: &Path,
        nofollow_src: bool,
    ) -> Result<TempFileGuard> {
        let src_file = Self::open_source_for_read(src, nofollow_src)?;
        reflink_copy::reflink_file_to_path(&src_file, tmp_dest).map_err(|e| {
            MonarrError::Storage(format!(
                "reflink '{}' -> '{}' failed: {e}",
                src.display(),
                dst.display()
            ))
        })?;
        let guard = TempFileGuard::new(tmp_dest.to_path_buf());
        Self::sync_existing_temp_file(tmp_dest)?;
        Ok(guard)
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

    fn finalize_temp_rename(
        mut guard: TempFileGuard,
        tmp_dest: &Path,
        dst: &Path,
        parent: &Path,
        sync_parent: bool,
    ) -> Result<()> {
        fs::rename(tmp_dest, dst)?;
        guard.disarm();
        if sync_parent {
            Self::sync_parent_dir(parent)?;
        }
        Ok(())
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
        self.import_file_inner(source, dest, mode, source_transfer_hash, None)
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
        let src_roots = policy.allowed_source_roots.to_vec();
        let dst_roots = policy.allowed_dest_roots.to_vec();
        self.import_file_inner(
            source,
            dest,
            mode,
            source_transfer_hash,
            Some((src_roots, dst_roots, policy.sync_parent_dir)),
        )
        .await
    }

    async fn import_file_inner(
        &self,
        source: &Path,
        dest: &Path,
        mode: ImportMode,
        source_transfer_hash: Option<String>,
        root_policy: Option<(Vec<PathBuf>, Vec<PathBuf>, bool)>,
    ) -> Result<ImportOutcome> {
        let src_owned = source.to_path_buf();
        let dst_owned = dest.to_path_buf();
        let has_transfer_hash = source_transfer_hash.is_some();

        let (hardlinked, copied, moved, identity, fp, src_identity_opt) =
            tokio::task::spawn_blocking(move || -> Result<_> {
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
                        let guard = TempFileGuard::new(tmp_dest.clone());
                        Self::finalize_temp_rename(
                            guard,
                            &tmp_dest,
                            &dst_owned,
                            parent,
                            sync_parent,
                        )?;
                        hardlinked = true;
                    }
                    ImportMode::HardlinkOrCopy => match fs::hard_link(&src_owned, &tmp_dest) {
                        Ok(()) => {
                            let guard = TempFileGuard::new(tmp_dest.clone());
                            Self::finalize_temp_rename(
                                guard,
                                &tmp_dest,
                                &dst_owned,
                                parent,
                                sync_parent,
                            )?;
                            hardlinked = true;
                        }
                        Err(_) => {
                            let guard = Self::copy_to_new_temp_and_sync(
                                &src_owned,
                                &tmp_dest,
                                strict_roots,
                            )?;
                            Self::finalize_temp_rename(
                                guard,
                                &tmp_dest,
                                &dst_owned,
                                parent,
                                sync_parent,
                            )?;
                            copied = true;
                        }
                    },
                    ImportMode::Copy => {
                        let guard =
                            Self::copy_to_new_temp_and_sync(&src_owned, &tmp_dest, strict_roots)?;
                        Self::finalize_temp_rename(
                            guard,
                            &tmp_dest,
                            &dst_owned,
                            parent,
                            sync_parent,
                        )?;
                        copied = true;
                    }
                    ImportMode::Move => match fs::rename(&src_owned, &dst_owned) {
                        Ok(()) => {
                            if sync_parent {
                                Self::sync_parent_dir(parent)?;
                            }
                            moved = true;
                        }
                        Err(_) => {
                            let guard = Self::copy_to_new_temp_and_sync(
                                &src_owned,
                                &tmp_dest,
                                strict_roots,
                            )?;
                            Self::finalize_temp_rename(
                                guard,
                                &tmp_dest,
                                &dst_owned,
                                parent,
                                sync_parent,
                            )?;
                            fs::remove_file(&src_owned)?;
                            moved = true;
                        }
                    },
                    ImportMode::Reflink => {
                        let guard = Self::reflink_to_new_temp_and_sync(
                            &src_owned,
                            &dst_owned,
                            &tmp_dest,
                            strict_roots,
                        )?;
                        Self::finalize_temp_rename(
                            guard,
                            &tmp_dest,
                            &dst_owned,
                            parent,
                            sync_parent,
                        )?;
                        copied = true;
                    }
                    ImportMode::Symlink => {
                        #[cfg(unix)]
                        {
                            std::os::unix::fs::symlink(&src_owned, &tmp_dest)?;
                            let guard = TempFileGuard::new(tmp_dest.clone());
                            Self::finalize_temp_rename(
                                guard,
                                &tmp_dest,
                                &dst_owned,
                                parent,
                                sync_parent,
                            )?;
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
    /// or are referenced by multiple DB records. Inspects the leaf with `SYMLINK_NOFOLLOW`
    /// and holds the parent dirfd across the DB check before re-verifying and unlinking.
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
    /// and any symlinked parent directory or symlinked leaf inside `save_root` via FD-relative
    /// `openat(O_NOFOLLOW)` + `statat(SYMLINK_NOFOLLOW)` + `unlinkat`.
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

    async fn unlink_verified(
        &self,
        target: DeleteTarget,
        path: &Path,
        expected: &FileIdentity,
        policy: DeletePolicy,
    ) -> Result<DeleteOutcome> {
        let path_owned = path.to_path_buf();
        let expected_dev = expected.dev;
        let expected_ino = expected.ino;
        enum Verdict {
            Deleted,
            AlreadyAbsent,
            Aborted { reason: String, nlink_before: u64 },
        }

        let verdict = tokio::task::spawn_blocking(move || -> Result<Verdict> {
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
                    if (live.dev, live.ino) != (expected_dev, expected_ino) {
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

    async fn delete_with_policy_inner(
        &self,
        save_root: Option<&Path>,
        path: &Path,
        policy: DeletePolicy,
        dry_run: bool,
    ) -> Result<DeleteOutcome> {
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
                self.unlink_verified(target, path, &id, policy).await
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
}
