use super::wanted::MonitoredSource;
use chrono::Utc;
use monarr_core::{ImportMode, MonarrError, Result};
use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
use monarr_db::Database;
use monarr_storage::{
    FileIdentity, PreparedFile, PublicationMode, PublicationReceipt, StorageEngine,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub(crate) struct StagedMediaPublication {
    prepared: PreparedFile,
    source_roots: Vec<PathBuf>,
    dest_roots: Vec<PathBuf>,
}

fn preserve_error_class(err: MonarrError, reason: &str) -> MonarrError {
    match err {
        MonarrError::Config(_) => MonarrError::Config(reason.to_owned()),
        MonarrError::Database(_) => MonarrError::Database(reason.to_owned()),
        MonarrError::Storage(_) => MonarrError::Storage(reason.to_owned()),
        MonarrError::Policy(_) => MonarrError::Policy(reason.to_owned()),
        MonarrError::Indexer { indexer, .. } => MonarrError::Indexer {
            indexer,
            message: reason.to_owned(),
        },
        MonarrError::Transfer { backend, .. } => MonarrError::Transfer {
            backend,
            message: reason.to_owned(),
        },
        MonarrError::Network(_) => MonarrError::Network(reason.to_owned()),
        MonarrError::Parse(_) => MonarrError::Parse(reason.to_owned()),
        MonarrError::NotFound(_) => MonarrError::NotFound(reason.to_owned()),
        MonarrError::Io(e) => MonarrError::Io(std::io::Error::new(
            e.kind(),
            format!("{reason} ({})", e.kind()),
        )),
        MonarrError::Internal(_) => MonarrError::Internal(reason.to_owned()),
        other @ (MonarrError::ModuleDisabled(_)
        | MonarrError::ModuleNotCompiled(_)
        | MonarrError::ModuleUnavailable(_)
        | MonarrError::RateLimited { .. }
        | MonarrError::InsufficientPar2Recovery) => other,
    }
}

#[cfg(unix)]
fn unix_nofollow_nonblock_flags() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0x0004 | 0x0100
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0o4000 | 0o100000
    }
    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        ))
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0o4000 | 0o400000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux"
    )))]
    {
        0
    }
}

fn validate_real_dir_path(path: &Path, label: &str) -> Result<()> {
    let raw = path.to_string_lossy();
    if path.as_os_str().is_empty() || raw.trim().is_empty() {
        return Err(MonarrError::Config(format!("{label} is empty")));
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        || raw == "."
        || raw.ends_with("/.")
        || raw.ends_with("\\.")
        || raw.contains("/./")
    {
        return Err(MonarrError::Policy(format!(
            "{label} cannot contain parent ('..') or current ('.') traversal segments"
        )));
    }
    Ok(())
}

fn ensure_real_dir_strict(path: &Path, label: &str) -> Result<()> {
    validate_real_dir_path(path, label)?;
    let mut cur = path;
    loop {
        let meta = fs::symlink_metadata(cur)
            .map_err(|e| MonarrError::Storage(format!("{label} unavailable ({})", e.kind())))?;
        if meta.file_type().is_symlink() {
            #[cfg(target_os = "macos")]
            if matches!(cur.to_str(), Some("/var" | "/tmp" | "/etc")) {
                break;
            }
            return Err(MonarrError::Policy(format!(
                "{label} must be a real directory (not a symlink)"
            )));
        }
        if !meta.file_type().is_dir() {
            return Err(MonarrError::Policy(format!(
                "{label} must be a real directory (not a symlink)"
            )));
        }
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() && p != cur => cur = p,
            _ => break,
        }
    }
    Ok(())
}

fn ensure_dest_root_ready(dest_root: &Path) -> Result<()> {
    validate_real_dir_path(dest_root, "destination root")?;
    match fs::symlink_metadata(dest_root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(MonarrError::Policy(
                    "destination root must be a real directory (not a symlink)".into(),
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let mut missing_suffix = Vec::new();
            let mut cur = dest_root.to_path_buf();
            loop {
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                            return Err(MonarrError::Policy(
                                "destination root ancestor must be a real directory (not a symlink)".into(),
                            ));
                        }
                        break;
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {
                        let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
                            return Err(MonarrError::Storage(
                                "destination root has no existing ancestor".into(),
                            ));
                        };
                        missing_suffix.push(name);
                        if !cur.pop() || cur.as_os_str().is_empty() {
                            return Err(MonarrError::Storage(
                                "destination root has no existing ancestor".into(),
                            ));
                        }
                    }
                    Err(err) => {
                        return Err(MonarrError::Storage(format!(
                            "failed inspecting destination root ancestor ({})",
                            err.kind()
                        )));
                    }
                }
            }
            for seg in missing_suffix.into_iter().rev() {
                cur.push(seg);
                match fs::create_dir(&cur) {
                    Ok(()) => {}
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                        let meta = fs::symlink_metadata(&cur).map_err(|e| {
                            MonarrError::Storage(format!(
                                "failed inspecting destination root ({})",
                                e.kind()
                            ))
                        })?;
                        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                            return Err(MonarrError::Policy(
                                "destination root must be a real directory (not a symlink)".into(),
                            ));
                        }
                    }
                    Err(err) => {
                        return Err(MonarrError::Storage(format!(
                            "failed creating destination root ({})",
                            err.kind()
                        )));
                    }
                }
            }
            Ok(())
        }
        Err(e) => Err(MonarrError::Storage(format!(
            "destination root unavailable ({})",
            e.kind()
        ))),
    }
}

/// Preflight staged source and destination under explicit roots, and stage a
/// no-clobber `ImportMode::Move` sibling before any sidecar or media publication.
pub(crate) async fn prepare_media_publication(
    src_file: &Path,
    dest_path: &Path,
    staging_dir: Option<&Path>,
    dest_root: &Path,
) -> Result<StagedMediaPublication> {
    let src_owned = src_file.to_path_buf();
    let dest_owned = dest_path.to_path_buf();
    let staging_owned = staging_dir.map(Path::to_path_buf);
    let dest_root_owned = dest_root.to_path_buf();

    tokio::task::spawn_blocking(move || {
        ensure_dest_root_ready(&dest_root_owned)
            .map_err(|e| preserve_error_class(e, "media publication destination root invalid"))?;

        let staging_root = match staging_owned {
            Some(dir) => dir,
            None => src_owned
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .ok_or_else(|| {
                    MonarrError::Storage(
                        "staged media source has no parent staging directory".into(),
                    )
                })?,
        };
        ensure_real_dir_strict(&staging_root, "staging root")
            .map_err(|e| preserve_error_class(e, "media publication staging root invalid"))?;

        let source_roots = vec![staging_root];
        let dest_roots = vec![dest_root_owned];
        let expected = StorageEngine::catalog_source_identity(&src_owned, &source_roots)
            .map_err(|e| preserve_error_class(e, "media publication source identity invalid"))?;
        let prepared = PreparedFile::prepare(
            &src_owned,
            &dest_owned,
            &expected,
            ImportMode::Move,
            &source_roots,
            &dest_roots,
        )
        .map_err(|e| preserve_error_class(e, "media publication preparation failed"))?;

        Ok(StagedMediaPublication {
            prepared,
            source_roots,
            dest_roots,
        })
    })
    .await
    .map_err(|e| {
        MonarrError::Internal(format!(
            "media publication prepare task failed: {}",
            if e.is_cancelled() {
                "cancelled"
            } else {
                "panicked"
            }
        ))
    })?
}

impl StagedMediaPublication {
    /// Publish the staged sibling exclusively to `destination` and revalidate its
    /// inode identity and SHA-256 bytes. Leaves the original staged source intact
    /// until `retire_original` is called after DB/catalog effects succeed.
    #[cfg(test)]
    pub(crate) async fn commit_staged_media(&self) -> Result<FileIdentity> {
        let prepared = self.prepared.clone();
        let source_roots = self.source_roots.clone();
        let dest_roots = self.dest_roots.clone();

        tokio::task::spawn_blocking(move || {
            let res = (|| -> Result<FileIdentity> {
                prepared.publish(&source_roots, &dest_roots)?;
                prepared.verify_bytes()?;
                prepared.installed()
            })();
            if res.is_err() {
                let _ = prepared.rollback_uncommitted(&dest_roots);
            }
            res
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("media publication commit task failed: {e}")))?
    }

    /// Discard the uncommitted temporary sibling in `dest_dir` without touching
    /// the original staged source or any foreign destination occupant.
    pub(crate) async fn discard_uncommitted(&self) {
        let prepared = self.prepared.clone();
        let dest_roots = self.dest_roots.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = prepared.discard_uncommitted_under_roots(&dest_roots);
        })
        .await;
    }
}

/// Write an NFO file only if it does not already exist, refusing symlinks.
/// Returns `Ok(true)` if the file was newly created, `Ok(false)` if an existing regular file was kept.
pub(crate) async fn write_nfo_if_missing_tracked(path: &Path, content: &str) -> Result<bool> {
    let path_owned = path.to_path_buf();
    let bytes = content.as_bytes().to_vec();
    tokio::task::spawn_blocking(move || {
        let Some(parent) = path_owned.parent() else {
            return Err(MonarrError::Policy(
                "NFO path has no parent directory".into(),
            ));
        };
        ensure_real_dir_strict(parent, "NFO parent directory")?;
        if let Ok(meta) = fs::symlink_metadata(&path_owned) {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(MonarrError::Policy(format!(
                    "refusing to write NFO over symlink or non-regular file '{}'",
                    path_owned.display()
                )));
            }
            return Ok(false);
        }
        let tmp_path = parent.join(format!(".monarr-nfo-{}.tmp", Uuid::new_v4()));
        let write_res = (|| -> Result<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.custom_flags(unix_nofollow_nonblock_flags());
            }
            let mut tmp = opts
                .open(&tmp_path)
                .map_err(|e| MonarrError::Storage(format!("failed creating NFO temp: {e}")))?;
            tmp.write_all(&bytes)
                .and_then(|()| tmp.sync_all())
                .map_err(|e| MonarrError::Storage(format!("failed writing NFO temp: {e}")))?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
        let link_res = fs::hard_link(&tmp_path, &path_owned);
        let _ = fs::remove_file(&tmp_path);
        match link_res {
            Ok(()) => {
                #[cfg(unix)]
                if let Ok(d) = fs::File::open(parent) {
                    let _ = d.sync_all();
                }
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(&path_owned).map_err(|me| {
                    MonarrError::Storage(format!("failed inspecting existing NFO: {me}"))
                })?;
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(MonarrError::Policy(format!(
                        "refusing existing symlink or non-regular NFO '{}'",
                        path_owned.display()
                    )));
                }
                Ok(false)
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::Unsupported | ErrorKind::PermissionDenied
                ) =>
            {
                let mut opts = OpenOptions::new();
                opts.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.custom_flags(unix_nofollow_nonblock_flags());
                }
                match opts.open(&path_owned) {
                    Ok(mut file) => {
                        if let Err(we) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
                            let _ = fs::remove_file(&path_owned);
                            return Err(MonarrError::Storage(format!(
                                "failed writing NFO '{}': {we}",
                                path_owned.display()
                            )));
                        }
                        Ok(true)
                    }
                    Err(oe) if oe.kind() == ErrorKind::AlreadyExists => Ok(false),
                    Err(oe) => Err(MonarrError::Storage(format!(
                        "failed creating NFO '{}': {oe}",
                        path_owned.display()
                    ))),
                }
            }
            Err(e) => Err(MonarrError::Storage(format!(
                "failed installing NFO '{}': {e}",
                path_owned.display()
            ))),
        }
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("NFO write task failed: {e}")))?
}

/// Write an NFO file only if it does not already exist, refusing symlinks.
#[allow(dead_code)]
pub(crate) async fn write_nfo_if_missing(path: &Path, content: &str) -> Result<()> {
    let _ = write_nfo_if_missing_tracked(path, content).await?;
    Ok(())
}

const YOUTUBE_PUBLICATION_KEY_PREFIX: &str = "publication.youtube.v1.";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct YouTubePublicationReceipt {
    video: PreparedFile,
    video_id: String,
    owner: String,
    node_id: Option<String>,
    file_id: String,
    committed: bool,
    retire: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publication_receipt: Option<PublicationReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    monitored_source: Option<MonitoredSource>,
}

impl YouTubePublicationReceipt {
    fn to_storage_receipt(&self) -> Result<PublicationReceipt> {
        let mut receipt = if let Some(existing) = &self.publication_receipt {
            if existing.prepared != self.video
                || existing.owner_id.as_deref() != Some(self.owner.as_str())
                || existing.occurrence_key.as_deref() != Some(self.video_id.as_str())
                || (existing.committed && !self.committed)
                || (existing.retire && !self.retire)
            {
                return Err(MonarrError::Policy(
                    "youtube storage publication receipt mismatch".into(),
                ));
            }
            existing.clone()
        } else {
            self.video.to_receipt(
                PublicationMode::Move,
                Some(self.owner.clone()),
                None,
                Some(self.video_id.clone()),
            )
        };
        if self.committed {
            receipt.mark_committed();
        }
        receipt.retire = self.retire;
        Ok(receipt)
    }
}

/// Durable YouTube media publication receipt backed by `kv_settings` and `PreparedFile`.
#[derive(Clone)]
pub(crate) struct DurablePublication {
    pub(crate) key: String,
    pub(crate) pending: serde_json::Value,
    pub(crate) file_id: String,
    db: Database,
    prepared: PreparedFile,
    source_roots: Vec<PathBuf>,
    dest_roots: Vec<PathBuf>,
    video_id: String,
    owner: String,
    node_id: Option<String>,
    monitored_source: Option<MonitoredSource>,
}

fn youtube_publication_key(dest: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(dest.to_string_lossy().as_bytes());
    format!(
        "{YOUTUBE_PUBLICATION_KEY_PREFIX}{}",
        hex::encode(hasher.finalize())
    )
}

fn resolve_and_validate_roots(
    src: &Path,
    staging_dir: Option<&Path>,
    dest_root: &Path,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    ensure_dest_root_ready(dest_root)?;
    let staging_root = match staging_dir {
        Some(dir) => dir.to_path_buf(),
        None => src
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .ok_or_else(|| {
                MonarrError::Storage("staged media source has no parent staging directory".into())
            })?,
    };
    ensure_real_dir_strict(&staging_root, "staging root")?;
    Ok((vec![staging_root], vec![dest_root.to_path_buf()]))
}

/// Snapshot the exact post-remux file whose audio was reviewed. A source
/// pathname alone cannot identify the media across async admission waits.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ReviewedFile {
    identity: FileIdentity,
    sha256: String,
}

impl ReviewedFile {
    #[cfg(test)]
    pub(super) async fn capture(path: &Path) -> Result<Self> {
        let path = std::path::absolute(path)?;
        tokio::task::spawn_blocking(move || {
            let parent = path
                .parent()
                .ok_or_else(|| MonarrError::Policy("Missing review staging directory.".into()))?;
            ensure_real_dir_strict(parent, "review staging directory")?;
            let roots = [parent.to_path_buf()];
            let identity = StorageEngine::catalog_source_identity(&path, &roots)?;
            let sha256 = sha256_regular_file(&path)?;
            if StorageEngine::catalog_source_identity(&path, &roots)? != identity {
                return Err(MonarrError::Storage(
                    "YouTube review source changed during verification.".into(),
                ));
            }
            Ok(Self { identity, sha256 })
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("YouTube review verification failed: {e}")))?
    }

    fn matches(&self, prepared: &PreparedFile) -> bool {
        // Storage can hardlink the temporary sibling or copy across devices.
        self.identity.same_revision(&prepared.original) && self.sha256 == prepared.sha256
    }
}

fn sha256_regular_file(path: &Path) -> Result<String> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        MonarrError::Storage(format!("failed inspecting publication file ({})", e.kind()))
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
        return Err(MonarrError::Storage(
            "publication file is not a regular non-empty file".into(),
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(unix_nofollow_nonblock_flags());
    }
    let mut file = options.open(path).map_err(|e| {
        MonarrError::Storage(format!("failed opening publication file ({})", e.kind()))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let opened = file.metadata()?;
        if (opened.dev(), opened.ino()) != (meta.dev(), meta.ino()) {
            return Err(MonarrError::Storage(
                "Publication file changed on open.".into(),
            ));
        }
    }
    let mut hasher = Sha256::new();
    let mut bytes = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf).map_err(|e| {
            MonarrError::Storage(format!("failed hashing publication file ({})", e.kind()))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        bytes += n as u64;
    }
    if bytes != meta.len() {
        return Err(MonarrError::Storage(
            "Publication file changed during hashing.".into(),
        ));
    }
    Ok(hex::encode(hasher.finalize()))
}

fn parse_receipt(raw: &str) -> Result<(serde_json::Value, YouTubePublicationReceipt)> {
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|_| MonarrError::Policy("corrupt youtube publication receipt".into()))?;
    let receipt: YouTubePublicationReceipt = serde_json::from_value(value.clone())
        .map_err(|_| MonarrError::Policy("corrupt youtube publication receipt".into()))?;
    if Uuid::parse_str(&receipt.file_id).is_err() {
        return Err(MonarrError::Policy(
            "corrupt youtube publication receipt file_id".into(),
        ));
    }
    Ok((value, receipt))
}

fn check_receipt_identity(
    receipt: &YouTubePublicationReceipt,
    video_id: &str,
    owner: &str,
    node_id: Option<&str>,
    src: &Path,
    dest: &Path,
) -> Result<()> {
    if receipt.video_id != video_id
        || receipt.owner != owner
        || receipt.node_id.as_deref() != node_id
        || receipt.video.source != src
        || receipt.video.destination != dest
    {
        return Err(MonarrError::Policy(
            "youtube publication receipt mismatch".into(),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn validate_pending_replay(
    db: &Database,
    key: String,
    raw: &str,
    video_id: &str,
    owner: &str,
    node_id: Option<&str>,
    src: &Path,
    dest: &Path,
    staging_dir: Option<&Path>,
    dest_root: &Path,
    monitored_source: Option<&MonitoredSource>,
    reviewed: Option<&ReviewedFile>,
) -> Result<DurablePublication> {
    let (pending, receipt) = parse_receipt(raw)?;
    if receipt.monitored_source.as_ref() != monitored_source {
        return Err(MonarrError::Policy(
            "The YouTube publication source changed.".into(),
        ));
    }
    if receipt.committed || receipt.retire {
        return Err(MonarrError::Policy(
            "youtube publication receipt already committed".into(),
        ));
    }
    check_receipt_identity(&receipt, video_id, owner, node_id, src, dest)?;
    if reviewed.is_some_and(|proof| !proof.matches(&receipt.video)) {
        return Err(MonarrError::Policy(
            "Pending YouTube publication differs from the reviewed file.".into(),
        ));
    }

    let temp_path = pending
        .get("video")
        .and_then(|v| v.get("temporary"))
        .and_then(|t| t.as_str())
        .map(PathBuf::from)
        .ok_or_else(|| {
            MonarrError::Policy("corrupt youtube publication receipt temporary path".into())
        })?;

    let storage_receipt = receipt.to_storage_receipt()?;
    let src_owned = src.to_path_buf();
    let staging_owned = staging_dir.map(Path::to_path_buf);
    let dest_root_owned = dest_root.to_path_buf();
    let permit = db.acquire_byte_verify_permit(true).await?;

    let (source_roots, dest_roots) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let (source_roots, dest_roots) =
            resolve_and_validate_roots(&src_owned, staging_owned.as_deref(), &dest_root_owned)
                .map_err(|e| preserve_error_class(e, "youtube publication replay roots invalid"))?;
        storage_receipt
            .validate_paths(&source_roots, &dest_roots)
            .map_err(|e| {
                preserve_error_class(e, "youtube publication receipt paths failed validation")
            })?;
        let prepared = PreparedFile::from_receipt(&storage_receipt, &source_roots, &dest_roots)
            .map_err(|e| {
                preserve_error_class(e, "youtube publication receipt paths failed validation")
            })?;
        prepared
            .check_source()
            .map_err(|e| preserve_error_class(e, "youtube publication source identity mismatch"))?;
        let source_sha = sha256_regular_file(&prepared.source).map_err(|e| {
            preserve_error_class(e, "youtube publication source digest check failed")
        })?;
        if source_sha != prepared.sha256 {
            return Err(MonarrError::Storage(
                "youtube publication source bytes changed".into(),
            ));
        }
        let dest_exists = prepared.destination.try_exists().map_err(|e| {
            preserve_error_class(
                MonarrError::Io(e),
                "youtube publication destination check failed",
            )
        })?;
        if dest_exists {
            storage_receipt
                .recover_placed(&source_roots, &dest_roots, || Ok(()))
                .map_err(|e| {
                    preserve_error_class(e, "youtube publication destination verification failed")
                })?;
        } else {
            let temp_id =
                StorageEngine::catalog_source_identity(&temp_path, &dest_roots).map_err(|e| {
                    preserve_error_class(e, "youtube publication staged identity check failed")
                })?;
            if !temp_id.same_revision(&prepared.staged)
                || sha256_regular_file(&temp_path).map_err(|e| {
                    preserve_error_class(e, "youtube publication staged digest check failed")
                })? != prepared.sha256
            {
                return Err(MonarrError::Storage(
                    "youtube publication staged bytes changed".into(),
                ));
            }
        }
        Ok((source_roots, dest_roots))
    })
    .await
    .map_err(|e| {
        MonarrError::Internal(format!(
            "youtube publication replay check failed: {}",
            if e.is_cancelled() {
                "cancelled"
            } else {
                "panicked"
            }
        ))
    })??;

    Ok(DurablePublication {
        key,
        pending,
        file_id: receipt.file_id,
        db: db.clone(),
        prepared: receipt.video,
        source_roots,
        dest_roots,
        video_id: receipt.video_id,
        owner: receipt.owner,
        node_id: receipt.node_id,
        monitored_source: receipt.monitored_source,
    })
}

/// Reserve an immutable YouTube publication receipt in `kv_settings` before
/// publishing media to its final destination, or safely re-open an existing
/// matching pending receipt for idempotent replay.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn reserve_publication(
    db: &Database,
    video_id: &str,
    owner: &str,
    node_id: Option<&str>,
    src: &Path,
    dest: &Path,
    staging_dir: Option<&Path>,
    dest_root: &Path,
) -> Result<DurablePublication> {
    reserve_publication_with_source(
        db,
        video_id,
        owner,
        node_id,
        src,
        dest,
        staging_dir,
        dest_root,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn reserve_publication_with_source(
    db: &Database,
    video_id: &str,
    owner: &str,
    node_id: Option<&str>,
    src: &Path,
    dest: &Path,
    staging_dir: Option<&Path>,
    dest_root: &Path,
    monitored_source: Option<&MonitoredSource>,
) -> Result<DurablePublication> {
    reserve_reviewed_publication(
        db,
        video_id,
        owner,
        node_id,
        src,
        dest,
        staging_dir,
        dest_root,
        monitored_source,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn reserve_reviewed_publication(
    db: &Database,
    video_id: &str,
    owner: &str,
    node_id: Option<&str>,
    src: &Path,
    dest: &Path,
    staging_dir: Option<&Path>,
    dest_root: &Path,
    monitored_source: Option<&MonitoredSource>,
    reviewed: Option<&ReviewedFile>,
) -> Result<DurablePublication> {
    if video_id.trim().is_empty() {
        return Err(MonarrError::Config("youtube video_id is empty".into()));
    }
    if owner.trim().is_empty() {
        return Err(MonarrError::Config("youtube catalog owner is empty".into()));
    }
    if let Some(nid) = node_id {
        if nid.trim().is_empty() {
            return Err(MonarrError::Config("youtube node_id is empty".into()));
        }
    }

    let key = youtube_publication_key(dest);
    let existing: Option<String> = db
        .with_conn({
            let key = key.clone();
            move |conn| {
                conn.query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            }
        })
        .await?;

    if let Some(raw) = existing {
        return validate_pending_replay(
            db,
            key,
            &raw,
            video_id,
            owner,
            node_id,
            src,
            dest,
            staging_dir,
            dest_root,
            monitored_source,
            reviewed,
        )
        .await;
    }

    let staged = {
        let _permit = db.acquire_byte_verify_permit(true).await?;
        prepare_media_publication(src, dest, staging_dir, dest_root).await?
    };
    // Once inserted, a pending receipt can be replayed without the original
    // caller. Only reserve the revision and digest that passed review.
    if reviewed.is_some_and(|proof| !proof.matches(&staged.prepared)) {
        staged.discard_uncommitted().await;
        return Err(MonarrError::Policy(
            "The staged YouTube file changed after review.".into(),
        ));
    }
    let file_id = Uuid::new_v4().to_string();
    let storage_receipt = staged.prepared.to_receipt(
        PublicationMode::Move,
        Some(owner.to_owned()),
        None,
        Some(video_id.to_owned()),
    );
    let receipt = YouTubePublicationReceipt {
        video: staged.prepared.clone(),
        video_id: video_id.to_owned(),
        owner: owner.to_owned(),
        node_id: node_id.map(str::to_owned),
        file_id: file_id.clone(),
        committed: false,
        retire: false,
        publication_receipt: Some(storage_receipt),
        monitored_source: monitored_source.cloned(),
    };
    let pending = serde_json::to_value(&receipt)
        .map_err(|e| MonarrError::Internal(format!("serialize youtube receipt failed: {e}")))?;
    let value_json = serde_json::to_string(&pending)
        .map_err(|e| MonarrError::Internal(format!("serialize youtube receipt failed: {e}")))?;

    let contention_existing: Option<String> = db
        .with_conn({
            let key = key.clone();
            move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let inserted = tx
                    .execute(
                        "INSERT OR IGNORE INTO kv_settings (key, value_json, updated_at)
                         VALUES (?1, ?2, ?3)",
                        params![key, value_json, Utc::now().to_rfc3339()],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if inserted == 1 {
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(None)
                } else {
                    let row: String = tx
                        .query_row(
                            "SELECT value_json FROM kv_settings WHERE key = ?1",
                            params![key],
                            |r| r.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(Some(row))
                }
            }
        })
        .await?;

    if let Some(raw) = contention_existing {
        staged.discard_uncommitted().await;
        return validate_pending_replay(
            db,
            key,
            &raw,
            video_id,
            owner,
            node_id,
            src,
            dest,
            staging_dir,
            dest_root,
            monitored_source,
            reviewed,
        )
        .await;
    }

    Ok(DurablePublication {
        key,
        pending,
        file_id,
        db: db.clone(),
        prepared: staged.prepared,
        source_roots: staged.source_roots,
        dest_roots: staged.dest_roots,
        video_id: video_id.to_owned(),
        owner: owner.to_owned(),
        node_id: node_id.map(str::to_owned),
        monitored_source: monitored_source.cloned(),
    })
}

impl DurablePublication {
    pub(crate) fn sha256_hex(&self) -> &str {
        &self.prepared.sha256
    }

    fn verify_receipt_matches(&self, receipt: &YouTubePublicationReceipt) -> Result<()> {
        if receipt.file_id != self.file_id
            || receipt.video_id != self.video_id
            || receipt.owner != self.owner
            || receipt.node_id != self.node_id
            || receipt.monitored_source != self.monitored_source
            || receipt.video != self.prepared
        {
            return Err(MonarrError::Policy(
                "youtube publication receipt no longer matches reservation".into(),
            ));
        }
        Ok(())
    }

    /// Re-verify reservation authorization, publish staged media to its final
    /// destination without rolling back on ambiguous errors, and verify bytes.
    pub(crate) async fn publish(&self) -> Result<FileIdentity> {
        self.db.check_recovery_claim().await?;
        let key = self.key.clone();
        let raw = self
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![key],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?
            .ok_or_else(|| MonarrError::Policy("youtube publication reservation missing".into()))?;

        let (_, receipt) = parse_receipt(&raw)?;
        if receipt.committed || receipt.retire {
            return Err(MonarrError::Policy(
                "youtube publication reservation already committed".into(),
            ));
        }
        self.verify_receipt_matches(&receipt)?;

        let prepared = self.prepared.clone();
        let source_roots = self.source_roots.clone();
        let dest_roots = self.dest_roots.clone();
        let permit = self.db.acquire_byte_verify_permit(true).await?;

        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let dest_root = dest_roots.first().ok_or_else(|| {
                MonarrError::Config("youtube publication missing destination root".into())
            })?;
            let source_root = source_roots.first().ok_or_else(|| {
                MonarrError::Config("youtube publication missing staging root".into())
            })?;
            ensure_dest_root_ready(dest_root).map_err(|e| {
                preserve_error_class(e, "youtube publication destination root invalid")
            })?;
            ensure_real_dir_strict(source_root, "staging root")
                .map_err(|e| preserve_error_class(e, "youtube publication staging root invalid"))?;

            prepared
                .publish_checked(&source_roots, &dest_roots, || {
                    let source_sha = sha256_regular_file(&prepared.source).map_err(|e| {
                        preserve_error_class(e, "youtube publication source digest check failed")
                    })?;
                    if source_sha != prepared.sha256 {
                        return Err(MonarrError::Storage(
                            "youtube publication source bytes changed".into(),
                        ));
                    }
                    Ok(())
                })
                .map_err(|e| preserve_error_class(e, "youtube publication publish failed"))?;
            prepared
                .verify_bytes()
                .map_err(|e| preserve_error_class(e, "youtube publication verification failed"))?;
            prepared
                .installed()
                .map_err(|e| preserve_error_class(e, "youtube publication install check failed"))
        })
        .await
        .map_err(|e| {
            MonarrError::Internal(format!(
                "youtube publication publish task failed: {}",
                if e.is_cancelled() {
                    "cancelled"
                } else {
                    "panicked"
                }
            ))
        })?
    }

    /// Verify that the DB commit succeeded and `verified_media_file` matches
    /// owner, identity, and SHA-256, then retire the staged source and delete
    /// the exact committed receipt.
    pub(crate) async fn finish(&self) -> Result<()> {
        let key = self.key.clone();
        let file_id = self.file_id.clone();
        let owner = self.owner.clone();
        let dest_str = self.prepared.destination.to_string_lossy().into_owned();

        let (raw_json, rev_sha256) = self
            .db
            .with_conn(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT value_json FROM kv_settings WHERE key = ?1",
                        params![key],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rev: Option<Vec<u8>> = conn
                    .query_row(
                        "SELECT r.sha256
                         FROM media_files f
                         JOIN catalog_items c ON c.id = f.catalog_item_id
                         JOIN media_file_revisions r ON r.media_file_id = f.id
                         WHERE f.id = ?1
                           AND f.catalog_item_id = ?2
                           AND f.path = ?3
                           AND f.superseded = 0
                           AND NOT monarr_restricted_kind(c.kind)",
                        params![file_id, owner, dest_str],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((raw, rev))
            })
            .await?;

        let raw_json = raw_json
            .ok_or_else(|| MonarrError::Policy("youtube publication receipt missing".into()))?;
        let (_, receipt) = parse_receipt(&raw_json)?;
        if !receipt.committed || !receipt.retire {
            return Err(MonarrError::Policy(
                "youtube publication is not committed".into(),
            ));
        }
        self.verify_receipt_matches(&receipt)?;

        let rev_hex = rev_sha256.map(hex::encode);
        if rev_hex.as_deref() != Some(self.prepared.sha256.as_str()) {
            return Err(MonarrError::Policy(
                "youtube publication media revision mismatch".into(),
            ));
        }

        let verified = self
            .db
            .verified_media_file(&self.file_id)
            .await?
            .ok_or_else(|| MonarrError::Policy("verified media file missing or changed".into()))?;
        if verified.id != self.file_id
            || verified.catalog_item_id != self.owner
            || verified.path != self.prepared.destination
            || verified.dev != self.prepared.staged.dev
            || verified.ino != self.prepared.staged.ino
            || verified.size_bytes != self.prepared.staged.size_bytes
        {
            return Err(MonarrError::Policy(
                "verified media file identity mismatch".into(),
            ));
        }

        let prepared = self.prepared.clone();
        let source_roots = self.source_roots.clone();
        let dest_roots = self.dest_roots.clone();
        let permit = self.db.acquire_byte_verify_permit(true).await?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let dest_root = dest_roots.first().ok_or_else(|| {
                MonarrError::Config("youtube publication missing destination root".into())
            })?;
            let source_root = source_roots.first().ok_or_else(|| {
                MonarrError::Config("youtube publication missing staging root".into())
            })?;
            ensure_dest_root_ready(dest_root).map_err(|e| {
                preserve_error_class(e, "youtube publication destination root invalid")
            })?;
            ensure_real_dir_strict(source_root, "staging root")
                .map_err(|e| preserve_error_class(e, "youtube publication staging root invalid"))?;
            prepared
                .retire_original(&source_roots, &dest_roots)
                .map_err(|e| preserve_error_class(e, "youtube publication retirement failed"))
        })
        .await
        .map_err(|e| {
            MonarrError::Internal(format!(
                "youtube publication retire task failed: {}",
                if e.is_cancelled() {
                    "cancelled"
                } else {
                    "panicked"
                }
            ))
        })??;

        let key = self.key.clone();
        self.db
            .with_conn(move |conn| {
                let deleted = conn
                    .execute(
                        "DELETE FROM kv_settings WHERE key = ?1 AND value_json = ?2",
                        params![key, raw_json],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if deleted != 1 {
                    return Err(MonarrError::Policy(
                        "youtube publication receipt changed during retirement".into(),
                    ));
                }
                Ok(())
            })
            .await
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Recovery {
    Fresh,
    Pending {
        source: PathBuf,
        destination: PathBuf,
        monitored_source: Option<MonitoredSource>,
    },
    Committed {
        file_id: String,
        destination: PathBuf,
    },
}

struct MatchedReceipt {
    key: String,
    raw: String,
    value: serde_json::Value,
    receipt: YouTubePublicationReceipt,
}

fn is_valid_youtube_publication_key(key: &str) -> bool {
    let Some(hex_part) = key.strip_prefix(YOUTUBE_PUBLICATION_KEY_PREFIX) else {
        return false;
    };
    hex_part.len() == 64
        && hex_part
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_dir_for_lookup(path: &Path, label: &str) -> Result<()> {
    validate_real_dir_path(path, label)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(MonarrError::Policy(format!(
                    "{label} must be a real directory (not a symlink)"
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(MonarrError::Storage(format!(
            "{label} unavailable ({})",
            e.kind()
        ))),
    }
}

async fn load_staging_receipt(db: &Database, staging_dir: &Path) -> Result<Option<MatchedReceipt>> {
    let rows: Vec<(String, String)> = db
        .with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT key, value_json FROM kv_settings
                     WHERE key LIKE 'publication.youtube.v1.%'
                     ORDER BY key ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mapped = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for item in mapped {
                out.push(item.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await?;

    let staging_needle = staging_dir.to_string_lossy();
    let mut matched: Option<MatchedReceipt> = None;
    for (key, raw) in rows {
        if !is_valid_youtube_publication_key(&key) {
            tracing::warn!(key = %key, "skipping corrupt youtube publication receipt key");
            continue;
        }
        let (value, receipt) = match parse_receipt(&raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                if !staging_needle.is_empty() && raw.contains(staging_needle.as_ref()) {
                    return Err(err);
                }
                tracing::warn!(key = %key, error = %err, "skipping corrupt youtube publication receipt");
                continue;
            }
        };
        if receipt.committed != receipt.retire {
            if receipt.video.source.parent() == Some(staging_dir) {
                return Err(MonarrError::Policy(
                    "corrupt youtube publication receipt state".into(),
                ));
            }
            tracing::warn!(key = %key, "skipping youtube publication receipt with mismatched committed/retire state");
            continue;
        }
        if youtube_publication_key(&receipt.video.destination) != key {
            if receipt.video.source.parent() == Some(staging_dir) {
                return Err(MonarrError::Policy(
                    "youtube publication receipt key mismatch".into(),
                ));
            }
            tracing::warn!(key = %key, "skipping youtube publication receipt with key mismatch");
            continue;
        }
        if receipt.video.source.parent() == Some(staging_dir) {
            if matched.is_some() {
                return Err(MonarrError::Policy(
                    "multiple youtube publication receipts match staging directory".into(),
                ));
            }
            matched = Some(MatchedReceipt {
                key,
                raw,
                value,
                receipt,
            });
        }
    }
    Ok(matched)
}

/// Check whether `staging_dir` already has a durable publication receipt,
/// failing closed on corrupt, mismatched, or duplicate receipts.
pub(crate) async fn has_pending_staging(db: &Database, staging_dir: &Path) -> Result<bool> {
    let staging_owned = staging_dir.to_path_buf();
    tokio::task::spawn_blocking(move || validate_dir_for_lookup(&staging_owned, "staging root"))
        .await
        .map_err(|e| MonarrError::Internal(format!("staging check task failed: {e}")))??;

    Ok(load_staging_receipt(db, staging_dir).await?.is_some())
}

/// Recover an existing durable YouTube publication receipt for `staging_dir`
/// before any downloader or filesystem mutation runs.
pub(crate) async fn recover_staging(
    db: &Database,
    video_id: &str,
    owner: Option<&str>,
    node_id: Option<&str>,
    staging_dir: &Path,
    dest_root: &Path,
) -> Result<Recovery> {
    db.check_recovery_claim().await?;
    if video_id.trim().is_empty() {
        return Err(MonarrError::Config("youtube video_id is empty".into()));
    }
    if let Some(o) = owner {
        if o.trim().is_empty() {
            return Err(MonarrError::Config("youtube catalog owner is empty".into()));
        }
    }
    if let Some(nid) = node_id {
        if nid.trim().is_empty() {
            return Err(MonarrError::Config("youtube node_id is empty".into()));
        }
    }

    let staging_owned = staging_dir.to_path_buf();
    let dest_root_owned = dest_root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        validate_dir_for_lookup(&staging_owned, "staging root")?;
        validate_dir_for_lookup(&dest_root_owned, "destination root")
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("youtube recovery validation failed: {e}")))??;

    let Some(matched) = load_staging_receipt(db, staging_dir).await? else {
        return Ok(Recovery::Fresh);
    };

    let owner = owner.ok_or_else(|| {
        MonarrError::Policy("youtube publication recovery requires resolved catalog owner".into())
    })?;

    check_receipt_identity(
        &matched.receipt,
        video_id,
        owner,
        node_id,
        &matched.receipt.video.source,
        &matched.receipt.video.destination,
    )?;

    if !matched.receipt.committed {
        let pub_handle = validate_pending_replay(
            db,
            matched.key,
            &matched.raw,
            video_id,
            owner,
            node_id,
            &matched.receipt.video.source,
            &matched.receipt.video.destination,
            Some(staging_dir),
            dest_root,
            matched.receipt.monitored_source.as_ref(),
            // Replay revalidates the recorded source revision and hashes
            // both the source and the prepared or already-installed media.
            None,
        )
        .await?;
        return Ok(Recovery::Pending {
            source: pub_handle.prepared.source,
            destination: pub_handle.prepared.destination,
            monitored_source: pub_handle.monitored_source,
        });
    }

    let storage_receipt = matched.receipt.to_storage_receipt()?;
    let prepared = matched.receipt.video.clone();
    let src_owned = prepared.source.clone();
    let staging_owned = staging_dir.to_path_buf();
    let dest_root_owned = dest_root.to_path_buf();

    let (source_roots, dest_roots) = tokio::task::spawn_blocking(move || {
        let (source_roots, dest_roots) =
            resolve_and_validate_roots(&src_owned, Some(&staging_owned), &dest_root_owned)
                .map_err(|e| preserve_error_class(e, "youtube recovery roots invalid"))?;
        storage_receipt
            .validate_paths(&source_roots, &dest_roots)
            .map_err(|e| {
                preserve_error_class(e, "youtube recovery receipt paths failed validation")
            })?;
        let _ = PreparedFile::from_receipt(&storage_receipt, &source_roots, &dest_roots).map_err(
            |e| preserve_error_class(e, "youtube recovery receipt paths failed validation"),
        )?;
        Ok::<_, MonarrError>((source_roots, dest_roots))
    })
    .await
    .map_err(|e| {
        MonarrError::Internal(format!(
            "youtube recovery root check failed: {}",
            if e.is_cancelled() {
                "cancelled"
            } else {
                "panicked"
            }
        ))
    })??;

    let pub_handle = DurablePublication {
        key: matched.key,
        pending: matched.value,
        file_id: matched.receipt.file_id,
        db: db.clone(),
        prepared: matched.receipt.video,
        source_roots,
        dest_roots,
        video_id: matched.receipt.video_id,
        owner: matched.receipt.owner,
        node_id: matched.receipt.node_id,
        monitored_source: matched.receipt.monitored_source,
    };
    pub_handle.finish().await?;

    Ok(Recovery::Committed {
        file_id: pub_handle.file_id,
        destination: pub_handle.prepared.destination,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{CatalogItem, MediaKind};
    use monarr_db::MediaFileEntry;
    use tempfile::tempdir;

    async fn setup_fixture() -> Result<(
        tempfile::TempDir,
        Database,
        PathBuf,
        PathBuf,
        PathBuf,
        PathBuf,
    )> {
        let dir = tempdir()?;
        let staging_dir = dir.path().join("staging");
        let dest_root = dir.path().join("library");
        fs::create_dir_all(&staging_dir)?;
        fs::create_dir_all(&dest_root)?;
        let src = staging_dir.join("vid-1.mp4");
        let dest = dest_root.join("Channel").join("vid-1.mp4");
        fs::write(&src, b"youtube-video-bytes-v1")?;
        let db = Database::open_in_memory()?;
        Ok((dir, db, staging_dir, dest_root, src, dest))
    }

    async fn commit_receipt_and_media(
        db: &Database,
        pub_handle: &DurablePublication,
        dest_root: &Path,
        owner: &str,
    ) -> Result<()> {
        let now = Utc::now();
        let item = CatalogItem {
            id: owner.to_owned(),
            kind: MediaKind::ChannelFeed,
            title: "Test Channel".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dest_root.to_path_buf(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await?;

        let meta = fs::metadata(&pub_handle.prepared.destination)?;
        let mut file =
            MediaFileEntry::discovered(owner, pub_handle.prepared.destination.clone(), &meta);
        file.id = pub_handle.file_id.clone();
        db.insert_media_file(&file).await?;
        let rev = Database::capture_media_revision(&file).await?;

        let key = pub_handle.key.clone();
        let mut committed = pub_handle.pending.clone();
        committed["committed"] = serde_json::json!(true);
        committed["retire"] = serde_json::json!(true);
        let committed_json =
            serde_json::to_string(&committed).map_err(|e| MonarrError::Internal(e.to_string()))?;
        let file_id = pub_handle.file_id.clone();

        db.with_conn(move |conn| {
            rev.record(conn, &file_id)?;
            conn.execute(
                "UPDATE kv_settings SET value_json = ?2, updated_at = ?3 WHERE key = ?1",
                params![key, committed_json, Utc::now().to_rfc3339()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn reviewed_publication_pins_revision_and_bytes_through_recovery() -> Result<()> {
        let (_dir, db, staging_dir, dest_root, src, dest) = setup_fixture().await?;
        // Use a whole second so restoring the original mtime does not
        // depend on the platform's timestamp setter precision.
        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let restore_mtime = || {
            OpenOptions::new()
                .write(true)
                .open(&src)?
                .set_modified(modified)
        };
        restore_mtime()?;
        let reviewed = ReviewedFile::capture(&src).await?;
        let write = |bytes: &[u8]| -> Result<()> {
            fs::write(&src, bytes)?;
            restore_mtime()?;
            Ok(())
        };
        let reserve = || {
            reserve_reviewed_publication(
                &db,
                "vid-1",
                "cat-1",
                Some("node-1"),
                &src,
                &dest,
                Some(&staging_dir),
                &dest_root,
                None,
                Some(&reviewed),
            )
        };
        let recover = || {
            recover_staging(
                &db,
                "vid-1",
                Some("cat-1"),
                Some("node-1"),
                &staging_dir,
                &dest_root,
            )
        };

        #[cfg(unix)]
        {
            // Same name, bytes and mtime, but a different inode.
            let saved = staging_dir.join("saved");
            fs::rename(&src, &saved)?;
            write(b"youtube-video-bytes-v1")?;
            assert!(matches!(reserve().await, Err(MonarrError::Policy(_))));
            assert_eq!(recover().await?, Recovery::Fresh);
            fs::rename(saved, &src)?;
        }
        // Same inode, size and mtime, but only the digest differs.
        write(b"youtube-video-bytes-v2")?;
        assert!(reviewed
            .identity
            .same_revision(&StorageEngine::inspect_file(&src)?));
        assert!(matches!(reserve().await, Err(MonarrError::Policy(_))));
        assert_eq!(recover().await?, Recovery::Fresh);
        assert_eq!(fs::read(&src)?, b"youtube-video-bytes-v2");
        assert_eq!(fs::read_dir(dest.parent().unwrap())?.count(), 0);

        write(b"youtube-video-bytes-v1")?;
        let receipt = reserve().await?;
        assert_eq!(receipt.sha256_hex(), reviewed.sha256);
        assert!(matches!(recover().await?, Recovery::Pending { .. }));
        assert_eq!(reserve().await?.file_id, receipt.file_id);
        write(b"youtube-video-bytes-v2")?;
        assert!(recover().await.is_err());
        assert!(receipt.publish().await.is_err());
        assert!(!dest.exists());
        Ok(())
    }

    #[tokio::test]
    async fn youtube_durable_reopen_pending_before_publish_unchanged_and_changed_bytes(
    ) -> Result<()> {
        let (_dir, db, staging_dir, dest_root, src, dest) = setup_fixture().await?;
        let pub1 = reserve_publication(
            &db,
            "vid-1",
            "cat-1",
            Some("node-1"),
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await?;
        assert!(pub1.key.starts_with(YOUTUBE_PUBLICATION_KEY_PREFIX));
        assert_eq!(pub1.pending["committed"], serde_json::json!(false));
        assert_eq!(pub1.pending["retire"], serde_json::json!(false));

        let pub2 = reserve_publication(
            &db,
            "vid-1",
            "cat-1",
            Some("node-1"),
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await?;
        assert_eq!(pub2.key, pub1.key);
        assert_eq!(pub2.file_id, pub1.file_id);
        assert_eq!(pub2.pending, pub1.pending);

        let wrong_owner = reserve_publication(
            &db,
            "vid-1",
            "cat-other",
            Some("node-1"),
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await;
        assert!(wrong_owner.is_err());

        fs::write(&src, b"youtube-video-bytes-v2")?;
        let changed = reserve_publication(
            &db,
            "vid-1",
            "cat-1",
            Some("node-1"),
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await;
        assert!(changed.is_err());
        assert!(src.exists());
        Ok(())
    }

    #[tokio::test]
    async fn youtube_durable_reopen_pending_after_publish_unchanged_and_changed_bytes() -> Result<()>
    {
        let (_dir, db, staging_dir, dest_root, src, dest) = setup_fixture().await?;
        let pub1 = reserve_publication(
            &db,
            "vid-1",
            "cat-1",
            None,
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await?;
        let id1 = pub1.publish().await?;
        assert!(dest.exists());
        assert!(src.exists());

        let pub2 = reserve_publication(
            &db,
            "vid-1",
            "cat-1",
            None,
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await?;
        assert_eq!(pub2.key, pub1.key);
        assert_eq!(pub2.file_id, pub1.file_id);
        let id2 = pub2.publish().await?;
        assert_eq!(id2, id1);

        fs::write(&dest, b"tampered-dest-bytes-!!")?;
        let tampered = reserve_publication(
            &db,
            "vid-1",
            "cat-1",
            None,
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await;
        assert!(tampered.is_err());
        assert!(dest.exists());
        Ok(())
    }

    #[tokio::test]
    async fn youtube_durable_no_retirement_prior_to_db_transition() -> Result<()> {
        let (_dir, db, staging_dir, dest_root, src, dest) = setup_fixture().await?;
        let pub1 = reserve_publication(
            &db,
            "vid-1",
            "cat-1",
            Some("node-1"),
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await?;
        pub1.publish().await?;

        let pre_commit_finish = pub1.finish().await;
        assert!(pre_commit_finish.is_err());
        assert!(src.exists());
        assert!(dest.exists());

        commit_receipt_and_media(&db, &pub1, &dest_root, "cat-1").await?;
        pub1.finish().await?;
        assert!(!src.exists());
        assert!(dest.exists());

        let key = pub1.key.clone();
        let remaining: Option<String> = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        assert!(remaining.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn youtube_recovery_pending_receipt_after_reopen_and_fresh_queued() -> Result<()> {
        let (_dir, db, staging_dir, dest_root, src, dest) = setup_fixture().await?;
        assert!(!has_pending_staging(&db, &staging_dir).await?);
        assert_eq!(
            recover_staging(&db, "vid-1", None, Some("node-1"), &staging_dir, &dest_root).await?,
            Recovery::Fresh
        );

        let pin = MonitoredSource::Automatic {
            channel_id: "UCAAAAAAAAAAAAAAAAAAAAAA".into(),
            language: "es".into(),
        };
        let pub1 = reserve_publication_with_source(
            &db,
            "vid-1",
            "cat-1",
            Some("node-1"),
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
            Some(&pin),
        )
        .await?;
        assert!(has_pending_staging(&db, &staging_dir).await?);

        let hold =
            recover_staging(&db, "vid-1", None, Some("node-1"), &staging_dir, &dest_root).await;
        assert!(matches!(hold, Err(MonarrError::Policy(_))));

        let recovered = recover_staging(
            &db,
            "vid-1",
            Some("cat-1"),
            Some("node-1"),
            &staging_dir,
            &dest_root,
        )
        .await?;
        assert_eq!(
            recovered,
            Recovery::Pending {
                source: src.clone(),
                destination: dest.clone(),
                monitored_source: Some(pin.clone()),
            }
        );

        let Recovery::Pending {
            source,
            destination,
            monitored_source,
        } = recovered
        else {
            unreachable!();
        };
        // A manual retry cannot silently strip the recorded audio requirement.
        assert!(matches!(
            reserve_publication(
                &db,
                "vid-1",
                "cat-1",
                Some("node-1"),
                &source,
                &destination,
                Some(&staging_dir),
                &dest_root,
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        let pub2 = reserve_publication_with_source(
            &db,
            "vid-1",
            "cat-1",
            Some("node-1"),
            &source,
            &destination,
            Some(&staging_dir),
            &dest_root,
            monitored_source.as_ref(),
        )
        .await?;
        assert_eq!(pub2.key, pub1.key);
        assert_eq!(pub2.file_id, pub1.file_id);

        pub2.publish().await?;
        let recovered_after_publish = recover_staging(
            &db,
            "vid-1",
            Some("cat-1"),
            Some("node-1"),
            &staging_dir,
            &dest_root,
        )
        .await?;
        assert_eq!(
            recovered_after_publish,
            Recovery::Pending {
                source: src,
                destination: dest,
                monitored_source: Some(pin.clone()),
            }
        );
        Ok(())
    }

    #[tokio::test]
    async fn youtube_recovery_rejects_source_swap_without_deleting_source() -> Result<()> {
        let (_dir, db, staging_dir, dest_root, src, dest) = setup_fixture().await?;
        let _pub1 = reserve_publication(
            &db,
            "vid-1",
            "cat-1",
            Some("node-1"),
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await?;

        fs::write(&src, b"swapped-source-bytes-v2")?;
        let res = recover_staging(
            &db,
            "vid-1",
            Some("cat-1"),
            Some("node-1"),
            &staging_dir,
            &dest_root,
        )
        .await;
        assert!(res.is_err());
        assert_eq!(fs::read(&src)?, b"swapped-source-bytes-v2");
        Ok(())
    }

    #[tokio::test]
    async fn youtube_recovery_committed_cleanup_with_and_without_retired_source() -> Result<()> {
        let (_dir, db, staging_dir, dest_root, src, dest) = setup_fixture().await?;
        let pub1 = reserve_publication(
            &db,
            "vid-1",
            "cat-1",
            Some("node-1"),
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await?;
        pub1.publish().await?;
        commit_receipt_and_media(&db, &pub1, &dest_root, "cat-1").await?;

        let recovered = recover_staging(
            &db,
            "vid-1",
            Some("cat-1"),
            Some("node-1"),
            &staging_dir,
            &dest_root,
        )
        .await?;
        assert_eq!(
            recovered,
            Recovery::Committed {
                file_id: pub1.file_id.clone(),
                destination: dest.clone(),
            }
        );
        assert!(!src.exists());
        assert!(dest.exists());
        assert!(!has_pending_staging(&db, &staging_dir).await?);
        assert_eq!(
            recover_staging(
                &db,
                "vid-1",
                Some("cat-1"),
                Some("node-1"),
                &staging_dir,
                &dest_root,
            )
            .await?,
            Recovery::Fresh
        );

        // Also handle committed receipt when source was already retired before recovery.
        let src2 = staging_dir.join("vid-2.mp4");
        let dest2 = dest_root.join("Channel").join("vid-2.mp4");
        fs::write(&src2, b"youtube-video-bytes-v2")?;
        let pub2 = reserve_publication(
            &db,
            "vid-2",
            "cat-1",
            Some("node-2"),
            &src2,
            &dest2,
            Some(&staging_dir),
            &dest_root,
        )
        .await?;
        pub2.publish().await?;
        commit_receipt_and_media(&db, &pub2, &dest_root, "cat-1").await?;
        fs::remove_file(&src2)?;

        let recovered2 = recover_staging(
            &db,
            "vid-2",
            Some("cat-1"),
            Some("node-2"),
            &staging_dir,
            &dest_root,
        )
        .await?;
        assert_eq!(
            recovered2,
            Recovery::Committed {
                file_id: pub2.file_id.clone(),
                destination: dest2.clone(),
            }
        );
        assert!(dest2.exists());
        assert!(!has_pending_staging(&db, &staging_dir).await?);
        Ok(())
    }

    #[tokio::test]
    async fn youtube_recovery_rejects_mismatched_owner_and_committed_mismatch_without_source_deletion(
    ) -> Result<()> {
        let (_dir, db, staging_dir, dest_root, src, dest) = setup_fixture().await?;
        let pub1 = reserve_publication(
            &db,
            "vid-1",
            "cat-1",
            Some("node-1"),
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await?;

        assert!(matches!(
            recover_staging(
                &db,
                "vid-1",
                Some("cat-other"),
                Some("node-1"),
                &staging_dir,
                &dest_root,
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            recover_staging(
                &db,
                "vid-other",
                Some("cat-1"),
                Some("node-1"),
                &staging_dir,
                &dest_root,
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            recover_staging(
                &db,
                "vid-1",
                Some("cat-1"),
                Some("node-other"),
                &staging_dir,
                &dest_root,
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(src.exists());

        // Committed mismatch must not delete source or receipt.
        pub1.publish().await?;
        commit_receipt_and_media(&db, &pub1, &dest_root, "cat-1").await?;

        assert!(matches!(
            recover_staging(
                &db,
                "vid-1",
                Some("cat-other"),
                Some("node-1"),
                &staging_dir,
                &dest_root,
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(src.exists());

        // Even with matching owner, if DB media_files does not match, source must remain intact.
        let file_id = pub1.file_id.clone();
        db.with_conn(move |conn| {
            conn.execute("DELETE FROM media_files WHERE id = ?1", params![file_id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;

        assert!(matches!(
            recover_staging(
                &db,
                "vid-1",
                Some("cat-1"),
                Some("node-1"),
                &staging_dir,
                &dest_root,
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(src.exists());
        assert!(has_pending_staging(&db, &staging_dir).await?);
        Ok(())
    }

    #[tokio::test]
    async fn youtube_recovery_rejects_ambiguity_and_corrupt_receipts() -> Result<()> {
        let (_dir, db, staging_dir, dest_root, src, dest) = setup_fixture().await?;
        let _pub1 = reserve_publication(
            &db,
            "vid-1",
            "cat-1",
            Some("node-1"),
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await?;

        let src2 = staging_dir.join("vid-2.mp4");
        let dest2 = dest_root.join("Channel").join("vid-2.mp4");
        fs::write(&src2, b"youtube-video-bytes-v2")?;
        let _pub2 = reserve_publication(
            &db,
            "vid-2",
            "cat-1",
            Some("node-2"),
            &src2,
            &dest2,
            Some(&staging_dir),
            &dest_root,
        )
        .await?;

        assert!(matches!(
            has_pending_staging(&db, &staging_dir).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            recover_staging(
                &db,
                "vid-1",
                Some("cat-1"),
                Some("node-1"),
                &staging_dir,
                &dest_root,
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(src.exists());
        assert!(src2.exists());

        // Corrupt key/JSON must fail closed.
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO kv_settings (key, value_json, updated_at)
                 VALUES (?1, ?2, ?3)",
                params![
                    format!("{YOUTUBE_PUBLICATION_KEY_PREFIX}not-a-sha256"),
                    "{}",
                    Utc::now().to_rfc3339()
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;

        assert!(matches!(
            has_pending_staging(&db, &staging_dir).await,
            Err(MonarrError::Policy(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn youtube_replay_and_recovery_errors_redact_paths_and_preserve_error_class() -> Result<()>
    {
        let (_dir, db, staging_dir, dest_root, src, dest) = setup_fixture().await?;
        let pub1 = reserve_publication(
            &db,
            "vid-1",
            "cat-1",
            Some("node-1"),
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await?;

        // Source byte tampering before publish must fail closed with Storage error and no raw paths.
        fs::write(&src, b"tampered-source-bytes")?;
        let replay_src_err = reserve_publication(
            &db,
            "vid-1",
            "cat-1",
            Some("node-1"),
            &src,
            &dest,
            Some(&staging_dir),
            &dest_root,
        )
        .await
        .err()
        .expect("tampered source replay must fail");
        assert!(matches!(replay_src_err, MonarrError::Storage(_)));
        let replay_src_msg = replay_src_err.to_string();
        assert!(!replay_src_msg.contains(&*staging_dir.to_string_lossy()));
        assert!(!replay_src_msg.contains(&*dest_root.to_string_lossy()));
        assert!(!replay_src_msg.contains(&*src.to_string_lossy()));
        assert!(!replay_src_msg.contains(&*dest.to_string_lossy()));
        assert_eq!(fs::read(&src)?, b"tampered-source-bytes");

        // Destination byte tampering after publish must fail closed with Storage error and no raw paths.
        let (_dir2, db2, staging_dir2, dest_root2, src2, dest2) = setup_fixture().await?;
        let pub2 = reserve_publication(
            &db2,
            "vid-2",
            "cat-1",
            Some("node-1"),
            &src2,
            &dest2,
            Some(&staging_dir2),
            &dest_root2,
        )
        .await?;
        pub2.publish().await?;
        fs::write(&dest2, b"tampered-dest-bytes")?;

        let recov_dest_err = recover_staging(
            &db2,
            "vid-2",
            Some("cat-1"),
            Some("node-1"),
            &staging_dir2,
            &dest_root2,
        )
        .await
        .expect_err("tampered destination recovery must fail");
        assert!(matches!(recov_dest_err, MonarrError::Storage(_)));
        let recov_dest_msg = recov_dest_err.to_string();
        assert!(!recov_dest_msg.contains(&*staging_dir2.to_string_lossy()));
        assert!(!recov_dest_msg.contains(&*dest_root2.to_string_lossy()));
        assert!(!recov_dest_msg.contains(&*src2.to_string_lossy()));
        assert!(!recov_dest_msg.contains(&*dest2.to_string_lossy()));
        assert!(src2.exists());
        assert_eq!(fs::read(&dest2)?, b"tampered-dest-bytes");
        drop(pub1);
        Ok(())
    }

    #[test]
    fn preserve_error_class_preserves_insufficient_par2_recovery() {
        let preserved =
            preserve_error_class(MonarrError::InsufficientPar2Recovery, "redacted reason");
        assert!(matches!(preserved, MonarrError::InsufficientPar2Recovery));
    }
}
