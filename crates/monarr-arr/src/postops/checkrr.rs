use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::IntegrityModuleConfig;
use monarr_core::{
    ArrModuleMeta, CatalogItem, EventBus, IntegrityCheckResult, Module, ModuleId, MonarrError,
    MonarrEvent, PostImportProcessor, Result, SafetyVerdict,
};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use monarr_db::{Database, PostprocessJobV2Row};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::debug;

pub const SHA256_STREAM_CHUNK_BYTES: usize = 64 * 1024;
const INTEGRITY_EVIDENCE_KEY_PREFIX: &str = "checkrr.evidence.v1:";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerProbeResult {
    pub healthy: bool,
    pub probe_method: String,
    pub detail: String,
    pub sha256: Option<String>,
    pub format_name: Option<String>,
    pub stream_count: Option<usize>,
    pub ffprobe_available: bool,
    #[serde(default)]
    pub inconclusive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetailedIntegrityEntry {
    pub result: IntegrityCheckResult,
    pub probe: ContainerProbeResult,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetailedIntegrityScanReport {
    pub report: IntegrityScanReport,
    pub entries: Vec<DetailedIntegrityEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrityScanReport {
    pub scanned: usize,
    pub total_library_files: usize,
    pub healthy: usize,
    pub corrupt: usize,
    pub truncated: bool,
    pub duration_ms: u64,
    pub results: Vec<IntegrityCheckResult>,
}

/// File integrity & container header checker (Checkrr).
/// Verifies existence, non-zero byte length, and magic container headers (MKV/EBML, MP4/M4B ftyp,
/// FLAC, ZIP/EPUB/CBZ, RAR, MP3/ID3, Ogg, PDF) without mutating source files.
#[derive(Clone)]
pub struct IntegrityEngine {
    cfg: Arc<RwLock<IntegrityModuleConfig>>,
    db: Database,
    events: EventBus,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct IntegrityJobDetail {
    #[serde(default)]
    detail: String,
    #[serde(default)]
    status_kind: String,
    #[serde(default)]
    dev: Option<u64>,
    #[serde(default)]
    ino: Option<u64>,
    #[serde(default)]
    size_bytes: Option<u64>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    confirmation_count: u32,
    #[serde(default)]
    confirmed_persistent: bool,
    #[serde(default)]
    sha256_confirmation_count: u32,
    #[serde(default)]
    reacquire_dispatched: bool,
    #[serde(default)]
    reacquire_attempts: u32,
    #[serde(default)]
    probe_method: Option<String>,
    #[serde(default)]
    format_name: Option<String>,
    #[serde(default)]
    stream_count: Option<usize>,
    #[serde(default)]
    ffprobe_available: Option<bool>,
}

enum IntegrityClassification {
    Healthy { detail: String },
    Corrupt { detail: String },
    Inconclusive { detail: String },
    UnavailableMount { detail: String },
    IdentityChanged { detail: String },
}

struct EvaluatedIntegrity {
    healthy: bool,
    status: &'static str,
    detail: String,
    reacquire_recommended: bool,
    detail_json: serde_json::Value,
}

fn file_identity(meta: &std::fs::Metadata) -> (u64, u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino(), meta.len())
    }
    #[cfg(not(unix))]
    {
        (0, 0, meta.len())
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

fn open_regular_file_nofollow(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(unix_nofollow_nonblock_flags())
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "target is not a regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let meta = path.symlink_metadata()?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "target is not a regular file",
            ));
        }
        File::open(path)
    }
}

fn check_root_and_file_access(
    root_path: Option<&Path>,
    file_path: &Path,
) -> std::result::Result<(u64, u64, u64), String> {
    if let Some(root) = root_path.filter(|p| !p.as_os_str().is_empty()) {
        let root_meta = std::fs::metadata(root).map_err(|e| {
            format!(
                "unavailable mount: root '{}' unreachable ({e})",
                root.display()
            )
        })?;
        if !root_meta.is_dir() {
            return Err(format!(
                "unavailable mount: root '{}' is not a directory",
                root.display()
            ));
        }
        let mut entries = std::fs::read_dir(root).map_err(|e| {
            format!(
                "unavailable mount: root '{}' unreadable ({e})",
                root.display()
            )
        })?;
        if entries.next().is_none() && file_path.symlink_metadata().is_err() {
            return Err(format!(
                "unavailable mount: root '{}' is empty and target '{}' is absent",
                root.display(),
                file_path.display()
            ));
        }
    }

    let meta = file_path.symlink_metadata().map_err(|e| {
        format!(
            "unavailable mount or missing file '{}': {e}",
            file_path.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "unavailable target '{}': not a regular file",
            file_path.display()
        ));
    }
    let opened = open_regular_file_nofollow(file_path).map_err(|e| {
        format!(
            "unavailable mount or unreadable file '{}': {e}",
            file_path.display()
        )
    })?;
    let fd_meta = opened.metadata().map_err(|e| {
        format!(
            "unavailable mount or unreadable metadata '{}': {e}",
            file_path.display()
        )
    })?;
    if !fd_meta.is_file() {
        return Err(format!(
            "unavailable target '{}': not a regular file",
            file_path.display()
        ));
    }
    Ok(file_identity(&fd_meta))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfirmedCorruptEvidence {
    dev: u64,
    ino: u64,
    size_bytes: u64,
    sha256: String,
}

const EBML_TRUNCATED: &str = "declared EBML header or Matroska Segment extends beyond EOF";
const EBML_MISMATCH: &str = "Matroska container missing its mandatory EBML signature";
const WAV_MISMATCH: &str = "WAVE container missing its RIFF signature";
const WAV_TRUNCATED: &str = "declared RIFF and WAVE data sizes extend beyond EOF";
const MP4_TRUNCATED: &str = "declared MP4 movie or data box extends beyond EOF";

/// A declined decoder tells us nothing about corruption. Only return independent
/// evidence from the file itself, with no guesses about stream or codec support.
fn native_header_damage(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    if matches!(extension.as_str(), "mp4" | "m4v" | "mov" | "m4a" | "m4b") {
        let mut file = open_regular_file_nofollow(path).ok()?;
        return monarr_probe::mp4_declared_truncation(&mut file).then_some(MP4_TRUNCATED);
    }
    if !matches!(extension.as_str(), "mkv" | "webm" | "mka" | "wav") {
        return None;
    }
    let mut file = open_regular_file_nofollow(path).ok()?;
    let size = file.metadata().ok()?.len();
    let mut prefix = [0; 4096];
    let head = &mut prefix[..size.min(4096) as usize];
    file.read_exact(head).ok()?;
    if extension == "wav" {
        // Only canonical WAVE with two independent, agreeing finite sizes.
        if head.starts_with(b"RIFF")
            && head.get(8..20)? == b"WAVEfmt \x10\0\0\0"
            && head.get(36..40)? == b"data"
        {
            let riff = u32::from_le_bytes(head[4..8].try_into().ok()?);
            let data = u32::from_le_bytes(head.get(40..44)?.try_into().ok()?);
            return (riff != u32::MAX
                && data.checked_add(36 + (data & 1)) == Some(riff)
                && u64::from(data) + 44 > size)
                .then_some(WAV_TRUNCATED);
        }
        // Include RF64, broadcast WAV, big-endian RIFX and Sony Wave64.
        return (!matches!(
            head.get(..4)?,
            b"RIFF" | b"RF64" | b"BW64" | b"RIFX" | b"riff"
        ) && !head.starts_with(b"ID3"))
        .then_some(WAV_MISMATCH);
    }
    if !head.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return Some(EBML_MISMATCH);
    }
    monarr_probe::matroska_declared_truncation(head, size).then_some(EBML_TRUNCATED)
}

fn is_reliable_detailed_probe_fields(
    probe_method: Option<&str>,
    detail: &str,
    sha256: Option<&str>,
) -> bool {
    let Some(method) = probe_method else {
        return false;
    };
    let Some(hash) = sha256 else {
        return false;
    };
    if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return false;
    }

    match method {
        "native_header" => matches!(
            detail,
            EBML_TRUNCATED | EBML_MISMATCH | WAV_MISMATCH | WAV_TRUNCATED | MP4_TRUNCATED
        ),
        "native_decode" | "native" => detail.starts_with("file truncated on disk ("),
        "magic_tail_fallback" => {
            !detail.contains("(ffprobe error:")
                && (detail.starts_with("file truncated (")
                    || detail.starts_with("file truncated on disk (")
                    || detail.starts_with("magic header mismatch for .")
                    || detail == "short header read"
                    || detail == "truncated or unreadable file tail")
        }
        "ffprobe" => {
            if detail.starts_with("file truncated on disk (") {
                return true;
            }
            if let Some(rest) = detail.strip_prefix("ffprobe failed (exit ") {
                let Some((exit_part, stderr_part)) = rest.split_once("):") else {
                    return false;
                };
                if exit_part != "Some(1)" {
                    return false;
                }
                let stderr_trimmed = stderr_part.trim();
                if stderr_trimmed.is_empty() {
                    return false;
                }
                let lower = stderr_trimmed.to_ascii_lowercase();
                if is_cli_or_transient_probe_error(&lower) {
                    return false;
                }
                return is_trustworthy_corruption_message(&lower);
            }
            false
        }
        "ffmpeg_decode" => {
            if detail.starts_with("ffmpeg decode truncated (") {
                return true;
            }
            if let Some(rest) = detail.strip_prefix("ffmpeg decode failed (exit Some(") {
                let Some((code_part, stderr_part)) = rest.split_once(")):") else {
                    return false;
                };
                let Ok(code) = code_part.parse::<i32>() else {
                    return false;
                };
                if code == 2 || code == 126 || code == 127 {
                    return false;
                }
                let stderr_trimmed = stderr_part.trim();
                if stderr_trimmed.is_empty() {
                    return false;
                }
                let lower = stderr_trimmed.to_ascii_lowercase();
                if is_cli_or_transient_probe_error(&lower) {
                    return false;
                }
                return is_trustworthy_corruption_message(&lower)
                    || is_trustworthy_decode_message(&lower);
            }
            false
        }
        _ => false,
    }
}

fn is_cli_or_transient_probe_error(lower: &str) -> bool {
    const CLI_OR_TRANSIENT_PATTERNS: &[&str] = &[
        "unrecognized option",
        "unknown option",
        "invalid option",
        "missing argument",
        "option not found",
        "usage:",
        "command not found",
        "permission denied",
        "exec format error",
        "error while loading shared libraries",
        "dyld:",
        "library not loaded",
        "image not found",
        "no such file or directory",
        "cannot allocate memory",
        "resource temporarily unavailable",
    ];
    CLI_OR_TRANSIENT_PATTERNS.iter().any(|p| lower.contains(p))
}

fn is_trustworthy_corruption_message(lower: &str) -> bool {
    const TRUSTWORTHY_CORRUPTION_PATTERNS: &[&str] = &[
        "invalid data found",
        "moov atom not found",
        "ebml header parsing failed",
        "error reading header",
        "could not find codec parameters",
        "header missing",
        "missing header",
        "bad magic",
        "checksum mismatch",
        "crc mismatch",
        "corrupt",
        "truncated",
        "truncating packet",
        "file ended prematurely",
        "ended prematurely",
        "malformed",
        "unexpected end of file",
        "end of file",
        "does not contain any stream",
        "no streams found",
    ];
    TRUSTWORTHY_CORRUPTION_PATTERNS
        .iter()
        .any(|p| lower.contains(p))
}

fn is_trustworthy_decode_message(lower: &str) -> bool {
    const TRUSTWORTHY_DECODE_PATTERNS: &[&str] = &[
        "error while decoding",
        "error submitting packet",
        "read error",
        "invalid nal",
        "frame header",
        "stream error",
        "concealing",
        "missing reference",
    ];
    TRUSTWORTHY_DECODE_PATTERNS
        .iter()
        .any(|p| lower.contains(p))
}

fn extract_confirmed_corrupt_evidence(
    status: &str,
    detail_json: serde_json::Value,
) -> Option<ConfirmedCorruptEvidence> {
    if status != "corrupt" {
        return None;
    }
    let parsed: IntegrityJobDetail = serde_json::from_value(detail_json).ok()?;
    if !parsed.status_kind.is_empty() && parsed.status_kind != "corrupt" {
        return None;
    }
    if !parsed.confirmed_persistent
        || parsed.confirmation_count < 2
        || parsed.sha256_confirmation_count < 2
    {
        return None;
    }
    if !is_reliable_detailed_probe_fields(
        parsed.probe_method.as_deref(),
        &parsed.detail,
        parsed.sha256.as_deref(),
    ) {
        return None;
    }
    Some(ConfirmedCorruptEvidence {
        dev: parsed.dev?,
        ino: parsed.ino?,
        size_bytes: parsed.size_bytes?,
        sha256: parsed.sha256?,
    })
}

fn replacement_claim_key(
    media_file_id: &str,
    dev: u64,
    ino: u64,
    size_bytes: u64,
    sha256: &str,
) -> String {
    format!("checkrr.replacement_claim.v1:{media_file_id}:{dev}:{ino}:{size_bytes}:{sha256}")
}

fn evidence_key_for(media_file_id: &str) -> String {
    format!("{INTEGRITY_EVIDENCE_KEY_PREFIX}{media_file_id}")
}

type LoadedMediaAndEvidence = (String, PathBuf, PathBuf, u64, u64, ConfirmedCorruptEvidence);

fn load_media_and_evidence(
    conn: &Connection,
    media_file_id: &str,
) -> Result<Option<LoadedMediaAndEvidence>> {
    let media_row: Option<(String, String, i64, i64, String)> = conn
        .query_row(
            "SELECT m.catalog_item_id, m.path, m.dev, m.ino, c.root_path
             FROM media_files m
             JOIN catalog_items c ON c.id = m.catalog_item_id
             WHERE m.id = ?1 AND m.superseded = 0 AND NOT monarr_restricted_kind(c.kind)",
            params![media_file_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;

    let Some((catalog_item_id, path_str, dev_i64, ino_i64, root_str)) = media_row else {
        return Ok(None);
    };
    let (Ok(mf_dev), Ok(mf_ino)) = (u64::try_from(dev_i64), u64::try_from(ino_i64)) else {
        return Ok(None);
    };

    let kv_key = evidence_key_for(media_file_id);
    let kv_raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![kv_key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;

    let ev = if let Some(raw) = kv_raw {
        let detail_val: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
        let status_str = detail_val
            .get("status_kind")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        extract_confirmed_corrupt_evidence(&status_str, detail_val)
    } else {
        let job_id = format!("checkrr:{media_file_id}");
        let job_row: Option<(String, String)> = conn
            .query_row(
                "SELECT status, detail_json
                 FROM postprocess_jobs
                 WHERE id = ?1",
                params![job_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let Some((status, detail_raw)) = job_row else {
            return Ok(None);
        };
        let detail_val: serde_json::Value = serde_json::from_str(&detail_raw).unwrap_or_default();
        extract_confirmed_corrupt_evidence(&status, detail_val)
    };

    let Some(ev) = ev else {
        return Ok(None);
    };

    if !((mf_dev == 0 && mf_ino == 0) || (ev.dev == mf_dev && ev.ino == mf_ino)) {
        return Ok(None);
    }

    Ok(Some((
        catalog_item_id,
        PathBuf::from(path_str),
        PathBuf::from(root_str),
        mf_dev,
        mf_ino,
        ev,
    )))
}

fn verify_job_lease_active_conn(
    conn: &Connection,
    job: &PostprocessJobV2Row,
    now: chrono::DateTime<Utc>,
) -> Result<()> {
    let Some(ref lease_owner) = job.lease_owner else {
        return Ok(());
    };
    let row: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT status, lease_owner, lease_expires_at
             FROM postprocess_jobs WHERE id = ?1",
            params![job.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let Some((status, db_owner, db_expires_raw)) = row else {
        return Err(MonarrError::Policy("postprocess job lost its claim".into()));
    };
    if status != "running" || db_owner.as_deref() != Some(lease_owner.as_str()) {
        return Err(MonarrError::Policy("postprocess job lost its claim".into()));
    }
    let Some(expires_raw) = db_expires_raw else {
        return Err(MonarrError::Policy(
            "postprocess job lost its claim (missing lease expiry)".into(),
        ));
    };
    let expires_at = chrono::DateTime::parse_from_rfc3339(expires_raw.trim())
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|_| {
            MonarrError::Policy("postprocess job lost its claim (invalid lease expiry)".into())
        })?;
    if expires_at <= now {
        return Err(MonarrError::Policy(
            "postprocess job lost its claim (lease expired)".into(),
        ));
    }
    Ok(())
}

impl IntegrityEngine {
    pub fn new(cfg: IntegrityModuleConfig, db: Database, events: EventBus) -> Self {
        Self {
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            events,
        }
    }

    pub fn update_cfg(&self, cfg: IntegrityModuleConfig) {
        if let Ok(mut guard) = self.cfg.write() {
            *guard = cfg;
        } else {
            // Recover poisoned lock so live dry-run/config updates never silently drop.
            *self.cfg.write().unwrap_or_else(|e| e.into_inner()) = cfg;
        }
    }

    fn current_cfg(&self) -> IntegrityModuleConfig {
        self.cfg
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    async fn sort_files_least_recently_scanned(
        &self,
        files: &mut [monarr_db::MediaFileEntry],
    ) -> Result<()> {
        if files.len() <= 1 {
            return Ok(());
        }
        let scanned_at: HashMap<String, String> = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT key, updated_at FROM kv_settings WHERE key LIKE ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let prefix_like = format!("{INTEGRITY_EVIDENCE_KEY_PREFIX}%");
                let rows = stmt
                    .query_map(params![prefix_like], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = HashMap::new();
                for row in rows {
                    let (key, updated_at) =
                        row.map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(mf_id) = key.strip_prefix(INTEGRITY_EVIDENCE_KEY_PREFIX) {
                        out.insert(mf_id.to_string(), updated_at);
                    }
                }
                Ok(out)
            })
            .await?;
        files.sort_by(|a, b| {
            let ta = scanned_at
                .get(&a.id)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s.trim()).ok())
                .map(|dt| dt.with_timezone(&Utc));
            let tb = scanned_at
                .get(&b.id)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s.trim()).ok())
                .map(|dt| dt.with_timezone(&Utc));
            match (ta, tb) {
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (Some(da), Some(db)) => da.cmp(&db).then_with(|| a.id.cmp(&b.id)),
                (None, None) => a.id.cmp(&b.id),
            }
        });
        Ok(())
    }

    async fn load_scan_context(
        &self,
        selected: &[monarr_db::MediaFileEntry],
    ) -> Result<(
        HashMap<String, PathBuf>,
        HashMap<String, IntegrityJobDetail>,
    )> {
        if selected.is_empty() {
            return Ok((HashMap::new(), HashMap::new()));
        }
        let mut item_ids: Vec<String> =
            selected.iter().map(|f| f.catalog_item_id.clone()).collect();
        item_ids.sort();
        item_ids.dedup();
        let items = self.db.get_catalog_items_by_ids(&item_ids).await?;
        let roots: HashMap<String, PathBuf> = items
            .into_iter()
            .map(|item| (item.id, item.root_path))
            .collect();

        let mut prev_details = HashMap::new();
        if selected.len() <= 64 {
            let job_ids: Vec<String> = selected
                .iter()
                .map(|f| format!("checkrr:{}", f.id))
                .collect();
            let kv_keys: Vec<String> = selected.iter().map(|f| evidence_key_for(&f.id)).collect();
            let (legacy_rows, kv_entries) = self
                .db
                .with_conn(move |conn| {
                    let job_placeholders = (1..=job_ids.len())
                        .map(|i| format!("?{i}"))
                        .collect::<Vec<_>>()
                        .join(",");
                    let job_sql = format!(
                        "SELECT id, status, detail_json FROM postprocess_jobs WHERE id IN ({job_placeholders})"
                    );
                    let mut job_stmt = conn
                        .prepare(&job_sql)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let job_params: Vec<&dyn monarr_db::rusqlite::ToSql> = job_ids
                        .iter()
                        .map(|s| s as &dyn monarr_db::rusqlite::ToSql)
                        .collect();
                    let legacy_iter = job_stmt
                        .query_map(job_params.as_slice(), |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                            ))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut legacy_rows = Vec::new();
                    for row in legacy_iter {
                        legacy_rows.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }

                    let kv_placeholders = (1..=kv_keys.len())
                        .map(|i| format!("?{i}"))
                        .collect::<Vec<_>>()
                        .join(",");
                    let kv_sql = format!(
                        "SELECT key, value_json FROM kv_settings WHERE key IN ({kv_placeholders})"
                    );
                    let mut kv_stmt = conn
                        .prepare(&kv_sql)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let kv_params: Vec<&dyn monarr_db::rusqlite::ToSql> = kv_keys
                        .iter()
                        .map(|s| s as &dyn monarr_db::rusqlite::ToSql)
                        .collect();
                    let kv_iter = kv_stmt
                        .query_map(kv_params.as_slice(), |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut kv_entries = Vec::new();
                    for row in kv_iter {
                        kv_entries.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                    Ok((legacy_rows, kv_entries))
                })
                .await?;
            for (job_id, status, detail_raw) in legacy_rows {
                let detail_val: serde_json::Value =
                    serde_json::from_str(&detail_raw).unwrap_or_default();
                let mut parsed: IntegrityJobDetail =
                    serde_json::from_value(detail_val).unwrap_or_default();
                if parsed.status_kind.is_empty() {
                    parsed.status_kind = status;
                }
                prev_details.insert(job_id, parsed);
            }
            for (key, value_json) in kv_entries {
                if let Some(mf_id) = key.strip_prefix(INTEGRITY_EVIDENCE_KEY_PREFIX) {
                    if let Ok(parsed) = serde_json::from_str::<IntegrityJobDetail>(&value_json) {
                        prev_details.insert(format!("checkrr:{mf_id}"), parsed);
                    }
                }
            }
        } else {
            let jobs = self.db.list_postprocess_jobs_v2(None).await?;
            for job in jobs {
                if job.id.starts_with("checkrr:") {
                    let mut parsed: IntegrityJobDetail =
                        serde_json::from_value(job.detail_json).unwrap_or_default();
                    if parsed.status_kind.is_empty() {
                        parsed.status_kind = job.status;
                    }
                    prev_details.insert(job.id, parsed);
                }
            }
            let kv_entries = self
                .db
                .with_conn(|conn| {
                    let mut stmt = conn
                        .prepare("SELECT key, value_json FROM kv_settings WHERE key LIKE ?1")
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let prefix_like = format!("{INTEGRITY_EVIDENCE_KEY_PREFIX}%");
                    let rows = stmt
                        .query_map(params![prefix_like], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut out = Vec::new();
                    for row in rows {
                        out.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                    Ok(out)
                })
                .await?;
            for (key, value_json) in kv_entries {
                if let Some(mf_id) = key.strip_prefix(INTEGRITY_EVIDENCE_KEY_PREFIX) {
                    if let Ok(parsed) = serde_json::from_str::<IntegrityJobDetail>(&value_json) {
                        prev_details.insert(format!("checkrr:{mf_id}"), parsed);
                    }
                }
            }
        }
        Ok((roots, prev_details))
    }

    async fn persist_evidence_batch(&self, items: Vec<(String, serde_json::Value)>) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let now = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                {
                    let mut stmt = tx
                        .prepare_cached(
                            "INSERT INTO kv_settings (key, value_json, updated_at)
                             VALUES (?1, ?2, ?3)
                             ON CONFLICT(key) DO UPDATE SET
                                value_json = excluded.value_json,
                                updated_at = excluded.updated_at",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for (mf_id, val) in items {
                        let key = evidence_key_for(&mf_id);
                        let raw = serde_json::to_string(&val)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        stmt.execute(params![key, raw, now])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    async fn persist_evidence_batch_for_job(
        &self,
        job: &PostprocessJobV2Row,
        items: Vec<(String, serde_json::Value)>,
    ) -> Result<()> {
        if job.dry_run {
            return self.ensure_job_lease_active(job).await;
        }
        let job_snapshot = job.clone();
        self.db
            .with_conn(move |conn| {
                let now_dt = Utc::now();
                let now = now_dt.to_rfc3339();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                verify_job_lease_active_conn(&tx, &job_snapshot, now_dt)?;
                if !items.is_empty() {
                    let mut stmt = tx
                        .prepare_cached(
                            "INSERT INTO kv_settings (key, value_json, updated_at)
                             VALUES (?1, ?2, ?3)
                             ON CONFLICT(key) DO UPDATE SET
                                value_json = excluded.value_json,
                                updated_at = excluded.updated_at",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for (mf_id, val) in items {
                        let key = evidence_key_for(&mf_id);
                        let raw = serde_json::to_string(&val)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        stmt.execute(params![key, raw, now])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    fn evaluate_outcome(
        &self,
        classification: IntegrityClassification,
        prev: Option<&IntegrityJobDetail>,
        cur_identity: Option<(u64, u64, u64)>,
        probe: Option<&ContainerProbeResult>,
    ) -> EvaluatedIntegrity {
        let cfg = self.current_cfg();
        let (dev, ino, size_bytes) = match cur_identity {
            Some((d, i, s)) => (Some(d), Some(i), Some(s)),
            None => (
                prev.and_then(|p| p.dev),
                prev.and_then(|p| p.ino),
                prev.and_then(|p| p.size_bytes),
            ),
        };
        let same_identity = cur_identity.is_some_and(|(d, i, s)| {
            prev.is_some_and(|p| p.dev == Some(d) && p.ino == Some(i) && p.size_bytes == Some(s))
        });
        let sha256 = probe
            .and_then(|p| p.sha256.clone())
            .or_else(|| prev.and_then(|p| p.sha256.clone()));
        let probe_method = probe.map(|p| p.probe_method.clone()).or_else(|| {
            same_identity
                .then(|| prev.and_then(|p| p.probe_method.clone()))
                .flatten()
        });
        let format_name = probe.and_then(|p| p.format_name.clone()).or_else(|| {
            same_identity
                .then(|| prev.and_then(|p| p.format_name.clone()))
                .flatten()
        });
        let stream_count = probe.and_then(|p| p.stream_count).or_else(|| {
            same_identity
                .then(|| prev.and_then(|p| p.stream_count))
                .flatten()
        });
        let ffprobe_available = probe.map(|p| p.ffprobe_available).or_else(|| {
            same_identity
                .then(|| prev.and_then(|p| p.ffprobe_available))
                .flatten()
        });

        match classification {
            IntegrityClassification::Healthy { detail } => {
                let job_detail = IntegrityJobDetail {
                    detail: detail.clone(),
                    status_kind: "healthy".to_string(),
                    dev,
                    ino,
                    size_bytes,
                    sha256,
                    confirmation_count: 0,
                    confirmed_persistent: false,
                    sha256_confirmation_count: 0,
                    reacquire_dispatched: false,
                    reacquire_attempts: 0,
                    probe_method,
                    format_name,
                    stream_count,
                    ffprobe_available,
                };
                EvaluatedIntegrity {
                    healthy: true,
                    status: "healthy",
                    detail,
                    reacquire_recommended: false,
                    detail_json: serde_json::to_value(job_detail).unwrap_or_default(),
                }
            }
            IntegrityClassification::Inconclusive { detail } => {
                let job_detail = IntegrityJobDetail {
                    detail: detail.clone(),
                    status_kind: "inconclusive".to_string(),
                    dev,
                    ino,
                    size_bytes,
                    sha256,
                    confirmation_count: prev.map_or(0, |p| p.confirmation_count),
                    confirmed_persistent: prev.is_some_and(|p| p.confirmed_persistent),
                    sha256_confirmation_count: prev.map_or(0, |p| p.sha256_confirmation_count),
                    reacquire_dispatched: prev.is_some_and(|p| p.reacquire_dispatched),
                    reacquire_attempts: prev.map_or(0, |p| p.reacquire_attempts),
                    probe_method,
                    format_name,
                    stream_count,
                    ffprobe_available,
                };
                EvaluatedIntegrity {
                    healthy: false,
                    status: "inconclusive",
                    detail,
                    reacquire_recommended: false,
                    detail_json: serde_json::to_value(job_detail).unwrap_or_default(),
                }
            }
            IntegrityClassification::UnavailableMount { detail } => {
                let job_detail = IntegrityJobDetail {
                    detail: detail.clone(),
                    status_kind: "unavailable_mount".to_string(),
                    dev,
                    ino,
                    size_bytes,
                    sha256,
                    confirmation_count: prev.map_or(0, |p| p.confirmation_count),
                    confirmed_persistent: prev.is_some_and(|p| p.confirmed_persistent),
                    sha256_confirmation_count: prev.map_or(0, |p| p.sha256_confirmation_count),
                    reacquire_dispatched: prev.is_some_and(|p| p.reacquire_dispatched),
                    reacquire_attempts: prev.map_or(0, |p| p.reacquire_attempts),
                    probe_method,
                    format_name,
                    stream_count,
                    ffprobe_available,
                };
                EvaluatedIntegrity {
                    healthy: false,
                    status: "unavailable_mount",
                    detail,
                    reacquire_recommended: false,
                    detail_json: serde_json::to_value(job_detail).unwrap_or_default(),
                }
            }
            IntegrityClassification::IdentityChanged { detail } => {
                let job_detail = IntegrityJobDetail {
                    detail: detail.clone(),
                    status_kind: "identity_changed".to_string(),
                    dev,
                    ino,
                    size_bytes,
                    sha256: probe.and_then(|p| p.sha256.clone()),
                    confirmation_count: 0,
                    confirmed_persistent: false,
                    sha256_confirmation_count: 0,
                    reacquire_dispatched: false,
                    reacquire_attempts: 0,
                    probe_method: probe.map(|p| p.probe_method.clone()),
                    format_name: probe.and_then(|p| p.format_name.clone()),
                    stream_count: probe.and_then(|p| p.stream_count),
                    ffprobe_available: probe.map(|p| p.ffprobe_available),
                };
                EvaluatedIntegrity {
                    healthy: false,
                    status: "identity_changed",
                    detail,
                    reacquire_recommended: false,
                    detail_json: serde_json::to_value(job_detail).unwrap_or_default(),
                }
            }
            IntegrityClassification::Corrupt { detail } => {
                let prev_corrupt = prev.is_some_and(|p| p.status_kind == "corrupt");
                let prev_reliable = prev.is_some_and(|p| {
                    is_reliable_detailed_probe_fields(
                        p.probe_method.as_deref(),
                        &p.detail,
                        p.sha256.as_deref(),
                    )
                });
                let preserve_prev_detailed =
                    probe.is_none() && prev_corrupt && same_identity && prev_reliable;
                let effective_detail = if preserve_prev_detailed {
                    prev.map(|p| p.detail.clone())
                        .unwrap_or_else(|| detail.clone())
                } else {
                    detail.clone()
                };
                let confirmation_count = if preserve_prev_detailed {
                    prev.map_or(1, |p| p.confirmation_count.max(1))
                } else if prev_corrupt {
                    prev.map_or(1, |p| p.confirmation_count.saturating_add(1))
                } else {
                    1
                };
                let confirmed_persistent = confirmation_count >= 2;
                let probe_sha = probe.and_then(|p| p.sha256.as_deref());
                let probe_reliable = probe.is_some_and(|p| {
                    is_reliable_detailed_probe_fields(
                        Some(p.probe_method.as_str()),
                        &p.detail,
                        p.sha256.as_deref(),
                    )
                });
                let sha256_confirmation_count = if probe_reliable {
                    if prev_corrupt
                        && same_identity
                        && prev.and_then(|p| p.sha256.as_deref()) == probe_sha
                    {
                        prev.map_or(1, |p| p.sha256_confirmation_count.saturating_add(1))
                    } else {
                        1
                    }
                } else if preserve_prev_detailed {
                    // Header-only scans must not downgrade prior detailed SHA-256 confirmation counts.
                    prev.map_or(0, |p| p.sha256_confirmation_count)
                } else {
                    0
                };
                let prev_dispatched = prev.is_some_and(|p| p.reacquire_dispatched);
                let prev_attempts = prev.map_or(0, |p| p.reacquire_attempts);

                // Never mark reacquire_dispatched true until claim_replacement_search actually claims it.
                let (reacquire_dispatched, reacquire_attempts, reacquire_recommended) =
                    if confirmed_persistent && cfg.trigger_reacquire_on_corrupt {
                        if !prev_dispatched && prev_attempts == 0 {
                            (prev_dispatched, 1, true)
                        } else {
                            (prev_dispatched, prev_attempts, false)
                        }
                    } else {
                        (prev_dispatched, prev_attempts, confirmed_persistent)
                    };

                let job_detail = IntegrityJobDetail {
                    detail: effective_detail.clone(),
                    status_kind: "corrupt".to_string(),
                    dev,
                    ino,
                    size_bytes,
                    sha256,
                    confirmation_count,
                    confirmed_persistent,
                    sha256_confirmation_count,
                    reacquire_dispatched,
                    reacquire_attempts,
                    probe_method,
                    format_name,
                    stream_count,
                    ffprobe_available,
                };
                EvaluatedIntegrity {
                    healthy: false,
                    status: "corrupt",
                    detail: effective_detail,
                    reacquire_recommended,
                    detail_json: serde_json::to_value(job_detail).unwrap_or_default(),
                }
            }
        }
    }

    pub fn verify_file_header(path: &Path) -> (bool, String) {
        let Ok(mut f) = open_regular_file_nofollow(path) else {
            return (false, "file missing or unreadable".to_string());
        };
        let Ok(meta) = f.metadata() else {
            return (false, "metadata unreadable".to_string());
        };
        if meta.len() < 8 {
            return (false, format!("file truncated ({} bytes)", meta.len()));
        }
        let mut hdr = [0u8; 16];
        let Ok(n) = f.read(&mut hdr) else {
            return (false, "failed reading file header".to_string());
        };
        if n < 4 {
            return (false, "short header read".to_string());
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        let valid = match ext.as_str() {
            "mkv" | "webm" => hdr[0..4] == [0x1A, 0x45, 0xDF, 0xA3],
            "mp4" | "m4v" | "m4a" | "m4b" | "mov" => n >= 8 && &hdr[4..8] == b"ftyp",
            "flac" => &hdr[0..4] == b"fLaC",
            "zip" | "cbz" | "epub" => hdr[0..2] == [0x50, 0x4B],
            "rar" | "cbr" => &hdr[0..4] == b"Rar!",
            "ogg" | "opus" => &hdr[0..4] == b"OggS",
            "pdf" => &hdr[0..4] == b"%PDF",
            "mp3" => &hdr[0..3] == b"ID3" || (hdr[0] == 0xFF && (hdr[1] & 0xE0) == 0xE0),
            _ => true,
        };

        if valid {
            (true, format!("valid {ext} header ({} bytes)", meta.len()))
        } else {
            (false, format!("magic header mismatch for .{ext} container"))
        }
    }

    /// Verify container magic header AND perform a bounded tail read to ensure
    /// the file is not truncated mid-stream or unreadable at its EOF boundary.
    pub fn verify_file_magic_and_tail(path: &Path) -> (bool, String) {
        let (hdr_ok, hdr_msg) = Self::verify_file_header(path);
        if !hdr_ok {
            return (false, hdr_msg);
        }
        let Ok(mut f) = open_regular_file_nofollow(path) else {
            return (
                false,
                "file missing or unreadable for tail probe".to_string(),
            );
        };
        let Ok(meta) = f.metadata() else {
            return (false, "metadata unreadable for tail probe".to_string());
        };
        let len = meta.len();
        let tail_len = usize::try_from(len.min(64)).unwrap_or(64);
        if f.seek(SeekFrom::End(-(tail_len as i64))).is_err() {
            return (false, "failed seeking to file tail".to_string());
        }
        let mut tail = [0u8; 64];
        if f.read_exact(&mut tail[..tail_len]).is_err() {
            return (false, "truncated or unreadable file tail".to_string());
        }
        (true, format!("{hdr_msg}; tail-read ok ({tail_len}B)"))
    }

    /// Stream SHA-256 over a file using a bounded 64 KiB stack buffer so multi-GiB
    /// media files never allocate unbounded RAM.
    pub fn stream_sha256_file(path: &Path) -> Result<String> {
        stream_sha256_file(path)
    }

    /// Inspect the container in Rust. Incomplete inventories are inconclusive.
    pub async fn probe_container(
        &self,
        path: &Path,
        ffprobe_bin: Option<&Path>,
        include_sha256: bool,
    ) -> Result<ContainerProbeResult> {
        probe_container_with_tools(path, ffprobe_bin, None, include_sha256, None).await
    }

    /// Inspect and decode in Rust. Unsupported tracks may use the configured decoder.
    pub async fn probe_container_with_tools(
        &self,
        path: &Path,
        ffprobe_bin: Option<&Path>,
        ffmpeg_bin: Option<&Path>,
        include_sha256: bool,
    ) -> Result<ContainerProbeResult> {
        probe_container_with_tools(path, ffprobe_bin, ffmpeg_bin, include_sha256, None).await
    }

    pub async fn scan_all(&self) -> Result<IntegrityScanReport> {
        self.scan_bounded(None, None).await
    }

    pub async fn scan_bounded(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
    ) -> Result<IntegrityScanReport> {
        let started = Instant::now();
        let mut files = self.db.list_media_files(None).await?;
        let total_library_files = files.len();
        if limit.is_some_and(|lim| lim < files.len()) || time_budget_ms.is_some() {
            self.sort_files_least_recently_scanned(&mut files).await?;
        }
        let target_count = match limit {
            Some(lim) => files.len().min(lim),
            None => files.len(),
        };
        let selected = files.into_iter().take(target_count).collect::<Vec<_>>();
        let (roots, prev_details) = self.load_scan_context(&selected).await?;
        let budget = time_budget_ms.map(Duration::from_millis);

        let roots_for_task = roots;
        let prev_for_task = prev_details.clone();
        let probed = tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(selected.len());
            for (idx, f) in selected.into_iter().enumerate() {
                if idx > 0 {
                    if let Some(max_dur) = budget {
                        if started.elapsed() >= max_dur {
                            break;
                        }
                    }
                }
                let root_path = roots_for_task.get(&f.catalog_item_id).map(PathBuf::as_path);
                let prev = prev_for_task.get(&format!("checkrr:{}", f.id));
                let (classification, cur_identity) =
                    match check_root_and_file_access(root_path, &f.path) {
                        Err(unavail) => (
                            IntegrityClassification::UnavailableMount { detail: unavail },
                            None,
                        ),
                        Ok((dev, ino, disk_size)) => {
                            let inode_changed = prev
                                .and_then(|p| p.dev.zip(p.ino))
                                .filter(|&(pd, pi)| (pd, pi) != (dev, ino));
                            let classification = if let Some((pd, pi)) = inode_changed {
                                IntegrityClassification::IdentityChanged {
                                    detail: format!(
                                        "file identity changed (inode {pd}:{pi} -> {dev}:{ino})"
                                    ),
                                }
                            } else {
                                let (hdr_ok, hdr_detail) =
                                    Self::verify_file_magic_and_tail(&f.path);
                                if !hdr_ok {
                                    IntegrityClassification::Corrupt { detail: hdr_detail }
                                } else if f.size_bytes > 0 && disk_size < f.size_bytes {
                                    IntegrityClassification::Corrupt {
                                        detail: format!(
                                        "file truncated on disk ({disk_size} < {} expected bytes)",
                                        f.size_bytes
                                    ),
                                    }
                                } else if f.size_bytes > 0 && disk_size != f.size_bytes {
                                    IntegrityClassification::IdentityChanged {
                                        detail: format!(
                                            "file identity changed (size {} -> {disk_size} bytes)",
                                            f.size_bytes
                                        ),
                                    }
                                } else if let Some(prev_corrupt) = prev.filter(|p| {
                                    p.status_kind == "corrupt"
                                        && p.dev == Some(dev)
                                        && p.ino == Some(ino)
                                        && p.size_bytes == Some(disk_size)
                                        && is_reliable_detailed_probe_fields(
                                            p.probe_method.as_deref(),
                                            &p.detail,
                                            p.sha256.as_deref(),
                                        )
                                }) {
                                    // Header-only scan cannot refute a prior reliable detailed failure.
                                    IntegrityClassification::Corrupt {
                                        detail: prev_corrupt.detail.clone(),
                                    }
                                } else {
                                    IntegrityClassification::Healthy { detail: hdr_detail }
                                }
                            };
                            (classification, Some((dev, ino, disk_size)))
                        }
                    };
                out.push((f, classification, cur_identity));
            }
            out
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("integrity scan task failed: {e}")))?;

        const MAX_FAILURE_EVENTS: usize = 10;

        let now = Utc::now();
        let mut results = Vec::with_capacity(probed.len());
        let mut evidence_batch = Vec::with_capacity(probed.len());
        let mut healthy_cnt = 0usize;
        let mut corrupt_cnt = 0usize;
        let mut emitted_failures = 0usize;

        for (f, classification, cur_identity) in probed {
            let job_id = format!("checkrr:{}", f.id);
            let eval = self.evaluate_outcome(
                classification,
                prev_details.get(&job_id),
                cur_identity,
                None,
            );
            match eval.status {
                "healthy" => healthy_cnt += 1,
                "corrupt" => {
                    corrupt_cnt += 1;
                    if emitted_failures < MAX_FAILURE_EVENTS {
                        emitted_failures += 1;
                        self.events.publish(MonarrEvent::PostProcessCompleted {
                            module: ModuleId::Integrity,
                            catalog_item_id: f.catalog_item_id.clone(),
                            media_file_id: f.id.clone(),
                            dry_run: true,
                            summary: eval.detail.clone(),
                            at: now,
                        });
                    }
                }
                _ => {}
            }

            evidence_batch.push((f.id.clone(), eval.detail_json.clone()));

            results.push(IntegrityCheckResult {
                media_file_id: f.id,
                path: f.path,
                healthy: eval.healthy,
                detail: eval.detail,
                reacquire_recommended: eval.reacquire_recommended,
            });
        }

        // Background scans persist evidence strictly in kv_settings (never non-canonical postprocess_jobs statuses).
        self.persist_evidence_batch(evidence_batch).await?;
        results.sort_by_key(|r| r.healthy);
        let scanned = results.len();
        let truncated = scanned < total_library_files;
        let duration_ms = started.elapsed().as_millis() as u64;

        if scanned > 0 {
            self.events.publish(MonarrEvent::PostProcessCompleted {
                module: ModuleId::Integrity,
                catalog_item_id: "library".to_string(),
                media_file_id: format!("{scanned} scanned"),
                dry_run: true,
                summary: format!(
                    "scanned {scanned} files: {healthy_cnt} healthy, {corrupt_cnt} failed"
                ),
                at: Utc::now(),
            });
        }

        Ok(IntegrityScanReport {
            scanned,
            total_library_files,
            healthy: healthy_cnt,
            corrupt: corrupt_cnt,
            truncated,
            duration_ms,
            results,
        })
    }

    /// Combine native stream inspection with independent FFmpeg decode verification
    /// and optional SHA-256 computed in 64 KiB chunks.
    pub async fn scan_detailed(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
        ffprobe_bin: Option<&Path>,
        include_sha256: bool,
    ) -> Result<DetailedIntegrityScanReport> {
        self.scan_detailed_with_tools(limit, time_budget_ms, ffprobe_bin, None, include_sha256)
            .await
    }

    pub async fn scan_detailed_with_tools(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
        ffprobe_bin: Option<&Path>,
        ffmpeg_bin: Option<&Path>,
        include_sha256: bool,
    ) -> Result<DetailedIntegrityScanReport> {
        let started = Instant::now();
        let mut files = self.db.list_media_files(None).await?;
        let total_library_files = files.len();
        if limit.is_some_and(|lim| lim < files.len()) || time_budget_ms.is_some() {
            self.sort_files_least_recently_scanned(&mut files).await?;
        }
        let target_count = match limit {
            Some(lim) => files.len().min(lim),
            None => files.len(),
        };
        let selected = files.into_iter().take(target_count).collect::<Vec<_>>();
        let (roots, prev_details) = self.load_scan_context(&selected).await?;
        let budget = time_budget_ms.map(Duration::from_millis);

        let mut entries = Vec::with_capacity(selected.len());
        let mut results = Vec::with_capacity(selected.len());
        let mut evidence_batch = Vec::with_capacity(selected.len());
        let mut healthy_cnt = 0usize;
        let mut corrupt_cnt = 0usize;

        for (idx, f) in selected.into_iter().enumerate() {
            if idx > 0 {
                if let Some(max_dur) = budget {
                    if started.elapsed() >= max_dur {
                        break;
                    }
                }
            }
            let job_id = format!("checkrr:{}", f.id);
            let prev = prev_details.get(&job_id);
            let root_opt = roots.get(&f.catalog_item_id).cloned();
            let path_for_access = f.path.clone();
            let access = tokio::task::spawn_blocking(move || {
                check_root_and_file_access(root_opt.as_deref(), &path_for_access)
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("integrity access check failed: {e}")))?;

            let (probe, classification, cur_identity) = evaluate_file_probe(
                &f,
                prev,
                access,
                ffprobe_bin,
                ffmpeg_bin,
                include_sha256,
                None,
            )
            .await?;

            let eval = self.evaluate_outcome(classification, prev, cur_identity, Some(&probe));
            match eval.status {
                "healthy" => healthy_cnt += 1,
                "corrupt" => corrupt_cnt += 1,
                _ => {}
            }

            evidence_batch.push((f.id.clone(), eval.detail_json.clone()));

            let res = IntegrityCheckResult {
                media_file_id: f.id,
                path: f.path,
                healthy: eval.healthy,
                detail: eval.detail,
                reacquire_recommended: eval.reacquire_recommended,
            };
            results.push(res.clone());
            entries.push(DetailedIntegrityEntry { result: res, probe });
        }

        // Background scans persist evidence strictly in kv_settings (never non-canonical postprocess_jobs statuses).
        self.persist_evidence_batch(evidence_batch).await?;
        let scanned = results.len();
        let truncated = scanned < total_library_files;
        let duration_ms = started.elapsed().as_millis() as u64;

        Ok(DetailedIntegrityScanReport {
            report: IntegrityScanReport {
                scanned,
                total_library_files,
                healthy: healthy_cnt,
                corrupt: corrupt_cnt,
                truncated,
                duration_ms,
                results,
            },
            entries,
        })
    }

    /// Returns `true` when `media_file_id` has repeated reliable detailed
    /// corruption evidence for its current revision and has not yet been
    /// durably claimed for replacement search.
    pub async fn is_replacement_search_eligible(&self, media_file_id: &str) -> Result<bool> {
        if !self.current_cfg().trigger_reacquire_on_corrupt {
            return Ok(false);
        }

        let mf_id = media_file_id.to_string();
        self.db
            .with_conn(move |conn| {
                let Some((_catalog_item_id, _file_path, _root_path, _mf_dev, _mf_ino, ev)) =
                    load_media_and_evidence(conn, &mf_id)?
                else {
                    return Ok(false);
                };
                let claim_key =
                    replacement_claim_key(&mf_id, ev.dev, ev.ino, ev.size_bytes, &ev.sha256);
                let already_claimed: Option<String> = conn
                    .query_row(
                        "SELECT key FROM kv_settings WHERE key = ?1",
                        params![claim_key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(already_claimed.is_none())
            })
            .await
    }

    pub async fn claim_replacement_search(&self, media_file_id: &str) -> Result<Option<String>> {
        if !self.current_cfg().trigger_reacquire_on_corrupt {
            return Ok(None);
        }

        let mf_id = media_file_id.to_string();
        let candidate = self
            .db
            .with_conn(move |conn| load_media_and_evidence(conn, &mf_id))
            .await?;
        let Some((catalog_item_id, file_path, root_path, _mf_dev, _mf_ino, ev)) = candidate else {
            return Ok(None);
        };

        let verify_path = file_path.clone();
        let verify_root = root_path.clone();
        let verify_ev = ev.clone();
        let verified = tokio::task::spawn_blocking(move || -> bool {
            if verify_root.as_os_str().is_empty() {
                return false;
            }
            if check_root_and_file_access(Some(&verify_root), &verify_path).is_err() {
                return false;
            }
            let Ok(canon_root) = std::fs::canonicalize(&verify_root) else {
                return false;
            };
            let Ok(canon_file) = std::fs::canonicalize(&verify_path) else {
                return false;
            };
            if !canon_file.starts_with(&canon_root) {
                return false;
            }
            let Ok(meta_before) = verify_path.symlink_metadata() else {
                return false;
            };
            if meta_before.file_type().is_symlink() || !meta_before.is_file() {
                return false;
            }
            if file_identity(&meta_before) != (verify_ev.dev, verify_ev.ino, verify_ev.size_bytes) {
                return false;
            }
            let Ok(actual_sha256) = stream_sha256_file(&verify_path) else {
                return false;
            };
            let Ok(meta_after) = verify_path.symlink_metadata() else {
                return false;
            };
            if meta_after.file_type().is_symlink() || !meta_after.is_file() {
                return false;
            }
            if file_identity(&meta_after) != (verify_ev.dev, verify_ev.ino, verify_ev.size_bytes) {
                return false;
            }
            actual_sha256 == verify_ev.sha256
        })
        .await
        .map_err(|e| {
            MonarrError::Internal(format!("replacement claim verification task failed: {e}"))
        })?;

        if !verified {
            return Ok(None);
        }

        let mf_id = media_file_id.to_string();
        let expected_path = file_path;
        let expected_root = root_path;
        let expected_catalog_item_id = catalog_item_id;
        let expected_ev = ev;
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some((cur_catalog_item_id, cur_path, cur_root, _mf_dev, _mf_ino, cur_ev)) =
                    load_media_and_evidence(&tx, &mf_id)?
                else {
                    return Ok(None);
                };
                if cur_catalog_item_id != expected_catalog_item_id
                    || cur_path != expected_path
                    || cur_root != expected_root
                    || cur_ev != expected_ev
                {
                    return Ok(None);
                }

                let claim_key = replacement_claim_key(
                    &mf_id,
                    cur_ev.dev,
                    cur_ev.ino,
                    cur_ev.size_bytes,
                    &cur_ev.sha256,
                );
                let now = Utc::now().to_rfc3339();
                let claim_value = serde_json::json!({
                    "media_file_id": mf_id,
                    "catalog_item_id": cur_catalog_item_id,
                    "dev": cur_ev.dev,
                    "ino": cur_ev.ino,
                    "size_bytes": cur_ev.size_bytes,
                    "sha256": cur_ev.sha256,
                    "claimed_at": now,
                })
                .to_string();

                let inserted = tx
                    .execute(
                        "INSERT OR IGNORE INTO kv_settings (key, value_json, updated_at)
                         VALUES (?1, ?2, ?3)",
                        params![claim_key, claim_value, now],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if inserted == 0 {
                    return Ok(None);
                }

                // Mark evidence as dispatched only once the durable replacement claim is inserted.
                let ev_key = evidence_key_for(&mf_id);
                if let Some(ev_raw) = tx
                    .query_row(
                        "SELECT value_json FROM kv_settings WHERE key = ?1",
                        params![ev_key],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                {
                    if let Ok(mut parsed) = serde_json::from_str::<IntegrityJobDetail>(&ev_raw) {
                        parsed.reacquire_dispatched = true;
                        if let Ok(updated) = serde_json::to_string(&parsed) {
                            let _ = tx.execute(
                                "UPDATE kv_settings SET value_json = ?2, updated_at = ?3 WHERE key = ?1",
                                params![ev_key, updated, now],
                            );
                        }
                    }
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(Some(cur_catalog_item_id))
            })
            .await
    }

    /// Execute a worker-claimed `integrity_check` / `media_audit` `PostprocessJobV2Row`
    /// without writing non-canonical status strings (`healthy`/`corrupt`) into
    /// `postprocess_jobs.status`. Evidence is persisted in `kv_settings` and the
    /// structured outcome is returned for `postprocess_jobs.result_json`.
    pub async fn execute_claimed_postprocess_job(
        &self,
        job: &PostprocessJobV2Row,
        cancel: &CancellationToken,
    ) -> Result<serde_json::Value> {
        for forbidden in ["ffprobe_bin", "ffmpeg_bin"] {
            if job.detail_json.get(forbidden).is_some_and(|v| !v.is_null()) {
                return Err(MonarrError::Policy(format!(
                    "integrity job detail_json cannot override server executable '{forbidden}'"
                )));
            }
        }
        let use_ffprobe = job
            .detail_json
            .get("use_ffprobe")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let ffprobe_path = if use_ffprobe {
            Some(PathBuf::from("ffprobe"))
        } else {
            None
        };
        self.execute_claimed_postprocess_job_with_tools(job, ffprobe_path.as_deref(), None, cancel)
            .await
    }

    /// Claim-aware integrity execution with explicit `ffprobe_bin`, `ffmpeg_bin`, and
    /// cancellation token.
    pub async fn execute_claimed_postprocess_job_with_tools(
        &self,
        job: &PostprocessJobV2Row,
        ffprobe_bin: Option<&Path>,
        ffmpeg_bin: Option<&Path>,
        cancel: &CancellationToken,
    ) -> Result<serde_json::Value> {
        if cancel.is_cancelled() {
            return Err(MonarrError::Policy("integrity check cancelled".into()));
        }

        let include_sha256 = job
            .detail_json
            .get("include_sha256")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        if let Some(mf_id) = job
            .media_file_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mf_id_check = mf_id.to_string();
            let active: Option<bool> = self
                .db
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT superseded = 0 FROM media_files WHERE id = ?1",
                        params![mf_id_check],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await?;
            let file = if active == Some(true) {
                self.db.get_media_file(mf_id).await?
            } else {
                None
            }
            .ok_or_else(|| MonarrError::NotFound(format!("active media file '{mf_id}'")))?;
            let (roots, prev_details) = self.load_scan_context(std::slice::from_ref(&file)).await?;
            let prev = prev_details.get(&format!("checkrr:{}", file.id));
            let root_opt = roots.get(&file.catalog_item_id).cloned();
            let path_for_access = file.path.clone();
            let access = tokio::task::spawn_blocking(move || {
                check_root_and_file_access(root_opt.as_deref(), &path_for_access)
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("integrity access check failed: {e}")))?;

            let (probe, classification, cur_identity) = evaluate_file_probe(
                &file,
                prev,
                access,
                ffprobe_bin,
                ffmpeg_bin,
                include_sha256,
                Some(cancel),
            )
            .await?;
            let eval = self.evaluate_outcome(classification, prev, cur_identity, Some(&probe));
            let parsed_detail: IntegrityJobDetail =
                serde_json::from_value(eval.detail_json.clone()).unwrap_or_default();

            self.persist_evidence_batch_for_job(
                job,
                vec![(file.id.clone(), eval.detail_json.clone())],
            )
            .await?;

            let replacement_search_eligible = if job.dry_run {
                false
            } else {
                self.is_replacement_search_eligible(&file.id).await?
            };

            return Ok(serde_json::json!({
                "job_id": job.id,
                "media_file_id": file.id,
                "catalog_item_id": file.catalog_item_id,
                "status": eval.status,
                "healthy": eval.healthy,
                "detail": eval.detail,
                "reacquire_recommended": eval.reacquire_recommended,
                "replacement_search_eligible": replacement_search_eligible,
                "confirmed_persistent": parsed_detail.confirmed_persistent,
                "confirmation_count": parsed_detail.confirmation_count,
                "sha256_confirmation_count": parsed_detail.sha256_confirmation_count,
                "probe": probe,
                "dry_run": job.dry_run,
            }));
        }

        // Library-wide bounded claimed scan without writing non-canonical status rows to postprocess_jobs.
        let started = Instant::now();
        let limit = job
            .detail_json
            .get("limit")
            .and_then(|v| v.as_u64())
            .and_then(|v| usize::try_from(v).ok());
        let budget = job
            .detail_json
            .get("time_budget_ms")
            .and_then(|v| v.as_u64())
            .map(Duration::from_millis);
        let mut files = self.db.list_media_files(None).await?;
        let total_library_files = files.len();
        if limit.is_some_and(|lim| lim < files.len()) || budget.is_some() {
            self.sort_files_least_recently_scanned(&mut files).await?;
        }
        let target_count = match limit {
            Some(lim) => files.len().min(lim),
            None => files.len(),
        };
        let selected = files.into_iter().take(target_count).collect::<Vec<_>>();
        let (roots, prev_details) = self.load_scan_context(&selected).await?;

        let mut entries = Vec::with_capacity(selected.len());
        let mut evidence_batch = Vec::with_capacity(selected.len());
        let mut eligible_ids = Vec::new();
        let mut healthy_cnt = 0usize;
        let mut corrupt_cnt = 0usize;

        for (idx, file) in selected.into_iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(MonarrError::Policy("integrity check cancelled".into()));
            }
            if idx > 0 {
                if let Some(max_dur) = budget {
                    if started.elapsed() >= max_dur {
                        break;
                    }
                }
            }
            let prev = prev_details.get(&format!("checkrr:{}", file.id));
            let root_opt = roots.get(&file.catalog_item_id).cloned();
            let path_for_access = file.path.clone();
            let access = tokio::task::spawn_blocking(move || {
                check_root_and_file_access(root_opt.as_deref(), &path_for_access)
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("integrity access check failed: {e}")))?;

            let (probe, classification, cur_identity) = evaluate_file_probe(
                &file,
                prev,
                access,
                ffprobe_bin,
                ffmpeg_bin,
                include_sha256,
                Some(cancel),
            )
            .await?;
            let eval = self.evaluate_outcome(classification, prev, cur_identity, Some(&probe));
            match eval.status {
                "healthy" => healthy_cnt += 1,
                "corrupt" => corrupt_cnt += 1,
                _ => {}
            }
            evidence_batch.push((file.id.clone(), eval.detail_json.clone()));
            entries.push(serde_json::json!({
                "media_file_id": file.id,
                "catalog_item_id": file.catalog_item_id,
                "status": eval.status,
                "healthy": eval.healthy,
                "detail": eval.detail,
                "reacquire_recommended": eval.reacquire_recommended,
                "probe": probe,
            }));
        }

        let scanned_ids: Vec<String> = evidence_batch.iter().map(|(id, _)| id.clone()).collect();
        self.persist_evidence_batch_for_job(job, evidence_batch)
            .await?;
        if !job.dry_run {
            for id in scanned_ids {
                if self.is_replacement_search_eligible(&id).await? {
                    eligible_ids.push(id);
                }
            }
        }

        let scanned = entries.len();
        Ok(serde_json::json!({
            "job_id": job.id,
            "scanned": scanned,
            "total_library_files": total_library_files,
            "healthy": healthy_cnt,
            "corrupt": corrupt_cnt,
            "truncated": scanned < total_library_files,
            "eligible_media_file_ids": eligible_ids,
            "entries": entries,
            "dry_run": job.dry_run,
        }))
    }

    async fn ensure_job_lease_active(&self, job: &PostprocessJobV2Row) -> Result<()> {
        if job.lease_owner.is_none() {
            return Ok(());
        }
        let job_snapshot = job.clone();
        self.db
            .with_conn(move |conn| verify_job_lease_active_conn(conn, &job_snapshot, Utc::now()))
            .await
    }
}

async fn evaluate_file_probe(
    f: &monarr_db::MediaFileEntry,
    prev: Option<&IntegrityJobDetail>,
    access: std::result::Result<(u64, u64, u64), String>,
    ffprobe_bin: Option<&Path>,
    ffmpeg_bin: Option<&Path>,
    include_sha256: bool,
    cancel: Option<&CancellationToken>,
) -> Result<(
    ContainerProbeResult,
    IntegrityClassification,
    Option<(u64, u64, u64)>,
)> {
    Ok(match access {
        Err(unavail) => {
            let probe = ContainerProbeResult {
                healthy: false,
                probe_method: "mount_check".to_string(),
                detail: unavail.clone(),
                sha256: None,
                format_name: None,
                stream_count: None,
                ffprobe_available: false,
                inconclusive: false,
            };
            (
                probe,
                IntegrityClassification::UnavailableMount { detail: unavail },
                None,
            )
        }
        Ok((dev, ino, disk_size)) => {
            if let Some((pd, pi)) = prev
                .and_then(|p| p.dev.zip(p.ino))
                .filter(|&(pd, pi)| (pd, pi) != (dev, ino))
            {
                let detail = format!("file identity changed (inode {pd}:{pi} -> {dev}:{ino})");
                let probe = ContainerProbeResult {
                    healthy: false,
                    probe_method: "identity_check".to_string(),
                    detail: detail.clone(),
                    sha256: None,
                    format_name: None,
                    stream_count: None,
                    ffprobe_available: false,
                    inconclusive: false,
                };
                (
                    probe,
                    IntegrityClassification::IdentityChanged { detail },
                    Some((dev, ino, disk_size)),
                )
            } else {
                let mut probe = probe_container_with_tools(
                    &f.path,
                    ffprobe_bin,
                    ffmpeg_bin,
                    include_sha256,
                    cancel,
                )
                .await?;
                let sha_changed = prev
                    .and_then(|p| p.sha256.as_deref())
                    .zip(probe.sha256.as_deref())
                    .is_some_and(|(old_sha, new_sha)| old_sha != new_sha);
                let prev_healthy = prev.is_some_and(|p| p.status_kind == "healthy");
                let classification = if probe.inconclusive {
                    IntegrityClassification::Inconclusive {
                        detail: probe.detail.clone(),
                    }
                } else if sha_changed && prev_healthy && !probe.healthy {
                    // Previously healthy file with identical (dev, ino, size) whose decode/probe now fails
                    // is in-place bitrot rather than a benign replacement.
                    IntegrityClassification::Corrupt {
                        detail: probe.detail.clone(),
                    }
                } else if sha_changed {
                    probe.healthy = false;
                    let detail = "file identity changed (sha256 mismatch)".to_string();
                    probe.detail = detail.clone();
                    IntegrityClassification::IdentityChanged { detail }
                } else if !probe.healthy {
                    IntegrityClassification::Corrupt {
                        detail: probe.detail.clone(),
                    }
                } else if f.size_bytes > 0 && disk_size < f.size_bytes {
                    probe.healthy = false;
                    let detail = format!(
                        "file truncated on disk ({disk_size} < {} expected bytes)",
                        f.size_bytes
                    );
                    probe.detail = detail.clone();
                    IntegrityClassification::Corrupt { detail }
                } else if f.size_bytes > 0 && disk_size != f.size_bytes {
                    probe.healthy = false;
                    let detail = format!(
                        "file identity changed (size {} -> {disk_size} bytes)",
                        f.size_bytes
                    );
                    probe.detail = detail.clone();
                    IntegrityClassification::IdentityChanged { detail }
                } else {
                    IntegrityClassification::Healthy {
                        detail: probe.detail.clone(),
                    }
                };
                (probe, classification, Some((dev, ino, disk_size)))
            }
        }
    })
}

/// Compute lowercase hex SHA-256 digest of `path` using a bounded 64 KiB read buffer.
pub fn stream_sha256_file(path: &Path) -> Result<String> {
    let mut f = open_regular_file_nofollow(path).map_err(|e| {
        MonarrError::Storage(format!(
            "failed opening '{}' for sha256: {e}",
            path.display()
        ))
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; SHA256_STREAM_CHUNK_BYTES];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(MonarrError::Storage(format!(
                    "failed reading '{}' for sha256: {e}",
                    path.display()
                )));
            }
        }
    }
    let digest = hasher.finalize();
    let mut hex_out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex_out, "{byte:02x}");
    }
    Ok(hex_out)
}

fn resolve_ffmpeg_bin(ffprobe_bin: Option<&Path>, ffmpeg_bin: Option<&Path>) -> Option<PathBuf> {
    if let Some(bin) = ffmpeg_bin {
        return Some(bin.to_path_buf());
    }
    match ffprobe_bin {
        None => Some(PathBuf::from("ffmpeg")),
        Some(p) if p == Path::new("ffprobe") || p == Path::new("native") => {
            Some(PathBuf::from("ffmpeg"))
        }
        Some(p) => {
            let sibling_name = if cfg!(windows) {
                "ffmpeg.exe"
            } else {
                "ffmpeg"
            };
            let sibling = p.with_file_name(sibling_name);
            sibling.is_file().then_some(sibling)
        }
    }
}

#[derive(Default)]
struct FfmpegDecodeProgress {
    out_time_secs: Option<f64>,
    ended: bool,
}

fn parse_ffmpeg_out_time(value: &str) -> Option<f64> {
    let mut parts = value.trim().split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let mins: f64 = parts.next()?.parse().ok()?;
    let secs: f64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let total = hours * 3600.0 + mins * 60.0 + secs;
    (total.is_finite() && total >= 0.0).then_some(total)
}

fn parse_ffmpeg_progress_text(text: &str) -> FfmpegDecodeProgress {
    let mut progress = FfmpegDecodeProgress::default();
    for line in text.lines() {
        if let Some((k, v)) = line.trim().split_once('=') {
            let val = v.trim();
            match k.trim() {
                "out_time_us" => {
                    if let Ok(us) = val.parse::<i64>() {
                        if us >= 0 {
                            progress.out_time_secs = Some(us as f64 / 1_000_000.0);
                        }
                    }
                }
                "out_time" => {
                    if let Some(secs) = parse_ffmpeg_out_time(val) {
                        // Overwrite on each progress update so out_time_us=N/A never freezes at frame 1.
                        progress.out_time_secs = Some(secs);
                    }
                }
                "progress" if val == "end" => {
                    progress.ended = true;
                }
                _ => {}
            }
        }
    }
    progress
}

async fn read_decode_progress_bounded(
    mut stdout: tokio::process::ChildStdout,
) -> std::io::Result<FfmpegDecodeProgress> {
    const MAX_PROGRESS_BYTES: usize = 2 * 1024 * 1024;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stdout.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if buf.len().saturating_add(n) > MAX_PROGRESS_BYTES {
            return Err(std::io::Error::other(
                "ffmpeg decode progress exceeded byte limit",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let text = String::from_utf8_lossy(&buf);
    Ok(parse_ffmpeg_progress_text(&text))
}

async fn read_decode_stderr_bounded(
    mut stderr: tokio::process::ChildStderr,
) -> std::io::Result<Vec<u8>> {
    const MAX_STDERR_BYTES: u64 = 64 * 1024;
    let mut buf = Vec::new();
    (&mut stderr)
        .take(MAX_STDERR_BYTES + 1)
        .read_to_end(&mut buf)
        .await?;
    if buf.len() as u64 > MAX_STDERR_BYTES {
        let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
    }
    Ok(buf)
}

fn scaled_ffmpeg_decode_timeout(expected_duration: Option<f64>) -> Duration {
    let secs = match expected_duration {
        Some(dur) if dur.is_finite() && dur > 0.0 => (300.0 + 2.0 * dur) as u64,
        _ => 300,
    };
    Duration::from_secs(secs.clamp(120, 12 * 3600))
}

enum DecodeOutcome {
    Ok,
    Corrupt(String),
    Inconclusive(String),
}

async fn verify_ffmpeg_decode(
    ffmpeg_bin: &Path,
    path: &Path,
    expected_duration: Option<f64>,
    cancel: Option<&CancellationToken>,
) -> Result<DecodeOutcome> {
    verify_ffmpeg_decode_with_timeout(
        ffmpeg_bin,
        path,
        expected_duration,
        scaled_ffmpeg_decode_timeout(expected_duration),
        cancel,
    )
    .await
}

async fn verify_ffmpeg_decode_with_timeout(
    ffmpeg_bin: &Path,
    path: &Path,
    expected_duration: Option<f64>,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<DecodeOutcome> {
    let abs_path = std::path::absolute(path)?;
    let mut child = match Command::new(ffmpeg_bin)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(&abs_path)
        .args([
            "-map",
            "0:v?",
            "-map",
            "0:a?",
            "-progress",
            "pipe:1",
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok(DecodeOutcome::Inconclusive(
                "native decoder could not verify the file and FFmpeg is unavailable".into(),
            ));
        }
        Err(e) => {
            return Ok(DecodeOutcome::Inconclusive(format!(
                "ffmpeg decode launch error: {e}"
            )))
        }
    };

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| MonarrError::Storage("missing ffmpeg decode stdout".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| MonarrError::Storage("missing ffmpeg decode stderr".into()))?;

    let decode_fut = tokio::time::timeout(timeout, async {
        let (progress, stderr_bytes) = tokio::try_join!(
            read_decode_progress_bounded(stdout),
            read_decode_stderr_bounded(stderr)
        )?;
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((progress, stderr_bytes, status))
    });

    let outcome = match cancel {
        Some(tok) => tokio::select! {
            biased;
            _ = tok.cancelled() => {
                return Err(MonarrError::Policy("integrity decode cancelled".into()));
            }
            res = decode_fut => res,
        },
        None => decode_fut.await,
    };

    let (progress, stderr_bytes, status) = match outcome {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(e)) => {
            return Ok(DecodeOutcome::Inconclusive(format!(
                "ffmpeg decode I/O error: {e}"
            )))
        }
        Err(_) => {
            return Ok(DecodeOutcome::Inconclusive(format!(
                "ffmpeg decode timed out after {}s",
                timeout.as_secs()
            )))
        }
    };

    let err_snip: String = String::from_utf8_lossy(&stderr_bytes)
        .chars()
        .take(512)
        .collect();
    if !status.success() || !err_snip.trim().is_empty() {
        if err_snip.trim().is_empty() {
            if let Some(expected) = expected_duration.filter(|d| d.is_finite() && *d >= 1.0) {
                let decoded = progress.out_time_secs.unwrap_or(0.0);
                let min_expected = (expected - 0.5).max(expected * 0.5);
                if decoded < min_expected {
                    return Ok(DecodeOutcome::Corrupt(format!(
                        "ffmpeg decode truncated (decoded {decoded:.2}s < {expected:.2}s expected)"
                    )));
                }
            }
        }
        return Ok(DecodeOutcome::Corrupt(format!(
            "ffmpeg decode failed (exit {:?}): {}",
            status.code(),
            err_snip.trim()
        )));
    }
    if !progress.ended {
        return Ok(DecodeOutcome::Corrupt(
            "ffmpeg decode truncated (missing progress end)".to_string(),
        ));
    }
    if let Some(expected) = expected_duration.filter(|d| d.is_finite() && *d >= 1.0) {
        let decoded = progress.out_time_secs.unwrap_or(0.0);
        let min_expected = (expected - 0.5).max(expected * 0.5);
        if decoded < min_expected {
            return Ok(DecodeOutcome::Corrupt(format!(
                "ffmpeg decode truncated (decoded {decoded:.2}s < {expected:.2}s expected)"
            )));
        }
    }
    Ok(DecodeOutcome::Ok)
}

async fn probe_container_with_tools(
    path: &Path,
    ffprobe_bin: Option<&Path>,
    ffmpeg_bin: Option<&Path>,
    include_sha256: bool,
    cancel: Option<&CancellationToken>,
) -> Result<ContainerProbeResult> {
    let sha256 = if include_sha256 {
        let p = path.to_path_buf();
        tokio::task::spawn_blocking(move || stream_sha256_file(&p))
            .await
            .map_err(|e| MonarrError::Internal(format!("sha256 task failed: {e}")))?
            .ok()
    } else {
        None
    };

    let bin = ffprobe_bin.unwrap_or_else(|| Path::new("ffprobe"));
    match monarr_probe::ffprobe(bin, path, monarr_probe::Profile::Integrity).await {
        Ok(out) => {
            if out.status.success() {
                let parsed: serde_json::Value =
                    serde_json::from_slice(&out.stdout).unwrap_or_default();
                let format_name = parsed
                    .pointer("/format/format_name")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let streams = parsed.get("streams").and_then(|v| v.as_array());
                let stream_count = streams.map(|a| a.len());
                let has_av_stream = streams.is_some_and(|arr| {
                    arr.iter().any(|s| {
                        matches!(
                            s.get("codec_type").and_then(|v| v.as_str()),
                            Some("video" | "audio")
                        )
                    })
                });
                let expected_duration = parsed
                    .pointer("/format/duration")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|d| d.is_finite() && *d > 0.0);
                let healthy = stream_count.unwrap_or(0) > 0
                    || format_name.as_deref().is_some_and(|s| !s.is_empty());
                if healthy && has_av_stream {
                    match super::native::verify(
                        path,
                        expected_duration,
                        scaled_ffmpeg_decode_timeout(expected_duration),
                        cancel,
                    )
                    .await
                    {
                        Ok(true) => {
                            return Ok(ContainerProbeResult {
                                healthy: true,
                                probe_method: "native_decode".into(),
                                detail: "Rust decoded every audio and video track".into(),
                                sha256,
                                format_name,
                                stream_count,
                                ffprobe_available: true,
                                inconclusive: false,
                            })
                        }
                        Ok(false) => {}
                        Err(err) if cancel.is_some_and(CancellationToken::is_cancelled) => {
                            return Err(err)
                        }
                        Err(err) => {
                            return Ok(ContainerProbeResult {
                                healthy: false,
                                probe_method: "native_decode".into(),
                                detail: err.to_string(),
                                sha256,
                                format_name,
                                stream_count,
                                ffprobe_available: true,
                                inconclusive: true,
                            })
                        }
                    }
                    if let Some(ffmpeg_path) = resolve_ffmpeg_bin(ffprobe_bin, ffmpeg_bin) {
                        match verify_ffmpeg_decode(&ffmpeg_path, path, expected_duration, cancel)
                            .await?
                        {
                            DecodeOutcome::Ok => {}
                            DecodeOutcome::Corrupt(decode_err) => {
                                return Ok(ContainerProbeResult {
                                    healthy: false,
                                    probe_method: "ffmpeg_decode".to_string(),
                                    detail: decode_err,
                                    sha256,
                                    format_name,
                                    stream_count,
                                    ffprobe_available: true,
                                    inconclusive: false,
                                });
                            }
                            DecodeOutcome::Inconclusive(reason) => {
                                return Ok(ContainerProbeResult {
                                    healthy: false,
                                    probe_method: "ffmpeg_decode".to_string(),
                                    detail: reason,
                                    sha256,
                                    format_name,
                                    stream_count,
                                    ffprobe_available: true,
                                    inconclusive: true,
                                });
                            }
                        }
                    } else {
                        return Ok(ContainerProbeResult {
                            healthy: false,
                            probe_method: "native_decode".into(),
                            detail: "no decoder could fully verify the file".into(),
                            sha256,
                            format_name,
                            stream_count,
                            ffprobe_available: true,
                            inconclusive: true,
                        });
                    }
                }
                let detail = if healthy {
                    format!(
                        "native inspection ok (format={}, streams={})",
                        format_name.as_deref().unwrap_or("unknown"),
                        stream_count.unwrap_or(0)
                    )
                } else {
                    "native inspection returned no streams or container format".to_string()
                };
                Ok(ContainerProbeResult {
                    healthy,
                    probe_method: "native".to_string(),
                    detail,
                    sha256,
                    format_name,
                    stream_count,
                    ffprobe_available: true,
                    inconclusive: false,
                })
            } else {
                let err_snip: String = String::from_utf8_lossy(&out.stderr)
                    .chars()
                    .take(512)
                    .collect();
                Ok(ContainerProbeResult {
                    healthy: false,
                    probe_method: "native".to_string(),
                    detail: format!(
                        "ffprobe failed (exit {:?}): {}",
                        out.status.code(),
                        err_snip.trim()
                    ),
                    sha256,
                    format_name: None,
                    stream_count: None,
                    ffprobe_available: true,
                    inconclusive: false,
                })
            }
        }
        Err(monarr_probe::ProbeError::Io(e))
            if matches!(
                e.kind(),
                ErrorKind::Unsupported | ErrorKind::InvalidData | ErrorKind::UnexpectedEof
            ) =>
        {
            let p = path.to_path_buf();
            let damage = tokio::task::spawn_blocking(move || native_header_damage(&p))
                .await
                .map_err(|err| MonarrError::Internal(format!("header probe failed: {err}")))?;
            Ok(ContainerProbeResult {
                healthy: false,
                probe_method: "native_header".into(),
                detail: damage.map_or_else(
                    || format!("native inspection inconclusive: {e}"),
                    String::from,
                ),
                sha256,
                format_name: None,
                stream_count: None,
                ffprobe_available: true,
                inconclusive: damage.is_none(),
            })
        }
        Err(e) => Ok(ContainerProbeResult {
            healthy: false,
            probe_method: "native".to_string(),
            detail: e.to_string(),
            sha256,
            format_name: None,
            stream_count: None,
            ffprobe_available: true,
            inconclusive: true,
        }),
    }
}

#[async_trait]
impl PostImportProcessor for IntegrityEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::Integrity)
            .expect("checkrr metadata registered")
    }

    fn check_inode_safety(&self, _safety: &SafetyVerdict) -> Result<()> {
        Ok(())
    }

    async fn plan_action(
        &self,
        item: &CatalogItem,
        file_path: &Path,
        _safety: &SafetyVerdict,
        _dry_run: bool,
    ) -> Result<serde_json::Value> {
        item.kind.ensure_public_catalog()?;
        let p = file_path.to_path_buf();
        let root = item.root_path.clone();
        let (healthy, status, detail, reacquire_recommended) =
            tokio::task::spawn_blocking(move || {
                match check_root_and_file_access(Some(&root), &p) {
                    Err(unavail) => (false, "unavailable_mount", unavail, false),
                    Ok(_) => {
                        let (ok, msg) = Self::verify_file_magic_and_tail(&p);
                        (ok, if ok { "healthy" } else { "corrupt" }, msg, !ok)
                    }
                }
            })
            .await
            .unwrap_or((false, "corrupt", "probe failed".to_string(), false));
        Ok(serde_json::json!({
            "module": "checkrr",
            "catalog_item_id": item.id,
            "healthy": healthy,
            "status": status,
            "detail": detail,
            "reacquire_recommended": reacquire_recommended,
        }))
    }
}

#[async_trait]
impl Module for IntegrityEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Integrity
    }

    fn display_name(&self) -> &'static str {
        "Integrity Checker (Checkrr)"
    }

    fn description(&self) -> &'static str {
        "Container magic-byte & size verification flagging corrupt media files for re-acquisition"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        loop {
            let secs = self.current_cfg().scan_interval_secs.max(300);
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(secs)) => {
                    if let Ok(rep) = self.scan_all().await {
                        debug!(scanned = rep.scanned, corrupt = rep.corrupt, "integrity scan completed");
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{CatalogNode, CatalogNodeKind, MediaKind, NodeStatus};
    use monarr_db::MediaFileEntry;
    use tempfile::tempdir;

    #[tokio::test]
    async fn native_conversion_integrity_decodes_without_helpers() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("clip.mp4");
        std::fs::write(
            &path,
            include_bytes!("../../../monarr-probe/tests/fixtures/gray-silence.mp4"),
        )
        .unwrap();
        let absent = dir.path().join("absent");
        let result = probe_container_with_tools(&path, Some(&absent), Some(&absent), true, None)
            .await
            .unwrap();
        assert!(result.healthy && !result.inconclusive, "{}", result.detail);
        assert_eq!(result.probe_method, "native_decode");
        assert_eq!(result.stream_count, Some(2));
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(probe_container_with_tools(
            &path,
            Some(&absent),
            Some(&absent),
            false,
            Some(&cancel)
        )
        .await
        .is_err());
    }

    fn sample_tv_item(id: &str, root_path: PathBuf) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.to_string(),
            kind: MediaKind::Tv,
            title: "Control Show".to_string(),
            year: Some(2025),
            external_id: Some("tvdb:99999".to_string()),
            monitored: true,
            quality_profile: "default".to_string(),
            root_path,
            status: "available".to_string(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn sample_episode_node(id: &str, item_id: &str) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: item_id.to_string(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Pilot".to_string(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: serde_json::json!({ "episode_file_id": "mf-1" }),
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn unavailable_mount_preserves_file_and_suppresses_reacquisition() {
        let dir = tempdir().unwrap();
        let offline_root = dir.path().join("offline_mount");
        let missing_file = offline_root.join("Control Show/S01E01.mkv");

        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let item = sample_tv_item("tv-offline", offline_root);
        let node = sample_episode_node("ep-offline", &item.id);
        db.upsert_catalog_item(&item).await.unwrap();
        db.upsert_catalog_node(&node).await.unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-offline".to_string(),
            catalog_item_id: item.id.clone(),
            path: missing_file.clone(),
            size_bytes: 1024,
            dev: 1,
            ino: 10,
            quality_label: "WEB-1080p".to_string(),
            score: 1000,
            source_info_hash: Some("seed-hash-1".to_string()),
            imported_at: Utc::now(),
        })
        .await
        .unwrap();

        let engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            db.clone(),
            events.clone(),
        );

        let rep = engine.scan_all().await.unwrap();
        assert_eq!(rep.scanned, 1);
        assert_eq!(rep.healthy, 0);
        assert_eq!(rep.corrupt, 0);
        assert!(!rep.results[0].reacquire_recommended);
        assert!(rep.results[0].detail.contains("unavailable mount"));

        let detailed = engine.scan_detailed(None, None, None, false).await.unwrap();
        assert_eq!(detailed.report.corrupt, 0);
        assert!(!detailed.report.results[0].reacquire_recommended);

        assert!(db.get_media_file("mf-offline").await.unwrap().is_some());
        let nodes = db.list_catalog_nodes(&item.id).await.unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].status, NodeStatus::Available);

        assert!(db.list_postprocess_jobs(None).await.unwrap().is_empty());
        let ev_raw: String = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT value_json FROM kv_settings WHERE key = 'checkrr.evidence.v1:mf-offline'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        let ev: serde_json::Value = serde_json::from_str(&ev_raw).unwrap();
        assert_eq!(ev["status_kind"], "unavailable_mount");
    }

    /// Build a small, valid, decodable deterministic RIFF/WAVE PCM (16-bit mono, 8 kHz) fixture.
    fn valid_pcm_wav_bytes(sample_count: usize, amplitude: i16) -> Vec<u8> {
        let data_len = u32::try_from(sample_count * 2).expect("wav data_len fits u32");
        let riff_size = 36u32 + data_len;
        let mut buf = Vec::with_capacity(44 + data_len as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
        buf.extend_from_slice(&1u16.to_le_bytes()); // audio format: PCM
        buf.extend_from_slice(&1u16.to_le_bytes()); // channels: 1
        buf.extend_from_slice(&8000u32.to_le_bytes()); // sample rate: 8000 Hz
        buf.extend_from_slice(&16000u32.to_le_bytes()); // byte rate: 8000 * 1 * 2
        buf.extend_from_slice(&2u16.to_le_bytes()); // block align: 1 * 2
        buf.extend_from_slice(&16u16.to_le_bytes()); // bits per sample: 16
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..sample_count {
            let sample = if (i % 8) < 4 { amplitude } else { -amplitude };
            buf.extend_from_slice(&sample.to_le_bytes());
        }
        buf
    }

    #[tokio::test]
    async fn changed_identity_is_distinct_from_corruption_and_suppresses_reacquisition() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let target = root.join("Control.Show.S01E01.wav");
        let original_bytes = valid_pcm_wav_bytes(64, 1000);
        std::fs::write(&target, original_bytes).unwrap();
        let meta = std::fs::metadata(&target).unwrap();
        let (dev, ino, size_bytes) = file_identity(&meta);

        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let item = sample_tv_item("tv-id", root.clone());
        db.upsert_catalog_item(&item).await.unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-id".to_string(),
            catalog_item_id: item.id.clone(),
            path: target.clone(),
            size_bytes,
            dev,
            ino,
            quality_label: "WEB-1080p".to_string(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();

        let engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            db.clone(),
            events,
        );

        let first = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert_eq!(first.report.healthy, 1);
        assert_eq!(first.report.corrupt, 0);

        let replacement = root.join("Control.Show.S01E01.wav.new");
        let new_bytes = valid_pcm_wav_bytes(96, 2000);
        std::fs::write(&replacement, new_bytes).unwrap();
        std::fs::rename(&replacement, &target).unwrap();

        let second = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert_eq!(second.report.scanned, 1);
        assert_eq!(second.report.healthy, 0);
        assert_eq!(second.report.corrupt, 0);
        assert!(!second.report.results[0].reacquire_recommended);
        assert!(second.report.results[0].detail.contains("identity changed"));

        assert!(db.list_postprocess_jobs(None).await.unwrap().is_empty());
        let ev_raw: String = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT value_json FROM kv_settings WHERE key = 'checkrr.evidence.v1:mf-id'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        let ev: serde_json::Value = serde_json::from_str(&ev_raw).unwrap();
        assert_eq!(ev["status_kind"], "identity_changed");
    }

    #[tokio::test]
    async fn same_inode_sha256_change_is_identity_changed_not_corruption() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let target = root.join("Control.Show.S01E02.wav");
        std::fs::write(&target, valid_pcm_wav_bytes(64, 1000)).unwrap();
        let meta = std::fs::metadata(&target).unwrap();
        let (dev, ino, size_bytes) = file_identity(&meta);

        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let item = sample_tv_item("tv-sha", root);
        db.upsert_catalog_item(&item).await.unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-sha".to_string(),
            catalog_item_id: item.id.clone(),
            path: target.clone(),
            size_bytes,
            dev,
            ino,
            quality_label: "WEB-1080p".to_string(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();

        let engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            db.clone(),
            events,
        );

        let first = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert_eq!(first.report.healthy, 1);
        assert_eq!(first.report.corrupt, 0);

        // In-place overwrite with same byte length preserves (dev, ino, size_bytes)
        // while changing SHA-256 digest.
        std::fs::write(&target, valid_pcm_wav_bytes(64, 2500)).unwrap();

        let second = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert_eq!(second.report.scanned, 1);
        assert_eq!(second.report.healthy, 0);
        assert_eq!(second.report.corrupt, 0);
        assert!(!second.report.results[0].reacquire_recommended);
        assert!(second.report.results[0].detail.contains("sha256 mismatch"));

        assert!(db.list_postprocess_jobs(None).await.unwrap().is_empty());
        let ev_raw: String = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT value_json FROM kv_settings WHERE key = 'checkrr.evidence.v1:mf-sha'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        let ev: serde_json::Value = serde_json::from_str(&ev_raw).unwrap();
        assert_eq!(ev["status_kind"], "identity_changed");
    }

    #[tokio::test]
    async fn verified_corruption_replay_triggers_bounded_reacquisition_once() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let target = root.join("Truncated.Episode.mkv");
        // Valid EBML header, but truncated relative to the recorded 1024-byte size.
        std::fs::write(
            &target,
            [0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
        )
        .unwrap();
        let meta = std::fs::metadata(&target).unwrap();
        let (dev, ino, _) = file_identity(&meta);

        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let item = sample_tv_item("tv-corrupt", root);
        db.upsert_catalog_item(&item).await.unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-corrupt".to_string(),
            catalog_item_id: item.id.clone(),
            path: target,
            size_bytes: 1024,
            dev,
            ino,
            quality_label: "WEB-1080p".to_string(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();

        let engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            db.clone(),
            events,
        );

        // First scan: detects truncation/corruption, awaits second confirmation probe.
        let scan1 = engine.scan_detailed(None, None, None, false).await.unwrap();
        assert_eq!(scan1.report.corrupt, 1);
        assert!(!scan1.report.results[0].reacquire_recommended);

        // Second scan (replay): confirms persistent corruption and dispatches once.
        let scan2 = engine.scan_detailed(None, None, None, false).await.unwrap();
        assert_eq!(scan2.report.corrupt, 1);
        assert!(scan2.report.results[0].reacquire_recommended);

        assert!(db.list_postprocess_jobs(None).await.unwrap().is_empty());
        let ev_after_2: serde_json::Value = serde_json::from_str(
            &db.with_conn(|conn| {
                conn.query_row(
                    "SELECT value_json FROM kv_settings WHERE key = 'checkrr.evidence.v1:mf-corrupt'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(ev_after_2["status_kind"], "corrupt");
        assert_eq!(
            ev_after_2
                .get("confirmed_persistent")
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            ev_after_2
                .get("reacquire_attempts")
                .and_then(|v| v.as_u64()),
            Some(1)
        );
        // Never prematurely mark reacquire_dispatched before claim_replacement_search runs.
        assert_eq!(
            ev_after_2
                .get("reacquire_dispatched")
                .and_then(|v| v.as_bool()),
            Some(false)
        );

        // Third scan (subsequent replay): bounded retry does not re-dispatch.
        let scan3 = engine.scan_detailed(None, None, None, false).await.unwrap();
        assert_eq!(scan3.report.corrupt, 1);
        assert!(!scan3.report.results[0].reacquire_recommended);

        let ev_after_3: serde_json::Value = serde_json::from_str(
            &db.with_conn(|conn| {
                conn.query_row(
                    "SELECT value_json FROM kv_settings WHERE key = 'checkrr.evidence.v1:mf-corrupt'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            ev_after_3
                .get("reacquire_attempts")
                .and_then(|v| v.as_u64()),
            Some(1)
        );
    }

    async fn setup_corrupt_media_file(
        db: &Database,
        root: &Path,
        item_id: &str,
        file_id: &str,
        filename: &str,
        bytes: &[u8],
    ) -> PathBuf {
        let target = root.join(filename);
        std::fs::write(&target, bytes).unwrap();
        let meta = std::fs::metadata(&target).unwrap();
        let (dev, ino, _) = file_identity(&meta);

        let item = sample_tv_item(item_id, root.to_path_buf());
        db.upsert_catalog_item(&item).await.unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: file_id.to_string(),
            catalog_item_id: item.id,
            path: target.clone(),
            size_bytes: 1024,
            dev,
            ino,
            quality_label: "WEB-1080p".to_string(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();
        target
    }

    #[tokio::test]
    async fn claim_replacement_search_succeeds_after_repeated_detailed_corruption_and_blocks_duplicate_and_reopen(
    ) {
        let dir = tempdir().unwrap();
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let db_path = dir.path().join("checkrr-claim.db");

        let db = Database::open(&db_path).unwrap();
        let events = EventBus::default();
        let _target = setup_corrupt_media_file(
            &db,
            &root,
            "tv-claim-ok",
            "mf-claim-ok",
            "Claim.Success.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
        )
        .await;

        let engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            db.clone(),
            events.clone(),
        );

        // First detailed probe: only 1 confirmation, must not claim yet.
        let scan1 = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert_eq!(scan1.report.corrupt, 1);
        assert_eq!(
            engine
                .claim_replacement_search("mf-claim-ok")
                .await
                .unwrap(),
            None
        );

        // Second detailed probe with SHA-256: repeated confirmed corruption -> claim succeeds.
        let scan2 = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert_eq!(scan2.report.corrupt, 1);
        assert!(scan2.report.results[0].reacquire_recommended);
        assert_eq!(
            engine
                .claim_replacement_search("mf-claim-ok")
                .await
                .unwrap(),
            Some("tv-claim-ok".to_string())
        );

        // Duplicate claim for the same revision must return None.
        assert_eq!(
            engine
                .claim_replacement_search("mf-claim-ok")
                .await
                .unwrap(),
            None
        );

        // Reopen database from disk (simulating restart): claim remains durable.
        drop(engine);
        drop(db);
        let reopened_db = Database::open(&db_path).unwrap();
        let reopened_engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            reopened_db.clone(),
            events.clone(),
        );
        assert_eq!(
            reopened_engine
                .claim_replacement_search("mf-claim-ok")
                .await
                .unwrap(),
            None
        );

        // Concurrent claim attempts on a newly confirmed file: exactly one wins.
        let _target2 = setup_corrupt_media_file(
            &reopened_db,
            &root,
            "tv-claim-race",
            "mf-claim-race",
            "Claim.Race.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60],
        )
        .await;
        let _ = reopened_engine
            .scan_detailed(None, None, None, true)
            .await
            .unwrap();
        let _ = reopened_engine
            .scan_detailed(None, None, None, true)
            .await
            .unwrap();
        let (c1, c2) = tokio::join!(
            reopened_engine.claim_replacement_search("mf-claim-race"),
            reopened_engine.claim_replacement_search("mf-claim-race"),
        );
        let winners = [c1.unwrap(), c2.unwrap()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(winners, vec!["tv-claim-race".to_string()]);
    }

    #[tokio::test]
    async fn claim_replacement_search_returns_none_when_disabled_or_missing_evidence() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();

        let _target = setup_corrupt_media_file(
            &db,
            &root,
            "tv-disabled",
            "mf-disabled",
            "Disabled.Or.Missing.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
        )
        .await;

        let disabled_engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: false,
            },
            db.clone(),
            events.clone(),
        );
        let _ = disabled_engine
            .scan_detailed(None, None, None, true)
            .await
            .unwrap();
        let _ = disabled_engine
            .scan_detailed(None, None, None, true)
            .await
            .unwrap();
        assert_eq!(
            disabled_engine
                .claim_replacement_search("mf-disabled")
                .await
                .unwrap(),
            None
        );

        let enabled_engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            db.clone(),
            events,
        );
        // Unknown media_file_id -> None.
        assert_eq!(
            enabled_engine
                .claim_replacement_search("mf-unknown")
                .await
                .unwrap(),
            None
        );

        // Detailed probe without SHA-256 -> None.
        let _target_no_sha = setup_corrupt_media_file(
            &db,
            &root,
            "tv-nosha",
            "mf-nosha",
            "NoSha.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x09, 0x08, 0x07, 0x06, 0x05, 0x04],
        )
        .await;
        let _ = enabled_engine
            .scan_detailed(None, None, None, false)
            .await
            .unwrap();
        let _ = enabled_engine
            .scan_detailed(None, None, None, false)
            .await
            .unwrap();
        assert_eq!(
            enabled_engine
                .claim_replacement_search("mf-nosha")
                .await
                .unwrap(),
            None
        );

        // Non-detailed scan_bounded -> None.
        let _target_bounded = setup_corrupt_media_file(
            &db,
            &root,
            "tv-bounded",
            "mf-bounded",
            "BoundedOnly.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16],
        )
        .await;
        let _ = enabled_engine.scan_bounded(None, None).await.unwrap();
        let _ = enabled_engine.scan_bounded(None, None).await.unwrap();
        assert_eq!(
            enabled_engine
                .claim_replacement_search("mf-bounded")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn claim_replacement_search_returns_none_for_changed_bytes_or_replaced_inode_or_symlink()
    {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            db.clone(),
            events,
        );

        // 1) In-place byte change (same inode + size, different SHA-256).
        let target_bytes = setup_corrupt_media_file(
            &db,
            &root,
            "tv-bytes",
            "mf-bytes",
            "Changed.Bytes.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
        )
        .await;
        let _ = engine.scan_detailed(None, None, None, true).await.unwrap();
        let _ = engine.scan_detailed(None, None, None, true).await.unwrap();
        std::fs::write(
            &target_bytes,
            [0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05, 0xFF],
        )
        .unwrap();
        assert_eq!(
            engine.claim_replacement_search("mf-bytes").await.unwrap(),
            None
        );

        // 2) Replaced inode via atomic rename.
        let target_inode = setup_corrupt_media_file(
            &db,
            &root,
            "tv-inode",
            "mf-inode",
            "Replaced.Inode.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26],
        )
        .await;
        let _ = engine.scan_detailed(None, None, None, true).await.unwrap();
        let _ = engine.scan_detailed(None, None, None, true).await.unwrap();
        let replacement = root.join("Replaced.Inode.mkv.new");
        std::fs::write(
            &replacement,
            [0x1A, 0x45, 0xDF, 0xA3, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26],
        )
        .unwrap();
        std::fs::rename(&replacement, &target_inode).unwrap();
        assert_eq!(
            engine.claim_replacement_search("mf-inode").await.unwrap(),
            None
        );

        // 3) Symlink source must be rejected.
        #[cfg(unix)]
        {
            let target_sym = setup_corrupt_media_file(
                &db,
                &root,
                "tv-sym",
                "mf-sym",
                "Symlinked.Source.mkv",
                &[0x1A, 0x45, 0xDF, 0xA3, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36],
            )
            .await;
            let _ = engine.scan_detailed(None, None, None, true).await.unwrap();
            let _ = engine.scan_detailed(None, None, None, true).await.unwrap();
            let real_backing = root.join("real_backing.mkv");
            std::fs::write(
                &real_backing,
                [0x1A, 0x45, 0xDF, 0xA3, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36],
            )
            .unwrap();
            std::fs::remove_file(&target_sym).unwrap();
            std::os::unix::fs::symlink(&real_backing, &target_sym).unwrap();
            assert_eq!(
                engine.claim_replacement_search("mf-sym").await.unwrap(),
                None
            );
        }
    }

    const MATROSKA: &[u8] = include_bytes!("../../../monarr-probe/tests/fixtures/audio-blocks.mka");

    #[tokio::test]
    async fn native_conversion_integrity_only_trusts_conclusive_damage() {
        let dir = tempdir().unwrap();
        let absent = dir.path().join("no-helper");
        let wave = valid_pcm_wav_bytes(256, 200);
        let mp4 = include_bytes!("../../../monarr-probe/tests/fixtures/gray-silence.mp4");
        let mut open_ended = mp4[..512].to_vec();
        assert_eq!(&open_ended[32..36], b"mdat");
        open_ended[28..32].fill(0);
        let mut live = MATROSKA.to_vec();
        // Keep a valid EBML document and change the finite Segment size to unknown.
        // Streaming Matroska may legally use an unknown size.
        assert_eq!(&live[40..45], &[0x18, 0x53, 0x80, 0x67, 1]);
        live[45..52].fill(0xff);
        for (ext, bytes, expected) in [
            ("mkv", b"not an EBML file".as_slice(), Some(EBML_MISMATCH)),
            ("mkv", &MATROSKA[..MATROSKA.len() / 2], Some(EBML_TRUNCATED)),
            ("mkv", live.as_slice(), None),
            ("wav", &wave[..128], Some(WAV_TRUNCATED)),
            ("mp4", &mp4[..512], Some(MP4_TRUNCATED)),
            ("mp4", open_ended.as_slice(), None),
        ] {
            let target = dir.path().join("recording").with_extension(ext);
            std::fs::write(&target, bytes).unwrap();
            let result =
                probe_container_with_tools(&target, Some(&absent), Some(&absent), true, None)
                    .await
                    .unwrap();
            assert!(!result.healthy);
            assert_eq!(result.inconclusive, expected.is_none(), "{}", result.detail);
            if let Some(reason) = expected {
                assert_eq!(result.detail, reason);
            }
            assert_eq!(
                is_reliable_detailed_probe_fields(
                    Some(&result.probe_method),
                    &result.detail,
                    result.sha256.as_deref()
                ),
                expected.is_some()
            );
            assert!(!is_reliable_detailed_probe_fields(
                Some(&result.probe_method),
                &result.detail,
                None
            ));
        }
        let size = MATROSKA.len() as u64;
        assert!(!monarr_probe::matroska_declared_truncation(
            &MATROSKA[..12],
            size
        ));
        assert!(!monarr_probe::matroska_declared_truncation(MATROSKA, size));
        assert!(!monarr_probe::matroska_declared_truncation(
            &live[..128],
            128
        ));
    }

    #[test]
    fn legacy_cli_errors_and_transient_failures_are_untrusted() {
        let hash = "a".repeat(64);
        let reliable =
            |detail: &str| is_reliable_detailed_probe_fields(Some("ffprobe"), detail, Some(&hash));
        for failure in [
            "ffprobe failed (exit Some(1)): Unrecognized option '-protocol_whitelist'",
            "ffprobe failed (exit Some(2)): usage: ffprobe [OPTIONS] INPUT_FILE",
            "ffprobe failed (exit None):",
            "ffprobe failed (exit Some(1)): unexpected wrapper failure",
            "ffprobe failed (exit Some(1)):",
            "ffprobe failed (exit Some(0)): Invalid data found when processing input",
        ] {
            assert!(!reliable(failure));
        }
        assert!(reliable(
            "ffprobe failed (exit Some(1)): Invalid data found when processing input"
        ));
    }

    #[tokio::test]
    async fn realistic_scan_sequence_preserves_claim_eligibility_after_cheap_scan_byte_change_and_skipped_gate(
    ) {
        let dir = tempdir().unwrap();
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();

        let target = setup_corrupt_media_file(
            &db,
            &root,
            "tv-seq",
            "mf-seq",
            "Realistic.Sequence.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
        )
        .await;

        let engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            db.clone(),
            events,
        );

        // 1) Cheap check before detailed: detects corruption, no reliable sha256 yet.
        let cheap1 = engine.scan_bounded(None, None).await.unwrap();
        assert_eq!(cheap1.corrupt, 1);
        assert!(!cheap1.results[0].reacquire_recommended);
        assert!(!engine
            .is_replacement_search_eligible("mf-seq")
            .await
            .unwrap());

        // 2) First detailed probe: heuristic recommendation fires once, but claim
        //    eligibility is still delayed until a second matching reliable probe.
        let det1 = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert_eq!(det1.report.corrupt, 1);
        assert!(det1.report.results[0].reacquire_recommended);
        assert!(!engine
            .is_replacement_search_eligible("mf-seq")
            .await
            .unwrap());
        assert_eq!(
            engine.claim_replacement_search("mf-seq").await.unwrap(),
            None
        );

        // 3) In-place byte change (same inode/size, different SHA-256) resets state.
        std::fs::write(
            &target,
            [0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05, 0xFF],
        )
        .unwrap();
        let changed = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert_eq!(changed.report.corrupt, 0);
        assert!(!changed.report.results[0].reacquire_recommended);
        assert!(!engine
            .is_replacement_search_eligible("mf-seq")
            .await
            .unwrap());

        // 4) First detailed probe on new revision: not yet persistent/eligible.
        let rev_det1 = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert_eq!(rev_det1.report.corrupt, 1);
        assert!(!rev_det1.report.results[0].reacquire_recommended);
        assert!(!engine
            .is_replacement_search_eligible("mf-seq")
            .await
            .unwrap());

        // 5) Second detailed probe on new revision: eligible, but gate is skipped
        //    for this cycle without calling claim_replacement_search.
        let rev_det2 = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert_eq!(rev_det2.report.corrupt, 1);
        assert!(rev_det2.report.results[0].reacquire_recommended);
        assert!(engine
            .is_replacement_search_eligible("mf-seq")
            .await
            .unwrap());

        // 6) Third detailed probe on same matching revision: heuristic
        //    reacquire_recommended remains false (one-time), yet explicit durable
        //    claim eligibility stays true and claims exactly once.
        let rev_det3 = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert_eq!(rev_det3.report.corrupt, 1);
        assert!(!rev_det3.report.results[0].reacquire_recommended);
        assert!(engine
            .is_replacement_search_eligible("mf-seq")
            .await
            .unwrap());
        assert_eq!(
            engine.claim_replacement_search("mf-seq").await.unwrap(),
            Some("tv-seq".to_string())
        );
        assert!(!engine
            .is_replacement_search_eligible("mf-seq")
            .await
            .unwrap());
        assert_eq!(
            engine.claim_replacement_search("mf-seq").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn revoked_padded_restricted_kind_blocks_cached_evidence_and_replacement_claim() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();

        let _target = setup_corrupt_media_file(
            &db,
            &root,
            "tv-revoked",
            "mf-revoked",
            "Revoked.Kind.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
        )
        .await;

        let engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            db.clone(),
            events,
        );

        let _ = engine.scan_detailed(None, None, None, true).await.unwrap();
        let _ = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert!(engine
            .is_replacement_search_eligible("mf-revoked")
            .await
            .unwrap());

        // Reclassify the catalog record to a padded restricted kind without
        // cleaning up existing postprocess_jobs evidence or mutating media_files.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = '  adult  ' WHERE id = ?1",
                params!["tv-revoked"],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let direct_lookup = db
            .with_conn(|conn| load_media_and_evidence(conn, "mf-revoked"))
            .await
            .unwrap();
        assert!(direct_lookup.is_none());

        assert!(!engine
            .is_replacement_search_eligible("mf-revoked")
            .await
            .unwrap());
        assert_eq!(
            engine.claim_replacement_search("mf-revoked").await.unwrap(),
            None
        );

        let bounded = engine.scan_bounded(None, None).await.unwrap();
        assert_eq!(bounded.scanned, 0);
        assert!(bounded.results.is_empty());

        let detailed = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert_eq!(detailed.report.scanned, 0);
        assert!(detailed.entries.is_empty());

        let (claim_count, job_count, ev_status, mf_superseded): (i64, i64, String, i64) = db
            .with_conn(|conn| {
                let claims: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM kv_settings WHERE key LIKE 'checkrr.replacement_claim.v1:mf-revoked:%'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let jobs: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM postprocess_jobs WHERE id = 'checkrr:mf-revoked'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let ev_raw: String = conn
                    .query_row(
                        "SELECT value_json FROM kv_settings WHERE key = 'checkrr.evidence.v1:mf-revoked'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let ev_val: serde_json::Value = serde_json::from_str(&ev_raw).unwrap_or_default();
                let status = ev_val["status_kind"].as_str().unwrap_or("").to_string();
                let superseded: i64 = conn
                    .query_row(
                        "SELECT superseded FROM media_files WHERE id = 'mf-revoked'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((claims, jobs, status, superseded))
            })
            .await
            .unwrap();
        assert_eq!(claim_count, 0);
        assert_eq!(job_count, 0);
        assert_eq!(ev_status, "corrupt");
        assert_eq!(mf_superseded, 0);
    }

    #[tokio::test]
    async fn native_conversion_integrity_claimed_truncated_segment_preserves_status() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let absent = dir.path().join("absent");

        let db_path = dir.path().join("claimed-checkrr.db");
        let db = Database::open(&db_path).unwrap();
        let events = EventBus::default();
        let target = setup_corrupt_media_file(
            &db,
            &root,
            "tv-trunc-hdr",
            "mf-trunc-hdr",
            "ValidHeader.TruncatedPayload.mkv",
            &MATROSKA[..MATROSKA.len() / 2],
        )
        .await;
        // Align DB size_bytes with disk size so the declared Segment size is the sole truncation evidence.
        let disk_len = std::fs::metadata(&target).unwrap().len() as i64;
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_files SET size_bytes = ?1 WHERE id = 'mf-trunc-hdr'",
                params![disk_len],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let now = Utc::now();
        let claimed_job = PostprocessJobV2Row {
            id: "checkrr:mf-trunc-hdr".into(),
            module_id: "integrity".into(),
            catalog_item_id: Some("tv-trunc-hdr".into()),
            media_file_id: Some("mf-trunc-hdr".into()),
            job_kind: "integrity_check".into(),
            status: "running".into(),
            priority: 50,
            attempts: 1,
            max_attempts: 5,
            next_run_at: now,
            started_at: Some(now),
            finished_at: None,
            lease_owner: Some("boot#claim-1".into()),
            lease_expires_at: Some(now + chrono::Duration::seconds(60)),
            last_error: None,
            inode_lock_checked: true,
            dry_run: false,
            detail_json: serde_json::json!({ "include_sha256": true }),
            result_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.insert_postprocess_job_v2(&claimed_job).await.unwrap();

        let engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            db.clone(),
            events.clone(),
        );

        // First probe: detects the bounded Segment overrun, confirmation_count=1, NOT yet eligible.
        let out1 = engine
            .execute_claimed_postprocess_job_with_tools(
                &claimed_job,
                Some(&absent),
                Some(&absent),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out1["status"], "corrupt");
        assert_eq!(out1["healthy"], false);
        assert_eq!(out1["confirmation_count"], 1);
        assert_eq!(out1["replacement_search_eligible"], false);
        assert_eq!(out1["probe"]["probe_method"], "native_header");
        assert_eq!(out1["probe"]["detail"], EBML_TRUNCATED);
        assert_eq!(
            engine
                .claim_replacement_search("mf-trunc-hdr")
                .await
                .unwrap(),
            None
        );
        // Must NOT overwrite postprocess_jobs.status with non-canonical 'corrupt'.
        let job_status: String = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT status FROM postprocess_jobs WHERE id = 'checkrr:mf-trunc-hdr'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(job_status, "running");

        // Second probe: confirms persistent corruption, becomes eligible, claims once across reopen.
        let out2 = engine
            .execute_claimed_postprocess_job_with_tools(
                &claimed_job,
                Some(&absent),
                Some(&absent),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out2["status"], "corrupt");
        assert_eq!(out2["confirmation_count"], 2);
        assert_eq!(out2["sha256_confirmation_count"], 2);
        assert_eq!(out2["confirmed_persistent"], true);
        assert_eq!(out2["replacement_search_eligible"], true);

        assert_eq!(
            engine
                .claim_replacement_search("mf-trunc-hdr")
                .await
                .unwrap(),
            Some("tv-trunc-hdr".to_string())
        );

        drop(engine);
        drop(db);
        let reopened_db = Database::open(&db_path).unwrap();
        let reopened_engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            reopened_db,
            events,
        );
        assert_eq!(
            reopened_engine
                .claim_replacement_search("mf-trunc-hdr")
                .await
                .unwrap(),
            None
        );

        // Missing mount via claimed execution triggers zero replacement claims.
        let offline_root = dir.path().join("library-offline");
        std::fs::rename(&root, &offline_root).unwrap();
        let out_missing = reopened_engine
            .execute_claimed_postprocess_job_with_tools(
                &claimed_job,
                Some(&absent),
                Some(&absent),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out_missing["status"], "unavailable_mount");
        assert_eq!(out_missing["replacement_search_eligible"], false);
        assert_eq!(
            reopened_engine
                .claim_replacement_search("mf-trunc-hdr")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn as16_checkrr_rejects_caller_controlled_tool_paths_in_detail_json() {
        let db = Database::open_in_memory().unwrap();
        let engine = IntegrityEngine::new(IntegrityModuleConfig::default(), db, EventBus::new(8));
        for key in ["ffprobe_bin", "ffmpeg_bin"] {
            let job = PostprocessJobV2Row {
                id: format!("job-{key}"),
                module_id: "integrity".into(),
                job_kind: "integrity_check".into(),
                catalog_item_id: None,
                media_file_id: None,
                status: "running".into(),
                priority: 1,
                attempts: 1,
                max_attempts: 1,
                next_run_at: Utc::now(),
                started_at: None,
                finished_at: None,
                lease_owner: None,
                lease_expires_at: None,
                last_error: None,
                inode_lock_checked: false,
                dry_run: true,
                detail_json: serde_json::json!({ key: "/tmp/evil.sh" }),
                result_json: serde_json::json!({}),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };
            let err = engine
                .execute_claimed_postprocess_job(&job, &CancellationToken::new())
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for {key}, got {err}"
            );
        }
    }

    async fn read_ev_json(db: &Database, mf_id: &str) -> Option<serde_json::Value> {
        let key = evidence_key_for(mf_id);
        let raw: Option<String> = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        raw.map(|s| serde_json::from_str(&s).unwrap())
    }

    #[tokio::test]
    async fn as19_live_update_cfg_disables_reacquisition_without_rebuild() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let db = Database::open_in_memory().unwrap();
        let _target = setup_corrupt_media_file(
            &db,
            &root,
            "tv-livecfg",
            "mf-livecfg",
            "LiveCfg.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
        )
        .await;
        let engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            db.clone(),
            EventBus::default(),
        );
        let _ = engine.scan_detailed(None, None, None, true).await.unwrap();
        let _ = engine.scan_detailed(None, None, None, true).await.unwrap();
        assert!(engine
            .is_replacement_search_eligible("mf-livecfg")
            .await
            .unwrap());

        engine.update_cfg(IntegrityModuleConfig {
            scan_interval_secs: 86400,
            trigger_reacquire_on_corrupt: false,
        });
        assert!(!engine
            .is_replacement_search_eligible("mf-livecfg")
            .await
            .unwrap());
        assert_eq!(
            engine.claim_replacement_search("mf-livecfg").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn as87_header_scan_preserves_detailed_sha256_confirmation_and_no_postprocess_jobs() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let db = Database::open_in_memory().unwrap();
        let _target = setup_corrupt_media_file(
            &db,
            &root,
            "tv-as87",
            "mf-as87",
            "As87.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
        )
        .await;
        let engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            db.clone(),
            EventBus::default(),
        );

        let _ = engine.scan_detailed(None, None, None, true).await.unwrap();
        let mid = read_ev_json(&db, "mf-as87").await.unwrap();
        assert_eq!(mid["sha256_confirmation_count"], 1);
        assert_eq!(mid["probe_method"], "native_header");

        let _ = engine.scan_all().await.unwrap();
        let after_header = read_ev_json(&db, "mf-as87").await.unwrap();
        assert_eq!(after_header["sha256_confirmation_count"], 1);
        assert_eq!(after_header["probe_method"], "native_header");

        let _ = engine.scan_detailed(None, None, None, true).await.unwrap();
        let after_second = read_ev_json(&db, "mf-as87").await.unwrap();
        assert_eq!(after_second["sha256_confirmation_count"], 2);
        assert!(engine
            .is_replacement_search_eligible("mf-as87")
            .await
            .unwrap());
        assert!(db.list_postprocess_jobs(None).await.unwrap().is_empty());

        // Claiming replacement search flips reacquire_dispatched to true durably.
        assert_eq!(
            engine.claim_replacement_search("mf-as87").await.unwrap(),
            Some("tv-as87".to_string())
        );
        let after_claim = read_ev_json(&db, "mf-as87").await.unwrap();
        assert_eq!(after_claim["reacquire_dispatched"], true);
    }

    #[tokio::test]
    async fn as88_dry_run_skips_kv_writes_and_expired_lease_fails_with_lost_claim() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let db = Database::open_in_memory().unwrap();
        let _target = setup_corrupt_media_file(
            &db,
            &root,
            "tv-as88",
            "mf-as88",
            "As88.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
        )
        .await;
        let engine = IntegrityEngine::new(
            IntegrityModuleConfig {
                scan_interval_secs: 86400,
                trigger_reacquire_on_corrupt: true,
            },
            db.clone(),
            EventBus::default(),
        );
        let now = Utc::now();
        let dry_job = PostprocessJobV2Row {
            id: "job-as88-dry".into(),
            module_id: "integrity".into(),
            catalog_item_id: Some("tv-as88".into()),
            media_file_id: Some("mf-as88".into()),
            job_kind: "integrity_check".into(),
            status: "running".into(),
            priority: 1,
            attempts: 1,
            max_attempts: 1,
            next_run_at: now,
            started_at: Some(now),
            finished_at: None,
            lease_owner: Some("owner-1".into()),
            lease_expires_at: Some(now + chrono::Duration::seconds(60)),
            last_error: None,
            inode_lock_checked: true,
            dry_run: true,
            detail_json: serde_json::json!({ "include_sha256": true }),
            result_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.insert_postprocess_job_v2(&dry_job).await.unwrap();
        let out = engine
            .execute_claimed_postprocess_job_with_tools(
                &dry_job,
                None,
                None,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out["dry_run"], true);
        assert!(read_ev_json(&db, "mf-as88").await.is_none());

        // Expired lease must reject with "lost its claim" and make zero KV writes.
        let mut expired_job = dry_job;
        expired_job.id = "job-as88-exp".into();
        expired_job.dry_run = false;
        expired_job.lease_expires_at = Some(now - chrono::Duration::seconds(5));
        db.insert_postprocess_job_v2(&expired_job).await.unwrap();
        let err = engine
            .execute_claimed_postprocess_job_with_tools(
                &expired_job,
                None,
                None,
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("lost its claim"),
            "unexpected error: {err}"
        );
        assert!(read_ev_json(&db, "mf-as88").await.is_none());
    }

    #[tokio::test]
    async fn as89_progress_overwrites_out_time_bounded_scan_rotates_and_timeout_is_inconclusive() {
        let parsed = parse_ffmpeg_progress_text(
            "out_time=00:00:00.040000\nout_time_us=N/A\nout_time=00:00:10.000000\nprogress=end\n",
        );
        assert_eq!(parsed.out_time_secs, Some(10.0));
        assert!(parsed.ended);

        // Bounded scan must rotate least-recently-scanned files instead of starving tail files.
        let dir = tempdir().unwrap();
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let db = Database::open_in_memory().unwrap();
        let _a = setup_corrupt_media_file(
            &db,
            &root,
            "tv-rot-a",
            "mf-a",
            "A.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
        )
        .await;
        let _b = setup_corrupt_media_file(
            &db,
            &root,
            "tv-rot-b",
            "mf-b",
            "B.mkv",
            &[0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
        )
        .await;
        let engine = IntegrityEngine::new(
            IntegrityModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let r1 = engine.scan_bounded(Some(1), None).await.unwrap();
        let r2 = engine.scan_bounded(Some(1), None).await.unwrap();
        assert_ne!(r1.results[0].media_file_id, r2.results[0].media_file_id);

        // Decode timeout must classify as Inconclusive, never Corrupt.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bin_dir = dir.path().join("bin");
            std::fs::create_dir_all(&bin_dir).unwrap();
            let slow_ffmpeg = bin_dir.join("slow-ffmpeg");
            std::fs::write(&slow_ffmpeg, "#!/bin/sh\nsleep 5\n").unwrap();
            std::fs::set_permissions(&slow_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
            let outcome = verify_ffmpeg_decode_with_timeout(
                &slow_ffmpeg,
                &_a,
                Some(10.0),
                Duration::from_millis(100),
                None,
            )
            .await
            .unwrap();
            assert!(matches!(outcome, DecodeOutcome::Inconclusive(_)));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn as120_in_place_bitrot_and_symlink_open_rejected() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let symlink_path = root.join("sym.mkv");
        let real_path = root.join("real.mkv");
        std::fs::write(&real_path, valid_pcm_wav_bytes(64, 1000)).unwrap();
        std::os::unix::fs::symlink(&real_path, &symlink_path).unwrap();
        assert!(open_regular_file_nofollow(&symlink_path).is_err());

        // Healthy WAV whose bytes are corrupted in-place (same inode/size, different SHA-256)
        // must be classified Corrupt rather than masked as IdentityChanged.
        let absent = dir.path().join("absent");
        let target = root.join("Bitrot.wav");
        let good = valid_pcm_wav_bytes(64, 1000);
        let len = good.len();
        std::fs::write(&target, &good).unwrap();
        let meta = std::fs::metadata(&target).unwrap();
        let (dev, ino, size_bytes) = file_identity(&meta);

        let db = Database::open_in_memory().unwrap();
        let item = sample_tv_item("tv-bitrot", root);
        db.upsert_catalog_item(&item).await.unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-bitrot".into(),
            catalog_item_id: item.id,
            path: target.clone(),
            size_bytes,
            dev,
            ino,
            quality_label: "WEB-1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();
        let engine = IntegrityEngine::new(
            IntegrityModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let s1 = engine
            .scan_detailed(None, None, Some(&absent), true)
            .await
            .unwrap();
        assert_eq!(s1.report.healthy, 1);

        // Overwrite in place keeping identical length + inode, corrupting container header.
        let mut corrupt = vec![0xDEu8; len];
        corrupt[0..4].copy_from_slice(b"BAD!");
        std::fs::write(&target, &corrupt).unwrap();
        let s2 = engine
            .scan_detailed(None, None, Some(&absent), true)
            .await
            .unwrap();
        assert_eq!(s2.report.corrupt, 1);
    }
}
