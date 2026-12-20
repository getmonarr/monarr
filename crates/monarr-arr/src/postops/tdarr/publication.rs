use super::{
    cow_output_path, cow_output_path_with_ext, inspect_source, transcode_policy_revision,
    StagedOutput, TranscodeActionMode, TranscodeEngine,
};
use chrono::{SecondsFormat, Utc};
use monarr_core::{MonarrError, Result};
use monarr_db::rusqlite::{
    params, Connection, Error as SqlError, OptionalExtension, TransactionBehavior,
};
use monarr_db::{Database, MediaFileEntry, MediaRevision, PostprocessJobV2Row};
use monarr_storage::{FileIdentity, RecycleLocation, StorageEngine};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

const INTENT_KEY_PREFIX: &str = "publication.transcode.v1.";
const REVERSE_INTENT_KEY_PREFIX: &str = "publication.transcode.reverse_intent.v1.";
const RECEIPT_KEY_PREFIX: &str = "publication.transcode.receipt.v1.";
const REVERSED_KEY_PREFIX: &str = "publication.transcode.reversed.v1.";
const ACTIVE_RECEIPT_KEY_PREFIX: &str = "publication.transcode.active.v1.";
const JOB_RECEIPT_KEY_PREFIX: &str = "publication.transcode.job.v1.";
const REVERT_ROOT_DIR: &str = ".monarr-revert";

fn check_movie_scope(file: &MediaFileEntry, path: &Path) -> Result<()> {
    if monarr_core::movie_owner::current()?.is_some_and(|o| {
        o.item_id == file.catalog_item_id || o.overlaps(&file.path) || o.overlaps(path)
    }) {
        return Err(monarr_core::movie_owner::denied());
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct TranscodePublicationIntent {
    #[serde(default)]
    pub(super) publication_id: String,
    pub(super) mode: TranscodeActionMode,
    pub(super) original: MediaFileEntry,
    pub(super) produced: MediaFileEntry,
    pub(super) destination: PathBuf,
    pub(super) stage_path: PathBuf,
    pub(super) backup_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) revert_backup_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) original_identity: Option<FileIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) produced_identity: Option<FileIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) lease_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) policy_revision: Option<String>,
    pub(super) original_sha256: String,
    pub(super) produced_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscodePublicationReceipt {
    pub publication_id: String,
    pub mode: TranscodeActionMode,
    pub catalog_item_id: String,
    pub original: MediaFileEntry,
    pub produced: MediaFileEntry,
    pub original_identity: FileIdentity,
    pub produced_identity: FileIdentity,
    pub destination: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub original_sha256: String,
    pub produced_sha256: String,
    pub job_id: Option<String>,
    pub lease_owner: Option<String>,
    pub policy_revision: Option<String>,
    pub committed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reversed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ActivePublicationPointer {
    pub(super) publication_id: String,
    pub(super) produced_media_file_id: String,
    pub(super) original_sha256: String,
    pub(super) produced_sha256: String,
    pub(super) policy_revision: Option<String>,
    pub(super) mode: TranscodeActionMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct JobPublicationPointer {
    pub(super) publication_id: String,
    pub(super) media_file_id: String,
    pub(super) reversed: bool,
}

#[derive(Debug, Clone)]
pub struct ReverseTranscodePublicationRequest<'a> {
    pub publication_id: &'a str,
    pub expected_catalog_item_id: &'a str,
    pub expected_media_file_id: &'a str,
    pub expected_job_id: Option<&'a str>,
    pub expected_lease_owner: Option<&'a str>,
    pub active_reverse_lease: Option<(&'a str, &'a str)>,
    pub allowed_media_roots: Option<&'a [PathBuf]>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscodeReverseOutcome {
    pub publication_id: String,
    pub mode: TranscodeActionMode,
    pub catalog_item_id: String,
    pub restored_media_file_id: String,
    pub removed_media_file_id: Option<String>,
    pub restored_path: PathBuf,
    pub restored_sha256: String,
    pub dry_run: bool,
    pub reversed: bool,
    pub reversible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TranscodeReverseIntent {
    publication_id: String,
    receipt_key: String,
    receipt: TranscodePublicationReceipt,
    raw_receipt_json: String,
    produced_backup_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_lease_owner: Option<String>,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevertBackupGcPolicy {
    pub max_age_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_bytes: Option<u64>,
    pub max_removals: usize,
    #[serde(default)]
    pub allowed_media_roots: Vec<PathBuf>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevertBackupGcEntry {
    pub publication_id: String,
    pub backup_path: PathBuf,
    pub size_bytes: u64,
    pub committed_at: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevertBackupGcReport {
    pub dry_run: bool,
    pub scanned_receipts: usize,
    pub candidate_count: usize,
    pub candidate_bytes: u64,
    pub removed_count: usize,
    pub reclaimed_bytes: u64,
    pub skipped_count: usize,
    pub entries: Vec<RevertBackupGcEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DbPublicationState {
    Committed,
    Uncommitted,
}

struct PublicationTxParams<'a> {
    intent_key: &'a str,
    intent_json: &'a str,
    publication_id: &'a str,
    file: &'a MediaFileEntry,
    source: &'a Path,
    produced: &'a FileIdentity,
    produced_entry: &'a MediaFileEntry,
    revision: &'a MediaRevision,
    source_sha: &'a str,
    mode: TranscodeActionMode,
    original: Option<&'a FileIdentity>,
    original_identity: &'a FileIdentity,
    backup_path: Option<&'a Path>,
    revert_backup_path: Option<&'a Path>,
    dest: &'a Path,
    active_job_id: Option<&'a str>,
    expected_lease: Option<(&'a str, &'a str)>,
    receipt_lease_owner: Option<&'a str>,
    policy_revision: Option<&'a str>,
}

fn db_error(e: SqlError) -> MonarrError {
    MonarrError::Database(e.to_string())
}

pub(super) fn intent_key_for(source_id: &str) -> String {
    format!("{INTENT_KEY_PREFIX}{source_id}")
}

fn reverse_intent_key_for(source_id: &str) -> String {
    format!("{REVERSE_INTENT_KEY_PREFIX}{source_id}")
}

fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let dir_path = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        let dir_file = std::fs::File::open(dir_path)?;
        if let Err(err) = dir_file.sync_all() {
            if !matches!(
                err.kind(),
                std::io::ErrorKind::InvalidInput
                    | std::io::ErrorKind::ReadOnlyFilesystem
                    | std::io::ErrorKind::Unsupported
            ) {
                return Err(err.into());
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

fn receipt_key_for(publication_id: &str) -> String {
    format!("{RECEIPT_KEY_PREFIX}{publication_id}")
}

fn reversed_key_for(publication_id: &str) -> String {
    format!("{REVERSED_KEY_PREFIX}{publication_id}")
}

fn active_receipt_key_for(media_file_id: &str) -> String {
    format!("{ACTIVE_RECEIPT_KEY_PREFIX}{media_file_id}")
}

fn job_receipt_key_for(job_id: &str) -> String {
    format!("{JOB_RECEIPT_KEY_PREFIX}{job_id}")
}

fn parse_canonical_uuid(raw: &str, label: &str) -> Result<String> {
    let trimmed = raw.trim();
    let parsed = Uuid::parse_str(trimmed)
        .ok()
        .filter(|u| u.to_string() == trimmed)
        .ok_or_else(|| MonarrError::Policy(format!("invalid {label} UUID")))?;
    Ok(parsed.to_string())
}

fn revert_backup_path_for(source: &Path, publication_id: &str) -> Result<PathBuf> {
    let parent = source.parent().ok_or_else(|| {
        MonarrError::Policy("transcode source path missing parent directory".into())
    })?;
    Ok(parent
        .join(REVERT_ROOT_DIR)
        .join(publication_id)
        .join("original"))
}

fn parent_dev_ino(dir: &Path) -> Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.is_dir() {
            return Err(MonarrError::Policy(format!(
                "expected real directory at '{}'",
                dir.display()
            )));
        }
        Ok((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.is_dir() {
            return Err(MonarrError::Policy(format!(
                "expected real directory at '{}'",
                dir.display()
            )));
        }
        Ok((0, 0))
    }
}

fn validate_private_dir_on_device(dir: &Path, expected_dev: u64) -> Result<()> {
    if !has_clean_abs_path(dir) {
        return Err(MonarrError::Policy(format!(
            "transcode revert directory '{}' must be clean and absolute",
            dir.display()
        )));
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(MonarrError::Policy(format!(
            "transcode revert path '{}' is not a real directory",
            dir.display()
        )));
    }
    if std::fs::canonicalize(dir)? != dir {
        return Err(MonarrError::Policy(format!(
            "transcode revert directory '{}' has symlinked ancestor",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != expected_dev || (meta.mode() & 0o077) != 0 {
            return Err(MonarrError::Policy(format!(
                "transcode revert directory '{}' must be private (0700) on the same filesystem",
                dir.display()
            )));
        }
    }
    #[cfg(not(unix))]
    let _ = expected_dev;
    Ok(())
}

fn ensure_private_dir_on_device(dir: &Path, expected_dev: u64) -> Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(_) => validate_private_dir_on_device(dir, expected_dev),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(dir) {
                Ok(()) => {}
                Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(create_err) => return Err(create_err.into()),
            }
            validate_private_dir_on_device(dir, expected_dev)
        }
        Err(e) => Err(e.into()),
    }
}

fn validate_revert_target_before_replace(
    source: &Path,
    expected_dev: u64,
    revert_backup_path: Option<&Path>,
) -> Result<()> {
    let backup = revert_backup_path.ok_or_else(|| {
        MonarrError::Policy(
            "destructive in-place transcode refused: missing reversible backup path".into(),
        )
    })?;
    let pub_dir = backup.parent().ok_or_else(|| {
        MonarrError::Policy("invalid transcode revert backup path: missing publication dir".into())
    })?;
    let revert_root = pub_dir.parent().ok_or_else(|| {
        MonarrError::Policy("invalid transcode revert backup path: missing revert root".into())
    })?;
    if revert_root.file_name().and_then(|n| n.to_str()) != Some(REVERT_ROOT_DIR)
        || revert_root.parent() != source.parent()
    {
        return Err(MonarrError::Policy(
            "transcode revert directory must reside directly under source parent".into(),
        ));
    }
    ensure_not_symlink(revert_root)?;
    if path_exists_no_follow(revert_root)? {
        validate_private_dir_on_device(revert_root, expected_dev)?;
    }
    if path_exists_no_follow(pub_dir)? || path_exists_no_follow(backup)? {
        return Err(MonarrError::Policy(
            "transcode revert backup slot already occupied, refusing overwrite".into(),
        ));
    }
    ensure_private_dir_on_device(revert_root, expected_dev)?;
    ensure_private_dir_on_device(pub_dir, expected_dev)?;
    Ok(())
}

fn cleanup_empty_revert_dir(revert_backup_path: &Path) {
    if let Some(pub_dir) = revert_backup_path.parent() {
        let _ = std::fs::remove_dir(pub_dir);
        if let Some(revert_root) = pub_dir.parent() {
            if revert_root.file_name().and_then(|n| n.to_str()) == Some(REVERT_ROOT_DIR) {
                let _ = std::fs::remove_dir(revert_root);
            }
        }
    }
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn path_exists_no_follow(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn has_clean_abs_path(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
}

fn ensure_owned_scratch_dir(stage_path: &Path) -> Result<()> {
    if !has_clean_abs_path(stage_path) {
        return Err(MonarrError::Policy(
            "transcode stage path must be clean and absolute".into(),
        ));
    }
    let stage_dir = stage_path.parent().ok_or_else(|| {
        MonarrError::Policy("transcode stage path missing parent directory".into())
    })?;
    let stage_dir_name = stage_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| MonarrError::Policy("invalid transcode stage directory name".into()))?;
    let uuid_str = stage_dir_name
        .strip_prefix(".monarr-transcode-")
        .ok_or_else(|| MonarrError::Policy("invalid transcode stage directory prefix".into()))?;
    if Uuid::parse_str(uuid_str).is_err() {
        return Err(MonarrError::Policy(
            "invalid transcode stage directory uuid".into(),
        ));
    }
    match std::fs::symlink_metadata(stage_dir) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(MonarrError::Policy(
                    "transcode stage directory is not a real directory".into(),
                ));
            }
            let parent = stage_dir.parent().ok_or_else(|| {
                MonarrError::Policy("transcode stage directory missing parent".into())
            })?;
            if !std::fs::symlink_metadata(parent)?.is_dir() {
                return Err(MonarrError::Policy(
                    "transcode stage parent is not a real directory".into(),
                ));
            }
            if std::fs::canonicalize(stage_dir)? != stage_dir {
                return Err(MonarrError::Policy(
                    "transcode stage directory has symlinked ancestor".into(),
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn ensure_not_symlink(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(MonarrError::Policy(format!(
                    "transcode path '{}' is a symlink",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn inspect_regular_matching(path: &Path, expected: &FileIdentity) -> Result<FileIdentity> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(MonarrError::Policy(format!(
            "transcode path '{}' is not a regular file",
            path.display()
        )));
    }
    let actual = StorageEngine::inspect_file(path)?;
    if (actual.dev, actual.ino, actual.size_bytes)
        != (expected.dev, expected.ino, expected.size_bytes)
    {
        return Err(MonarrError::Policy(format!(
            "transcode file identity mismatch at '{}'",
            path.display()
        )));
    }
    Ok(actual)
}

fn identity_from_entry(entry: &MediaFileEntry) -> FileIdentity {
    FileIdentity {
        dev: entry.dev,
        ino: entry.ino,
        nlink: 1,
        size_bytes: entry.size_bytes,
        modified_at: entry.imported_at,
    }
}

fn validate_intent(
    intent: &TranscodePublicationIntent,
    file: &MediaFileEntry,
    source: &Path,
) -> Result<()> {
    let copy = match intent.mode {
        TranscodeActionMode::CopyOnWrite => true,
        TranscodeActionMode::SafeInPlace => false,
        TranscodeActionMode::Block => {
            return Err(MonarrError::Policy(
                "invalid blocked transcode publication intent".into(),
            ));
        }
    };

    if intent.original.id != file.id
        || intent.original.catalog_item_id != file.catalog_item_id
        || intent.original.path != file.path
        || !is_valid_sha256_hex(&intent.original_sha256)
        || !is_valid_sha256_hex(&intent.produced_sha256)
    {
        return Err(MonarrError::Policy(
            "transcode publication intent does not match catalog file".into(),
        ));
    }

    if !has_clean_abs_path(&file.path)
        || !has_clean_abs_path(source)
        || !std::fs::symlink_metadata(&file.path)?.is_file()
        || std::fs::canonicalize(&file.path)? != source
        || std::fs::canonicalize(source)? != source
    {
        return Err(MonarrError::Policy(
            "transcode source path changed or is not a regular file".into(),
        ));
    }

    if copy {
        if intent.produced.id.is_empty() || intent.produced.id == file.id {
            return Err(MonarrError::Policy(
                "invalid copy-on-write produced file id in intent".into(),
            ));
        }
    } else if intent.produced.id != file.id {
        return Err(MonarrError::Policy(
            "invalid in-place produced file id in intent".into(),
        ));
    }

    if intent.produced.catalog_item_id != file.catalog_item_id {
        return Err(MonarrError::Policy(
            "transcode produced catalog item mismatch in intent".into(),
        ));
    }

    let expected_ext = intent
        .destination
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| matches!(e.to_ascii_lowercase().as_str(), "mkv" | "mp4"))
        .map(|e| e.to_ascii_lowercase());
    let expected_produced_path = if copy {
        let same_ext = cow_output_path(&file.path);
        if intent.produced.path == same_ext {
            same_ext
        } else if let Some(ref ext) = expected_ext {
            cow_output_path_with_ext(&file.path, Some(ext.as_str()))
        } else {
            same_ext
        }
    } else {
        file.path.clone()
    };
    let expected_dest = if copy {
        let same_ext = cow_output_path(source);
        if intent.destination == same_ext {
            same_ext
        } else if let Some(ref ext) = expected_ext {
            cow_output_path_with_ext(source, Some(ext.as_str()))
        } else {
            same_ext
        }
    } else {
        source.to_path_buf()
    };
    if !has_clean_abs_path(&intent.produced.path)
        || !has_clean_abs_path(&intent.destination)
        || intent.produced.path != expected_produced_path
        || intent.destination != expected_dest
    {
        return Err(MonarrError::Policy(
            "transcode destination path mismatch in intent".into(),
        ));
    }

    ensure_owned_scratch_dir(&intent.stage_path)?;
    let stage_dir = intent.stage_path.parent().ok_or_else(|| {
        MonarrError::Policy("transcode stage path missing parent directory".into())
    })?;
    if stage_dir.parent() != source.parent() {
        return Err(MonarrError::Policy(
            "transcode stage directory outside source parent".into(),
        ));
    }

    let ext = intent
        .destination
        .extension()
        .and_then(|e| e.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("mkv");
    let expected_stage_name = format!("output.{ext}");
    if intent.stage_path.file_name().and_then(|n| n.to_str()) != Some(expected_stage_name.as_str())
    {
        return Err(MonarrError::Policy(
            "invalid transcode stage file name in intent".into(),
        ));
    }

    let pub_id = parse_canonical_uuid(&intent.publication_id, "transcode publication")?;
    let expected_revert = if copy {
        None
    } else {
        Some(revert_backup_path_for(source, &pub_id)?)
    };
    if intent.revert_backup_path != expected_revert {
        return Err(MonarrError::Policy(
            "destructive in-place transcode missing reversible backup path, retained for review"
                .into(),
        ));
    }

    let expected_backup = if copy {
        None
    } else {
        Some(stage_dir.join("original"))
    };
    if intent.backup_path != expected_backup {
        return Err(MonarrError::Policy(
            "invalid transcode backup path in intent".into(),
        ));
    }

    ensure_not_symlink(source)?;
    ensure_not_symlink(&intent.destination)?;
    ensure_not_symlink(&intent.produced.path)?;
    ensure_not_symlink(stage_dir)?;
    ensure_not_symlink(&intent.stage_path)?;
    if let Some(ref backup) = intent.backup_path {
        ensure_not_symlink(backup)?;
    }
    if let Some(ref revert_backup) = intent.revert_backup_path {
        if let Some(pub_dir) = revert_backup.parent() {
            if let Some(revert_root) = pub_dir.parent() {
                ensure_not_symlink(revert_root)?;
            }
            ensure_not_symlink(pub_dir)?;
        }
        ensure_not_symlink(revert_backup)?;
    }

    Ok(())
}

fn commit_publication_tx<F, R>(
    conn: &mut Connection,
    params_tx: &PublicationTxParams<'_>,
    pre_commit_fs: F,
    on_commit_err: R,
) -> Result<()>
where
    F: FnOnce() -> Result<()>,
    R: FnOnce() -> Result<()>,
{
    let copy = params_tx.mode == TranscodeActionMode::CopyOnWrite;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let lease_now_s = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);

    if let Some((job_id, lease_owner)) = params_tx.expected_lease {
        let owns_lease: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM postprocess_jobs
                    WHERE id = ?1
                      AND status = 'running'
                      AND lease_owner = ?2
                      AND dry_run = 0
                      AND lease_expires_at IS NOT NULL
                      AND julianday(lease_expires_at) > julianday(?3)
                )",
                params![job_id, lease_owner, lease_now_s],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if !owns_lease {
            return Err(MonarrError::Policy(
                "postprocess job lost its claim (lease expired or lost before transcode commit)"
                    .into(),
            ));
        }
    } else {
        let foreign_live_lease: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM postprocess_jobs
                    WHERE media_file_id = ?1
                      AND status = 'running'
                      AND dry_run = 0
                      AND lease_expires_at IS NOT NULL
                      AND julianday(lease_expires_at) > julianday(?2)
                      AND (?3 IS NULL OR id != ?3)
                )",
                params![params_tx.file.id, lease_now_s, params_tx.active_job_id],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if foreign_live_lease {
            return Err(MonarrError::Policy(
                "cannot commit transcode while another worker holds an active lease".into(),
            ));
        }
    }

    let intent_untouched: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1 AND value_json=?2)",
            params![params_tx.intent_key, params_tx.intent_json],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if !intent_untouched {
        return Err(MonarrError::Policy(
            "transcode publication intent missing or modified".into(),
        ));
    }

    let valid: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM media_file_revisions r JOIN media_files f
                ON f.id=r.media_file_id WHERE f.id=?1 AND f.catalog_item_id=?2
                AND lower(hex(r.sha256))=?3 AND f.superseded=0)",
            params![
                params_tx.file.id,
                params_tx.file.catalog_item_id,
                params_tx.source_sha
            ],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if !valid {
        return Err(MonarrError::Policy(
            "transcode source revision changed".into(),
        ));
    }

    let published = &params_tx.produced_entry.id;
    let changed = if copy {
        tx.execute(
            "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino,
                quality_label, score, imported_at, superseded)
             SELECT ?1, catalog_item_id, ?2, ?3, ?4, ?5, quality_label, score, ?6, 0
             FROM media_files WHERE id=?7 AND path=?8 AND dev=?9 AND ino=?10 AND superseded=0",
            params![
                published,
                params_tx.produced_entry.path.to_string_lossy(),
                params_tx.produced.size_bytes as i64,
                params_tx.produced.dev as i64,
                params_tx.produced.ino as i64,
                Utc::now().to_rfc3339(),
                params_tx.file.id,
                params_tx.file.path.to_string_lossy(),
                params_tx.file.dev as i64,
                params_tx.file.ino as i64
            ],
        )
    } else {
        tx.execute(
            "UPDATE media_files SET size_bytes=?1, dev=?2, ino=?3
             WHERE id=?4 AND path=?5 AND dev=?6 AND ino=?7 AND superseded=0
             AND NOT EXISTS (SELECT 1 FROM transfer_bindings b
                 WHERE b.info_hash=media_files.source_info_hash COLLATE NOCASE AND b.hnr_protected=1)",
            params![
                params_tx.produced.size_bytes as i64,
                params_tx.produced.dev as i64,
                params_tx.produced.ino as i64,
                params_tx.file.id,
                params_tx.file.path.to_string_lossy(),
                params_tx.file.dev as i64,
                params_tx.file.ino as i64
            ],
        )
    }
    .map_err(db_error)?;

    if changed != 1 {
        return Err(MonarrError::Policy(
            "transcode source or protection changed".into(),
        ));
    }

    if let Some(original) = params_tx.original {
        let current = inspect_source(params_tx.file, params_tx.source)?;
        if current.modified_at != original.modified_at
            || current.nlink != original.nlink
            || (!copy && current.nlink != 1)
        {
            return Err(MonarrError::Policy(
                "transcode source or protection changed".into(),
            ));
        }
    } else if copy {
        let _ = inspect_source(params_tx.file, params_tx.source)?;
        let dest_id = inspect_regular_matching(params_tx.dest, params_tx.produced)?;
        if dest_id.modified_at != params_tx.produced.modified_at {
            return Err(MonarrError::Policy(
                "installed transcode destination modified during recovery".into(),
            ));
        }
    } else {
        let backup = params_tx.backup_path.ok_or_else(|| {
            MonarrError::Policy("missing backup path for in-place recovery".into())
        })?;
        let orig_expected = identity_from_entry(params_tx.file);
        let backup_id = inspect_regular_matching(backup, &orig_expected)?;
        let dest_id = inspect_regular_matching(params_tx.dest, params_tx.produced)?;
        if backup_id.nlink != 1 || dest_id.nlink != 1 {
            return Err(MonarrError::Policy(
                "transcode source or protection changed".into(),
            ));
        }
    }

    let now_s = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let now_rfc3339 = Utc::now().to_rfc3339();
    if !copy {
        // A validated conversion is an intentional revision change.
        // Clear stale stream metadata and bind the replacement in this
        // transaction. Ordinary registration cannot replace a digest.
        tx.execute(
            "DELETE FROM media_file_revisions WHERE media_file_id=?1",
            params![published],
        )
        .map_err(db_error)?;
        tx.execute(
            "UPDATE media_file_details SET mediainfo_json=NULL, mediainfo_probed_at=NULL,
                mediainfo_fingerprint=NULL, updated_at=?2 WHERE media_file_id=?1",
            params![published, now_rfc3339],
        )
        .map_err(db_error)?;
        tx.execute(
            "UPDATE postprocess_jobs SET status='blocked', lease_owner=NULL,
                lease_expires_at=NULL, updated_at=?2, last_error='transcode replaced source revision'
                WHERE media_file_id=?1 AND status IN ('queued','retry_wait','running')
                AND id<>?3 AND (?4 IS NULL OR id<>?4)",
            params![
                published,
                now_rfc3339,
                format!("tdarr:{published}"),
                params_tx.active_job_id,
            ],
        )
        .map_err(db_error)?;

        // Flag dependent sidecar subtitle_tracks for timing revalidation against
        // the converted file revision and enqueue bounded subtitle_sync jobs.
        let dependent_tracks: Vec<(String, String, String, Option<String>)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, catalog_item_id, path, sha256
                     FROM subtitle_tracks
                     WHERE media_file_id=?1
                     ORDER BY id ASC",
                )
                .map_err(db_error)?;
            let rows = stmt
                .query_map(params![published], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .map_err(db_error)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(db_error)?);
            }
            out
        };
        if !dependent_tracks.is_empty() {
            tx.execute(
                "UPDATE subtitle_tracks
                 SET synced=0, sync_engine='none', sync_offset_ms=NULL,
                     sync_error='transcode_revision_changed', updated_at=?2
                 WHERE media_file_id=?1",
                params![published, now_s],
            )
            .map_err(db_error)?;
            let now_dt = Utc::now();
            let new_media_sha = params_tx.revision.sha256();
            let sha_prefix = &new_media_sha[..new_media_sha.len().min(16)];
            let mut sync_jobs = Vec::with_capacity(dependent_tracks.len());
            for (track_id, catalog_item_id, track_path, track_sha) in dependent_tracks {
                let mut detail = serde_json::Map::new();
                detail.insert("track_id".to_string(), serde_json::json!(track_id));
                detail.insert(
                    "expected_track_path".to_string(),
                    serde_json::json!(track_path),
                );
                detail.insert(
                    "expected_track_updated_at".to_string(),
                    serde_json::json!(now_s),
                );
                detail.insert(
                    "expected_media_sha256".to_string(),
                    serde_json::json!(new_media_sha),
                );
                detail.insert(
                    "reason".to_string(),
                    serde_json::json!("transcode_revision_changed"),
                );
                detail.insert(
                    "source_revision".to_string(),
                    serde_json::json!(new_media_sha),
                );
                detail.insert(
                    "operation".to_string(),
                    serde_json::json!(format!("subtitle_sync:{track_id}")),
                );
                detail.insert(
                    "policy_or_recipe_revision".to_string(),
                    serde_json::json!("v1"),
                );
                if let Some(sha) = track_sha.as_deref().filter(|s| {
                    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                }) {
                    detail.insert("expected_track_sha256".to_string(), serde_json::json!(sha));
                }
                let sync_job_id = format!("sub-recheck:{track_id}:{sha_prefix}");
                sync_jobs.push(PostprocessJobV2Row {
                    id: sync_job_id,
                    module_id: "subtitles".to_string(),
                    catalog_item_id: Some(catalog_item_id),
                    media_file_id: Some(published.clone()),
                    job_kind: "subtitle_sync".to_string(),
                    status: "queued".to_string(),
                    priority: 60,
                    attempts: 0,
                    max_attempts: 5,
                    next_run_at: now_dt,
                    started_at: None,
                    finished_at: None,
                    lease_owner: None,
                    lease_expires_at: None,
                    last_error: None,
                    inode_lock_checked: true,
                    dry_run: false,
                    detail_json: serde_json::Value::Object(detail),
                    result_json: serde_json::json!({}),
                    created_at: now_dt,
                    updated_at: now_dt,
                });
            }
            Database::enqueue_postprocess_jobs_tx(&tx, &sync_jobs)?;
        }
    } else {
        // Ensure a Copy-on-Write publication never inherits stale cached probe metadata.
        tx.execute(
            "UPDATE media_file_details SET mediainfo_json=NULL, mediainfo_probed_at=NULL,
                mediainfo_fingerprint=NULL, updated_at=?2 WHERE media_file_id=?1",
            params![published, now_rfc3339],
        )
        .map_err(db_error)?;

        // Preserve original file's subtitle_tracks untouched (since its bytes did not change),
        // and enqueue subtitle discovery/recheck for the new CoW media file when dependent
        // subtitles exist on the source file.
        let source_has_subs: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM subtitle_tracks WHERE media_file_id=?1)",
                params![params_tx.file.id],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if source_has_subs {
            let now_dt = Utc::now();
            let fetch_job_id = format!("bazarr:fetch:{published}");
            let fetch_job = PostprocessJobV2Row {
                id: fetch_job_id,
                module_id: "subtitles".to_string(),
                catalog_item_id: Some(params_tx.file.catalog_item_id.clone()),
                media_file_id: Some(published.clone()),
                job_kind: "subtitle_fetch".to_string(),
                status: "queued".to_string(),
                priority: 60,
                attempts: 0,
                max_attempts: 5,
                next_run_at: now_dt,
                started_at: None,
                finished_at: None,
                lease_owner: None,
                lease_expires_at: None,
                last_error: None,
                inode_lock_checked: true,
                dry_run: false,
                detail_json: serde_json::json!({
                    "reason": "transcode_cow_published",
                    "source_media_file_id": params_tx.file.id,
                    "media_sha256": params_tx.revision.sha256(),
                    "source_revision": params_tx.revision.sha256(),
                    "operation": "subtitle_fetch",
                    "policy_or_recipe_revision": "v1",
                }),
                result_json: serde_json::json!({}),
                created_at: now_dt,
                updated_at: now_dt,
            };
            Database::enqueue_postprocess_jobs_tx(&tx, &[fetch_job])?;
        }
    }

    params_tx.revision.record(&tx, published)?;
    pre_commit_fs()?;

    let original_identity = FileIdentity {
        nlink: if copy {
            params_tx.original_identity.nlink
        } else {
            1
        },
        ..params_tx.original_identity.clone()
    };
    let produced_identity = FileIdentity {
        nlink: 1,
        ..params_tx.produced.clone()
    };
    let receipt = TranscodePublicationReceipt {
        publication_id: params_tx.publication_id.to_string(),
        mode: params_tx.mode,
        catalog_item_id: params_tx.file.catalog_item_id.clone(),
        original: params_tx.file.clone(),
        produced: params_tx.produced_entry.clone(),
        original_identity,
        produced_identity,
        destination: params_tx.dest.to_path_buf(),
        backup_path: params_tx.revert_backup_path.map(Path::to_path_buf),
        original_sha256: params_tx.source_sha.to_string(),
        produced_sha256: params_tx.revision.sha256(),
        job_id: params_tx.active_job_id.map(ToOwned::to_owned),
        lease_owner: params_tx.receipt_lease_owner.map(ToOwned::to_owned),
        policy_revision: params_tx.policy_revision.map(ToOwned::to_owned),
        committed_at: now_rfc3339.clone(),
        reversed_at: None,
    };
    let receipt_json = serde_json::to_string(&receipt)
        .map_err(|e| MonarrError::Internal(format!("serialize transcode receipt failed: {e}")))?;
    let receipt_inserted = tx
        .execute(
            "INSERT INTO kv_settings (key, value_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO NOTHING",
            params![
                receipt_key_for(params_tx.publication_id),
                receipt_json,
                now_rfc3339
            ],
        )
        .map_err(db_error)?;
    if receipt_inserted != 1 {
        on_commit_err()?;
        return Err(MonarrError::Policy(
            "transcode publication receipt already exists".into(),
        ));
    }

    let active_ptr = ActivePublicationPointer {
        publication_id: params_tx.publication_id.to_string(),
        produced_media_file_id: params_tx.produced_entry.id.clone(),
        original_sha256: params_tx.source_sha.to_string(),
        produced_sha256: params_tx.revision.sha256(),
        policy_revision: params_tx.policy_revision.map(ToOwned::to_owned),
        mode: params_tx.mode,
    };
    let active_json = serde_json::to_string(&active_ptr).map_err(|e| {
        MonarrError::Internal(format!("serialize active publication pointer failed: {e}"))
    })?;
    tx.execute(
        "INSERT INTO kv_settings (key, value_json, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
            value_json = excluded.value_json,
            updated_at = excluded.updated_at",
        params![
            active_receipt_key_for(&params_tx.file.id),
            active_json,
            now_rfc3339
        ],
    )
    .map_err(db_error)?;

    if let Some(job_id) = params_tx.active_job_id {
        let job_ptr = JobPublicationPointer {
            publication_id: params_tx.publication_id.to_string(),
            media_file_id: params_tx.file.id.clone(),
            reversed: false,
        };
        let job_json = serde_json::to_string(&job_ptr).map_err(|e| {
            MonarrError::Internal(format!("serialize job publication pointer failed: {e}"))
        })?;
        let job_inserted = tx
            .execute(
                "INSERT INTO kv_settings (key, value_json, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO NOTHING",
                params![job_receipt_key_for(job_id), job_json, now_rfc3339],
            )
            .map_err(db_error)?;
        if job_inserted != 1 {
            on_commit_err()?;
            return Err(MonarrError::Policy(
                "transcode job already recorded a publication".into(),
            ));
        }
    }

    tx.execute(
        "DELETE FROM kv_settings WHERE key = ?1",
        params![format!(
            "publication.transcode.pending.v1.{}",
            params_tx.file.id
        )],
    )
    .map_err(db_error)?;

    if let Err(err) = tx.commit() {
        on_commit_err()?;
        return Err(db_error(err));
    }

    #[cfg(test)]
    super::crash_tests::exit_if_requested("committed");

    Ok(())
}

fn db_entry_matches_revision(
    conn: &Connection,
    entry: &MediaFileEntry,
    expected_sha256: &str,
) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM media_files f
            JOIN media_file_revisions r ON r.media_file_id=f.id
            WHERE f.id=?1 AND f.catalog_item_id=?2 AND f.path=?3
              AND f.size_bytes=?4 AND f.dev=?5 AND f.ino=?6 AND f.superseded=0
              AND lower(hex(r.sha256))=?7
        )",
        params![
            entry.id,
            entry.catalog_item_id,
            entry.path.to_string_lossy(),
            entry.size_bytes as i64,
            entry.dev as i64,
            entry.ino as i64,
            expected_sha256,
        ],
        |r| r.get(0),
    )
    .map_err(db_error)
}

fn check_db_publication_state(
    conn: &Connection,
    intent: &TranscodePublicationIntent,
) -> Result<DbPublicationState> {
    let copy = intent.mode == TranscodeActionMode::CopyOnWrite;
    let produced_committed =
        db_entry_matches_revision(conn, &intent.produced, &intent.produced_sha256)?;

    if produced_committed {
        if copy && !db_entry_matches_revision(conn, &intent.original, &intent.original_sha256)? {
            return Err(MonarrError::Policy(
                "transcode original mapping changed after commit, retained for review".into(),
            ));
        }
        return Ok(DbPublicationState::Committed);
    }

    if !db_entry_matches_revision(conn, &intent.original, &intent.original_sha256)? {
        return Err(MonarrError::Policy(
            "transcode catalog state diverged from intent, retained for review".into(),
        ));
    }

    if copy {
        let produced_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM media_files WHERE id=?1)",
                params![intent.produced.id],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if produced_exists {
            return Err(MonarrError::Policy(
                "transcode output id conflict in catalog, retained for review".into(),
            ));
        }
    }

    Ok(DbPublicationState::Uncommitted)
}

fn cleanup_empty_stage_dir(stage_path: &Path) {
    if ensure_owned_scratch_dir(stage_path).is_ok() {
        if let Some(parent) = stage_path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

async fn cleanup_uninstalled_stage(
    stage_path: &Path,
    produced_entry: &MediaFileEntry,
    produced_sha256: &str,
) -> Result<()> {
    ensure_owned_scratch_dir(stage_path)?;
    if path_exists_no_follow(stage_path)? {
        let expected = identity_from_entry(produced_entry);
        inspect_regular_matching(stage_path, &expected)?;
        let stage_entry = MediaFileEntry {
            path: stage_path.to_path_buf(),
            ..produced_entry.clone()
        };
        if Database::capture_media_revision(&stage_entry)
            .await?
            .sha256()
            != produced_sha256
        {
            return Err(MonarrError::Policy(
                "transcode staging output changed, retained for review".into(),
            ));
        }
        std::fs::remove_file(stage_path)?;
        if let Some(parent) = stage_path.parent() {
            let _ = sync_dir(parent);
        }
    }
    cleanup_empty_stage_dir(stage_path);
    Ok(())
}

fn inspect_exact_regular(
    path: &Path,
    expected: &FileIdentity,
    expected_nlink: Option<u64>,
) -> Result<FileIdentity> {
    let actual = inspect_regular_matching(path, expected)?;
    if actual.modified_at != expected.modified_at
        || expected_nlink.is_some_and(|nlink| actual.nlink != nlink)
    {
        return Err(MonarrError::Policy(format!(
            "transcode file identity or hardlink count mismatch at '{}'",
            path.display()
        )));
    }
    Ok(actual)
}

async fn verify_backup_matches_original(
    path: &Path,
    original: &MediaFileEntry,
    original_sha256: &str,
) -> Result<FileIdentity> {
    let expected = identity_from_entry(original);
    let actual = inspect_regular_matching(path, &expected)?;
    if actual.nlink != 1 {
        return Err(MonarrError::Policy(
            "transcode backup hardlink count unsafe, retained for review".into(),
        ));
    }
    let backup_file = MediaFileEntry {
        path: path.to_path_buf(),
        ..original.clone()
    };
    if Database::capture_media_revision(&backup_file)
        .await?
        .sha256()
        != original_sha256
    {
        return Err(MonarrError::Policy(
            "transcode backup changed, retained for review".into(),
        ));
    }
    Ok(actual)
}

async fn cleanup_matching_scratch(intent: &TranscodePublicationIntent) -> Result<()> {
    ensure_owned_scratch_dir(&intent.stage_path)?;
    if intent.mode == TranscodeActionMode::CopyOnWrite {
        if path_exists_no_follow(&intent.stage_path)? {
            let expected = identity_from_entry(&intent.produced);
            inspect_regular_matching(&intent.stage_path, &expected)?;
            let stage_entry = MediaFileEntry {
                path: intent.stage_path.clone(),
                ..intent.produced.clone()
            };
            if Database::capture_media_revision(&stage_entry)
                .await?
                .sha256()
                != intent.produced_sha256
            {
                return Err(MonarrError::Policy(
                    "transcode staging output changed, retained for review".into(),
                ));
            }
            std::fs::remove_file(&intent.stage_path)?;
        }
        cleanup_empty_stage_dir(&intent.stage_path);
        return Ok(());
    }

    let revert_backup = intent.revert_backup_path.as_deref().ok_or_else(|| {
        MonarrError::Policy(
            "destructive in-place transcode missing reversible backup path, retained for review"
                .into(),
        )
    })?;
    let backup_path = intent.backup_path.as_deref().ok_or_else(|| {
        MonarrError::Policy("missing backup path for in-place publication".into())
    })?;

    if path_exists_no_follow(backup_path)? {
        let backup_id =
            verify_backup_matches_original(backup_path, &intent.original, &intent.original_sha256)
                .await?;
        let stage_dir = intent.stage_path.parent().ok_or_else(|| {
            MonarrError::Policy("transcode stage path missing parent directory".into())
        })?;
        let pub_dir = revert_backup.parent().ok_or_else(|| {
            MonarrError::Policy("transcode revert path missing publication dir".into())
        })?;
        let revert_root = pub_dir
            .parent()
            .ok_or_else(|| MonarrError::Policy("transcode revert path missing root dir".into()))?;
        let stage_dir_id = parent_dev_ino(stage_dir)?;
        let backup_owned = backup_path.to_path_buf();
        let revert_owned = revert_backup.to_path_buf();
        let revert_root_owned = revert_root.to_path_buf();
        let pub_dir_owned = pub_dir.to_path_buf();
        tokio::task::spawn_blocking(move || -> Result<()> {
            if path_exists_no_follow(&revert_root_owned)? {
                validate_private_dir_on_device(&revert_root_owned, backup_id.dev)?;
            }
            if path_exists_no_follow(&pub_dir_owned)? {
                validate_private_dir_on_device(&pub_dir_owned, backup_id.dev)?;
            }
            match StorageEngine::recycle_file_under_parent(
                &backup_owned,
                &revert_owned,
                &backup_id,
                Some(stage_dir_id),
                true,
            )? {
                RecycleLocation::Staged => {}
                RecycleLocation::Original => {
                    return Err(MonarrError::Policy(
                        "transcode reversible backup relocation failed".into(),
                    ));
                }
            }
            validate_private_dir_on_device(&revert_root_owned, backup_id.dev)?;
            validate_private_dir_on_device(&pub_dir_owned, backup_id.dev)?;
            let _ = sync_dir(&pub_dir_owned);
            let _ = sync_dir(&revert_root_owned);
            Ok(())
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("retain transcode backup failed: {e}")))??;
    } else if path_exists_no_follow(revert_backup)? {
        let pub_dir = revert_backup.parent().ok_or_else(|| {
            MonarrError::Policy("transcode revert path missing publication dir".into())
        })?;
        let revert_root = pub_dir
            .parent()
            .ok_or_else(|| MonarrError::Policy("transcode revert path missing root dir".into()))?;
        let expected_dev = intent.original.dev;
        validate_private_dir_on_device(revert_root, expected_dev)?;
        validate_private_dir_on_device(pub_dir, expected_dev)?;
        let _ = verify_backup_matches_original(
            revert_backup,
            &intent.original,
            &intent.original_sha256,
        )
        .await?;
    } else {
        return Err(MonarrError::Policy(
            "transcode reversible backup missing during finalization, retained for review".into(),
        ));
    }

    cleanup_empty_stage_dir(&intent.stage_path);
    Ok(())
}

fn rollback_installed_publication(
    copy: bool,
    dest: &Path,
    produced: &FileIdentity,
    backup_path: Option<&Path>,
    original: &FileIdentity,
) -> Result<()> {
    let Ok(dest_id) = inspect_regular_matching(dest, produced) else {
        return Ok(());
    };
    if dest_id.modified_at != produced.modified_at {
        return Ok(());
    }
    if copy {
        std::fs::remove_file(dest)?;
    } else if let Some(backup) = backup_path {
        let Ok(backup_id) = inspect_regular_matching(backup, original) else {
            return Ok(());
        };
        if backup_id.modified_at != original.modified_at || backup_id.nlink != 1 {
            return Ok(());
        }
        std::fs::rename(backup, dest)?;
    }
    Ok(())
}

impl TranscodeEngine {
    async fn insert_intent(&self, key: &str, value_json: &str) -> Result<()> {
        let key = key.to_string();
        let value_json = value_json.to_string();
        let now = Utc::now().to_rfc3339();
        let inserted = self
            .db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO kv_settings (key, value_json, updated_at)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO NOTHING",
                    params![key, value_json, now],
                )
                .map_err(db_error)
            })
            .await?;
        if inserted != 1 {
            return Err(MonarrError::Policy(
                "transcode publication intent already exists".into(),
            ));
        }
        Ok(())
    }

    async fn delete_intent(&self, key: &str, value_json: &str) -> Result<()> {
        let key = key.to_string();
        let value_json = value_json.to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "DELETE FROM kv_settings WHERE key=?1 AND value_json=?2",
                    params![key, value_json],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
    }

    /// Keep the last identity check, no-clobber publication and catalog update
    /// serialized with binding changes. All encoding and probing happen outside SQLite.
    pub(super) async fn publish_transcode(
        &self,
        staged: StagedOutput,
        file: MediaFileEntry,
        source: PathBuf,
        original: FileIdentity,
        mode: TranscodeActionMode,
    ) -> Result<String> {
        let default_policy = transcode_policy_revision(&self.current_cfg());
        self.publish_transcode_with_options(
            staged,
            file,
            source,
            original,
            mode,
            None,
            None,
            None,
            Some(&default_policy),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn publish_transcode_with_options(
        &self,
        mut staged: StagedOutput,
        file: MediaFileEntry,
        source: PathBuf,
        original: FileIdentity,
        mode: TranscodeActionMode,
        active_job_id: Option<&str>,
        expected_lease_owner: Option<&str>,
        target_ext: Option<&str>,
        policy_revision: Option<&str>,
    ) -> Result<String> {
        check_movie_scope(&file, &source)?;
        let produced = StorageEngine::inspect_file(&staged.path)?;
        let copy = mode == TranscodeActionMode::CopyOnWrite;
        let publication_id = Uuid::new_v4().to_string();
        let output_id = if copy {
            Uuid::new_v4().to_string()
        } else {
            file.id.clone()
        };
        let staged_entry = MediaFileEntry {
            id: output_id.clone(),
            path: staged.path.clone(),
            size_bytes: produced.size_bytes,
            dev: produced.dev,
            ino: produced.ino,
            ..file.clone()
        };
        let revision = Database::capture_media_revision(&staged_entry).await?;
        let source_sha = Database::capture_media_revision(&file).await?.sha256();
        let produced_sha = revision.sha256();
        let dest = if copy {
            cow_output_path_with_ext(&source, target_ext)
        } else {
            source.clone()
        };
        let produced_entry = MediaFileEntry {
            path: if copy {
                cow_output_path_with_ext(&file.path, target_ext)
            } else {
                file.path.clone()
            },
            ..staged_entry.clone()
        };
        let backup_path = (!copy).then(|| staged.path.with_file_name("original"));
        let revert_backup_path = if copy {
            None
        } else {
            Some(revert_backup_path_for(&source, &publication_id)?)
        };

        let intent = TranscodePublicationIntent {
            publication_id: publication_id.clone(),
            mode,
            original: file.clone(),
            produced: produced_entry.clone(),
            destination: dest.clone(),
            stage_path: staged.path.clone(),
            backup_path: backup_path.clone(),
            revert_backup_path: revert_backup_path.clone(),
            original_identity: Some(original.clone()),
            produced_identity: Some(FileIdentity {
                nlink: 1,
                ..produced.clone()
            }),
            job_id: active_job_id.map(ToOwned::to_owned),
            lease_owner: expected_lease_owner.map(ToOwned::to_owned),
            policy_revision: policy_revision.map(ToOwned::to_owned),
            original_sha256: source_sha.clone(),
            produced_sha256: produced_sha,
        };
        let intent_key = intent_key_for(&file.id);
        let intent_json = serde_json::to_string(&intent).map_err(|e| {
            MonarrError::Internal(format!("serialize transcode intent failed: {e}"))
        })?;

        self.insert_intent(&intent_key, &intent_json).await?;
        staged.disarm();

        let tx_intent_key = intent_key.clone();
        let tx_intent_json = intent_json.clone();
        let tx_pub_id = publication_id.clone();
        let tx_file = file.clone();
        let tx_source = source.clone();
        let tx_produced = produced.clone();
        let tx_produced_entry = produced_entry.clone();
        let tx_revision = revision.clone();
        let tx_source_sha = source_sha.clone();
        let tx_dest = dest.clone();
        let tx_staged_path = staged.path.clone();
        let tx_backup_path = backup_path.clone();
        let tx_revert_backup_path = revert_backup_path.clone();

        let tx_active_job_id = active_job_id.map(ToOwned::to_owned);
        let tx_lease_owner = expected_lease_owner.map(ToOwned::to_owned);
        let tx_policy_revision = policy_revision.map(ToOwned::to_owned);
        let tx_original_ident = original.clone();

        let tx_res = self
            .db
            .with_conn(move |conn| {
                let expected_lease = tx_active_job_id
                    .as_deref()
                    .zip(tx_lease_owner.as_deref());
                let params_tx = PublicationTxParams {
                    intent_key: &tx_intent_key,
                    intent_json: &tx_intent_json,
                    publication_id: &tx_pub_id,
                    file: &tx_file,
                    source: &tx_source,
                    produced: &tx_produced,
                    produced_entry: &tx_produced_entry,
                    revision: &tx_revision,
                    source_sha: &tx_source_sha,
                    mode,
                    original: Some(&original),
                    original_identity: &tx_original_ident,
                    backup_path: tx_backup_path.as_deref(),
                    revert_backup_path: tx_revert_backup_path.as_deref(),
                    dest: &tx_dest,
                    active_job_id: tx_active_job_id.as_deref(),
                    expected_lease,
                    receipt_lease_owner: tx_lease_owner.as_deref(),
                    policy_revision: tx_policy_revision.as_deref(),
                };
                commit_publication_tx(
                    conn,
                    &params_tx,
                    || {
                        let stage_id = inspect_regular_matching(&tx_staged_path, &tx_produced)?;
                        if stage_id != tx_produced {
                            return Err(MonarrError::Policy(
                                "transcode staging identity changed".into(),
                            ));
                        }
                        let source_id = inspect_regular_matching(&tx_source, &original)?;
                        if source_id.modified_at != original.modified_at
                            || source_id.nlink != original.nlink
                            || (!copy && source_id.nlink != 1)
                        {
                            return Err(MonarrError::Policy(
                                "transcode source or protection changed".into(),
                            ));
                        }
                        if copy {
                            // Unlike rename, hard_link fails if the destination appeared during encoding.
                            std::fs::hard_link(&tx_staged_path, &tx_dest)?;
                            if let Some(parent) = tx_dest.parent() {
                                sync_dir(parent)?;
                            }
                        } else {
                            validate_revert_target_before_replace(
                                &tx_source,
                                original.dev,
                                tx_revert_backup_path.as_deref(),
                            )?;
                            if let Some(ref rev_bak) = tx_revert_backup_path {
                                if let Some(pub_dir) = rev_bak.parent() {
                                    sync_dir(pub_dir)?;
                                    if let Some(rev_root) = pub_dir.parent() {
                                        sync_dir(rev_root)?;
                                    }
                                }
                            }
                            let backup = tx_backup_path.as_deref().expect("in-place backup path");
                            if let Err(err) = std::fs::hard_link(&tx_source, backup) {
                                if let Some(ref rev_bak) = tx_revert_backup_path {
                                    cleanup_empty_revert_dir(rev_bak);
                                }
                                return Err(err.into());
                            }
                            if let Some(stage_dir) = backup.parent() {
                                sync_dir(stage_dir)?;
                            }
                            let pre_rename_ok = (|| -> Result<()> {
                                let backup_id = inspect_regular_matching(backup, &original)?;
                                let source_after = inspect_regular_matching(&tx_source, &original)?;
                                let stage_after =
                                    inspect_regular_matching(&tx_staged_path, &tx_produced)?;
                                if backup_id.nlink != 2
                                    || source_after.nlink != 2
                                    || source_after.modified_at != original.modified_at
                                    || stage_after != tx_produced
                                {
                                    return Err(MonarrError::Policy(
                                        "transcode backup, source or staging identity changed before rename"
                                            .into(),
                                    ));
                                }
                                Ok(())
                            })();
                            if let Err(err) = pre_rename_ok {
                                let _ = std::fs::remove_file(backup);
                                if let Some(ref rev_bak) = tx_revert_backup_path {
                                    cleanup_empty_revert_dir(rev_bak);
                                }
                                return Err(err);
                            }
                            #[cfg(test)]
                            super::crash_tests::exit_if_requested("pre_rename");
                            if let Err(err) = std::fs::rename(&tx_staged_path, &tx_dest) {
                                let _ = std::fs::remove_file(backup);
                                if let Some(ref rev_bak) = tx_revert_backup_path {
                                    cleanup_empty_revert_dir(rev_bak);
                                }
                                return Err(err.into());
                            }
                            if let Some(parent) = tx_dest.parent() {
                                sync_dir(parent)?;
                            }
                            if let Some(stage_dir) = tx_staged_path.parent() {
                                sync_dir(stage_dir)?;
                            }
                        }
                        #[cfg(test)]
                        super::crash_tests::exit_if_requested("installed");
                        Ok(())
                    },
                    || {
                        let res = rollback_installed_publication(
                            copy,
                            &tx_dest,
                            &tx_produced,
                            tx_backup_path.as_deref(),
                            &original,
                        );
                        if let Some(ref rev_bak) = tx_revert_backup_path {
                            cleanup_empty_revert_dir(rev_bak);
                        }
                        res
                    },
                )
            })
            .await;

        if let Err(err) = tx_res {
            // Only remove our pre-install intent if the destination does not already hold produced bytes,
            // no in-place backup remains on disk, and the owned staged file was safely cleaned up first.
            let installed = inspect_regular_matching(&dest, &produced)
                .is_ok_and(|cur| cur.modified_at == produced.modified_at);
            let backup_present = backup_path
                .as_ref()
                .is_some_and(|b| path_exists_no_follow(b).unwrap_or(true));
            if !installed && !backup_present {
                match cleanup_uninstalled_stage(
                    &intent.stage_path,
                    &intent.produced,
                    &intent.produced_sha256,
                )
                .await
                {
                    Ok(()) => {
                        if let Some(ref rev_bak) = revert_backup_path {
                            cleanup_empty_revert_dir(rev_bak);
                        }
                        let _ = self.delete_intent(&intent_key, &intent_json).await;
                    }
                    Err(clean_err) => {
                        tracing::warn!(
                            publication_id = %publication_id,
                            media_file_id = %file.id,
                            error = %clean_err,
                            "failed to remove uninstalled transcode stage; retaining intent for review"
                        );
                    }
                }
            }
            return Err(err);
        }

        if self.db.verified_media_file(&output_id).await?.is_none() {
            return Err(MonarrError::Policy(
                "published transcode revision unavailable".into(),
            ));
        }

        if let Err(err) = cleanup_matching_scratch(&intent).await {
            tracing::warn!(
                publication_id = %publication_id,
                media_file_id = %file.id,
                error = %err,
                "transcode publication committed; post-commit scratch cleanup failed (intent retained for recovery)"
            );
        } else if let Err(err) = self.delete_intent(&intent_key, &intent_json).await {
            tracing::warn!(
                publication_id = %publication_id,
                media_file_id = %file.id,
                error = %err,
                "transcode publication committed; failed to delete publication intent (retained for recovery)"
            );
        }
        Ok(publication_id)
    }

    pub(super) async fn recover_publication(
        &self,
        file: &MediaFileEntry,
        source: &Path,
    ) -> Result<Option<MediaFileEntry>> {
        check_movie_scope(file, source)?;
        if self.recover_reverse_publication(&file.id).await?.is_some() {
            return Ok(None);
        }
        let intent_key = intent_key_for(&file.id);
        let key_q = intent_key.clone();
        let raw_intent = self
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT value_json FROM kv_settings WHERE key=?1",
                    params![key_q],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(db_error)
            })
            .await?;

        let Some(intent_json) = raw_intent else {
            return Ok(None);
        };

        let intent: TranscodePublicationIntent =
            serde_json::from_str(&intent_json).map_err(|_| {
                MonarrError::Policy(
                    "invalid transcode publication intent, retained for review".into(),
                )
            })?;
        validate_intent(&intent, file, source)?;

        let intent_check = intent.clone();
        let db_state = self
            .db
            .with_conn(move |conn| check_db_publication_state(conn, &intent_check))
            .await?;

        let copy = intent.mode == TranscodeActionMode::CopyOnWrite;
        let produced_expected = identity_from_entry(&intent.produced);
        let original_expected = identity_from_entry(&intent.original);

        match db_state {
            DbPublicationState::Committed => {
                let dest_id = inspect_regular_matching(&intent.destination, &produced_expected)?;
                if !copy && dest_id.nlink != 1 {
                    return Err(MonarrError::Policy(
                        "committed in-place transcode has unexpected hardlink count".into(),
                    ));
                }
                let dest_entry = MediaFileEntry {
                    path: intent.destination.clone(),
                    ..intent.produced.clone()
                };
                if Database::capture_media_revision(&dest_entry)
                    .await?
                    .sha256()
                    != intent.produced_sha256
                {
                    return Err(MonarrError::Policy(
                        "committed transcode destination bytes altered, retained for review".into(),
                    ));
                }
                let verified = self
                    .db
                    .verified_media_file(&intent.produced.id)
                    .await?
                    .ok_or_else(|| {
                        MonarrError::Policy("published transcode revision unavailable".into())
                    })?;
                if let Err(err) = cleanup_matching_scratch(&intent).await {
                    tracing::warn!(
                        publication_id = %intent.publication_id,
                        media_file_id = %file.id,
                        error = %err,
                        "committed transcode recovery: scratch cleanup failed (intent retained)"
                    );
                } else if let Err(err) = self.delete_intent(&intent_key, &intent_json).await {
                    tracing::warn!(
                        publication_id = %intent.publication_id,
                        media_file_id = %file.id,
                        error = %err,
                        "committed transcode recovery: failed to delete intent (retained)"
                    );
                }
                Ok(Some(verified))
            }
            DbPublicationState::Uncommitted => {
                let dest_exists = path_exists_no_follow(&intent.destination)?;
                if dest_exists {
                    let meta = std::fs::symlink_metadata(&intent.destination)?;
                    if !meta.is_file() {
                        return Err(MonarrError::Policy(
                            "transcode destination is not a regular file, retained for review"
                                .into(),
                        ));
                    }
                    let dest_id = StorageEngine::inspect_file(&intent.destination)?;
                    if (dest_id.dev, dest_id.ino, dest_id.size_bytes)
                        == (
                            produced_expected.dev,
                            produced_expected.ino,
                            produced_expected.size_bytes,
                        )
                    {
                        let dest_entry = MediaFileEntry {
                            path: intent.destination.clone(),
                            ..intent.produced.clone()
                        };
                        let revision = Database::capture_media_revision(&dest_entry).await?;
                        if revision.sha256() != intent.produced_sha256 {
                            return Err(MonarrError::Policy(
                                "installed transcode digest mismatch, retained for review".into(),
                            ));
                        }
                        let orig_ident = if copy {
                            let sid = inspect_regular_matching(source, &original_expected)?;
                            if Database::capture_media_revision(&intent.original)
                                .await?
                                .sha256()
                                != intent.original_sha256
                            {
                                return Err(MonarrError::Policy(
                                    "transcode original digest mismatch, retained for review"
                                        .into(),
                                ));
                            }
                            intent.original_identity.clone().unwrap_or(sid)
                        } else {
                            let backup = intent.backup_path.as_deref().ok_or_else(|| {
                                MonarrError::Policy(
                                    "missing backup path for in-place recovery".into(),
                                )
                            })?;
                            let backup_id = inspect_regular_matching(backup, &original_expected)?;
                            if backup_id.nlink != 1 || dest_id.nlink != 1 {
                                return Err(MonarrError::Policy(
                                    "transcode backup or destination hardlink count unsafe, retained for review".into(),
                                ));
                            }
                            let backup_entry = MediaFileEntry {
                                path: backup.to_path_buf(),
                                ..intent.original.clone()
                            };
                            if Database::capture_media_revision(&backup_entry)
                                .await?
                                .sha256()
                                != intent.original_sha256
                            {
                                return Err(MonarrError::Policy(
                                    "transcode backup digest mismatch, retained for review".into(),
                                ));
                            }
                            if let Some(ref rev_bak) = intent.revert_backup_path {
                                if let Some(pub_dir) = rev_bak.parent() {
                                    if let Some(rev_root) = pub_dir.parent() {
                                        if path_exists_no_follow(rev_root)? {
                                            validate_private_dir_on_device(
                                                rev_root,
                                                backup_id.dev,
                                            )?;
                                        }
                                        if path_exists_no_follow(pub_dir)? {
                                            validate_private_dir_on_device(pub_dir, backup_id.dev)?;
                                        }
                                    }
                                }
                            }
                            intent.original_identity.clone().unwrap_or(backup_id)
                        };

                        if let Some(parent) = intent.destination.parent() {
                            sync_dir(parent)?;
                        }
                        if let Some(stage_dir) = intent.stage_path.parent() {
                            if path_exists_no_follow(stage_dir)? {
                                sync_dir(stage_dir)?;
                            }
                        }

                        let tx_intent_key = intent_key.clone();
                        let tx_intent_json = intent_json.clone();
                        let tx_pub_id = intent.publication_id.clone();
                        let tx_original = intent.original.clone();
                        let tx_source = source.to_path_buf();
                        let tx_produced = dest_id.clone();
                        let tx_produced_entry = intent.produced.clone();
                        let tx_revision = revision.clone();
                        let tx_source_sha = intent.original_sha256.clone();
                        let tx_mode = intent.mode;
                        let tx_backup = intent.backup_path.clone();
                        let tx_revert_backup = intent.revert_backup_path.clone();
                        let tx_dest = intent.destination.clone();
                        let tx_job_id = intent.job_id.clone();
                        let tx_lease_owner = intent.lease_owner.clone();
                        let tx_policy_revision = intent.policy_revision.clone();

                        self.db
                            .with_conn(move |conn| {
                                let params_tx = PublicationTxParams {
                                    intent_key: &tx_intent_key,
                                    intent_json: &tx_intent_json,
                                    publication_id: &tx_pub_id,
                                    file: &tx_original,
                                    source: &tx_source,
                                    produced: &tx_produced,
                                    produced_entry: &tx_produced_entry,
                                    revision: &tx_revision,
                                    source_sha: &tx_source_sha,
                                    mode: tx_mode,
                                    original: None,
                                    original_identity: &orig_ident,
                                    backup_path: tx_backup.as_deref(),
                                    revert_backup_path: tx_revert_backup.as_deref(),
                                    dest: &tx_dest,
                                    active_job_id: tx_job_id.as_deref(),
                                    expected_lease: None,
                                    receipt_lease_owner: tx_lease_owner.as_deref(),
                                    policy_revision: tx_policy_revision.as_deref(),
                                };
                                commit_publication_tx(conn, &params_tx, || Ok(()), || Ok(()))
                            })
                            .await?;

                        let verified = self
                            .db
                            .verified_media_file(&intent.produced.id)
                            .await?
                            .ok_or_else(|| {
                                MonarrError::Policy(
                                    "published transcode revision unavailable".into(),
                                )
                            })?;
                        if let Err(err) = cleanup_matching_scratch(&intent).await {
                            tracing::warn!(
                                publication_id = %intent.publication_id,
                                media_file_id = %file.id,
                                error = %err,
                                "roll-forward transcode recovery: scratch cleanup failed (intent retained)"
                            );
                        } else if let Err(err) = self.delete_intent(&intent_key, &intent_json).await
                        {
                            tracing::warn!(
                                publication_id = %intent.publication_id,
                                media_file_id = %file.id,
                                error = %err,
                                "roll-forward transcode recovery: failed to delete intent (retained)"
                            );
                        }
                        return Ok(Some(verified));
                    }

                    if copy {
                        return Err(MonarrError::Policy(
                            "transcode destination contains foreign file, retained for review"
                                .into(),
                        ));
                    }

                    if (dest_id.dev, dest_id.ino, dest_id.size_bytes)
                        != (
                            original_expected.dev,
                            original_expected.ino,
                            original_expected.size_bytes,
                        )
                        || Database::capture_media_revision(&intent.original)
                            .await?
                            .sha256()
                            != intent.original_sha256
                    {
                        return Err(MonarrError::Policy(
                            "transcode source changed pre-install, retained for review".into(),
                        ));
                    }
                    // Crash between hard_link(source, backup) and rename(stage, dest):
                    // unlink the verified pre-rename hardlink backup so source returns to nlink == 1.
                    if let Some(ref backup_path) = intent.backup_path {
                        if path_exists_no_follow(backup_path)? {
                            let backup_id =
                                inspect_regular_matching(backup_path, &original_expected)?;
                            if (backup_id.dev, backup_id.ino) != (dest_id.dev, dest_id.ino)
                                || backup_id.nlink != 2
                                || dest_id.nlink != 2
                            {
                                return Err(MonarrError::Policy(
                                    "transcode pre-install backup mismatch, retained for review"
                                        .into(),
                                ));
                            }
                            std::fs::remove_file(backup_path)?;
                            if let Some(stage_dir) = backup_path.parent() {
                                sync_dir(stage_dir)?;
                            }
                        }
                    }
                    cleanup_uninstalled_stage(
                        &intent.stage_path,
                        &intent.produced,
                        &intent.produced_sha256,
                    )
                    .await?;
                    if let Some(ref rev_bak) = intent.revert_backup_path {
                        cleanup_empty_revert_dir(rev_bak);
                    }
                    self.delete_intent(&intent_key, &intent_json).await?;
                    Ok(None)
                } else {
                    if !copy {
                        return Err(MonarrError::Policy(
                            "transcode source missing during recovery, retained for review".into(),
                        ));
                    }
                    inspect_regular_matching(source, &original_expected)?;
                    if Database::capture_media_revision(&intent.original)
                        .await?
                        .sha256()
                        != intent.original_sha256
                    {
                        return Err(MonarrError::Policy(
                            "transcode source changed pre-install, retained for review".into(),
                        ));
                    }
                    cleanup_uninstalled_stage(
                        &intent.stage_path,
                        &intent.produced,
                        &intent.produced_sha256,
                    )
                    .await?;
                    self.delete_intent(&intent_key, &intent_json).await?;
                    Ok(None)
                }
            }
        }
    }

    /// Look up an active, unreversed transcode publication receipt by `publication_id`.
    pub async fn get_publication_receipt(
        &self,
        publication_id: &str,
    ) -> Result<Option<TranscodePublicationReceipt>> {
        let pub_id = parse_canonical_uuid(publication_id, "transcode publication")?;
        let key = receipt_key_for(&pub_id);
        self.db
            .with_conn(move |conn| load_kv_json_opt(conn, &key, "transcode publication receipt"))
            .await
            .map(|opt| opt.map(|(_, r)| r))
    }

    /// Look up the latest active, unreversed transcode publication receipt for a media file.
    pub async fn active_publication_receipt_for_file(
        &self,
        media_file_id: &str,
    ) -> Result<Option<TranscodePublicationReceipt>> {
        let active_key = active_receipt_key_for(media_file_id.trim());
        self.db
            .with_conn(move |conn| {
                let Some((_, ptr)) = load_kv_json_opt::<ActivePublicationPointer>(
                    conn,
                    &active_key,
                    "active transcode publication pointer",
                )?
                else {
                    return Ok(None);
                };
                let rkey = receipt_key_for(&ptr.publication_id);
                load_kv_json_opt(conn, &rkey, "transcode publication receipt")
                    .map(|opt| opt.map(|(_, r)| r))
            })
            .await
    }

    pub(super) async fn load_active_receipts_by_media_file(
        &self,
    ) -> Result<HashMap<String, TranscodePublicationReceipt>> {
        self.db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare("SELECT value_json FROM kv_settings WHERE key LIKE ?1")
                    .map_err(db_error)?;
                let pattern = format!("{ACTIVE_RECEIPT_KEY_PREFIX}%");
                let mut rows = stmt.query(params![pattern]).map_err(db_error)?;
                let mut pub_ids = Vec::new();
                while let Some(row) = rows.next().map_err(db_error)? {
                    let raw: String = row.get(0).map_err(db_error)?;
                    if let Ok(ptr) = serde_json::from_str::<ActivePublicationPointer>(&raw) {
                        pub_ids.push(ptr.publication_id);
                    }
                }
                drop(rows);
                drop(stmt);

                let mut map = HashMap::new();
                for pub_id in pub_ids {
                    if let Some((_, receipt)) = load_kv_json_opt::<TranscodePublicationReceipt>(
                        conn,
                        &receipt_key_for(&pub_id),
                        "transcode publication receipt",
                    )? {
                        map.insert(receipt.original.id.clone(), receipt.clone());
                        map.insert(receipt.produced.id.clone(), receipt);
                    }
                }
                Ok(map)
            })
            .await
    }

    pub(super) async fn check_claimed_job_replay_or_reversed(
        &self,
        job: &PostprocessJobV2Row,
        file: &MediaFileEntry,
        policy_revision: &str,
    ) -> Result<Option<TranscodePublicationReceipt>> {
        let job_key = job_receipt_key_for(&job.id);
        let active_key = active_receipt_key_for(&file.id);
        let policy_rev = policy_revision.to_string();
        let loaded = self
            .db
            .with_conn(move |conn| {
                if let Some((_, jptr)) = load_kv_json_opt::<JobPublicationPointer>(
                    conn,
                    &job_key,
                    "job transcode publication pointer",
                )? {
                    if jptr.reversed {
                        return Ok(Some(Err(MonarrError::Policy(
                            "transcode publication for this job was already reversed; enqueue a new job to re-encode".into(),
                        ))));
                    }
                    let receipt = load_kv_json_opt::<TranscodePublicationReceipt>(
                        conn,
                        &receipt_key_for(&jptr.publication_id),
                        "transcode publication receipt",
                    )?
                    .map(|(_, r)| r)
                    .ok_or_else(|| {
                        MonarrError::Policy(
                            "missing transcode publication receipt for completed job".into(),
                        )
                    })?;
                    let active_ptr = load_kv_json_opt::<ActivePublicationPointer>(
                        conn,
                        &active_key,
                        "active transcode publication pointer",
                    )?
                    .map(|(_, p)| p);
                    return Ok(Some(Ok((receipt, active_ptr, true))));
                }
                let Some((_, aptr)) = load_kv_json_opt::<ActivePublicationPointer>(
                    conn,
                    &active_key,
                    "active transcode publication pointer",
                )?
                else {
                    return Ok(None);
                };
                if aptr.policy_revision.as_deref() != Some(policy_rev.as_str()) {
                    return Ok(None);
                }
                let receipt = load_kv_json_opt::<TranscodePublicationReceipt>(
                    conn,
                    &receipt_key_for(&aptr.publication_id),
                    "transcode publication receipt",
                )?
                .map(|(_, r)| r);
                Ok(receipt.map(|r| Ok((r, Some(aptr), false))))
            })
            .await?;

        let Some(res) = loaded else {
            return Ok(None);
        };
        let (receipt, active_ptr, by_job) = res?;
        if receipt.original.id != file.id || receipt.catalog_item_id != file.catalog_item_id {
            return Err(MonarrError::Policy(
                "transcode publication receipt owner does not match claimed job".into(),
            ));
        }
        if by_job {
            if receipt.job_id.as_deref() != Some(job.id.as_str()) {
                return Err(MonarrError::Policy(
                    "transcode publication job owner mismatch".into(),
                ));
            }
            let points_here = active_ptr
                .as_ref()
                .is_some_and(|p| p.publication_id == receipt.publication_id);
            if !points_here {
                return Err(MonarrError::Policy(
                    "transcode publication was superseded or reversed after job completion".into(),
                ));
            }
        } else {
            let matches_current_file = match receipt.mode {
                TranscodeActionMode::SafeInPlace => {
                    (file.size_bytes, file.dev, file.ino)
                        == (
                            receipt.produced.size_bytes,
                            receipt.produced.dev,
                            receipt.produced.ino,
                        )
                }
                TranscodeActionMode::CopyOnWrite => {
                    (file.size_bytes, file.dev, file.ino)
                        == (
                            receipt.original.size_bytes,
                            receipt.original.dev,
                            receipt.original.ino,
                        )
                }
                TranscodeActionMode::Block => false,
            };
            if !matches_current_file {
                return Ok(None);
            }
        }

        verify_active_publication_on_disk_and_db(&self.db, &receipt, receipt.backup_path.is_some())
            .await?;
        Ok(Some(receipt))
    }

    /// Recover an interrupted `reverse_publication` using its durable reverse intent.
    pub async fn recover_reverse_publication(
        &self,
        media_file_id: &str,
    ) -> Result<Option<TranscodeReverseOutcome>> {
        let rev_intent_key = reverse_intent_key_for(media_file_id.trim());
        let key_q = rev_intent_key.clone();
        let raw_opt = self
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT value_json FROM kv_settings WHERE key=?1",
                    params![key_q],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(db_error)
            })
            .await?;
        let Some(raw_intent_json) = raw_opt else {
            return Ok(None);
        };
        let rintent: TranscodeReverseIntent =
            serde_json::from_str(&raw_intent_json).map_err(|_| {
                MonarrError::Policy("invalid transcode reverse intent, retained for review".into())
            })?;
        self.recover_reverse_intent_inner(&rev_intent_key, &raw_intent_json, rintent)
            .await
    }

    async fn recover_reverse_intent_inner(
        &self,
        rev_intent_key: &str,
        raw_intent_json: &str,
        rintent: TranscodeReverseIntent,
    ) -> Result<Option<TranscodeReverseOutcome>> {
        let receipt = &rintent.receipt;
        let pub_id = parse_canonical_uuid(&rintent.publication_id, "transcode publication")?;
        validate_receipt_paths(receipt, None)?;
        check_movie_scope(&receipt.original, &receipt.destination)?;

        let expected_rev_dir = receipt
            .destination
            .parent()
            .ok_or_else(|| MonarrError::Policy("transcode destination missing parent".into()))?
            .join(REVERT_ROOT_DIR)
            .join(&pub_id);
        let expected_produced_bak = expected_rev_dir.join("produced.bak");
        if rintent.produced_backup_path != expected_produced_bak {
            return Err(MonarrError::Policy(
                "transcode reverse intent backup path mismatch, retained for review".into(),
            ));
        }
        ensure_not_symlink(&rintent.produced_backup_path)?;

        let receipt_key = receipt_key_for(&pub_id);
        let reversed_key = reversed_key_for(&pub_id);
        let (has_receipt, has_reversed): (bool, bool) = self
            .db
            .with_conn({
                let rk = receipt_key.clone();
                let revk = reversed_key.clone();
                move |conn| {
                    let r: bool = conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1)",
                            params![rk],
                            |row| row.get(0),
                        )
                        .map_err(db_error)?;
                    let rv: bool = conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1)",
                            params![revk],
                            |row| row.get(0),
                        )
                        .map_err(db_error)?;
                    Ok((r, rv))
                }
            })
            .await?;

        let removed_media_file_id =
            (receipt.mode == TranscodeActionMode::CopyOnWrite).then(|| receipt.produced.id.clone());

        // Case A: DB reversal already committed; only cleanup/intent retirement remains.
        if !has_receipt && has_reversed {
            if let Err(err) = cleanup_produced_backup_and_dirs(
                &rintent.produced_backup_path,
                &receipt.produced_identity,
                &receipt.produced_sha256,
            )
            .await
            {
                tracing::warn!(
                    publication_id = %pub_id,
                    error = %err,
                    "committed transcode reversal recovery: backup cleanup failed (intent retained)"
                );
            } else if let Err(err) = self.delete_intent(rev_intent_key, raw_intent_json).await {
                tracing::warn!(
                    publication_id = %pub_id,
                    error = %err,
                    "committed transcode reversal recovery: failed to delete reverse intent"
                );
            }
            return Ok(Some(TranscodeReverseOutcome {
                publication_id: pub_id,
                mode: receipt.mode,
                catalog_item_id: receipt.catalog_item_id.clone(),
                restored_media_file_id: receipt.original.id.clone(),
                removed_media_file_id,
                restored_path: receipt.original.path.clone(),
                restored_sha256: receipt.original_sha256.clone(),
                dry_run: false,
                reversed: true,
                reversible: false,
            }));
        }

        if !has_receipt || has_reversed {
            return Err(MonarrError::Policy(
                "transcode reverse intent state inconsistent with DB, retained for review".into(),
            ));
        }

        let dest_parent = receipt
            .destination
            .parent()
            .ok_or_else(|| MonarrError::Policy("transcode destination missing parent".into()))?;
        let dest_parent_id = parent_dev_ino(dest_parent)?;
        let produced_bak_exists = path_exists_no_follow(&rintent.produced_backup_path)?;
        let dest_exists = path_exists_no_follow(&receipt.destination)?;

        match receipt.mode {
            TranscodeActionMode::SafeInPlace => {
                let backup_path = receipt.backup_path.as_deref().ok_or_else(|| {
                    MonarrError::Policy("missing backup path for in-place reverse recovery".into())
                })?;
                let backup_exists = path_exists_no_follow(backup_path)?;

                // Pre-FS abort: nothing was moved yet.
                if dest_exists && backup_exists && !produced_bak_exists {
                    inspect_exact_regular(
                        &receipt.destination,
                        &receipt.produced_identity,
                        Some(1),
                    )?;
                    inspect_exact_regular(backup_path, &receipt.original_identity, Some(1))?;
                    self.delete_intent(rev_intent_key, raw_intent_json).await?;
                    return Ok(None);
                }

                // Mid-FS crash: produced moved to produced.bak, original still at backup_path.
                if !dest_exists && backup_exists && produced_bak_exists {
                    verify_exact_file_digest(
                        &rintent.produced_backup_path,
                        &receipt.produced,
                        &receipt.produced_identity,
                        &receipt.produced_sha256,
                    )
                    .await?;
                    verify_exact_file_digest(
                        backup_path,
                        &receipt.original,
                        &receipt.original_identity,
                        &receipt.original_sha256,
                    )
                    .await?;
                    StorageEngine::restore_recycled_file(
                        &receipt.destination,
                        backup_path,
                        &receipt.original_identity,
                        Some(dest_parent_id),
                    )?;
                    sync_dir(dest_parent)?;
                } else if dest_exists && !backup_exists && produced_bak_exists {
                    // Post-FS / pre-commit crash: original already restored at dest, produced at produced.bak.
                    verify_exact_file_digest(
                        &rintent.produced_backup_path,
                        &receipt.produced,
                        &receipt.produced_identity,
                        &receipt.produced_sha256,
                    )
                    .await?;
                } else {
                    return Err(MonarrError::Policy(
                        "in-place transcode reverse recovery filesystem state ambiguous, retained for review".into(),
                    ));
                }

                let restored_rev = verify_exact_file_digest(
                    &receipt.destination,
                    &receipt.original,
                    &receipt.original_identity,
                    &receipt.original_sha256,
                )
                .await?;
                sync_dir(dest_parent)?;
                sync_dir(&expected_rev_dir)?;

                commit_reverse_db_only(
                    &self.db,
                    rev_intent_key,
                    raw_intent_json,
                    receipt,
                    &rintent.raw_receipt_json,
                    Some(&restored_rev),
                )
                .await?;
            }
            TranscodeActionMode::CopyOnWrite => {
                if dest_exists && !produced_bak_exists {
                    inspect_exact_regular(
                        &receipt.destination,
                        &receipt.produced_identity,
                        Some(1),
                    )?;
                    self.delete_intent(rev_intent_key, raw_intent_json).await?;
                    return Ok(None);
                }
                if dest_exists || !produced_bak_exists {
                    return Err(MonarrError::Policy(
                        "CoW transcode reverse recovery filesystem state ambiguous, retained for review".into(),
                    ));
                }
                verify_exact_file_digest(
                    &rintent.produced_backup_path,
                    &receipt.produced,
                    &receipt.produced_identity,
                    &receipt.produced_sha256,
                )
                .await?;
                sync_dir(dest_parent)?;
                sync_dir(&expected_rev_dir)?;

                commit_reverse_db_only(
                    &self.db,
                    rev_intent_key,
                    raw_intent_json,
                    receipt,
                    &rintent.raw_receipt_json,
                    None,
                )
                .await?;
            }
            TranscodeActionMode::Block => {
                return Err(MonarrError::Policy(
                    "invalid blocked transcode reverse intent".into(),
                ));
            }
        }

        if let Err(err) = cleanup_produced_backup_and_dirs(
            &rintent.produced_backup_path,
            &receipt.produced_identity,
            &receipt.produced_sha256,
        )
        .await
        {
            tracing::warn!(
                publication_id = %pub_id,
                error = %err,
                "recovered transcode reversal committed; backup cleanup failed (intent retained)"
            );
        } else if let Err(err) = self.delete_intent(rev_intent_key, raw_intent_json).await {
            tracing::warn!(
                publication_id = %pub_id,
                error = %err,
                "recovered transcode reversal committed; failed to delete reverse intent"
            );
        }

        let verified = self
            .db
            .verified_media_file(&receipt.original.id)
            .await?
            .filter(|m| {
                m.path == receipt.original.path
                    && (m.dev, m.ino, m.size_bytes)
                        == (
                            receipt.original.dev,
                            receipt.original.ino,
                            receipt.original.size_bytes,
                        )
            })
            .ok_or_else(|| {
                MonarrError::Policy("reversed transcode reader mapping verification failed".into())
            })?;

        Ok(Some(TranscodeReverseOutcome {
            publication_id: pub_id,
            mode: receipt.mode,
            catalog_item_id: receipt.catalog_item_id.clone(),
            restored_media_file_id: verified.id,
            removed_media_file_id,
            restored_path: verified.path,
            restored_sha256: receipt.original_sha256.clone(),
            dry_run: false,
            reversed: true,
            reversible: false,
        }))
    }

    /// Preview or reverse a committed, ownership- and revision-bound transcode publication,
    /// restoring the original file digest and verified catalog/reader mapping cleanly.
    pub async fn reverse_publication(
        &self,
        req: ReverseTranscodePublicationRequest<'_>,
    ) -> Result<TranscodeReverseOutcome> {
        let pub_id = parse_canonical_uuid(req.publication_id, "transcode publication")?;
        if req.expected_catalog_item_id.trim().is_empty()
            || req.expected_media_file_id.trim().is_empty()
        {
            return Err(MonarrError::Policy(
                "transcode reversal requires non-empty catalog_item_id and media_file_id".into(),
            ));
        }

        let receipt_key = receipt_key_for(&pub_id);
        let reversed_key = reversed_key_for(&pub_id);
        let pub_id_for_lookup = pub_id.clone();
        let loaded = self
            .db
            .with_conn({
                let receipt_key = receipt_key.clone();
                let reversed_key = reversed_key.clone();
                move |conn| -> Result<Option<(String, TranscodePublicationReceipt)>> {
                    if let Some(found) = load_kv_json_opt::<TranscodePublicationReceipt>(
                        conn,
                        &receipt_key,
                        "transcode publication receipt",
                    )? {
                        return Ok(Some(found));
                    }
                    let already_rev: bool = conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1)",
                            params![reversed_key],
                            |r| r.get(0),
                        )
                        .map_err(db_error)?;
                    if already_rev {
                        return Ok(None);
                    }
                    Err(MonarrError::NotFound(format!(
                        "unknown transcode publication '{pub_id_for_lookup}'"
                    )))
                }
            })
            .await?;

        let Some((raw_receipt_json, receipt)) = loaded else {
            // Check if a pending reverse intent exists for this publication (post-commit crash cleanup).
            if !req.dry_run {
                if let Some((rk, rjson, rintent)) =
                    self.find_reverse_intent_by_pub_id(&pub_id).await?
                {
                    if let Some(outcome) = self
                        .recover_reverse_intent_inner(&rk, &rjson, rintent)
                        .await?
                    {
                        return Ok(outcome);
                    }
                }
            }
            return Err(MonarrError::Policy(format!(
                "transcode publication '{pub_id}' was already reversed"
            )));
        };

        if receipt.publication_id != pub_id {
            return Err(MonarrError::Policy(
                "transcode publication receipt id mismatch".into(),
            ));
        }
        if receipt.catalog_item_id != req.expected_catalog_item_id
            || receipt.original.catalog_item_id != req.expected_catalog_item_id
            || receipt.produced.catalog_item_id != req.expected_catalog_item_id
        {
            return Err(MonarrError::Policy(
                "transcode publication owner catalog mismatch (stale or wrong owner)".into(),
            ));
        }
        if receipt.original.id != req.expected_media_file_id {
            return Err(MonarrError::Policy(
                "transcode publication owner media file mismatch (stale or wrong owner)".into(),
            ));
        }
        if let Some(expected_job) = req.expected_job_id {
            if receipt.job_id.as_deref() != Some(expected_job) {
                return Err(MonarrError::Policy(
                    "transcode publication owner job mismatch (stale or wrong owner)".into(),
                ));
            }
        }
        if let Some(expected_owner) = req.expected_lease_owner {
            if receipt.lease_owner.as_deref() != Some(expected_owner) {
                return Err(MonarrError::Policy(
                    "transcode publication lease owner mismatch (stale or wrong owner)".into(),
                ));
            }
        }
        if receipt.mode == TranscodeActionMode::Block {
            return Err(MonarrError::Policy(
                "invalid blocked transcode publication receipt".into(),
            ));
        }

        validate_receipt_paths(&receipt, req.allowed_media_roots)?;

        // Check for an interrupted reverse intent on this media file before validating disk state.
        let reverse_intent_key = reverse_intent_key_for(&receipt.original.id);
        let existing_rev_intent = self
            .db
            .with_conn({
                let rk = reverse_intent_key.clone();
                move |conn| {
                    conn.query_row(
                        "SELECT value_json FROM kv_settings WHERE key=?1",
                        params![rk],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(db_error)
                }
            })
            .await?;
        if let Some(raw_ri) = existing_rev_intent {
            if req.dry_run {
                return Err(MonarrError::Policy(
                    "transcode publication has pending reversal intent; recover before previewing"
                        .into(),
                ));
            }
            let rintent: TranscodeReverseIntent = serde_json::from_str(&raw_ri).map_err(|_| {
                MonarrError::Policy("invalid transcode reverse intent, retained for review".into())
            })?;
            if rintent.publication_id != pub_id {
                return Err(MonarrError::Policy(
                    "another transcode reversal is pending for this media file".into(),
                ));
            }
            if let Some(outcome) = self
                .recover_reverse_intent_inner(&reverse_intent_key, &raw_ri, rintent)
                .await?
            {
                return Ok(outcome);
            }
        }

        // Check pending forward intent before inspecting DB/FS readiness.
        let pending_intent_key = intent_key_for(&receipt.original.id);
        let has_pending_intent: bool = self
            .db
            .with_conn({
                let pending_intent_key = pending_intent_key.clone();
                move |conn| {
                    conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1)",
                        params![pending_intent_key],
                        |r| r.get(0),
                    )
                    .map_err(db_error)
                }
            })
            .await?;
        if has_pending_intent {
            return Err(MonarrError::Policy(
                "transcode publication has pending uncommitted intent; recover before reversing"
                    .into(),
            ));
        }

        let restored_revision =
            verify_active_publication_on_disk_and_db(&self.db, &receipt, true).await?;

        self.db
            .with_conn({
                let receipt = receipt.clone();
                let raw_receipt_json = raw_receipt_json.clone();
                let exp_job_id = req.expected_job_id.map(ToOwned::to_owned);
                let exp_lease_owner = req.expected_lease_owner.map(ToOwned::to_owned);
                let active_rev_lease = req
                    .active_reverse_lease
                    .map(|(j, o)| (j.to_owned(), o.to_owned()));
                move |conn| {
                    check_reverse_db_ready(
                        conn,
                        &receipt,
                        &raw_receipt_json,
                        exp_job_id.as_deref(),
                        exp_lease_owner.as_deref(),
                        active_rev_lease
                            .as_ref()
                            .map(|(j, o)| (j.as_str(), o.as_str())),
                    )
                }
            })
            .await?;

        let removed_media_file_id =
            (receipt.mode == TranscodeActionMode::CopyOnWrite).then(|| receipt.produced.id.clone());

        if req.dry_run {
            return Ok(TranscodeReverseOutcome {
                publication_id: pub_id,
                mode: receipt.mode,
                catalog_item_id: receipt.catalog_item_id,
                restored_media_file_id: receipt.original.id,
                removed_media_file_id,
                restored_path: receipt.original.path,
                restored_sha256: receipt.original_sha256,
                dry_run: true,
                reversed: false,
                reversible: true,
            });
        }

        check_movie_scope(&receipt.original, &receipt.destination)?;
        let dest_parent = receipt.destination.parent().ok_or_else(|| {
            MonarrError::Policy("transcode destination missing parent directory".into())
        })?;
        let dest_parent_id = parent_dev_ino(dest_parent)?;
        let rev_pub_dir = dest_parent.join(REVERT_ROOT_DIR).join(&pub_id);
        let produced_bak = rev_pub_dir.join("produced.bak");
        if path_exists_no_follow(&produced_bak)? {
            return Err(MonarrError::Policy(
                "transcode reversal staging path already occupied, retained for review".into(),
            ));
        }

        let reverse_intent = TranscodeReverseIntent {
            publication_id: pub_id.clone(),
            receipt_key: receipt_key.clone(),
            receipt: receipt.clone(),
            raw_receipt_json: raw_receipt_json.clone(),
            produced_backup_path: produced_bak.clone(),
            expected_job_id: req.expected_job_id.map(ToOwned::to_owned),
            expected_lease_owner: req.expected_lease_owner.map(ToOwned::to_owned),
            created_at: Utc::now().to_rfc3339(),
        };
        let reverse_intent_json = serde_json::to_string(&reverse_intent).map_err(|e| {
            MonarrError::Internal(format!("serialize transcode reverse intent failed: {e}"))
        })?;
        self.insert_intent(&reverse_intent_key, &reverse_intent_json)
            .await?;

        let tx_rev_intent_key = reverse_intent_key.clone();
        let tx_rev_intent_json = reverse_intent_json.clone();
        let tx_receipt = receipt.clone();
        let tx_raw_json = raw_receipt_json.clone();
        let tx_exp_job_id = req.expected_job_id.map(ToOwned::to_owned);
        let tx_exp_lease_owner = req.expected_lease_owner.map(ToOwned::to_owned);
        let tx_active_rev_lease = req
            .active_reverse_lease
            .map(|(j, o)| (j.to_owned(), o.to_owned()));
        let tx_produced_bak = produced_bak.clone();

        let tx_res = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_error)?;
                let rev_intent_ok: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1 AND value_json=?2)",
                        params![tx_rev_intent_key, tx_rev_intent_json],
                        |r| r.get(0),
                    )
                    .map_err(db_error)?;
                if !rev_intent_ok {
                    return Err(MonarrError::Policy(
                        "transcode reverse intent missing or modified".into(),
                    ));
                }
                check_reverse_db_ready(
                    &tx,
                    &tx_receipt,
                    &tx_raw_json,
                    tx_exp_job_id.as_deref(),
                    tx_exp_lease_owner.as_deref(),
                    tx_active_rev_lease
                        .as_ref()
                        .map(|(j, o)| (j.as_str(), o.as_str())),
                )?;

                let now_rfc3339 = Utc::now().to_rfc3339();

                match tx_receipt.mode {
                    TranscodeActionMode::SafeInPlace => {
                        let backup_path = tx_receipt.backup_path.as_deref().ok_or_else(|| {
                            MonarrError::Policy("missing backup path for in-place reversal".into())
                        })?;
                        let restored_rev = restored_revision.as_ref().ok_or_else(|| {
                            MonarrError::Policy(
                                "missing verified original revision for in-place reversal".into(),
                            )
                        })?;

                        let changed = tx
                            .execute(
                                "UPDATE media_files SET size_bytes=?1, dev=?2, ino=?3
                                 WHERE id=?4 AND catalog_item_id=?5 AND path=?6
                                   AND size_bytes=?7 AND dev=?8 AND ino=?9 AND superseded=0
                                   AND NOT EXISTS (SELECT 1 FROM transfer_bindings b
                                       WHERE b.info_hash=media_files.source_info_hash COLLATE NOCASE
                                         AND b.hnr_protected=1)",
                                params![
                                    tx_receipt.original.size_bytes as i64,
                                    tx_receipt.original.dev as i64,
                                    tx_receipt.original.ino as i64,
                                    tx_receipt.original.id,
                                    tx_receipt.original.catalog_item_id,
                                    tx_receipt.original.path.to_string_lossy(),
                                    tx_receipt.produced.size_bytes as i64,
                                    tx_receipt.produced.dev as i64,
                                    tx_receipt.produced.ino as i64,
                                ],
                            )
                            .map_err(db_error)?;
                        if changed != 1 {
                            return Err(MonarrError::Policy(
                                "transcode destination mapping or HnR lock changed before reversal"
                                    .into(),
                            ));
                        }
                        tx.execute(
                            "DELETE FROM media_file_revisions WHERE media_file_id=?1",
                            params![tx_receipt.original.id],
                        )
                        .map_err(db_error)?;
                        restored_rev.record(&tx, &tx_receipt.original.id)?;
                        tx.execute(
                            "UPDATE media_file_details SET mediainfo_json=NULL,
                                mediainfo_probed_at=NULL, mediainfo_fingerprint=NULL,
                                updated_at=?2
                             WHERE media_file_id=?1",
                            params![tx_receipt.original.id, now_rfc3339],
                        )
                        .map_err(db_error)?;
                        tx.execute(
                            "UPDATE postprocess_jobs
                             SET status='blocked', lease_owner=NULL, lease_expires_at=NULL,
                                 updated_at=?2, last_error='transcode publication reversed'
                             WHERE media_file_id=?1 AND job_kind='subtitle_sync'
                               AND id LIKE 'sub-recheck:%'
                               AND status IN ('queued','retry_wait')",
                            params![tx_receipt.original.id, now_rfc3339],
                        )
                        .map_err(db_error)?;

                        mark_receipt_reversed_tx(&tx, &tx_receipt, &now_rfc3339)?;

                        inspect_exact_regular(
                            &tx_receipt.destination,
                            &tx_receipt.produced_identity,
                            Some(1),
                        )?;
                        inspect_exact_regular(backup_path, &tx_receipt.original_identity, Some(1))?;

                        StorageEngine::recycle_file_under_parent(
                            &tx_receipt.destination,
                            &tx_produced_bak,
                            &tx_receipt.produced_identity,
                            Some(dest_parent_id),
                            true,
                        )?;
                        if let Err(err) = StorageEngine::restore_recycled_file(
                            &tx_receipt.destination,
                            backup_path,
                            &tx_receipt.original_identity,
                            Some(dest_parent_id),
                        ) {
                            let _ = StorageEngine::restore_recycled_file(
                                &tx_receipt.destination,
                                &tx_produced_bak,
                                &tx_receipt.produced_identity,
                                Some(dest_parent_id),
                            );
                            return Err(err);
                        }
                        if let Some(parent) = tx_receipt.destination.parent() {
                            sync_dir(parent)?;
                        }
                        if let Some(rev_dir) = tx_produced_bak.parent() {
                            sync_dir(rev_dir)?;
                        }
                        if let Err(err) = tx.commit() {
                            let _ = StorageEngine::recycle_file_under_parent(
                                &tx_receipt.destination,
                                backup_path,
                                &tx_receipt.original_identity,
                                Some(dest_parent_id),
                                true,
                            );
                            let _ = StorageEngine::restore_recycled_file(
                                &tx_receipt.destination,
                                &tx_produced_bak,
                                &tx_receipt.produced_identity,
                                Some(dest_parent_id),
                            );
                            return Err(db_error(err));
                        }
                    }
                    TranscodeActionMode::CopyOnWrite => {
                        tx.execute(
                            "UPDATE postprocess_jobs
                             SET status='blocked', lease_owner=NULL, lease_expires_at=NULL,
                                 updated_at=?2, last_error='transcode publication reversed'
                             WHERE media_file_id=?1 AND status IN ('queued','retry_wait')",
                            params![tx_receipt.produced.id, now_rfc3339],
                        )
                        .map_err(db_error)?;
                        let deleted = tx
                            .execute(
                                "DELETE FROM media_files
                                 WHERE id=?1 AND catalog_item_id=?2 AND path=?3
                                   AND size_bytes=?4 AND dev=?5 AND ino=?6 AND superseded=0",
                                params![
                                    tx_receipt.produced.id,
                                    tx_receipt.produced.catalog_item_id,
                                    tx_receipt.produced.path.to_string_lossy(),
                                    tx_receipt.produced.size_bytes as i64,
                                    tx_receipt.produced.dev as i64,
                                    tx_receipt.produced.ino as i64,
                                ],
                            )
                            .map_err(db_error)?;
                        if deleted != 1 {
                            return Err(MonarrError::Policy(
                                "transcode CoW mapping changed before reversal".into(),
                            ));
                        }
                        if !db_entry_matches_revision(
                            &tx,
                            &tx_receipt.original,
                            &tx_receipt.original_sha256,
                        )? {
                            return Err(MonarrError::Policy(
                                "transcode CoW original mapping unavailable for reversal".into(),
                            ));
                        }
                        mark_receipt_reversed_tx(&tx, &tx_receipt, &now_rfc3339)?;

                        inspect_exact_regular(
                            &tx_receipt.destination,
                            &tx_receipt.produced_identity,
                            Some(1),
                        )?;
                        let dest_parent = tx_receipt.destination.parent().ok_or_else(|| {
                            MonarrError::Policy("missing destination parent".into())
                        })?;
                        let revert_root = dest_parent.join(REVERT_ROOT_DIR);
                        if path_exists_no_follow(&revert_root)? {
                            validate_private_dir_on_device(
                                &revert_root,
                                tx_receipt.produced_identity.dev,
                            )?;
                        }
                        StorageEngine::recycle_file_under_parent(
                            &tx_receipt.destination,
                            &tx_produced_bak,
                            &tx_receipt.produced_identity,
                            Some(dest_parent_id),
                            true,
                        )?;
                        sync_dir(dest_parent)?;
                        if let Some(rev_dir) = tx_produced_bak.parent() {
                            sync_dir(rev_dir)?;
                        }
                        if let Err(err) = tx.commit() {
                            let _ = StorageEngine::restore_recycled_file(
                                &tx_receipt.destination,
                                &tx_produced_bak,
                                &tx_receipt.produced_identity,
                                Some(dest_parent_id),
                            );
                            cleanup_empty_revert_dir(&tx_produced_bak);
                            return Err(db_error(err));
                        }
                    }
                    TranscodeActionMode::Block => unreachable!(),
                }
                Ok(())
            })
            .await;

        if let Err(err) = tx_res {
            let dest_is_produced =
                inspect_exact_regular(&receipt.destination, &receipt.produced_identity, Some(1))
                    .is_ok();
            let bak_absent = !path_exists_no_follow(&produced_bak).unwrap_or(true);
            let orig_bak_ok = match receipt.mode {
                TranscodeActionMode::SafeInPlace => {
                    receipt.backup_path.as_deref().is_some_and(|b| {
                        inspect_exact_regular(b, &receipt.original_identity, Some(1)).is_ok()
                    })
                }
                TranscodeActionMode::CopyOnWrite => true,
                TranscodeActionMode::Block => false,
            };
            if dest_is_produced && bak_absent && orig_bak_ok {
                let _ = self
                    .delete_intent(&reverse_intent_key, &reverse_intent_json)
                    .await;
            }
            return Err(err);
        }

        if let Err(err) = cleanup_produced_backup_and_dirs(
            &produced_bak,
            &receipt.produced_identity,
            &receipt.produced_sha256,
        )
        .await
        {
            tracing::warn!(
                publication_id = %pub_id,
                error = %err,
                "transcode reversal committed; post-commit backup cleanup failed (intent retained)"
            );
        } else if let Err(err) = self
            .delete_intent(&reverse_intent_key, &reverse_intent_json)
            .await
        {
            tracing::warn!(
                publication_id = %pub_id,
                error = %err,
                "transcode reversal committed; failed to delete reverse intent"
            );
        }

        let verified = self
            .db
            .verified_media_file(&receipt.original.id)
            .await?
            .filter(|m| {
                m.path == receipt.original.path
                    && (m.dev, m.ino, m.size_bytes)
                        == (
                            receipt.original.dev,
                            receipt.original.ino,
                            receipt.original.size_bytes,
                        )
            })
            .ok_or_else(|| {
                MonarrError::Policy("reversed transcode reader mapping verification failed".into())
            })?;

        Ok(TranscodeReverseOutcome {
            publication_id: pub_id,
            mode: receipt.mode,
            catalog_item_id: receipt.catalog_item_id,
            restored_media_file_id: verified.id,
            removed_media_file_id,
            restored_path: verified.path,
            restored_sha256: receipt.original_sha256,
            dry_run: false,
            reversed: true,
            reversible: false,
        })
    }

    async fn find_reverse_intent_by_pub_id(
        &self,
        pub_id: &str,
    ) -> Result<Option<(String, String, TranscodeReverseIntent)>> {
        let target = pub_id.to_string();
        self.db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare("SELECT key, value_json FROM kv_settings WHERE key LIKE ?1")
                    .map_err(db_error)?;
                let pattern = format!("{REVERSE_INTENT_KEY_PREFIX}%");
                let mut rows = stmt.query(params![pattern]).map_err(db_error)?;
                while let Some(row) = rows.next().map_err(db_error)? {
                    let key: String = row.get(0).map_err(db_error)?;
                    let raw: String = row.get(1).map_err(db_error)?;
                    if let Ok(parsed) = serde_json::from_str::<TranscodeReverseIntent>(&raw) {
                        if parsed.publication_id == target {
                            return Ok(Some((key, raw, parsed)));
                        }
                    }
                }
                Ok(None)
            })
            .await
    }

    /// Preview or prune expired / over-budget `.monarr-revert` backups with strict ownership,
    /// root-containment, and active-intent guards.
    pub async fn purge_expired_revert_backups(
        &self,
        policy: &RevertBackupGcPolicy,
    ) -> Result<RevertBackupGcReport> {
        if policy.max_removals == 0 {
            return Ok(RevertBackupGcReport {
                dry_run: policy.dry_run,
                scanned_receipts: 0,
                candidate_count: 0,
                candidate_bytes: 0,
                removed_count: 0,
                reclaimed_bytes: 0,
                skipped_count: 0,
                entries: Vec::new(),
            });
        }
        if !policy.dry_run && policy.allowed_media_roots.is_empty() {
            return Err(MonarrError::Policy(
                "revert backup GC requires explicit allowed_media_roots when dry_run is false"
                    .into(),
            ));
        }

        let (mut receipts, pinned_files) = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT key, value_json FROM kv_settings WHERE key LIKE ?1")
                    .map_err(db_error)?;
                let pattern = format!("{RECEIPT_KEY_PREFIX}%");
                let mut rows = stmt.query(params![pattern]).map_err(db_error)?;
                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(db_error)? {
                    let key: String = row.get(0).map_err(db_error)?;
                    let raw: String = row.get(1).map_err(db_error)?;
                    if let Ok(receipt) = serde_json::from_str::<TranscodePublicationReceipt>(&raw) {
                        if receipt.mode == TranscodeActionMode::SafeInPlace
                            && receipt.reversed_at.is_none()
                            && receipt.backup_path.is_some()
                        {
                            out.push((key, raw, receipt));
                        }
                    }
                }
                drop(rows);
                drop(stmt);

                let mut pinned = std::collections::HashSet::new();
                for prefix in [INTENT_KEY_PREFIX, REVERSE_INTENT_KEY_PREFIX] {
                    let mut p_stmt = conn
                        .prepare("SELECT key FROM kv_settings WHERE key LIKE ?1")
                        .map_err(db_error)?;
                    let p_pat = format!("{prefix}%");
                    let mut p_rows = p_stmt.query(params![p_pat]).map_err(db_error)?;
                    while let Some(row) = p_rows.next().map_err(db_error)? {
                        let key: String = row.get(0).map_err(db_error)?;
                        if let Some(id) = key.strip_prefix(prefix) {
                            pinned.insert(id.to_string());
                        }
                    }
                }
                Ok((out, pinned))
            })
            .await?;

        let scanned_receipts = receipts.len();
        receipts.sort_by(|a, b| a.2.committed_at.cmp(&b.2.committed_at));

        let now = Utc::now();
        let roots_opt = (!policy.allowed_media_roots.is_empty())
            .then_some(policy.allowed_media_roots.as_slice());

        struct EligibleBackup {
            key: String,
            raw: String,
            receipt: TranscodePublicationReceipt,
            backup_path: PathBuf,
            size_bytes: u64,
            expired: bool,
        }

        let mut eligible = Vec::new();
        let mut skipped_count = 0usize;
        let mut total_bytes = 0u64;

        for (key, raw, receipt) in receipts {
            if pinned_files.contains(&receipt.original.id)
                || check_movie_scope(&receipt.original, &receipt.destination).is_err()
                || validate_receipt_paths(&receipt, roots_opt).is_err()
            {
                skipped_count += 1;
                continue;
            }
            let Some(backup_path) = receipt.backup_path.clone() else {
                skipped_count += 1;
                continue;
            };
            let Some(pub_dir) = backup_path.parent() else {
                skipped_count += 1;
                continue;
            };
            let Some(revert_root) = pub_dir.parent() else {
                skipped_count += 1;
                continue;
            };
            if validate_private_dir_on_device(revert_root, receipt.original_identity.dev).is_err()
                || validate_private_dir_on_device(pub_dir, receipt.original_identity.dev).is_err()
            {
                skipped_count += 1;
                continue;
            }
            let Ok(actual) =
                inspect_exact_regular(&backup_path, &receipt.original_identity, Some(1))
            else {
                skipped_count += 1;
                continue;
            };
            let expired = chrono::DateTime::parse_from_rfc3339(&receipt.committed_at)
                .ok()
                .is_some_and(|dt| {
                    let age = now.signed_duration_since(dt.with_timezone(&Utc));
                    age.num_seconds() >= 0 && (age.num_seconds() as u64) >= policy.max_age_secs
                });
            total_bytes = total_bytes.saturating_add(actual.size_bytes);
            eligible.push(EligibleBackup {
                key,
                raw,
                receipt,
                backup_path,
                size_bytes: actual.size_bytes,
                expired,
            });
        }

        let mut remaining_bytes = total_bytes;
        let mut candidates = Vec::new();
        for item in eligible {
            if candidates.len() >= policy.max_removals {
                break;
            }
            let over_budget = policy
                .max_total_bytes
                .is_some_and(|cap| remaining_bytes > cap);
            if item.expired || over_budget {
                let reason = if item.expired {
                    "ttl_expired"
                } else {
                    "max_total_bytes_exceeded"
                };
                remaining_bytes = remaining_bytes.saturating_sub(item.size_bytes);
                candidates.push((item, reason.to_string()));
            }
        }

        let candidate_count = candidates.len();
        let candidate_bytes = candidates.iter().map(|(i, _)| i.size_bytes).sum();
        let mut entries = Vec::with_capacity(candidate_count);
        let mut removed_count = 0usize;
        let mut reclaimed_bytes = 0u64;

        for (item, reason) in candidates {
            if policy.dry_run {
                entries.push(RevertBackupGcEntry {
                    publication_id: item.receipt.publication_id,
                    backup_path: item.backup_path,
                    size_bytes: item.size_bytes,
                    committed_at: item.receipt.committed_at,
                    reason,
                });
                continue;
            }

            let mut updated_receipt = item.receipt.clone();
            updated_receipt.backup_path = None;
            let updated_json = serde_json::to_string(&updated_receipt).map_err(|e| {
                MonarrError::Internal(format!(
                    "serialize GC-updated transcode receipt failed: {e}"
                ))
            })?;
            let tx_key = item.key.clone();
            let tx_raw = item.raw.clone();
            let tx_orig_id = item.receipt.original.id.clone();
            let tx_prod_id = item.receipt.produced.id.clone();
            let tx_intent_key = intent_key_for(&tx_orig_id);
            let tx_rev_intent_key = reverse_intent_key_for(&tx_orig_id);

            let committed = self
                .db
                .with_conn(move |conn| {
                    let tx = conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(db_error)?;
                    let lease_now_s = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
                    let blocked: bool = tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key IN (?1, ?2))
                                OR EXISTS(
                                    SELECT 1 FROM postprocess_jobs
                                    WHERE media_file_id IN (?3, ?4)
                                      AND status = 'running'
                                      AND dry_run = 0
                                      AND lease_expires_at IS NOT NULL
                                      AND julianday(lease_expires_at) > julianday(?5)
                                )",
                            params![
                                tx_intent_key,
                                tx_rev_intent_key,
                                tx_orig_id,
                                tx_prod_id,
                                lease_now_s
                            ],
                            |r| r.get(0),
                        )
                        .map_err(db_error)?;
                    if blocked {
                        return Ok(false);
                    }
                    let changed = tx
                        .execute(
                            "UPDATE kv_settings SET value_json=?1, updated_at=?2
                             WHERE key=?3 AND value_json=?4",
                            params![updated_json, Utc::now().to_rfc3339(), tx_key, tx_raw],
                        )
                        .map_err(db_error)?;
                    if changed != 1 {
                        return Ok(false);
                    }
                    tx.commit().map_err(db_error)?;
                    Ok(true)
                })
                .await?;

            if !committed {
                skipped_count += 1;
                continue;
            }

            if let Ok(()) =
                inspect_exact_regular(&item.backup_path, &item.receipt.original_identity, Some(1))
                    .map(|_| ())
            {
                if let Err(err) = std::fs::remove_file(&item.backup_path) {
                    tracing::warn!(
                        publication_id = %item.receipt.publication_id,
                        path = %item.backup_path.display(),
                        error = %err,
                        "revert backup GC committed receipt update; failed to remove backup file"
                    );
                } else {
                    if let Some(pub_dir) = item.backup_path.parent() {
                        let _ = sync_dir(pub_dir);
                    }
                    cleanup_empty_revert_dir(&item.backup_path);
                    reclaimed_bytes = reclaimed_bytes.saturating_add(item.size_bytes);
                }
            }
            removed_count += 1;
            entries.push(RevertBackupGcEntry {
                publication_id: item.receipt.publication_id,
                backup_path: item.backup_path,
                size_bytes: item.size_bytes,
                committed_at: item.receipt.committed_at,
                reason,
            });
        }

        Ok(RevertBackupGcReport {
            dry_run: policy.dry_run,
            scanned_receipts,
            candidate_count,
            candidate_bytes,
            removed_count,
            reclaimed_bytes,
            skipped_count,
            entries,
        })
    }
}

async fn verify_exact_file_digest(
    path: &Path,
    entry: &MediaFileEntry,
    identity: &FileIdentity,
    expected_sha256: &str,
) -> Result<MediaRevision> {
    inspect_exact_regular(path, identity, Some(1))?;
    let probe_entry = MediaFileEntry {
        path: path.to_path_buf(),
        ..entry.clone()
    };
    let rev = Database::capture_media_revision(&probe_entry).await?;
    if rev.sha256() != expected_sha256 {
        return Err(MonarrError::Policy(format!(
            "transcode file digest mismatch at '{}', retained for review",
            path.display()
        )));
    }
    Ok(rev)
}

async fn cleanup_produced_backup_and_dirs(
    produced_bak: &Path,
    produced_identity: &FileIdentity,
    produced_sha256: &str,
) -> Result<()> {
    if path_exists_no_follow(produced_bak)? {
        inspect_exact_regular(produced_bak, produced_identity, Some(1))?;
        let bak_entry = MediaFileEntry {
            id: "reverse-produced-bak".into(),
            catalog_item_id: String::new(),
            path: produced_bak.to_path_buf(),
            size_bytes: produced_identity.size_bytes,
            dev: produced_identity.dev,
            ino: produced_identity.ino,
            quality_label: String::new(),
            score: 0,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        if Database::capture_media_revision(&bak_entry).await?.sha256() != produced_sha256 {
            return Err(MonarrError::Policy(
                "transcode reversal backup digest mismatch, retained for review".into(),
            ));
        }
        std::fs::remove_file(produced_bak)?;
        if let Some(pub_dir) = produced_bak.parent() {
            let _ = sync_dir(pub_dir);
        }
    }
    cleanup_empty_revert_dir(produced_bak);
    Ok(())
}

async fn commit_reverse_db_only(
    db: &Database,
    rev_intent_key: &str,
    raw_intent_json: &str,
    receipt: &TranscodePublicationReceipt,
    raw_receipt_json: &str,
    restored_rev: Option<&MediaRevision>,
) -> Result<()> {
    let tx_rev_key = rev_intent_key.to_string();
    let tx_rev_json = raw_intent_json.to_string();
    let tx_receipt = receipt.clone();
    let tx_raw_receipt = raw_receipt_json.to_string();
    let tx_restored_rev = restored_rev.cloned();
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let intent_ok: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1 AND value_json=?2)",
                params![tx_rev_key, tx_rev_json],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if !intent_ok {
            return Err(MonarrError::Policy(
                "transcode reverse intent missing or modified during recovery".into(),
            ));
        }
        let receipt_ok: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1 AND value_json=?2)",
                params![receipt_key_for(&tx_receipt.publication_id), tx_raw_receipt],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if !receipt_ok {
            return Err(MonarrError::Policy(
                "transcode publication receipt missing or modified during reverse recovery".into(),
            ));
        }
        let now_rfc3339 = Utc::now().to_rfc3339();
        match tx_receipt.mode {
            TranscodeActionMode::SafeInPlace => {
                let rev = tx_restored_rev.as_ref().ok_or_else(|| {
                    MonarrError::Policy(
                        "missing restored revision for in-place reverse recovery".into(),
                    )
                })?;
                let changed = tx
                    .execute(
                        "UPDATE media_files SET size_bytes=?1, dev=?2, ino=?3
                         WHERE id=?4 AND catalog_item_id=?5 AND path=?6
                           AND size_bytes=?7 AND dev=?8 AND ino=?9 AND superseded=0",
                        params![
                            tx_receipt.original.size_bytes as i64,
                            tx_receipt.original.dev as i64,
                            tx_receipt.original.ino as i64,
                            tx_receipt.original.id,
                            tx_receipt.original.catalog_item_id,
                            tx_receipt.original.path.to_string_lossy(),
                            tx_receipt.produced.size_bytes as i64,
                            tx_receipt.produced.dev as i64,
                            tx_receipt.produced.ino as i64,
                        ],
                    )
                    .map_err(db_error)?;
                if changed != 1 {
                    return Err(MonarrError::Policy(
                        "transcode destination mapping changed during reverse recovery".into(),
                    ));
                }
                tx.execute(
                    "DELETE FROM media_file_revisions WHERE media_file_id=?1",
                    params![tx_receipt.original.id],
                )
                .map_err(db_error)?;
                rev.record(&tx, &tx_receipt.original.id)?;
                tx.execute(
                    "UPDATE media_file_details SET mediainfo_json=NULL,
                        mediainfo_probed_at=NULL, mediainfo_fingerprint=NULL,
                        updated_at=?2
                     WHERE media_file_id=?1",
                    params![tx_receipt.original.id, now_rfc3339],
                )
                .map_err(db_error)?;
                tx.execute(
                    "UPDATE postprocess_jobs
                     SET status='blocked', lease_owner=NULL, lease_expires_at=NULL,
                         updated_at=?2, last_error='transcode publication reversed'
                     WHERE media_file_id=?1 AND job_kind='subtitle_sync'
                       AND id LIKE 'sub-recheck:%'
                       AND status IN ('queued','retry_wait')",
                    params![tx_receipt.original.id, now_rfc3339],
                )
                .map_err(db_error)?;
            }
            TranscodeActionMode::CopyOnWrite => {
                tx.execute(
                    "UPDATE postprocess_jobs
                     SET status='blocked', lease_owner=NULL, lease_expires_at=NULL,
                         updated_at=?2, last_error='transcode publication reversed'
                     WHERE media_file_id=?1 AND status IN ('queued','retry_wait')",
                    params![tx_receipt.produced.id, now_rfc3339],
                )
                .map_err(db_error)?;
                let deleted = tx
                    .execute(
                        "DELETE FROM media_files
                         WHERE id=?1 AND catalog_item_id=?2 AND path=?3
                           AND size_bytes=?4 AND dev=?5 AND ino=?6 AND superseded=0",
                        params![
                            tx_receipt.produced.id,
                            tx_receipt.produced.catalog_item_id,
                            tx_receipt.produced.path.to_string_lossy(),
                            tx_receipt.produced.size_bytes as i64,
                            tx_receipt.produced.dev as i64,
                            tx_receipt.produced.ino as i64,
                        ],
                    )
                    .map_err(db_error)?;
                if deleted != 1 {
                    return Err(MonarrError::Policy(
                        "transcode CoW mapping changed during reverse recovery".into(),
                    ));
                }
            }
            TranscodeActionMode::Block => unreachable!(),
        }
        mark_receipt_reversed_tx(&tx, &tx_receipt, &now_rfc3339)?;
        tx.commit().map_err(db_error)
    })
    .await
}

fn load_kv_json_opt<T: serde::de::DeserializeOwned>(
    conn: &Connection,
    key: &str,
    label: &str,
) -> Result<Option<(String, T)>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key=?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let parsed: T = serde_json::from_str(&raw)
        .map_err(|_| MonarrError::Policy(format!("invalid {label}, retained for review")))?;
    Ok(Some((raw, parsed)))
}

fn validate_receipt_paths(
    receipt: &TranscodePublicationReceipt,
    allowed_roots: Option<&[PathBuf]>,
) -> Result<()> {
    for (p, label) in [
        (&receipt.destination, "destination"),
        (&receipt.original.path, "original"),
        (&receipt.produced.path, "produced"),
    ] {
        if !has_clean_abs_path(p) {
            return Err(MonarrError::Policy(format!(
                "transcode receipt {label} path must be clean and absolute"
            )));
        }
        ensure_not_symlink(p)?;
        let parent = p.parent().ok_or_else(|| {
            MonarrError::Policy(format!("transcode receipt {label} path missing parent"))
        })?;
        ensure_not_symlink(parent)?;
        if std::fs::canonicalize(parent)? != parent {
            return Err(MonarrError::Policy(format!(
                "transcode receipt {label} parent has symlinked ancestor"
            )));
        }
    }

    if receipt.mode == TranscodeActionMode::SafeInPlace {
        let backup = receipt.backup_path.as_deref().ok_or_else(|| {
            MonarrError::Policy(
                "in-place transcode receipt missing backup path (purged or unavailable)".into(),
            )
        })?;
        let expected_backup =
            revert_backup_path_for(&receipt.original.path, &receipt.publication_id)?;
        if backup != expected_backup {
            return Err(MonarrError::Policy(
                "in-place transcode receipt backup path mismatch".into(),
            ));
        }
        if let Some(pub_dir) = backup.parent() {
            if let Some(rev_root) = pub_dir.parent() {
                ensure_not_symlink(rev_root)?;
            }
            ensure_not_symlink(pub_dir)?;
        }
        ensure_not_symlink(backup)?;
    } else if receipt.backup_path.is_some() {
        return Err(MonarrError::Policy(
            "copy-on-write transcode receipt cannot reference in-place backup".into(),
        ));
    }

    if let Some(roots) = allowed_roots {
        let mut dest_allowed = false;
        let mut orig_allowed = false;
        for root in roots {
            if let Ok(canon_root) = std::fs::canonicalize(root) {
                if receipt.destination.starts_with(&canon_root) {
                    dest_allowed = true;
                }
                if receipt.original.path.starts_with(&canon_root) {
                    orig_allowed = true;
                }
            }
        }
        if !dest_allowed || !orig_allowed {
            return Err(MonarrError::Policy(
                "transcode publication path outside allowed media roots".into(),
            ));
        }
    }

    Ok(())
}

async fn verify_active_publication_on_disk_and_db(
    db: &Database,
    receipt: &TranscodePublicationReceipt,
    require_backup: bool,
) -> Result<Option<MediaRevision>> {
    inspect_exact_regular(&receipt.destination, &receipt.produced_identity, Some(1))?;
    let dest_entry = MediaFileEntry {
        path: receipt.destination.clone(),
        ..receipt.produced.clone()
    };
    if Database::capture_media_revision(&dest_entry)
        .await?
        .sha256()
        != receipt.produced_sha256
    {
        return Err(MonarrError::Policy(
            "transcode destination changed after publication, refusing operation".into(),
        ));
    }

    let db_prod = db
        .verified_media_file(&receipt.produced.id)
        .await?
        .filter(|m| {
            m.catalog_item_id == receipt.catalog_item_id
                && m.path == receipt.produced.path
                && (m.size_bytes, m.dev, m.ino)
                    == (
                        receipt.produced.size_bytes,
                        receipt.produced.dev,
                        receipt.produced.ino,
                    )
        });
    if db_prod.is_none() {
        return Err(MonarrError::Policy(
            "published transcode catalog mapping missing or diverged".into(),
        ));
    }

    match receipt.mode {
        TranscodeActionMode::SafeInPlace => {
            if !require_backup {
                return Ok(None);
            }
            let backup = receipt.backup_path.as_deref().ok_or_else(|| {
                MonarrError::Policy("in-place transcode receipt missing backup path".into())
            })?;
            let pub_dir = backup.parent().ok_or_else(|| {
                MonarrError::Policy("in-place transcode backup missing publication dir".into())
            })?;
            let revert_root = pub_dir.parent().ok_or_else(|| {
                MonarrError::Policy("in-place transcode backup missing revert root".into())
            })?;
            validate_private_dir_on_device(revert_root, receipt.original_identity.dev)?;
            validate_private_dir_on_device(pub_dir, receipt.original_identity.dev)?;
            inspect_exact_regular(backup, &receipt.original_identity, Some(1))?;
            let backup_entry = MediaFileEntry {
                path: backup.to_path_buf(),
                ..receipt.original.clone()
            };
            let orig_rev = Database::capture_media_revision(&backup_entry).await?;
            if orig_rev.sha256() != receipt.original_sha256 {
                return Err(MonarrError::Policy(
                    "transcode original backup changed, refusing operation".into(),
                ));
            }
            Ok(Some(orig_rev))
        }
        TranscodeActionMode::CopyOnWrite => {
            inspect_exact_regular(&receipt.original.path, &receipt.original_identity, None)?;
            if Database::capture_media_revision(&receipt.original)
                .await?
                .sha256()
                != receipt.original_sha256
            {
                return Err(MonarrError::Policy(
                    "transcode original source changed after publication, refusing operation"
                        .into(),
                ));
            }
            let db_orig = db
                .verified_media_file(&receipt.original.id)
                .await?
                .filter(|m| {
                    m.catalog_item_id == receipt.catalog_item_id
                        && m.path == receipt.original.path
                        && (m.size_bytes, m.dev, m.ino)
                            == (
                                receipt.original.size_bytes,
                                receipt.original.dev,
                                receipt.original.ino,
                            )
                });
            if db_orig.is_none() {
                return Err(MonarrError::Policy(
                    "transcode CoW original catalog mapping missing or diverged".into(),
                ));
            }
            Ok(None)
        }
        TranscodeActionMode::Block => Err(MonarrError::Policy(
            "invalid blocked transcode receipt".into(),
        )),
    }
}

fn check_reverse_db_ready(
    conn: &Connection,
    receipt: &TranscodePublicationReceipt,
    raw_receipt_json: &str,
    expected_job_id: Option<&str>,
    expected_lease_owner: Option<&str>,
    active_reverse_lease: Option<(&str, &str)>,
) -> Result<()> {
    let receipt_key = receipt_key_for(&receipt.publication_id);
    let reversed_key = reversed_key_for(&receipt.publication_id);
    let active_key = active_receipt_key_for(&receipt.original.id);
    let intent_key = intent_key_for(&receipt.original.id);

    let kv_ok: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1 AND value_json=?2)
                AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key=?3)
                AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key=?4)",
            params![receipt_key, raw_receipt_json, reversed_key, intent_key],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if !kv_ok {
        return Err(MonarrError::Policy(
            "transcode publication receipt missing, reversed, or pending recovery".into(),
        ));
    }

    let Some((_, active_ptr)) = load_kv_json_opt::<ActivePublicationPointer>(
        conn,
        &active_key,
        "active transcode publication pointer",
    )?
    else {
        return Err(MonarrError::Policy(
            "transcode publication is no longer active (already reversed or missing)".into(),
        ));
    };
    if active_ptr.publication_id != receipt.publication_id {
        return Err(MonarrError::Policy(
            "transcode publication superseded by a newer publication (stale owner/receipt)".into(),
        ));
    }

    let cat_ok: bool = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM catalog_items WHERE id=?1 AND NOT monarr_restricted_kind(kind)
            )",
            params![receipt.catalog_item_id],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if !cat_ok {
        return Err(MonarrError::Policy(
            "transcode catalog owner missing or restricted".into(),
        ));
    }

    if !db_entry_matches_revision(conn, &receipt.produced, &receipt.produced_sha256)? {
        return Err(MonarrError::Policy(
            "published transcode catalog mapping or revision changed".into(),
        ));
    }

    if receipt.mode == TranscodeActionMode::CopyOnWrite
        && !db_entry_matches_revision(conn, &receipt.original, &receipt.original_sha256)?
    {
        return Err(MonarrError::Policy(
            "original catalog mapping changed after CoW publication".into(),
        ));
    }

    if receipt.mode == TranscodeActionMode::SafeInPlace {
        let hnr_locked: bool = conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM media_files f
                    JOIN transfer_bindings b ON b.info_hash=f.source_info_hash COLLATE NOCASE
                    WHERE f.id=?1 AND b.hnr_protected=1
                )",
                params![receipt.produced.id],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if hnr_locked {
            return Err(MonarrError::Policy(
                "transcode target gained HnR lock, refusing reversal".into(),
            ));
        }
    }

    let lease_now_s = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    if let Some((rev_job_id, rev_owner)) = active_reverse_lease {
        let owns_rev_lease: bool = conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM postprocess_jobs
                    WHERE id = ?1
                      AND status = 'running'
                      AND lease_owner = ?2
                      AND dry_run = 0
                      AND lease_expires_at IS NOT NULL
                      AND julianday(lease_expires_at) > julianday(?3)
                )",
                params![rev_job_id, rev_owner, lease_now_s],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if !owns_rev_lease {
            return Err(MonarrError::Policy(
                "transcode reversal worker lost its claim (lease expired or stale owner)".into(),
            ));
        }
    } else {
        if let Some(exp_owner) = expected_lease_owner {
            if let Some(job_id) = expected_job_id.or(receipt.job_id.as_deref()) {
                let row: Option<(String, Option<String>, Option<String>)> = conn
                    .query_row(
                        "SELECT status, lease_owner, lease_expires_at
                         FROM postprocess_jobs WHERE id = ?1",
                        params![job_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(db_error)?;
                if let Some((status, db_owner, db_exp)) = row {
                    if status == "running" {
                        let valid_running: bool = conn
                            .query_row(
                                "SELECT ?1 = ?2
                                    AND ?3 IS NOT NULL
                                    AND julianday(?3) > julianday(?4)",
                                params![
                                    db_owner.as_deref().unwrap_or(""),
                                    exp_owner,
                                    db_exp,
                                    lease_now_s
                                ],
                                |r| r.get(0),
                            )
                            .map_err(db_error)?;
                        if !valid_running {
                            return Err(MonarrError::Policy(
                                "transcode owner lost its claim (lease expired or superseded; stale owner)".into(),
                            ));
                        }
                    } else if matches!(status.as_str(), "blocked" | "dead_letter" | "cancelled") {
                        return Err(MonarrError::Policy(format!(
                            "transcode job owner is in terminal '{status}' state (stale owner)"
                        )));
                    }
                }
            }
        }

        let exclude_job = expected_lease_owner.and(expected_job_id.or(receipt.job_id.as_deref()));
        let foreign_live_lease: bool = conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM postprocess_jobs
                    WHERE media_file_id IN (?1, ?2)
                      AND status = 'running'
                      AND dry_run = 0
                      AND lease_expires_at IS NOT NULL
                      AND julianday(lease_expires_at) > julianday(?3)
                      AND (?4 IS NULL OR id != ?4)
                )",
                params![
                    receipt.original.id,
                    receipt.produced.id,
                    lease_now_s,
                    exclude_job,
                ],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if foreign_live_lease {
            return Err(MonarrError::Policy(
                "cannot reverse transcode while another worker holds an active lease".into(),
            ));
        }
    }

    Ok(())
}

fn mark_receipt_reversed_tx(
    tx: &Connection,
    receipt: &TranscodePublicationReceipt,
    now_rfc3339: &str,
) -> Result<()> {
    let mut reversed_receipt = receipt.clone();
    reversed_receipt.reversed_at = Some(now_rfc3339.to_string());
    let reversed_json = serde_json::to_string(&reversed_receipt).map_err(|e| {
        MonarrError::Internal(format!("serialize reversed transcode receipt failed: {e}"))
    })?;
    let changed = tx
        .execute(
            "UPDATE kv_settings SET key=?1, value_json=?2, updated_at=?3 WHERE key=?4",
            params![
                reversed_key_for(&receipt.publication_id),
                reversed_json,
                now_rfc3339,
                receipt_key_for(&receipt.publication_id),
            ],
        )
        .map_err(db_error)?;
    if changed != 1 {
        return Err(MonarrError::Policy(
            "transcode publication receipt vanished before reversal commit".into(),
        ));
    }

    tx.execute(
        "DELETE FROM kv_settings WHERE key=?1",
        params![active_receipt_key_for(&receipt.original.id)],
    )
    .map_err(db_error)?;

    if let Some(ref job_id) = receipt.job_id {
        let jkey = job_receipt_key_for(job_id);
        let jptr = JobPublicationPointer {
            publication_id: receipt.publication_id.clone(),
            media_file_id: receipt.original.id.clone(),
            reversed: true,
        };
        let jjson = serde_json::to_string(&jptr).map_err(|e| {
            MonarrError::Internal(format!("serialize reversed job pointer failed: {e}"))
        })?;
        tx.execute(
            "UPDATE kv_settings SET value_json=?2, updated_at=?3 WHERE key=?1",
            params![jkey, jjson, now_rfc3339],
        )
        .map_err(db_error)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::TranscodeModuleConfig;
    use monarr_core::{CatalogItem, EventBus, MediaKind};
    use tempfile::tempdir;

    fn test_item(id: &str, root_path: PathBuf) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.into(),
            kind: MediaKind::Movie,
            title: "Test Movie".into(),
            year: Some(2024),
            external_id: Some("tt0000001".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path,
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn cow_recovery_rechecks_installed_identity_in_tx() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db_path = root.join("pub.db");
        let source = root.join("Movie.mkv");
        let dest = cow_output_path(&source);
        std::fs::write(&source, b"ORIGINAL-BYTES").unwrap();
        std::fs::write(&dest, b"PRODUCED-BYTES").unwrap();

        let orig_id = StorageEngine::inspect_file(&source).unwrap();
        let prod_id = StorageEngine::inspect_file(&dest).unwrap();
        let db = Database::open(&db_path).unwrap();
        let item = test_item("mv-1", root.clone());
        let file = MediaFileEntry {
            id: "mf-1".into(),
            catalog_item_id: item.id.clone(),
            path: source.clone(),
            size_bytes: orig_id.size_bytes,
            dev: orig_id.dev,
            ino: orig_id.ino,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        db.register_verified_media(&[item], vec![file.clone()])
            .await
            .unwrap();

        let source_sha = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();
        let produced_entry = MediaFileEntry {
            id: "mf-2".into(),
            path: dest.clone(),
            size_bytes: prod_id.size_bytes,
            dev: prod_id.dev,
            ino: prod_id.ino,
            ..file.clone()
        };
        let revision = Database::capture_media_revision(&produced_entry)
            .await
            .unwrap();
        let stage_path = root
            .join(format!(".monarr-transcode-{}", Uuid::new_v4()))
            .join("output.mkv");
        let intent = TranscodePublicationIntent {
            publication_id: Uuid::new_v4().to_string(),
            mode: TranscodeActionMode::CopyOnWrite,
            original: file.clone(),
            produced: produced_entry.clone(),
            destination: dest.clone(),
            stage_path,
            backup_path: None,
            revert_backup_path: None,
            original_identity: Some(orig_id.clone()),
            produced_identity: Some(prod_id.clone()),
            job_id: None,
            lease_owner: None,
            policy_revision: None,
            original_sha256: source_sha.clone(),
            produced_sha256: revision.sha256(),
        };
        let intent_key = intent_key_for(&file.id);
        let intent_json = serde_json::to_string(&intent).unwrap();
        let engine = TranscodeEngine::new(
            TranscodeModuleConfig {
                dry_run: false,
                target_codec: "hevc".into(),
                copy_on_write_on_hardlink: true,
                respect_hnr_lock: true,
            },
            db.clone(),
            EventBus::default(),
        );
        engine
            .insert_intent(&intent_key, &intent_json)
            .await
            .unwrap();

        // Replace destination with a different file before commit_publication_tx runs.
        std::fs::write(&dest, b"SUBSTITUTED-EXTERNAL-FILE").unwrap();

        let tx_pub_id = intent.publication_id.clone();
        let res = db
            .with_conn(move |conn| {
                let params_tx = PublicationTxParams {
                    intent_key: &intent_key,
                    intent_json: &intent_json,
                    publication_id: &tx_pub_id,
                    file: &file,
                    source: &source,
                    produced: &prod_id,
                    produced_entry: &produced_entry,
                    revision: &revision,
                    source_sha: &source_sha,
                    mode: TranscodeActionMode::CopyOnWrite,
                    original: None,
                    original_identity: &orig_id,
                    backup_path: None,
                    revert_backup_path: None,
                    dest: &dest,
                    active_job_id: None,
                    expected_lease: None,
                    receipt_lease_owner: None,
                    policy_revision: None,
                };
                commit_publication_tx(conn, &params_tx, || Ok(()), || Ok(()))
            })
            .await;

        assert!(res.is_err());
        assert!(db.verified_media_file("mf-2").await.unwrap().is_none());
        assert_eq!(
            std::fs::read(cow_output_path(&root.join("Movie.mkv"))).unwrap(),
            b"SUBSTITUTED-EXTERNAL-FILE"
        );
    }

    #[test]
    fn rollback_leaves_substituted_destination_and_backup_untouched() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let dest = root.join("Movie.mkv");
        let backup = root.join("original");
        std::fs::write(&dest, b"PRODUCED-BYTES").unwrap();
        std::fs::write(&backup, b"ORIGINAL-BYTES").unwrap();
        let prod_id = StorageEngine::inspect_file(&dest).unwrap();
        let orig_id = StorageEngine::inspect_file(&backup).unwrap();

        // 1. Substituted destination (different size/inode) must not be deleted or overwritten.
        std::fs::write(&dest, b"USER-SUBSTITUTED").unwrap();
        rollback_installed_publication(true, &dest, &prod_id, None, &orig_id).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"USER-SUBSTITUTED");

        rollback_installed_publication(false, &dest, &prod_id, Some(&backup), &orig_id).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"USER-SUBSTITUTED");
        assert_eq!(std::fs::read(&backup).unwrap(), b"ORIGINAL-BYTES");

        // 2. Substituted backup must not overwrite destination.
        let stage = root.join("stage.mkv");
        std::fs::write(&stage, b"PRODUCED-BYTES").unwrap();
        let stage_id = StorageEngine::inspect_file(&stage).unwrap();
        std::fs::rename(&stage, &dest).unwrap();
        std::fs::write(&backup, b"FAKE-BACKUP").unwrap();
        rollback_installed_publication(false, &dest, &stage_id, Some(&backup), &orig_id).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"PRODUCED-BYTES");
        assert_eq!(std::fs::read(&backup).unwrap(), b"FAKE-BACKUP");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn validate_intent_and_cleanup_reject_symlinked_scratch_parent() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("output.mkv");
        std::fs::write(&outside_file, b"PRODUCED-BYTES").unwrap();
        let prod_id = StorageEngine::inspect_file(&outside_file).unwrap();

        let source = root.join("Movie.mkv");
        std::fs::write(&source, b"ORIGINAL-BYTES").unwrap();
        let orig_id = StorageEngine::inspect_file(&source).unwrap();

        let scratch_link = root.join(format!(".monarr-transcode-{}", Uuid::new_v4()));
        std::os::unix::fs::symlink(&outside, &scratch_link).unwrap();
        let stage_path = scratch_link.join("output.mkv");

        let file = MediaFileEntry {
            id: "mf-1".into(),
            catalog_item_id: "mv-1".into(),
            path: source.clone(),
            size_bytes: orig_id.size_bytes,
            dev: orig_id.dev,
            ino: orig_id.ino,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        let produced = MediaFileEntry {
            id: "mf-2".into(),
            path: cow_output_path(&source),
            size_bytes: prod_id.size_bytes,
            dev: prod_id.dev,
            ino: prod_id.ino,
            ..file.clone()
        };
        let sha = "a".repeat(64);
        let intent = TranscodePublicationIntent {
            publication_id: Uuid::new_v4().to_string(),
            mode: TranscodeActionMode::CopyOnWrite,
            original: file.clone(),
            produced,
            destination: cow_output_path(&source),
            stage_path,
            backup_path: None,
            revert_backup_path: None,
            original_identity: Some(orig_id),
            produced_identity: Some(prod_id),
            job_id: None,
            lease_owner: None,
            policy_revision: None,
            original_sha256: sha.clone(),
            produced_sha256: sha,
        };

        assert!(validate_intent(&intent, &file, &source).is_err());
        assert!(cleanup_matching_scratch(&intent).await.is_err());
        assert_eq!(std::fs::read(&outside_file).unwrap(), b"PRODUCED-BYTES");
    }

    #[tokio::test]
    async fn stage_ownership_transfer_retains_replaced_operator_file_on_drop() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db_path = root.join("pub.db");
        let source = root.join("Movie.mkv");
        let seed = root.join("seed-Movie.mkv");
        std::fs::write(&source, b"ORIGINAL-BYTES").unwrap();
        std::fs::hard_link(&source, &seed).unwrap();

        let orig_id = StorageEngine::inspect_file(&source).unwrap();
        let db = Database::open(&db_path).unwrap();
        let item = test_item("mv-stage", root.clone());
        let file = MediaFileEntry {
            id: "mf-stage".into(),
            catalog_item_id: item.id.clone(),
            path: source.clone(),
            size_bytes: orig_id.size_bytes,
            dev: orig_id.dev,
            ino: orig_id.ino,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        db.register_verified_media(&[item], vec![file.clone()])
            .await
            .unwrap();

        let engine = TranscodeEngine::new(
            TranscodeModuleConfig {
                dry_run: false,
                target_codec: "hevc".into(),
                copy_on_write_on_hardlink: true,
                respect_hnr_lock: true,
            },
            db.clone(),
            EventBus::default(),
        );

        // 1. Before intent ownership transfer, dropping StagedOutput cleans up temporary staging.
        let pre_intent_stage_path =
            super::super::staging_temp_path(&source, &cow_output_path(&source));
        let pre_intent_stage = StagedOutput::new(pre_intent_stage_path.clone()).unwrap();
        std::fs::write(&pre_intent_stage.path, b"FAILED-TRANSCODE").unwrap();
        drop(pre_intent_stage);
        assert!(!pre_intent_stage_path.exists());
        assert!(!pre_intent_stage_path.parent().unwrap().exists());

        // 2. Once durable intent owns stage, disarming StagedOutput retains a replaced operator file
        //    even when cleanup_matching_scratch rejects the changed file.
        let dest = cow_output_path(&source);
        let stage_path = super::super::staging_temp_path(&source, &dest);
        let mut staged = StagedOutput::new(stage_path.clone()).unwrap();
        std::fs::write(&staged.path, b"PRODUCED-BYTES").unwrap();
        let prod_id = StorageEngine::inspect_file(&staged.path).unwrap();
        let staged_entry = MediaFileEntry {
            id: "mf-stage-out".into(),
            path: staged.path.clone(),
            size_bytes: prod_id.size_bytes,
            dev: prod_id.dev,
            ino: prod_id.ino,
            ..file.clone()
        };
        let produced_sha = Database::capture_media_revision(&staged_entry)
            .await
            .unwrap()
            .sha256();
        let original_sha = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();
        let intent = TranscodePublicationIntent {
            publication_id: Uuid::new_v4().to_string(),
            mode: TranscodeActionMode::CopyOnWrite,
            original: file.clone(),
            produced: MediaFileEntry {
                path: dest.clone(),
                ..staged_entry
            },
            destination: dest,
            stage_path: stage_path.clone(),
            backup_path: None,
            revert_backup_path: None,
            original_identity: Some(orig_id.clone()),
            produced_identity: Some(prod_id),
            job_id: None,
            lease_owner: None,
            policy_revision: None,
            original_sha256: original_sha,
            produced_sha256: produced_sha,
        };
        let intent_key = intent_key_for(&file.id);
        let intent_json = serde_json::to_string(&intent).unwrap();
        engine
            .insert_intent(&intent_key, &intent_json)
            .await
            .unwrap();
        staged.disarm();

        let operator_tmp = root.join("operator-replacement.tmp");
        std::fs::write(&operator_tmp, b"OPERATOR-CHANGED-STAGE").unwrap();
        std::fs::rename(&operator_tmp, &staged.path).unwrap();

        assert!(cleanup_matching_scratch(&intent).await.is_err());
        drop(staged);

        assert_eq!(
            std::fs::read(&stage_path).unwrap(),
            b"OPERATOR-CHANGED-STAGE"
        );
        assert_eq!(std::fs::read(&seed).unwrap(), b"ORIGINAL-BYTES");

        // 3. If publish_transcode fails before insert_intent (e.g. intent already exists),
        //    StagedOutput remains armed and cleans up its own scratch file and directory.
        let blocked_stage_path =
            super::super::staging_temp_path(&source, &cow_output_path(&source));
        let blocked_staged = StagedOutput::new(blocked_stage_path.clone()).unwrap();
        std::fs::write(&blocked_staged.path, b"SECOND-TRANSCODE").unwrap();
        let err = engine
            .publish_transcode(
                blocked_staged,
                file.clone(),
                source.clone(),
                orig_id.clone(),
                TranscodeActionMode::CopyOnWrite,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert!(!blocked_stage_path.exists());
        assert!(!blocked_stage_path.parent().unwrap().exists());
    }

    #[tokio::test]
    async fn expired_worker_lease_is_rejected_at_transcode_publication_commit() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db = Database::open(&root.join("expired_commit.db")).unwrap();
        let source = root.join("Standalone.mkv");
        std::fs::write(&source, b"SOURCE-ORIGINAL-BYTES").unwrap();
        let orig_id = StorageEngine::inspect_file(&source).unwrap();
        let item = test_item("mv-exp-pub", root.clone());
        let file = MediaFileEntry {
            id: "mf-exp-pub".into(),
            catalog_item_id: item.id.clone(),
            path: source.clone(),
            size_bytes: orig_id.size_bytes,
            dev: orig_id.dev,
            ino: orig_id.ino,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        db.register_verified_media(&[item], vec![file.clone()])
            .await
            .unwrap();

        let past = Utc::now() - chrono::Duration::seconds(15);
        let expired_job = PostprocessJobV2Row {
            id: "pp-exp-tdarr".into(),
            module_id: "transcode".into(),
            catalog_item_id: Some("mv-exp-pub".into()),
            media_file_id: Some(file.id.clone()),
            job_kind: "transcode".into(),
            status: "running".into(),
            priority: 50,
            attempts: 1,
            max_attempts: 5,
            next_run_at: past,
            started_at: Some(past),
            finished_at: None,
            lease_owner: Some("boot-a#claim-1".into()),
            lease_expires_at: Some(past),
            last_error: None,
            inode_lock_checked: true,
            dry_run: false,
            detail_json: serde_json::json!({}),
            result_json: serde_json::json!({}),
            created_at: past,
            updated_at: past,
        };
        db.insert_postprocess_job_v2(&expired_job).await.unwrap();

        let cow_dest = cow_output_path(&source);
        let stage_path = super::super::staging_temp_path(&source, &cow_dest);
        let staged = StagedOutput::new(stage_path.clone()).unwrap();
        std::fs::write(&staged.path, b"NEW-HEVC-BYTES").unwrap();

        let engine = TranscodeEngine::new(
            monarr_core::config::TranscodeModuleConfig::default(),
            db.clone(),
            monarr_core::EventBus::default(),
        );
        let err = engine
            .publish_transcode_with_options(
                staged,
                file,
                source.clone(),
                orig_id,
                TranscodeActionMode::CopyOnWrite,
                Some("pp-exp-tdarr"),
                Some("boot-a#claim-1"),
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("lease expired"),
            "unexpected: {err}"
        );
        assert!(!cow_dest.exists());
        assert!(
            !stage_path.exists(),
            "AS-84: uninstalled staged file must be cleaned BEFORE delete_intent"
        );
        assert!(!stage_path.parent().unwrap().exists());
        assert_eq!(std::fs::read(&source).unwrap(), b"SOURCE-ORIGINAL-BYTES");
        assert_eq!(
            db.list_media_files(Some("mv-exp-pub".into()))
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn as84_crash_between_hardlink_and_rename_recovers_cleanly_with_nlink_one() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db = Database::open(&root.join("as84_pre_rename.db")).unwrap();
        let source = root.join("Standalone.mkv");
        std::fs::write(&source, b"AS84-ORIGINAL-BYTES").unwrap();
        let orig_id = StorageEngine::inspect_file(&source).unwrap();
        assert_eq!(orig_id.nlink, 1);

        let item = test_item("mv-as84-pr", root.clone());
        let file = MediaFileEntry {
            id: "mf-as84-pr".into(),
            catalog_item_id: item.id.clone(),
            path: source.clone(),
            size_bytes: orig_id.size_bytes,
            dev: orig_id.dev,
            ino: orig_id.ino,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        db.register_verified_media(&[item], vec![file.clone()])
            .await
            .unwrap();

        let pub_id = Uuid::new_v4().to_string();
        let stage_path = super::super::staging_temp_path(&source, &source);
        let mut staged = StagedOutput::new(stage_path.clone()).unwrap();
        std::fs::write(&staged.path, b"AS84-PRODUCED-BYTES").unwrap();
        let prod_id = StorageEngine::inspect_file(&staged.path).unwrap();
        let backup_path = stage_path.with_file_name("original");
        let revert_backup_path = revert_backup_path_for(&source, &pub_id).unwrap();
        validate_revert_target_before_replace(&source, orig_id.dev, Some(&revert_backup_path))
            .unwrap();
        std::fs::hard_link(&source, &backup_path).unwrap();
        assert_eq!(StorageEngine::inspect_file(&source).unwrap().nlink, 2);
        staged.disarm();

        let orig_sha = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();
        let prod_entry = MediaFileEntry {
            id: file.id.clone(),
            path: source.clone(),
            size_bytes: prod_id.size_bytes,
            dev: prod_id.dev,
            ino: prod_id.ino,
            ..file.clone()
        };
        let prod_sha = Database::capture_media_revision(&MediaFileEntry {
            path: stage_path.clone(),
            ..prod_entry.clone()
        })
        .await
        .unwrap()
        .sha256();

        let intent = TranscodePublicationIntent {
            publication_id: pub_id,
            mode: TranscodeActionMode::SafeInPlace,
            original: file.clone(),
            produced: prod_entry,
            destination: source.clone(),
            stage_path: stage_path.clone(),
            backup_path: Some(backup_path.clone()),
            revert_backup_path: Some(revert_backup_path),
            original_identity: Some(orig_id),
            produced_identity: Some(prod_id),
            job_id: None,
            lease_owner: None,
            policy_revision: None,
            original_sha256: orig_sha,
            produced_sha256: prod_sha,
        };
        let intent_key = intent_key_for(&file.id);
        let intent_json = serde_json::to_string(&intent).unwrap();
        let engine = TranscodeEngine::new(
            TranscodeModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        engine
            .insert_intent(&intent_key, &intent_json)
            .await
            .unwrap();

        let recovered = engine.recover_publication(&file, &source).await.unwrap();
        assert!(recovered.is_none());
        assert_eq!(std::fs::read(&source).unwrap(), b"AS84-ORIGINAL-BYTES");
        assert_eq!(StorageEngine::inspect_file(&source).unwrap().nlink, 1);
        assert!(!backup_path.exists());
        assert!(!stage_path.exists());
        assert!(!stage_path.parent().unwrap().exists());
        assert!(!root.join(".monarr-revert").exists());
        assert!(db.get_kv(&intent_key).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn as84_reverse_intent_recovers_post_fs_pre_commit() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db = Database::open(&root.join("as84_rev_intent.db")).unwrap();
        let source = root.join("Rev.mkv");
        std::fs::write(&source, b"REV-ORIGINAL-BYTES").unwrap();
        let orig_id = StorageEngine::inspect_file(&source).unwrap();
        let item = test_item("mv-as84-ri", root.clone());
        let file = MediaFileEntry {
            id: "mf-as84-ri".into(),
            catalog_item_id: item.id.clone(),
            path: source.clone(),
            size_bytes: orig_id.size_bytes,
            dev: orig_id.dev,
            ino: orig_id.ino,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        db.register_verified_media(&[item], vec![file.clone()])
            .await
            .unwrap();
        let orig_sha = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();

        let staged = StagedOutput::new(super::super::staging_temp_path(&source, &source)).unwrap();
        std::fs::write(&staged.path, b"REV-PRODUCED-BYTES").unwrap();
        let engine = TranscodeEngine::new(
            TranscodeModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let pub_id = engine
            .publish_transcode(
                staged,
                file.clone(),
                source.clone(),
                orig_id.clone(),
                TranscodeActionMode::SafeInPlace,
            )
            .await
            .unwrap();
        let receipt = engine
            .get_publication_receipt(&pub_id)
            .await
            .unwrap()
            .unwrap();
        let receipt_key = receipt_key_for(&pub_id);
        let raw_receipt_json: String = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT value_json FROM kv_settings WHERE key=?1",
                    params![receipt_key],
                    |r| r.get(0),
                )
                .map_err(db_error)
            })
            .await
            .unwrap();

        // Simulate crash right after FS swap and before SQLite commit.
        let dest_parent_id = parent_dev_ino(&root).unwrap();
        let produced_bak = root
            .join(REVERT_ROOT_DIR)
            .join(&pub_id)
            .join("produced.bak");
        let backup_path = receipt.backup_path.clone().unwrap();
        let rev_intent = TranscodeReverseIntent {
            publication_id: pub_id.clone(),
            receipt_key: receipt_key_for(&pub_id),
            receipt: receipt.clone(),
            raw_receipt_json,
            produced_backup_path: produced_bak.clone(),
            expected_job_id: None,
            expected_lease_owner: None,
            created_at: Utc::now().to_rfc3339(),
        };
        let ri_key = reverse_intent_key_for(&file.id);
        let ri_json = serde_json::to_string(&rev_intent).unwrap();
        engine.insert_intent(&ri_key, &ri_json).await.unwrap();

        StorageEngine::recycle_file_under_parent(
            &source,
            &produced_bak,
            &receipt.produced_identity,
            Some(dest_parent_id),
            true,
        )
        .unwrap();
        StorageEngine::restore_recycled_file(
            &source,
            &backup_path,
            &receipt.original_identity,
            Some(dest_parent_id),
        )
        .unwrap();

        let outcome = engine
            .recover_reverse_publication(&file.id)
            .await
            .unwrap()
            .expect("expected reverse recovery");
        assert!(outcome.reversed);
        assert_eq!(outcome.restored_sha256, orig_sha);
        assert_eq!(std::fs::read(&source).unwrap(), b"REV-ORIGINAL-BYTES");
        assert!(!produced_bak.exists());
        assert!(!root.join(REVERT_ROOT_DIR).exists());
        assert!(db.get_kv(&ri_key).await.unwrap().is_none());
        assert!(engine
            .get_publication_receipt(&pub_id)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn as85_purge_expired_revert_backups_dry_run_and_live_ttl() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db = Database::open(&root.join("as85_gc.db")).unwrap();
        let engine = TranscodeEngine::new(
            TranscodeModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );

        let mut pub_ids = Vec::new();
        let mut files = Vec::new();
        for idx in 0..2 {
            let source = root.join(format!("Item{idx}.mkv"));
            std::fs::write(&source, format!("ORIG-{idx}-PAYLOAD")).unwrap();
            let orig_id = StorageEngine::inspect_file(&source).unwrap();
            let item = test_item(&format!("mv-gc-{idx}"), root.clone());
            let file = MediaFileEntry {
                id: format!("mf-gc-{idx}"),
                catalog_item_id: item.id.clone(),
                path: source.clone(),
                size_bytes: orig_id.size_bytes,
                dev: orig_id.dev,
                ino: orig_id.ino,
                quality_label: "1080p".into(),
                score: 1000,
                source_info_hash: None,
                imported_at: Utc::now(),
            };
            db.register_verified_media(&[item], vec![file.clone()])
                .await
                .unwrap();
            let staged =
                StagedOutput::new(super::super::staging_temp_path(&source, &source)).unwrap();
            std::fs::write(&staged.path, format!("PROD-{idx}-PAYLOAD")).unwrap();
            let pid = engine
                .publish_transcode(
                    staged,
                    file.clone(),
                    source,
                    orig_id,
                    TranscodeActionMode::SafeInPlace,
                )
                .await
                .unwrap();
            pub_ids.push(pid);
            files.push(file);
        }

        // Backdate receipt 0 so only it is TTL-expired.
        let mut old_receipt = engine
            .get_publication_receipt(&pub_ids[0])
            .await
            .unwrap()
            .unwrap();
        let old_backup_path = old_receipt.backup_path.clone().unwrap();
        let fresh_backup_path = engine
            .get_publication_receipt(&pub_ids[1])
            .await
            .unwrap()
            .unwrap()
            .backup_path
            .unwrap();
        old_receipt.committed_at = (Utc::now() - chrono::Duration::seconds(7200)).to_rfc3339();
        let old_key = receipt_key_for(&pub_ids[0]);
        let old_json = serde_json::to_string(&old_receipt).unwrap();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE kv_settings SET value_json=?1 WHERE key=?2",
                params![old_json, old_key],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();

        // Dry-run previews expired backup without deleting anything.
        let preview = engine
            .purge_expired_revert_backups(&RevertBackupGcPolicy {
                max_age_secs: 3600,
                max_total_bytes: None,
                max_removals: 10,
                allowed_media_roots: vec![root.clone()],
                dry_run: true,
            })
            .await
            .unwrap();
        assert!(preview.dry_run);
        assert_eq!(preview.candidate_count, 1);
        assert_eq!(preview.removed_count, 0);
        assert!(old_backup_path.exists());
        assert!(fresh_backup_path.exists());

        // Live GC without allowed_media_roots fails closed.
        let no_roots_err = engine
            .purge_expired_revert_backups(&RevertBackupGcPolicy {
                max_age_secs: 3600,
                max_total_bytes: None,
                max_removals: 10,
                allowed_media_roots: vec![],
                dry_run: false,
            })
            .await
            .unwrap_err();
        assert!(matches!(no_roots_err, MonarrError::Policy(_)));

        // Live GC removes only expired backup and clears backup_path on its receipt.
        let report = engine
            .purge_expired_revert_backups(&RevertBackupGcPolicy {
                max_age_secs: 3600,
                max_total_bytes: None,
                max_removals: 10,
                allowed_media_roots: vec![root.clone()],
                dry_run: false,
            })
            .await
            .unwrap();
        assert_eq!(report.removed_count, 1);
        assert!(report.reclaimed_bytes > 0);
        assert!(!old_backup_path.exists());
        assert!(fresh_backup_path.exists());
        assert!(engine
            .get_publication_receipt(&pub_ids[0])
            .await
            .unwrap()
            .unwrap()
            .backup_path
            .is_none());

        // Reversing the GC'd publication refuses cleanly.
        let rev_err = engine
            .reverse_publication(ReverseTranscodePublicationRequest {
                publication_id: &pub_ids[0],
                expected_catalog_item_id: "mv-gc-0",
                expected_media_file_id: &files[0].id,
                expected_job_id: None,
                expected_lease_owner: None,
                active_reverse_lease: None,
                allowed_media_roots: Some(std::slice::from_ref(&root)),
                dry_run: false,
            })
            .await
            .unwrap_err();
        assert!(rev_err.to_string().contains("missing backup path"));
    }
}
