pub mod captions;
use crate::providers::{
    add_to_subtitle_blacklist, compute_opensubtitles_moviehash, delete_subtitle_track_tx,
    evaluate_profile_for_file, get_subtitle_track, insert_subtitle_history_row,
    list_subtitle_blacklist_for_file, list_subtitle_tracks_for_file,
    record_subtitle_provider_failure, record_track_sync_result_tx,
    resolve_effective_profile_for_item, search_providers_parallel_with_status,
    upsert_subtitle_track_tx, EmbeddedTrackExtractor, ProviderError, SubtitleBlacklistRow,
    SubtitleCandidate, SubtitleHistoryRow, SubtitleProvider, SubtitleSearchQuery, SubtitleTrackRow,
};
use crate::subtitle_module::{dedupe_wanted_slots, merge_sidecar_rows, subtitle_file_revision};
use crate::subtitles::{
    canonical_sidecar_filename, clean_ocr_errors, decode_subtitle_bytes_to_utf8,
    discover_all_sidecars, file_mediainfo_fingerprint, normalize_lang_code, parse_sidecar_filename,
    probe_embedded_tracks_cached, probe_embedded_tracks_for_search, read_subtitle_bytes_bounded,
    retime_srt_fps, shift_srt_timestamps, strip_sdh_hi_tags, validate_sidecar_target_path,
    validate_subtitle_content, write_sidecar_checked, SidecarSubtitleFormat, MAX_SUBTITLE_BYTES,
};
use crate::sync_tracks::Selection;
use crate::worker::{
    compute_job_stagger_secs, JobContext, JobOutcome, PostProcessJobHandler, PostProcessJobRecord,
};
use async_trait::async_trait;
use chrono::Utc;
use encoding_rs::{Encoding, UTF_16LE, UTF_8};
use monarr_core::config::SubtitlesModuleConfig;
use monarr_core::{MediaKind, MonarrError, PostProcessJobKind, Result};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::Database;
use monarr_kernel::{AdmissionKind, ContainerMemoryBudget, SharedAdmissionController};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

pub(crate) fn sanitized_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    crate::subprocess::sanitized_command(program)
}

fn sync_temp_file(sidecar_path: &Path) -> Result<tempfile::NamedTempFile> {
    let parent = sidecar_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| MonarrError::Parse("sidecar path missing parent directory".into()))?;
    Ok(tempfile::Builder::new()
        .prefix(".monarr-sync-")
        .suffix(".tmp.srt")
        .tempfile_in(parent)?)
}

const SUBTITLE_PUBLICATION_KEY_PREFIX: &str = "publication.subtitle.v1.";

fn canonical_publication_path(dest: &Path) -> PathBuf {
    let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return dest.to_path_buf();
    };
    let Some(file_name) = dest.file_name() else {
        return dest.to_path_buf();
    };
    match std::fs::canonicalize(parent) {
        Ok(canon_parent) => canon_parent.join(file_name),
        Err(_) => dest.to_path_buf(),
    }
}

fn subtitle_publication_key(dest: &Path) -> String {
    let canon = canonical_publication_path(dest);
    format!(
        "{SUBTITLE_PUBLICATION_KEY_PREFIX}{}",
        canon.to_string_lossy()
    )
}

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (slot, block) in w[..16].iter_mut().zip(chunk.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*block);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(out, "{word:08x}");
    }
    out
}

#[derive(Debug, Clone)]
struct SidecarInstallTarget {
    media_file_id: String,
    catalog_item_id: String,
    track_id: Option<String>,
}

#[derive(Debug, Clone)]
struct TrackInstallGuard {
    track_id: String,
    media_file_id: String,
    catalog_item_id: String,
    expected_path: String,
    expected_updated_at: chrono::DateTime<Utc>,
}

fn verify_track_install_guard_tx(
    tx: &monarr_db::rusqlite::Transaction<'_>,
    guard: &TrackInstallGuard,
) -> Result<()> {
    let row_updated_at: Option<String> = tx
        .query_row(
            "SELECT updated_at FROM subtitle_tracks
             WHERE id = ?1 AND media_file_id = ?2 AND catalog_item_id = ?3 AND path = ?4",
            params![
                &guard.track_id,
                &guard.media_file_id,
                &guard.catalog_item_id,
                &guard.expected_path
            ],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let Some(raw_updated_at) = row_updated_at else {
        return Err(MonarrError::Policy(
            "subtitle track changed or missing before install".into(),
        ));
    };
    let parsed = chrono::DateTime::parse_from_rfc3339(&raw_updated_at)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|_| MonarrError::Policy("subtitle track has invalid updated_at".into()))?;
    if parsed != guard.expected_updated_at {
        return Err(MonarrError::Policy(
            "subtitle track updated_at changed before install".into(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SyncPublicationRecord {
    outcome: SyncOutcome,
    expected_track_updated_at: String,
    expected_input_sha256: String,
    installed_sha256: String,
    installed_size_bytes: i64,
    #[serde(default)]
    recorded: bool,
}

fn file_mtime_ns(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(mtime.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SubtitlePublicationReceipt {
    job_id: String,
    owner: String,
    media_file_id: String,
    catalog_item_id: String,
    video_path: String,
    video_revision: String,
    dest_path: String,
    track_id: Option<String>,
    state: String,
    old_existed: bool,
    old_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    old_mtime_ns: Option<String>,
    old_sha256: Option<String>,
    backup_path: Option<String>,
    backup_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backup_mtime_ns: Option<String>,
    staged_path: String,
    staged_revision: String,
    staged_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dest_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sync_record: Option<SyncPublicationRecord>,
    hold_reason: Option<String>,
    updated_at: String,
}

#[derive(Debug, Clone)]
struct StagedSidecarReplacement {
    create_only: bool,
    dest: PathBuf,
    video: PathBuf,
    receipt: SubtitlePublicationReceipt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RecoveryVerdict {
    None,
    ActiveOwner,
    RecoveredOriginal,
    RestoredOriginal,
    PreservedManualEdit,
    Held(String),
}

fn cleanup_scratch_paths(staged: Option<&Path>, backup: Option<&Path>) {
    if let Some(p) = staged {
        let _ = std::fs::remove_file(p);
    }
    if let Some(p) = backup {
        let _ = std::fs::remove_file(p);
    }
}

fn write_persisted_temp_file(
    parent: &Path,
    prefix: &str,
    suffix: &str,
    bytes: &[u8],
    copy_mode_from: Option<&Path>,
) -> Result<(PathBuf, String)> {
    let mut tmp = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(suffix)
        .tempfile_in(parent)?;
    tmp.write_all(bytes)?;
    #[cfg(unix)]
    if let Some(src) = copy_mode_from {
        use std::os::unix::fs::PermissionsExt;
        let mode = src.symlink_metadata()?.permissions().mode() & 0o666;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    tmp.as_file().sync_all()?;
    let path = tmp
        .into_temp_path()
        .keep()
        .map_err(|e| MonarrError::Io(e.error))?;
    let rev = subtitle_file_revision(&path)
        .ok_or_else(|| MonarrError::Io(std::io::Error::other("staged sidecar missing revision")))?;
    Ok((path, rev))
}

async fn save_subtitle_receipt_in_claim(
    ctx: &JobContext,
    key: &str,
    receipt: &SubtitlePublicationReceipt,
    require_staged_owner: Option<(&str, &str)>,
) -> Result<()> {
    let key = key.to_string();
    let val = serde_json::to_value(receipt).map_err(|e| MonarrError::Database(e.to_string()))?;
    let val_s = serde_json::to_string(&val).map_err(|e| MonarrError::Database(e.to_string()))?;
    let now_s = Utc::now().to_rfc3339();
    let expected_owner = require_staged_owner.map(|(j, o)| (j.to_string(), o.to_string()));
    ctx.install_in_claim(move |tx| {
        if let Some((ref exp_job, ref exp_owner)) = expected_owner {
            let existing_json: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![&key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let Some(raw) = existing_json else {
                return Err(MonarrError::Policy(
                    "missing staged subtitle publication receipt".into(),
                ));
            };
            let existing: SubtitlePublicationReceipt = serde_json::from_str(&raw)
                .map_err(|_| MonarrError::Policy("corrupt subtitle publication receipt".into()))?;
            if existing.state != "staged"
                || existing.job_id != *exp_job
                || existing.owner != *exp_owner
            {
                return Err(MonarrError::Policy(
                    "subtitle publication receipt changed before commit".into(),
                ));
            }
        }
        tx.execute(
            "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                value_json = excluded.value_json,
                updated_at = excluded.updated_at",
            params![key, val_s, now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

async fn mark_subtitle_receipt_held(
    ctx: &JobContext,
    key: &str,
    mut receipt: SubtitlePublicationReceipt,
    reason: &str,
) -> Result<RecoveryVerdict> {
    receipt.state = "held".to_string();
    receipt.hold_reason = Some(reason.to_string());
    receipt.updated_at = Utc::now().to_rfc3339();
    save_subtitle_receipt_in_claim(ctx, key, &receipt, None).await?;
    Ok(RecoveryVerdict::Held(reason.to_string()))
}

const STAGE_COMMIT_UNSTARTED: u8 = 0;
const STAGE_COMMIT_IN_FLIGHT: u8 = 1;
const STAGE_COMMIT_COMMITTED: u8 = 2;
const STAGE_COMMIT_ABORTED: u8 = 3;

struct StagedScratchGuard {
    staged_path: Option<PathBuf>,
    backup_path: Option<PathBuf>,
    commit_state: Arc<std::sync::atomic::AtomicU8>,
    caller_dropped: Arc<std::sync::atomic::AtomicBool>,
    cleaned_up: Arc<std::sync::atomic::AtomicBool>,
}

impl StagedScratchGuard {
    fn new() -> Self {
        Self {
            staged_path: None,
            backup_path: None,
            commit_state: Arc::new(std::sync::atomic::AtomicU8::new(STAGE_COMMIT_UNSTARTED)),
            caller_dropped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cleaned_up: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn cleanup_once(
        cleaned_up: &std::sync::atomic::AtomicBool,
        staged: Option<&Path>,
        backup: Option<&Path>,
    ) {
        if !cleaned_up.swap(true, std::sync::atomic::Ordering::AcqRel) {
            cleanup_scratch_paths(staged, backup);
        }
    }
}

impl Drop for StagedScratchGuard {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        self.caller_dropped.store(true, Ordering::SeqCst);
        let state = self.commit_state.load(Ordering::SeqCst);
        // Only remove scratch when we are certain the receipt did NOT commit;
        // if the DB commit is in-flight, leave cleanup/preservation to the DB closure
        // so an uncertain commit never deletes files needed for crash recovery.
        if matches!(state, STAGE_COMMIT_UNSTARTED | STAGE_COMMIT_ABORTED) {
            Self::cleanup_once(
                &self.cleaned_up,
                self.staged_path.as_deref(),
                self.backup_path.as_deref(),
            );
        }
    }
}

struct StageDbClosureGuard {
    staged_path: PathBuf,
    backup_path: Option<PathBuf>,
    commit_state: Arc<std::sync::atomic::AtomicU8>,
    caller_dropped: Arc<std::sync::atomic::AtomicBool>,
    cleaned_up: Arc<std::sync::atomic::AtomicBool>,
    finished: bool,
}

impl StageDbClosureGuard {
    fn mark_tx_prepared(&mut self) {
        self.finished = true;
    }

    fn mark_aborted(&mut self) {
        use std::sync::atomic::Ordering;
        self.commit_state
            .store(STAGE_COMMIT_ABORTED, Ordering::SeqCst);
        if self.caller_dropped.load(Ordering::SeqCst) {
            StagedScratchGuard::cleanup_once(
                &self.cleaned_up,
                Some(&self.staged_path),
                self.backup_path.as_deref(),
            );
        }
        self.finished = true;
    }
}

impl Drop for StageDbClosureGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.mark_aborted();
        }
    }
}

#[cfg(test)]
type BeforeReceiptHook = Box<
    dyn FnOnce(
            &StagedSidecarReplacement,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
        + Send,
>;

#[cfg(test)]
async fn stage_and_record_sidecar_replacement(
    ctx: &JobContext,
    target: &SidecarInstallTarget,
    video_path: &Path,
    dest_path: &Path,
    new_bytes: &[u8],
    expected_old: Option<&[u8]>,
) -> Result<Option<StagedSidecarReplacement>> {
    stage_and_record_sidecar_replacement_inner(
        ctx,
        target,
        None,
        None,
        video_path,
        dest_path,
        new_bytes,
        expected_old,
        false,
        None,
    )
    .await
}

#[cfg(test)]
async fn stage_and_record_sidecar_replacement_with_hook(
    ctx: &JobContext,
    target: &SidecarInstallTarget,
    video_path: &Path,
    dest_path: &Path,
    new_bytes: &[u8],
    expected_old: Option<&[u8]>,
    before_receipt: BeforeReceiptHook,
) -> Result<Option<StagedSidecarReplacement>> {
    stage_and_record_sidecar_replacement_inner(
        ctx,
        target,
        None,
        None,
        video_path,
        dest_path,
        new_bytes,
        expected_old,
        false,
        Some(before_receipt),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn stage_and_record_sidecar_replacement_inner(
    ctx: &JobContext,
    target: &SidecarInstallTarget,
    track_guard: Option<&TrackInstallGuard>,
    pending_sync: Option<&SyncOutcome>,
    video_path: &Path,
    dest_path: &Path,
    new_bytes: &[u8],
    expected_old: Option<&[u8]>,
    create_only: bool,
    #[cfg(test)] before_receipt: Option<BeforeReceiptHook>,
) -> Result<Option<StagedSidecarReplacement>> {
    if !ctx.is_claim_active().await {
        return Err(MonarrError::Policy("subtitle stage lost its claim".into()));
    }
    if new_bytes.len() > MAX_SUBTITLE_BYTES {
        return Err(MonarrError::Policy(
            "subtitle content exceeds 4 MiB cap".into(),
        ));
    }
    let dest = validate_sidecar_target_path(video_path, dest_path)?;
    let parent = dest
        .parent()
        .ok_or_else(|| MonarrError::Internal("validated sidecar missing parent".into()))?;
    let video_revision = subtitle_file_revision(video_path)
        .ok_or_else(|| MonarrError::Policy("media missing before sidecar stage".into()))?;

    let mut guard = StagedScratchGuard::new();

    let (
        old_existed,
        old_revision,
        old_mtime_ns,
        old_sha256,
        backup_path,
        backup_revision,
        backup_mtime_ns,
    ) = match std::fs::symlink_metadata(&dest) {
        Ok(_) if create_only => {
            return Err(MonarrError::Policy(
                "Subtitle already exists. Kept the existing file.".into(),
            ))
        }
        Ok(meta) => {
            if !meta.is_file() {
                return Err(MonarrError::Policy(
                    "sidecar target must be a regular file".into(),
                ));
            }
            let old_bytes = read_subtitle_bytes_bounded(&dest)?;
            if let Some(exp) = expected_old {
                if old_bytes != exp {
                    return Err(MonarrError::Policy("subtitle changed during sync".into()));
                }
            }
            if old_bytes == new_bytes {
                return Ok(None);
            }
            let old_rev = subtitle_file_revision(&dest);
            let old_mtime = file_mtime_ns(&dest);
            let old_sha = sha256_hex(&old_bytes);
            let (bp, bp_rev) = write_persisted_temp_file(
                parent,
                ".monarr-sub-backup-",
                ".bak",
                &old_bytes,
                Some(&dest),
            )?;
            let bp_mtime = file_mtime_ns(&bp);
            guard.backup_path = Some(bp.clone());
            (
                true,
                old_rev,
                old_mtime,
                Some(old_sha),
                Some(bp),
                Some(bp_rev),
                bp_mtime,
            )
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if expected_old.is_some() {
                return Err(MonarrError::Policy("subtitle missing before stage".into()));
            }
            (false, None, None, None, None, None, None)
        }
        Err(e) => return Err(MonarrError::Io(e)),
    };

    let (staged_path, staged_revision) = write_persisted_temp_file(
        parent,
        ".monarr-sub-stage-",
        ".tmp",
        new_bytes,
        old_existed.then_some(dest.as_path()),
    )?;
    guard.staged_path = Some(staged_path.clone());

    let staged_sha256 = sha256_hex(new_bytes);
    let sync_record = match (pending_sync, track_guard) {
        (Some(outcome), Some(guard)) => {
            let installed_size_bytes = i64::try_from(new_bytes.len())
                .map_err(|_| MonarrError::Policy("installed subtitle size out of range".into()))?;
            let expected_input_sha256 = old_sha256.clone().ok_or_else(|| {
                MonarrError::Policy("sync replacement missing expected input digest".into())
            })?;
            Some(SyncPublicationRecord {
                outcome: outcome.clone(),
                expected_track_updated_at: guard.expected_updated_at.to_rfc3339(),
                expected_input_sha256,
                installed_sha256: staged_sha256.clone(),
                installed_size_bytes,
                recorded: false,
            })
        }
        _ => None,
    };

    let receipt = SubtitlePublicationReceipt {
        job_id: ctx.job_id.clone(),
        owner: ctx.lease_owner.clone(),
        media_file_id: target.media_file_id.clone(),
        catalog_item_id: target.catalog_item_id.clone(),
        video_path: video_path.to_string_lossy().to_string(),
        video_revision,
        dest_path: dest.to_string_lossy().to_string(),
        track_id: target.track_id.clone(),
        state: "staged".to_string(),
        old_existed,
        old_revision,
        old_mtime_ns,
        old_sha256,
        backup_path: backup_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string()),
        backup_revision,
        backup_mtime_ns,
        staged_path: staged_path.to_string_lossy().to_string(),
        staged_revision,
        staged_sha256,
        dest_revision: None,
        sync_record,
        hold_reason: None,
        updated_at: Utc::now().to_rfc3339(),
    };

    #[cfg(test)]
    if let Some(hook) = before_receipt {
        let preview = StagedSidecarReplacement {
            create_only,
            dest: dest.clone(),
            video: video_path.to_path_buf(),
            receipt: receipt.clone(),
        };
        hook(&preview).await?;
    }

    if !ctx.is_claim_active().await {
        return Err(MonarrError::Policy("subtitle stage lost its claim".into()));
    }

    let key = subtitle_publication_key(&dest);
    let val = serde_json::to_value(&receipt).map_err(|e| MonarrError::Database(e.to_string()))?;
    let val_s = serde_json::to_string(&val).map_err(|e| MonarrError::Database(e.to_string()))?;

    // Persist the staged receipt in kv_settings only while the claim is active
    // and no unresolved staged/held receipt already owns this destination.
    let job_id = ctx.job_id.clone();
    let owner = ctx.lease_owner.clone();
    let now_s = Utc::now().to_rfc3339();
    let track_guard_for_stage = track_guard.cloned();
    guard
        .commit_state
        .store(STAGE_COMMIT_IN_FLIGHT, std::sync::atomic::Ordering::SeqCst);
    let db_guard = StageDbClosureGuard {
        staged_path: staged_path.clone(),
        backup_path: backup_path.clone(),
        commit_state: Arc::clone(&guard.commit_state),
        caller_dropped: Arc::clone(&guard.caller_dropped),
        cleaned_up: Arc::clone(&guard.cleaned_up),
        finished: false,
    };
    let stage_res = ctx
        .install_in_claim(move |tx| {
            let mut db_guard = db_guard;
            if db_guard
                .caller_dropped
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(MonarrError::Policy("subtitle stage lost its claim".into()));
            }
            if let Some(ref g) = track_guard_for_stage {
                verify_track_install_guard_tx(tx, g)?;
            }
            let existing_json: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![&key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some(raw) = existing_json {
                let existing: SubtitlePublicationReceipt =
                    serde_json::from_str(&raw).map_err(|_| {
                        MonarrError::Policy("corrupt subtitle publication receipt".into())
                    })?;
                match existing.state.as_str() {
                    "committed" | "recovered_original" | "restored_original" => {}
                    "preserved_manual_edit" => {
                        if existing.job_id == job_id {
                            return Err(MonarrError::Policy(
                                "preserved later manual subtitle edit".into(),
                            ));
                        }
                    }
                    "held" => {
                        return Err(MonarrError::Policy(
                            existing
                                .hold_reason
                                .unwrap_or_else(|| "subtitle publication held".into()),
                        ));
                    }
                    "staged" => {
                        if existing.job_id.trim().is_empty() || existing.owner.trim().is_empty() {
                            return Err(MonarrError::Policy(
                                "pending subtitle stage has missing owner".into(),
                            ));
                        }
                        if existing.job_id != job_id || existing.owner != owner {
                            let foreign_active: bool = tx
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM postprocess_jobs
                                     WHERE id = ?1 AND status = 'running' AND lease_owner = ?2
                                       AND julianday(lease_expires_at) > julianday('now'))",
                                    params![&existing.job_id, &existing.owner],
                                    |r| r.get(0),
                                )
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            if foreign_active {
                                return Err(MonarrError::Policy(
                                    "subtitle destination staged by active owner".into(),
                                ));
                            }
                        }
                        return Err(MonarrError::Policy(
                            "subtitle destination has pending staged receipt".into(),
                        ));
                    }
                    _ => {
                        return Err(MonarrError::Policy(
                            "unknown subtitle publication receipt state".into(),
                        ));
                    }
                }
            }
            tx.execute(
                "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET
                    value_json = excluded.value_json,
                    updated_at = excluded.updated_at",
                params![key, val_s, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            db_guard.mark_tx_prepared();
            Ok(())
        })
        .await;

    match stage_res {
        Ok(()) => {
            guard
                .commit_state
                .store(STAGE_COMMIT_COMMITTED, std::sync::atomic::Ordering::SeqCst);
        }
        Err(e) => {
            guard
                .commit_state
                .store(STAGE_COMMIT_ABORTED, std::sync::atomic::Ordering::SeqCst);
            return Err(e);
        }
    }

    Ok(Some(StagedSidecarReplacement {
        create_only,
        dest,
        video: video_path.to_path_buf(),
        receipt,
    }))
}

#[cfg(test)]
type BeforeCommitReceiptHook = Box<
    dyn FnOnce(
            &SubtitlePublicationReceipt,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
        + Send,
>;

#[cfg(test)]
async fn install_staged_sidecar_replacement(
    ctx: &JobContext,
    staged: StagedSidecarReplacement,
) -> Result<()> {
    install_staged_sidecar_replacement_inner(ctx, staged, None, None, None).await
}

#[cfg(test)]
async fn install_staged_sidecar_replacement_with_hook(
    ctx: &JobContext,
    staged: StagedSidecarReplacement,
    before_commit_receipt: BeforeCommitReceiptHook,
) -> Result<()> {
    install_staged_sidecar_replacement_inner(ctx, staged, None, None, Some(before_commit_receipt))
        .await
}

/// Automatic timing happens inside a fetch job. Bind the outcome to the exact
/// input it fetched, including when a failed or no-op sync installs no bytes.
struct FetchedSubtitleSync {
    target: SidecarInstallTarget,
    path: String,
    input_sha256: String,
    outcome: SyncOutcome,
}

impl FetchedSubtitleSync {
    fn record(
        self,
        tx: &monarr_db::rusqlite::Transaction<'_>,
        installed: Option<(&str, i64)>,
    ) -> Result<()> {
        let changed = tx
            .execute(
                "UPDATE subtitle_tracks SET sha256 = COALESCE(?1, sha256),
                 size_bytes = COALESCE(?2, size_bytes), updated_at = ?3,
                 synced = ?9, sync_engine = ?10, sync_offset_ms = ?11, sync_error = ?12
                 WHERE id = ?4 AND media_file_id = ?5 AND catalog_item_id = ?6
                   AND path = ?7 AND sha256 = ?8",
                params![
                    installed.map(|(sha, _)| sha),
                    installed.map(|(_, size)| size),
                    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    self.target.track_id,
                    self.target.media_file_id,
                    self.target.catalog_item_id,
                    self.path,
                    self.input_sha256,
                    self.outcome.synced,
                    self.outcome.sync_engine,
                    self.outcome.sync_offset_ms,
                    self.outcome.error,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if installed.is_some() && changed != 1 {
            return Err(MonarrError::Policy(
                "subtitle track changed before automatic timing adjustment".into(),
            ));
        }
        Ok(())
    }
}

async fn install_staged_sidecar_replacement_inner(
    ctx: &JobContext,
    staged: StagedSidecarReplacement,
    track_guard: Option<&TrackInstallGuard>,
    auto_sync: Option<FetchedSubtitleSync>,
    #[cfg(test)] before_commit_receipt: Option<BeforeCommitReceiptHook>,
) -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};

    let key = subtitle_publication_key(&staged.dest);
    let dest = staged.dest.clone();
    let video = staged.video.clone();
    let receipt = staged.receipt.clone();
    let staged_path = PathBuf::from(&receipt.staged_path);
    let backup_path = receipt.backup_path.as_deref().map(PathBuf::from);
    let mut receipt_for_commit = receipt.clone();
    let dest_changed = Arc::new(AtomicBool::new(false));
    let dest_changed_in_closure = Arc::clone(&dest_changed);
    let track_guard_for_install = track_guard.cloned();
    let key_for_install = key.clone();
    let job_id_for_install = ctx.job_id.clone();
    let owner_for_install = ctx.lease_owner.clone();
    #[cfg(test)]
    let has_hook = before_commit_receipt.is_some();
    #[cfg(not(test))]
    let has_hook = false;

    let install_res = ctx
        .install_in_claim(move |tx| {
            if let Some(ref g) = track_guard_for_install {
                verify_track_install_guard_tx(tx, g)?;
            }
            let existing_json: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![&key_for_install],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let Some(raw) = existing_json else {
                return Err(MonarrError::Policy(
                    "missing staged subtitle publication receipt".into(),
                ));
            };
            let existing: SubtitlePublicationReceipt = serde_json::from_str(&raw)
                .map_err(|_| MonarrError::Policy("corrupt subtitle publication receipt".into()))?;
            if existing.state != "staged"
                || existing.job_id != job_id_for_install
                || existing.owner != owner_for_install
            {
                return Err(MonarrError::Policy(
                    "subtitle publication receipt changed before install".into(),
                ));
            }
            let _guard = crate::subtitles::sidecar_commit_lock();
            if subtitle_file_revision(&video).as_deref() != Some(receipt.video_revision.as_str()) {
                return Err(MonarrError::Policy(
                    "media changed before subtitle install".into(),
                ));
            }
            if subtitle_file_revision(&staged_path).as_deref()
                != Some(receipt.staged_revision.as_str())
            {
                return Err(MonarrError::Policy(
                    "staged subtitle changed before install".into(),
                ));
            }
            let staged_bytes = read_subtitle_bytes_bounded(&staged_path)?;
            if sha256_hex(&staged_bytes) != receipt.staged_sha256 {
                return Err(MonarrError::Policy(
                    "staged subtitle digest changed before install".into(),
                ));
            }
            if let Some(sync) = auto_sync {
                // Commit the verified bytes and status with the rename. A failed
                // rename rolls back the update. Never adopt a later disk edit.
                sync.record(
                    tx,
                    Some((&receipt.staged_sha256, staged_bytes.len() as i64)),
                )?;
            }
            if receipt.old_existed {
                if subtitle_file_revision(&dest) != receipt.old_revision {
                    dest_changed_in_closure.store(true, Ordering::Release);
                    return Err(MonarrError::Policy(
                        "subtitle changed before install".into(),
                    ));
                }
                let cur_bytes = match read_subtitle_bytes_bounded(&dest) {
                    Ok(b) => b,
                    Err(e) => {
                        dest_changed_in_closure.store(true, Ordering::Release);
                        return Err(e);
                    }
                };
                if Some(sha256_hex(&cur_bytes)) != receipt.old_sha256 {
                    dest_changed_in_closure.store(true, Ordering::Release);
                    return Err(MonarrError::Policy(
                        "subtitle content changed before install".into(),
                    ));
                }
            } else if dest.try_exists().unwrap_or(true) {
                dest_changed_in_closure.store(true, Ordering::Release);
                return Err(MonarrError::Policy(
                    "subtitle appeared before install".into(),
                ));
            }
            if staged.create_only {
                // Same-directory atomic publication. A concurrent writer always wins.
                std::fs::hard_link(&staged_path, &dest)?;
                let _ = std::fs::remove_file(&staged_path);
            } else {
                std::fs::rename(&staged_path, &dest)?;
            }
            if !has_hook {
                let dest_rev = subtitle_file_revision(&dest);
                let mut committed = existing;
                committed.state = "committed".to_string();
                committed.dest_revision = dest_rev;
                committed.updated_at = Utc::now().to_rfc3339();
                let val_s = serde_json::to_string(&committed)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                        value_json = excluded.value_json,
                        updated_at = excluded.updated_at",
                    params![&key_for_install, val_s, &committed.updated_at],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        })
        .await;

    match install_res {
        Ok(()) => {
            #[cfg(test)]
            if let Some(hook) = before_commit_receipt {
                receipt_for_commit.state = "committed".to_string();
                receipt_for_commit.dest_revision = subtitle_file_revision(&staged.dest);
                receipt_for_commit.updated_at = Utc::now().to_rfc3339();
                hook(&receipt_for_commit).await?;
                save_subtitle_receipt_in_claim(
                    ctx,
                    &key,
                    &receipt_for_commit,
                    Some((&ctx.job_id, &ctx.lease_owner)),
                )
                .await?;
            }
            cleanup_scratch_paths(None, backup_path.as_deref());
            Ok(())
        }
        Err(e) => {
            // Only label as preserved_manual_edit when the destination itself
            // changed or appeared; input/staged/rename failures keep the
            // original staged receipt and files intact for safe recovery.
            if dest_changed.load(Ordering::Acquire) && ctx.is_claim_active().await {
                receipt_for_commit.state = "preserved_manual_edit".to_string();
                receipt_for_commit.hold_reason = Some(e.to_string());
                receipt_for_commit.updated_at = Utc::now().to_rfc3339();
                if save_subtitle_receipt_in_claim(
                    ctx,
                    &key,
                    &receipt_for_commit,
                    Some((&ctx.job_id, &ctx.lease_owner)),
                )
                .await
                .is_ok()
                {
                    let staged_p = PathBuf::from(&receipt_for_commit.staged_path);
                    cleanup_scratch_paths(Some(&staged_p), backup_path.as_deref());
                }
            }
            Err(e)
        }
    }
}

async fn install_sidecar_claimed(
    ctx: &JobContext,
    target: &SidecarInstallTarget,
    video_path: &Path,
    dest_path: &Path,
    new_bytes: &[u8],
    expected_old: Option<&[u8]>,
) -> Result<()> {
    install_sidecar_claimed_with_guard(
        ctx,
        target,
        None,
        None,
        video_path,
        dest_path,
        new_bytes,
        expected_old,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn install_sidecar_claimed_with_guard(
    ctx: &JobContext,
    target: &SidecarInstallTarget,
    track_guard: Option<&TrackInstallGuard>,
    pending_sync: Option<&SyncOutcome>,
    video_path: &Path,
    dest_path: &Path,
    new_bytes: &[u8],
    expected_old: Option<&[u8]>,
    create_only: bool,
) -> Result<()> {
    let Some(staged) = stage_and_record_sidecar_replacement_inner(
        ctx,
        target,
        track_guard,
        pending_sync,
        video_path,
        dest_path,
        new_bytes,
        expected_old,
        create_only,
        #[cfg(test)]
        None,
    )
    .await?
    else {
        return Ok(());
    };
    // Explicit track and path syncs already record guarded results separately.
    // Only a fetch job adjusts an existing track without a separate sync guard.
    let auto_sync = match (pending_sync, track_guard, &target.track_id) {
        (Some(outcome), None, Some(_)) => Some(FetchedSubtitleSync {
            target: target.clone(),
            path: dest_path.to_string_lossy().into_owned(),
            input_sha256: staged.receipt.old_sha256.clone().ok_or_else(|| {
                MonarrError::Policy("missing original subtitle for automatic timing".into())
            })?,
            outcome: outcome.clone(),
        }),
        _ => None,
    };
    install_staged_sidecar_replacement_inner(
        ctx,
        staged,
        track_guard,
        auto_sync,
        #[cfg(test)]
        None,
    )
    .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StagedReceiptTransition {
    Applied,
    ActiveOwner,
    Changed,
}

async fn transition_staged_receipt_if_current(
    ctx: &JobContext,
    key: &str,
    expected_job_id: &str,
    expected_owner: &str,
    next: &SubtitlePublicationReceipt,
) -> Result<StagedReceiptTransition> {
    let key = key.to_string();
    let expected_job_id = expected_job_id.to_string();
    let expected_owner = expected_owner.to_string();
    let caller_job_id = ctx.job_id.clone();
    let caller_owner = ctx.lease_owner.clone();
    let cancel = ctx.cancel.clone();
    let val = serde_json::to_value(next).map_err(|e| MonarrError::Database(e.to_string()))?;
    let val_s = serde_json::to_string(&val).map_err(|e| MonarrError::Database(e.to_string()))?;
    let now_s = Utc::now().to_rfc3339();

    ctx.db
        .with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let caller_active: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM postprocess_jobs
                     WHERE id = ?1 AND status = 'running' AND lease_owner = ?2 AND dry_run = 0
                       AND julianday(lease_expires_at) > julianday('now'))",
                    params![caller_job_id, caller_owner],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if !caller_active || cancel.is_cancelled() {
                return Err(MonarrError::Policy(
                    "subtitle recovery lost its claim".into(),
                ));
            }
            let existing_json: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![&key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let Some(raw) = existing_json else {
                return Ok(StagedReceiptTransition::Changed);
            };
            let Ok(existing) = serde_json::from_str::<SubtitlePublicationReceipt>(&raw) else {
                return Ok(StagedReceiptTransition::Changed);
            };
            if existing.state != "staged"
                || existing.job_id != expected_job_id
                || existing.owner != expected_owner
            {
                return Ok(StagedReceiptTransition::Changed);
            }
            if expected_job_id != caller_job_id || expected_owner != caller_owner {
                let foreign_active: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM postprocess_jobs
                         WHERE id = ?1 AND status = 'running' AND lease_owner = ?2
                           AND julianday(lease_expires_at) > julianday('now'))",
                        params![&expected_job_id, &expected_owner],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if foreign_active {
                    return Ok(StagedReceiptTransition::ActiveOwner);
                }
            }
            tx.execute(
                "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET
                    value_json = excluded.value_json,
                    updated_at = excluded.updated_at",
                params![key, val_s, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(StagedReceiptTransition::Applied)
        })
        .await
}

struct StagedRecoveryOutcome<'a> {
    next_state: &'a str,
    hold_reason: Option<&'a str>,
    verdict: RecoveryVerdict,
    cleanup_staged: Option<&'a Path>,
    cleanup_backup: Option<&'a Path>,
}

async fn apply_staged_recovery(
    ctx: &JobContext,
    key: &str,
    mut receipt: SubtitlePublicationReceipt,
    outcome: StagedRecoveryOutcome<'_>,
) -> Result<RecoveryVerdict> {
    let expected_job_id = receipt.job_id.clone();
    let expected_owner = receipt.owner.clone();
    receipt.state = outcome.next_state.to_string();
    if let Some(reason) = outcome.hold_reason {
        receipt.hold_reason = Some(reason.to_string());
    }
    receipt.updated_at = Utc::now().to_rfc3339();
    match transition_staged_receipt_if_current(
        ctx,
        key,
        &expected_job_id,
        &expected_owner,
        &receipt,
    )
    .await?
    {
        StagedReceiptTransition::Applied => {
            cleanup_scratch_paths(outcome.cleanup_staged, outcome.cleanup_backup);
            Ok(outcome.verdict)
        }
        StagedReceiptTransition::ActiveOwner => Ok(RecoveryVerdict::ActiveOwner),
        StagedReceiptTransition::Changed => Err(MonarrError::Policy(
            "subtitle publication receipt changed during recovery".into(),
        )),
    }
}

async fn hold_staged_recovery(
    ctx: &JobContext,
    key: &str,
    receipt: SubtitlePublicationReceipt,
    reason: &str,
) -> Result<RecoveryVerdict> {
    apply_staged_recovery(
        ctx,
        key,
        receipt,
        StagedRecoveryOutcome {
            next_state: "held",
            hold_reason: Some(reason),
            verdict: RecoveryVerdict::Held(reason.to_string()),
            cleanup_staged: None,
            cleanup_backup: None,
        },
    )
    .await
}

fn revision_dev_ino(rev: &str) -> Option<(&str, &str)> {
    let mut parts = rev.split(':');
    let dev = parts.next()?;
    let ino = parts.next()?;
    if dev.is_empty() || ino.is_empty() || (dev == "0" && ino == "0") {
        return None;
    }
    Some((dev, ino))
}

struct StagedReceiptUpdate<'a> {
    key: &'a str,
    expected_job_id: &'a str,
    expected_owner: &'a str,
    caller_job_id: &'a str,
    caller_owner: &'a str,
    updated_json: &'a str,
    now_s: &'a str,
}

fn verify_and_update_staged_receipt_tx(
    tx: &monarr_db::rusqlite::Transaction<'_>,
    update: StagedReceiptUpdate<'_>,
) -> Result<StagedReceiptTransition> {
    let StagedReceiptUpdate {
        key,
        expected_job_id,
        expected_owner,
        caller_job_id,
        caller_owner,
        updated_json,
        now_s,
    } = update;
    let existing_json: Option<String> = tx
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let Some(raw) = existing_json else {
        return Ok(StagedReceiptTransition::Changed);
    };
    let Ok(existing) = serde_json::from_str::<SubtitlePublicationReceipt>(&raw) else {
        return Ok(StagedReceiptTransition::Changed);
    };
    if existing.state != "staged"
        || existing.job_id != expected_job_id
        || existing.owner != expected_owner
    {
        return Ok(StagedReceiptTransition::Changed);
    }
    if expected_job_id != caller_job_id || expected_owner != caller_owner {
        let foreign_active: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM postprocess_jobs
                 WHERE id = ?1 AND status = 'running' AND lease_owner = ?2
                   AND julianday(lease_expires_at) > julianday('now'))",
                params![expected_job_id, expected_owner],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if foreign_active {
            return Ok(StagedReceiptTransition::ActiveOwner);
        }
    }
    tx.execute(
        "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
            value_json = excluded.value_json,
            updated_at = excluded.updated_at",
        params![key, updated_json, now_s],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(StagedReceiptTransition::Applied)
}

async fn finish_staged_recovery(
    ctx: &JobContext,
    key: &str,
    receipt: SubtitlePublicationReceipt,
    next_state: &str,
    verdict: RecoveryVerdict,
    cleanup_staged: Option<&Path>,
    cleanup_backup: Option<&Path>,
) -> Result<RecoveryVerdict> {
    apply_staged_recovery(
        ctx,
        key,
        receipt,
        StagedRecoveryOutcome {
            next_state,
            hold_reason: None,
            verdict,
            cleanup_staged,
            cleanup_backup,
        },
    )
    .await
}

async fn recover_interrupted_sidecar_for_key(
    ctx: &JobContext,
    key: &str,
) -> Result<RecoveryVerdict> {
    let Some(val) = ctx.db.get_kv(key).await? else {
        return Ok(RecoveryVerdict::None);
    };
    let receipt: SubtitlePublicationReceipt = match serde_json::from_value(val) {
        Ok(r) => r,
        Err(_) => {
            let held = json!({
                "state": "held",
                "hold_reason": "corrupt subtitle publication receipt",
                "updated_at": Utc::now().to_rfc3339(),
            });
            let key_owned = key.to_string();
            let held_s =
                serde_json::to_string(&held).map_err(|e| MonarrError::Database(e.to_string()))?;
            let now_s = Utc::now().to_rfc3339();
            ctx.install_in_claim(move |tx| {
                tx.execute(
                    "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                        value_json = excluded.value_json,
                        updated_at = excluded.updated_at",
                    params![key_owned, held_s, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;
            return Ok(RecoveryVerdict::Held(
                "corrupt subtitle publication receipt".into(),
            ));
        }
    };

    match receipt.state.as_str() {
        "committed" | "recovered_original" | "restored_original" => {
            return Ok(RecoveryVerdict::None);
        }
        "preserved_manual_edit" => {
            if receipt.job_id == ctx.job_id {
                return Ok(RecoveryVerdict::PreservedManualEdit);
            }
            return Ok(RecoveryVerdict::None);
        }
        "held" => {
            return Ok(RecoveryVerdict::Held(
                receipt
                    .hold_reason
                    .unwrap_or_else(|| "subtitle publication held".into()),
            ));
        }
        "staged" => {}
        _ => {
            return mark_subtitle_receipt_held(
                ctx,
                key,
                receipt,
                "unknown subtitle publication receipt state",
            )
            .await;
        }
    }

    if receipt.job_id.trim().is_empty()
        || receipt.owner.trim().is_empty()
        || receipt.media_file_id.trim().is_empty()
        || receipt.catalog_item_id.trim().is_empty()
        || receipt.video_path.trim().is_empty()
        || receipt.video_revision.trim().is_empty()
        || receipt.dest_path.trim().is_empty()
        || receipt.staged_path.trim().is_empty()
        || receipt.staged_revision.trim().is_empty()
        || receipt.staged_sha256.trim().is_empty()
        || (receipt.old_existed
            && (receipt.old_revision.as_deref().unwrap_or("").is_empty()
                || receipt.old_sha256.as_deref().unwrap_or("").is_empty()))
    {
        return hold_staged_recovery(
            ctx,
            key,
            receipt,
            "missing subtitle publication receipt identity",
        )
        .await;
    }

    if receipt.job_id != ctx.job_id || receipt.owner != ctx.lease_owner {
        let foreign_job_id = receipt.job_id.clone();
        let owner = receipt.owner.clone();
        let active_owner: bool = ctx
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM postprocess_jobs
                     WHERE id = ?1 AND status = 'running' AND lease_owner = ?2
                       AND julianday(lease_expires_at) > julianday('now'))",
                    params![foreign_job_id, owner],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        if active_owner {
            return Ok(RecoveryVerdict::ActiveOwner);
        }
    }

    let video_path = PathBuf::from(&receipt.video_path);
    let dest_path = PathBuf::from(&receipt.dest_path);
    let verified_ok = matches!(
        ctx.db.verified_media_file(&receipt.media_file_id).await,
        Ok(Some(ref file))
            if file.path == video_path && file.catalog_item_id == receipt.catalog_item_id
    );
    if !verified_ok
        || subtitle_file_revision(&video_path).as_deref() != Some(receipt.video_revision.as_str())
        || validate_sidecar_target_path(&video_path, &dest_path).is_err()
    {
        return hold_staged_recovery(
            ctx,
            key,
            receipt,
            "media identity or revision mismatch during subtitle recovery",
        )
        .await;
    }

    let staged_path = PathBuf::from(&receipt.staged_path);
    let backup_path = receipt.backup_path.as_deref().map(PathBuf::from);

    let dest_meta = std::fs::symlink_metadata(&dest_path);
    match dest_meta {
        Ok(meta) => {
            if !meta.is_file() {
                return hold_staged_recovery(
                    ctx,
                    key,
                    receipt,
                    "sidecar destination is not a regular file",
                )
                .await;
            }
            let cur_bytes = read_subtitle_bytes_bounded(&dest_path)?;
            let cur_sha = sha256_hex(&cur_bytes);
            let cur_rev = subtitle_file_revision(&dest_path);

            let matches_old = receipt.old_existed
                && cur_rev == receipt.old_revision
                && Some(cur_sha.as_str()) == receipt.old_sha256.as_deref();
            let matches_restored_backup = receipt.old_existed
                && Some(cur_sha.as_str()) == receipt.old_sha256.as_deref()
                && backup_path.as_ref().is_some_and(|bp| !bp.exists())
                && cur_rev
                    .as_deref()
                    .and_then(revision_dev_ino)
                    .is_some_and(|cur_id| {
                        receipt
                            .backup_revision
                            .as_deref()
                            .and_then(revision_dev_ino)
                            == Some(cur_id)
                    });
            if matches_old {
                return finish_staged_recovery(
                    ctx,
                    key,
                    receipt,
                    "recovered_original",
                    RecoveryVerdict::RecoveredOriginal,
                    Some(&staged_path),
                    backup_path.as_deref(),
                )
                .await;
            }
            if matches_restored_backup {
                return finish_staged_recovery(
                    ctx,
                    key,
                    receipt,
                    "restored_original",
                    RecoveryVerdict::RestoredOriginal,
                    Some(&staged_path),
                    None,
                )
                .await;
            }

            if cur_sha == receipt.staged_sha256 {
                if receipt.old_existed {
                    let Some(bp) = backup_path.as_ref() else {
                        return hold_staged_recovery(
                            ctx,
                            key,
                            receipt,
                            "missing backup for interrupted subtitle replacement",
                        )
                        .await;
                    };
                    if !bp.exists()
                        || subtitle_file_revision(bp) != receipt.backup_revision
                        || read_subtitle_bytes_bounded(bp).ok().map(|b| sha256_hex(&b))
                            != receipt.old_sha256
                    {
                        return hold_staged_recovery(
                            ctx,
                            key,
                            receipt,
                            "backup revision mismatch during interrupted subtitle restore",
                        )
                        .await;
                    }
                    let bp_clone = bp.clone();
                    let dest_clone = dest_path.clone();
                    let staged_sha = receipt.staged_sha256.clone();
                    let old_sha = receipt.old_sha256.clone().unwrap_or_default();
                    let backup_rev = receipt.backup_revision.clone();
                    let key_owned = key.to_string();
                    let expected_job_id = receipt.job_id.clone();
                    let expected_owner = receipt.owner.clone();
                    let caller_job_id = ctx.job_id.clone();
                    let caller_owner = ctx.lease_owner.clone();
                    let mut restored = receipt.clone();
                    restored.state = "restored_original".to_string();
                    restored.updated_at = Utc::now().to_rfc3339();
                    let restored_s = serde_json::to_string(&restored)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let now_s = restored.updated_at.clone();
                    let active_owner_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let active_owner_flag = Arc::clone(&active_owner_seen);
                    let res = ctx
                        .install_in_claim(move |tx| {
                            let _guard = crate::subtitles::sidecar_commit_lock();
                            match verify_and_update_staged_receipt_tx(
                                tx,
                                StagedReceiptUpdate {
                                    key: &key_owned,
                                    expected_job_id: &expected_job_id,
                                    expected_owner: &expected_owner,
                                    caller_job_id: &caller_job_id,
                                    caller_owner: &caller_owner,
                                    updated_json: &restored_s,
                                    now_s: &now_s,
                                },
                            )? {
                                StagedReceiptTransition::Applied => {}
                                StagedReceiptTransition::ActiveOwner => {
                                    active_owner_flag
                                        .store(true, std::sync::atomic::Ordering::Release);
                                    return Err(MonarrError::Policy(
                                        "subtitle publication receipt owned by active job".into(),
                                    ));
                                }
                                StagedReceiptTransition::Changed => {
                                    return Err(MonarrError::Policy(
                                        "subtitle publication receipt changed during recovery"
                                            .into(),
                                    ));
                                }
                            }
                            if subtitle_file_revision(&bp_clone) != backup_rev
                                || sha256_hex(&read_subtitle_bytes_bounded(&bp_clone)?) != old_sha
                                || sha256_hex(&read_subtitle_bytes_bounded(&dest_clone)?)
                                    != staged_sha
                            {
                                return Err(MonarrError::Policy(
                                    "sidecar or backup changed during interrupted restore".into(),
                                ));
                            }
                            std::fs::rename(&bp_clone, &dest_clone)?;
                            Ok(())
                        })
                        .await;
                    if let Err(e) = res {
                        if active_owner_seen.load(std::sync::atomic::Ordering::Acquire) {
                            return Ok(RecoveryVerdict::ActiveOwner);
                        }
                        return Err(e);
                    }
                    cleanup_scratch_paths(Some(&staged_path), None);
                    return Ok(RecoveryVerdict::RestoredOriginal);
                } else {
                    let dest_clone = dest_path.clone();
                    let staged_sha = receipt.staged_sha256.clone();
                    ctx.install_if_claimed(move || {
                        let _guard = crate::subtitles::sidecar_commit_lock();
                        if sha256_hex(&read_subtitle_bytes_bounded(&dest_clone)?) != staged_sha {
                            return Err(MonarrError::Policy(
                                "sidecar changed during interrupted restore".into(),
                            ));
                        }
                        std::fs::remove_file(&dest_clone)?;
                        Ok(())
                    })
                    .await?;
                    return finish_staged_recovery(
                        ctx,
                        key,
                        receipt,
                        "restored_original",
                        RecoveryVerdict::RestoredOriginal,
                        Some(&staged_path),
                        None,
                    )
                    .await;
                }
            }

            // Destination exists with content differing from both old and staged versions:
            // preserve the later manual edit and sync track metadata digest so later jobs see it.
            let mf_for_track = receipt.media_file_id.clone();
            let track_id_for_track = receipt.track_id.clone();
            let dest_for_track = receipt.dest_path.clone();
            let sha_for_track = cur_sha.clone();
            let len_for_track = i64::try_from(cur_bytes.len()).unwrap_or(0);
            let now_for_track = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            ctx.install_in_claim(move |tx| {
                tx.execute(
                    "UPDATE subtitle_tracks
                     SET sha256 = ?1, size_bytes = ?2, updated_at = ?3
                     WHERE (media_file_id = ?4 AND path = ?5)
                        OR (?6 IS NOT NULL AND id = ?6 AND media_file_id = ?4)",
                    params![
                        sha_for_track,
                        len_for_track,
                        now_for_track,
                        mf_for_track,
                        dest_for_track,
                        track_id_for_track,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;
            finish_staged_recovery(
                ctx,
                key,
                receipt,
                "preserved_manual_edit",
                RecoveryVerdict::PreservedManualEdit,
                Some(&staged_path),
                backup_path.as_deref(),
            )
            .await
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !receipt.old_existed {
                return finish_staged_recovery(
                    ctx,
                    key,
                    receipt,
                    "recovered_original",
                    RecoveryVerdict::RecoveredOriginal,
                    Some(&staged_path),
                    backup_path.as_deref(),
                )
                .await;
            }
            let Some(bp) = backup_path.as_ref() else {
                return hold_staged_recovery(
                    ctx,
                    key,
                    receipt,
                    "missing backup for missing interrupted sidecar",
                )
                .await;
            };
            if !bp.exists()
                || subtitle_file_revision(bp) != receipt.backup_revision
                || read_subtitle_bytes_bounded(bp).ok().map(|b| sha256_hex(&b))
                    != receipt.old_sha256
            {
                return hold_staged_recovery(
                    ctx,
                    key,
                    receipt,
                    "backup revision mismatch for missing interrupted sidecar",
                )
                .await;
            }
            let bp_clone = bp.clone();
            let dest_clone = dest_path.clone();
            let old_sha = receipt.old_sha256.clone().unwrap_or_default();
            let backup_rev = receipt.backup_revision.clone();
            let key_owned = key.to_string();
            let expected_job_id = receipt.job_id.clone();
            let expected_owner = receipt.owner.clone();
            let caller_job_id = ctx.job_id.clone();
            let caller_owner = ctx.lease_owner.clone();
            let mut restored = receipt.clone();
            restored.state = "restored_original".to_string();
            restored.updated_at = Utc::now().to_rfc3339();
            let restored_s = serde_json::to_string(&restored)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let now_s = restored.updated_at.clone();
            let active_owner_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let active_owner_flag = Arc::clone(&active_owner_seen);
            let res = ctx
                .install_in_claim(move |tx| {
                    let _guard = crate::subtitles::sidecar_commit_lock();
                    match verify_and_update_staged_receipt_tx(
                        tx,
                        StagedReceiptUpdate {
                            key: &key_owned,
                            expected_job_id: &expected_job_id,
                            expected_owner: &expected_owner,
                            caller_job_id: &caller_job_id,
                            caller_owner: &caller_owner,
                            updated_json: &restored_s,
                            now_s: &now_s,
                        },
                    )? {
                        StagedReceiptTransition::Applied => {}
                        StagedReceiptTransition::ActiveOwner => {
                            active_owner_flag.store(true, std::sync::atomic::Ordering::Release);
                            return Err(MonarrError::Policy(
                                "subtitle publication receipt owned by active job".into(),
                            ));
                        }
                        StagedReceiptTransition::Changed => {
                            return Err(MonarrError::Policy(
                                "subtitle publication receipt changed during recovery".into(),
                            ));
                        }
                    }
                    if dest_clone.try_exists().unwrap_or(true)
                        || subtitle_file_revision(&bp_clone) != backup_rev
                        || sha256_hex(&read_subtitle_bytes_bounded(&bp_clone)?) != old_sha
                    {
                        return Err(MonarrError::Policy(
                            "destination or backup changed during interrupted restore".into(),
                        ));
                    }
                    std::fs::rename(&bp_clone, &dest_clone)?;
                    Ok(())
                })
                .await;
            if let Err(e) = res {
                if active_owner_seen.load(std::sync::atomic::Ordering::Acquire) {
                    return Ok(RecoveryVerdict::ActiveOwner);
                }
                return Err(e);
            }
            cleanup_scratch_paths(Some(&staged_path), None);
            Ok(RecoveryVerdict::RestoredOriginal)
        }
        Err(e) => Err(MonarrError::Io(e)),
    }
}

async fn recover_interrupted_sidecars_for_media_file(
    ctx: &JobContext,
    media_file_id: &str,
) -> Result<RecoveryVerdict> {
    let mf = media_file_id.to_string();
    let keys: Vec<String> = ctx
        .db
        .with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT key FROM kv_settings
                     WHERE key GLOB 'publication.subtitle.v1.*'
                       AND json_extract(value_json, '$.media_file_id') = ?1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![mf], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(rows.filter_map(std::result::Result::ok).collect())
        })
        .await?;
    for key in keys {
        match recover_interrupted_sidecar_for_key(ctx, &key).await? {
            v @ (RecoveryVerdict::Held(_)
            | RecoveryVerdict::PreservedManualEdit
            | RecoveryVerdict::ActiveOwner) => return Ok(v),
            RecoveryVerdict::None
            | RecoveryVerdict::RecoveredOriginal
            | RecoveryVerdict::RestoredOriginal => {}
        }
    }
    Ok(RecoveryVerdict::None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    Disabled,
    #[default]
    Auto,
    AlassOnly,
    RustRefOnly,
    RustAudioOnly,
    FfsubsyncOptIn,
}

impl SyncMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "disabled" | "none" | "off" => Self::Disabled,
            "alass" | "alass_only" => Self::AlassOnly,
            "rust_ref" | "rust_ref_only" => Self::RustRefOnly,
            "rust_audio" | "rust_audio_only" => Self::RustAudioOnly,
            "ffsubsync" | "ffsubsync_opt_in" => Self::FfsubsyncOptIn,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubtitleRepairOptions {
    pub strip_sdh: bool,
    pub clean_ocr: bool,
    pub offset_ms: Option<i64>,
    pub retime_fps: Option<(f64, f64)>,
}

/// Apply pure-Rust repair transforms (SDH/HI tag stripping, OCR cleanup, FPS retiming, offset shift).
pub fn repair_subtitle_text(
    input: &str,
    format: SidecarSubtitleFormat,
    opts: &SubtitleRepairOptions,
) -> Result<String> {
    let mut out = input.replace("\r\n", "\n").replace('\r', "\n");
    if opts.strip_sdh {
        out = strip_sdh_hi_tags(&out);
    }
    if opts.clean_ocr {
        out = clean_ocr_errors(&out);
    }
    if matches!(format, SidecarSubtitleFormat::Srt) {
        if let Some((src_fps, dst_fps)) = opts.retime_fps {
            out = retime_srt_fps(&out, src_fps, dst_fps)?;
        }
        if let Some(offset_ms) = opts.offset_ms {
            if offset_ms != 0 {
                out = shift_srt_timestamps(&out, offset_ms);
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncOutcome {
    pub synced: bool,
    pub sync_engine: String,
    pub sync_offset_ms: Option<i64>,
    pub confidence: Option<f64>,
    pub error: Option<String>,
}

impl SyncOutcome {
    fn none(reason: impl Into<String>) -> Self {
        Self {
            synced: false,
            sync_engine: "none".to_string(),
            sync_offset_ms: None,
            confidence: None,
            error: Some(reason.into()),
        }
    }

    fn failed(reason: impl Into<String>) -> Self {
        Self {
            synced: false,
            sync_engine: "failed".to_string(),
            sync_offset_ms: None,
            confidence: None,
            error: Some(reason.into()),
        }
    }
}

pub use crate::reference_sync::align_srt_to_reference;

struct SyncInput {
    claim: Option<JobContext>,
    install_target: Option<SidecarInstallTarget>,
    track_guard: Option<TrackInstallGuard>,
    media_revision: Option<String>,
    bytes: Vec<u8>,
    text: Arc<str>,
    encoding: &'static Encoding,
}

impl SyncInput {
    fn read(path: &Path, video: &Path) -> Result<Self> {
        if !path.symlink_metadata()?.is_file() {
            return Err(MonarrError::Policy(
                "sync requires a regular sidecar".into(),
            ));
        }
        let bytes = read_subtitle_bytes_bounded(path)?;
        // Display/import can guess a legacy encoding and normalize newlines.
        // Sync needs a reversible decode, including the BOM itself.
        let (encoding, _) = Encoding::for_bom(&bytes).unwrap_or((UTF_8, 0));
        let raw = encoding
            .decode_without_bom_handling_and_without_replacement(&bytes)
            .ok_or_else(|| {
                MonarrError::Parse("sync requires UTF-8 or BOM-marked UTF-16 SRT".into())
            })?;
        let content = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        if raw.len() > MAX_SUBTITLE_BYTES
            || content.is_empty()
            || content.chars().any(|ch| {
                matches!(ch, '\u{feff}' | '\u{fffd}' | '\u{fffe}' | '\u{ffff}')
                    || (ch.is_control() && !matches!(ch, '\t' | '\r' | '\n'))
            })
        {
            return Err(MonarrError::Parse(
                "unsafe or oversized subtitle text for sync".into(),
            ));
        }
        let text = Arc::from(raw.as_ref());
        Ok(Self {
            claim: None,
            install_target: None,
            track_guard: None,
            media_revision: subtitle_file_revision(video),
            bytes,
            text,
            encoding,
        })
    }

    async fn commit(
        &self,
        video: &Path,
        path: &Path,
        aligned: &str,
        pending_sync: Option<&SyncOutcome>,
    ) -> Result<()> {
        let encoded;
        let bytes = if self.encoding == UTF_8 {
            aligned.as_bytes()
        } else {
            let size = aligned.encode_utf16().count() * 2;
            if size > MAX_SUBTITLE_BYTES {
                return Err(MonarrError::Policy(
                    "aligned UTF-16 subtitle exceeds size limit".into(),
                ));
            }
            let encode = if self.encoding == UTF_16LE {
                u16::to_le_bytes
            } else {
                u16::to_be_bytes
            };
            encoded = aligned.encode_utf16().flat_map(encode).collect::<Vec<_>>();
            &encoded
        };
        if self.media_revision != subtitle_file_revision(video) {
            return Err(MonarrError::Policy(
                "media changed during subtitle sync".into(),
            ));
        }
        let Some(claim) = &self.claim else {
            write_sidecar_checked(video, path, bytes, Some(&self.bytes))?;
            return Ok(());
        };
        if bytes.len() > MAX_SUBTITLE_BYTES {
            return Err(MonarrError::Policy(
                "aligned subtitle exceeds size limit".into(),
            ));
        }
        if let Some(target) = &self.install_target {
            return install_sidecar_claimed_with_guard(
                claim,
                target,
                self.track_guard.as_ref(),
                pending_sync,
                video,
                path,
                bytes,
                Some(&self.bytes),
                false,
            )
            .await;
        }

        // Helper work can outlive a lease. Keep staging and byte comparisons
        // outside the actor, then check the lease and both revisions at rename.
        let dest = validate_sidecar_target_path(video, path)?;
        let revision = subtitle_file_revision(&dest);
        let mut scratch = sync_temp_file(&dest)?;
        scratch.write_all(bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = dest.symlink_metadata()?.permissions().mode() & 0o666;
            scratch
                .as_file()
                .set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        scratch.as_file().sync_all()?;
        crate::subtitles::check_sidecar_snapshot(&dest, &self.bytes)?;
        if bytes == self.bytes {
            return Ok(());
        }
        let staged_revision = subtitle_file_revision(scratch.path());
        let video = video.to_owned();
        let media_revision = self.media_revision.clone();
        let expected_bytes = self.bytes.clone();
        claim
            .install_if_claimed(move || {
                let _guard = crate::subtitles::sidecar_commit_lock();
                if revision.is_none()
                    || revision != subtitle_file_revision(&dest)
                    || media_revision.is_none()
                    || media_revision != subtitle_file_revision(&video)
                    || staged_revision.is_none()
                    || staged_revision != subtitle_file_revision(scratch.path())
                {
                    return Err(MonarrError::Policy(
                        "media or subtitle changed during sync".into(),
                    ));
                }
                crate::subtitles::check_sidecar_snapshot(&dest, &expected_bytes)?;
                scratch
                    .persist(&dest)
                    .map_err(|e| MonarrError::Io(e.error))?;
                Ok(())
            })
            .await
    }
}

/// Bounded subtitle sync engine (`alass` -> `rust_ref` -> opt-in cgroup-guarded audio sync),
/// preserving honest `synced = false` whenever alignment cannot run or fails sanity checks.
#[derive(Clone)]
pub struct SubtitleSyncEngine {
    admission: SharedAdmissionController,
    budget: ContainerMemoryBudget,
    mode: SyncMode,
    alass_bin: String,
    ffsubsync_bin: String,
    ffmpeg_bin: String,
    ffprobe_bin: PathBuf,
    audio_stream_index: Option<u32>,
    extractor: Option<EmbeddedTrackExtractor>,
    allow_ffsubsync: bool,
    force_ffsubsync: bool,
    timeout: Duration,
    max_offset_secs: i64,
}

impl SubtitleSyncEngine {
    pub fn new(
        admission: SharedAdmissionController,
        budget: ContainerMemoryBudget,
        cfg: &SubtitlesModuleConfig,
        ffmpeg_bin: impl Into<String>,
    ) -> Self {
        Self {
            admission,
            budget,
            mode: SyncMode::parse(&cfg.sync_mode),
            alass_bin: cfg
                .alass_bin
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "alass".to_string()),
            ffsubsync_bin: "ffsubsync".to_string(),
            ffmpeg_bin: ffmpeg_bin.into(),
            ffprobe_bin: "ffprobe".into(),
            audio_stream_index: None,
            extractor: None,
            allow_ffsubsync: cfg.allow_ffsubsync,
            force_ffsubsync: false,
            timeout: Duration::from_secs(cfg.sync_timeout_secs.clamp(10, 600)),
            max_offset_secs: cfg.sync_max_offset_secs.clamp(5, 300),
        }
    }

    pub fn with_mode(mut self, mode: SyncMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_ffprobe_bin(mut self, ffprobe_bin: impl Into<PathBuf>) -> Self {
        self.ffprobe_bin = ffprobe_bin.into();
        self
    }

    /// Absolute FFmpeg stream index, validated against this file at sync time.
    pub fn with_audio_stream_index(mut self, index: u32) -> Self {
        self.audio_stream_index = Some(index);
        self
    }

    pub fn with_embedded_extractor(mut self, extractor: EmbeddedTrackExtractor) -> Self {
        self.extractor = Some(extractor);
        self
    }

    pub fn with_bins(
        mut self,
        alass_bin: impl Into<String>,
        ffsubsync_bin: impl Into<String>,
    ) -> Self {
        self.alass_bin = alass_bin.into();
        self.ffsubsync_bin = ffsubsync_bin.into();
        self
    }

    pub fn with_ffsubsync_policy(mut self, allow: bool, force: bool) -> Self {
        self.allow_ffsubsync = allow;
        self.force_ffsubsync = force;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn is_ffsubsync_permitted(&self) -> bool {
        self.allow_ffsubsync && (self.budget.allow_ffsubsync || self.force_ffsubsync)
    }

    /// Synchronize SRT, or UTF-8 WebVTT in explicit Rust modes, against a video or reference.
    pub async fn sync_sidecar(
        &self,
        video_path: &Path,
        sidecar_path: &Path,
        reference_srt: Option<&str>,
    ) -> SyncOutcome {
        self.sync_sidecar_with_claim_and_target(
            video_path,
            sidecar_path,
            reference_srt,
            None,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn sync_sidecar_with_claim_and_target(
        &self,
        video_path: &Path,
        sidecar_path: &Path,
        reference_srt: Option<&str>,
        claim: Option<&JobContext>,
        install_target: Option<&SidecarInstallTarget>,
        track_guard: Option<&TrackInstallGuard>,
        expected_pre_sync_bytes: Option<&[u8]>,
    ) -> SyncOutcome {
        if self.mode == SyncMode::Disabled {
            return SyncOutcome::none("sync disabled");
        }
        if self.audio_stream_index.is_some() && self.mode != SyncMode::RustAudioOnly {
            return SyncOutcome::failed("an explicit audio stream requires rust_audio mode");
        }
        let ext = sidecar_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("srt");
        let vtt = ext.eq_ignore_ascii_case("vtt");
        if vtt && !matches!(self.mode, SyncMode::RustRefOnly | SyncMode::RustAudioOnly) {
            return SyncOutcome::none("WebVTT requires rust_ref or rust_audio mode");
        }
        if !vtt && !ext.eq_ignore_ascii_case("srt") {
            return SyncOutcome::none("sync supports .srt and .vtt sidecars only");
        }
        let mut original = match validate_sidecar_target_path(video_path, sidecar_path)
            .and_then(|path| SyncInput::read(&path, video_path))
        {
            Ok(s) => s,
            Err(e) => return SyncOutcome::failed(e.to_string()),
        };
        original.claim = claim.cloned();
        original.install_target = install_target.cloned();
        original.track_guard = track_guard.cloned();
        if let Some(exp_bytes) = expected_pre_sync_bytes {
            if original.bytes != exp_bytes {
                return SyncOutcome::failed("subtitle changed before sync");
            }
        }
        if vtt != crate::sync_timeline::is_webvtt(&original.text)
            || (vtt && original.encoding != UTF_8)
        {
            return SyncOutcome::failed(
                "WebVTT requires UTF-8, a WEBVTT header and a .vtt extension",
            );
        }
        let max_offset_ms = self.max_offset_secs.saturating_mul(1000);

        let selection = Selection::new(video_path, sidecar_path, &self.ffprobe_bin);
        if self.mode == SyncMode::RustAudioOnly {
            return self
                .sync_audio(
                    video_path,
                    sidecar_path,
                    &original,
                    max_offset_ms,
                    &selection,
                )
                .await;
        }

        // 1. Tier 1: external `alass` (preferred in Auto or AlassOnly).
        let mut alass_error = None;
        if matches!(self.mode, SyncMode::Auto | SyncMode::AlassOnly) {
            match self
                .run_external_sync_tool(
                    &self.alass_bin,
                    video_path,
                    sidecar_path,
                    &original,
                    max_offset_ms,
                    true,
                )
                .await
            {
                Ok(offset_ms) => {
                    return SyncOutcome {
                        synced: true,
                        sync_engine: "alass".to_string(),
                        sync_offset_ms: Some(offset_ms),
                        confidence: None,
                        error: None,
                    };
                }
                Err(MonarrError::NotFound(_)) if self.mode == SyncMode::Auto => {
                    // Fall through cleanly to Tier 2 (`rust_ref`) / Tier 3 (`ffsubsync`).
                }
                Err(e)
                    if self.mode == SyncMode::Auto
                        && (reference_srt.is_some() || self.extractor.is_some()) =>
                {
                    // After a failed tool, only the reference fallback is permitted.
                    alass_error = Some(e);
                }
                Err(e) => return SyncOutcome::failed(e.to_string()),
            }
        }

        // 2. Tier 2: pure-Rust reference alignment (`rust_ref`).
        if matches!(self.mode, SyncMode::Auto | SyncMode::RustRefOnly) {
            if reference_srt.is_some() || self.extractor.is_some() {
                let attempt = async {
                    let permit = self.admission.acquire_subtitle_transcode().await?;
                    let reference = match reference_srt {
                        Some(text) if text.len() <= MAX_SUBTITLE_BYTES => text.to_owned(),
                        Some(_) => return Err(MonarrError::Policy("reference too large".into())),
                        None => {
                            let Some((index, lang)) = selection.reference().await? else {
                                return Ok(None);
                            };
                            self.extractor
                                .as_ref()
                                .ok_or_else(|| {
                                    MonarrError::Internal("no subtitle extractor".into())
                                })?
                                .extract_admitted(video_path, index, lang)
                                .await?
                                .content
                        }
                    };
                    // Native alignment preserves the exact text, BOM and line endings.
                    let target = original.text.clone();
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        align_srt_to_reference(&target, &reference, max_offset_ms)
                    })
                    .await
                    .map_err(|e| MonarrError::Internal(e.to_string()))?
                    .map(Some)
                };
                // The worker never writes. A timeout cannot result in a late commit.
                match tokio::time::timeout(self.timeout, attempt).await {
                    Ok(Ok(None)) => {
                        if let Some(e) = alass_error {
                            return SyncOutcome::failed(e.to_string());
                        }
                        if self.mode == SyncMode::RustRefOnly {
                            return SyncOutcome::none("no eligible embedded text reference");
                        }
                    }
                    Ok(Ok(Some((aligned, offset, confidence)))) => {
                        let pending = SyncOutcome {
                            synced: true,
                            sync_engine: "rust_ref".to_string(),
                            sync_offset_ms: Some(offset),
                            confidence: Some(confidence),
                            error: None,
                        };
                        return match original
                            .commit(video_path, sidecar_path, &aligned, Some(&pending))
                            .await
                        {
                            Ok(()) => pending,
                            Err(e) => SyncOutcome::failed(e.to_string()),
                        };
                    }
                    Ok(Err(e))
                        if self.mode == SyncMode::RustRefOnly
                            || alass_error.is_some()
                            || !self.is_ffsubsync_permitted() =>
                    {
                        return SyncOutcome::failed(e.to_string());
                    }
                    Ok(Err(_)) => {}
                    Err(_) => return SyncOutcome::failed("reference sync timed out"),
                }
            } else if self.mode == SyncMode::RustRefOnly {
                return SyncOutcome::none(
                    "no embedded/reference subtitle track available for rust_ref",
                );
            }
        }

        // 3. Tier 3: opt-in cgroup-guarded `ffsubsync` / VAD wrapper.
        if matches!(self.mode, SyncMode::Auto | SyncMode::FfsubsyncOptIn)
            && self.is_ffsubsync_permitted()
        {
            match self
                .run_external_sync_tool(
                    &self.ffsubsync_bin,
                    video_path,
                    sidecar_path,
                    &original,
                    max_offset_ms,
                    false,
                )
                .await
            {
                Ok(offset_ms) => {
                    return SyncOutcome {
                        synced: true,
                        sync_engine: "ffsubsync".to_string(),
                        sync_offset_ms: Some(offset_ms),
                        confidence: None,
                        error: None,
                    };
                }
                Err(MonarrError::NotFound(_)) if self.mode == SyncMode::Auto => {
                    return self
                        .sync_audio(
                            video_path,
                            sidecar_path,
                            &original,
                            max_offset_ms,
                            &selection,
                        )
                        .await;
                }
                Err(MonarrError::NotFound(_)) => {
                    return SyncOutcome::none("ffsubsync binary not installed");
                }
                Err(e) => {
                    return SyncOutcome::failed(e.to_string());
                }
            }
        } else if self.mode == SyncMode::FfsubsyncOptIn {
            return SyncOutcome::none(
                "ffsubsync disabled by 256 MiB container memory ceiling or config opt-in",
            );
        }

        SyncOutcome::none("no sync engine or reference track available")
    }

    async fn sync_audio(
        &self,
        video_path: &Path,
        sidecar_path: &Path,
        original: &SyncInput,
        max_offset_ms: i64,
        selection: &Selection<'_>,
    ) -> SyncOutcome {
        if !self.budget.allow_ffsubsync {
            return SyncOutcome::none("audio sync disabled by container memory ceiling");
        }
        let attempt = async {
            let permit = self.admission.acquire_subtitle_transcode().await?;
            let index = selection.audio(self.audio_stream_index).await?;
            let aligned = crate::audio_sync::align(
                &self.ffmpeg_bin,
                video_path,
                &original.text,
                max_offset_ms,
                index,
            )
            .await?;
            Ok::<_, MonarrError>((permit, aligned))
        };
        let (_permit, (aligned, offset, confidence)) =
            match tokio::time::timeout(self.timeout, attempt).await {
                Ok(Ok(result)) => result,
                Ok(Err(error)) => return SyncOutcome::failed(error.to_string()),
                Err(_) => return SyncOutcome::failed("audio sync timed out"),
            };
        // Rate conversion can change every timestamp even when the
        // time-zero offset is zero. Commit only after the timeout gate.
        let pending = SyncOutcome {
            synced: true,
            sync_engine: "rust_audio".to_string(),
            sync_offset_ms: Some(offset),
            confidence: Some(confidence),
            error: None,
        };
        match original
            .commit(video_path, sidecar_path, &aligned, Some(&pending))
            .await
        {
            Ok(()) => pending,
            Err(e) => SyncOutcome::failed(e.to_string()),
        }
    }

    async fn run_external_sync_tool(
        &self,
        bin: &str,
        video_path: &Path,
        sidecar_path: &Path,
        original: &SyncInput,
        max_offset_ms: i64,
        is_alass: bool,
    ) -> Result<i64> {
        let _permit = self.admission.acquire_subtitle_transcode().await?;
        let abs_video = std::path::absolute(video_path)?;
        let canon_sidecar = validate_sidecar_target_path(&abs_video, sidecar_path)?;
        // Do not expose a writable original to the helper. Both scratch
        // paths are private and removed even if the future is cancelled.
        let mut scratch = sync_temp_file(&canon_sidecar)?;
        if is_alass {
            scratch.write_all(crate::sync_timeline::alass_input(&original.text)?.as_bytes())?;
        } else {
            scratch.write_all(&original.bytes)?;
        }
        let input = scratch.into_temp_path();
        let tmp_out = sync_temp_file(&canon_sidecar)?.into_temp_path();
        let abs_input = std::path::absolute(&input)?;
        let abs_output = std::path::absolute(&tmp_out)?;

        crate::subprocess::ensure_regular_file_nofollow(&abs_video)?;
        let mut cmd = sanitized_command(bin);
        if is_alass {
            // Keep positional ordering (`video`, `in`, `out`) for alass & mocks; all paths are absolute (`/...`).
            cmd.arg(&abs_video)
                .arg(&abs_input)
                .arg(&abs_output)
                .args(["--split-penalty", "7"]);
        } else {
            cmd.arg("-i")
                .arg(&abs_input)
                .arg("-o")
                .arg(&abs_output)
                .args(["--vad", "webrtc"])
                .arg("--")
                .arg(&abs_video);
        }
        // Only the bounded SRT output is a result. Neither unbounded helper
        // logs nor excerpts of the user's dialogue belong in an API reply.
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(MonarrError::NotFound(format!(
                    "sync binary '{bin}' not found"
                )));
            }
            Err(e) => return Err(MonarrError::Io(e)),
        };
        let mut pg_guard = crate::subprocess::ProcessGroupGuard::new(&child);
        match tokio::time::timeout(self.timeout, child.wait()).await {
            Ok(Ok(status)) if status.success() => {
                pg_guard.disarm();
            }
            Ok(Ok(status)) => {
                crate::subprocess::kill_and_reap_process_group(&mut child, &mut pg_guard).await;
                return Err(MonarrError::Internal(format!(
                    "sync tool '{bin}' exited with {status}"
                )));
            }
            Ok(Err(e)) => {
                crate::subprocess::kill_and_reap_process_group(&mut child, &mut pg_guard).await;
                return Err(MonarrError::Io(e));
            }
            Err(_) => {
                crate::subprocess::kill_and_reap_process_group(&mut child, &mut pg_guard).await;
                return Err(MonarrError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "sync tool '{bin}' timed out after {}s",
                        self.timeout.as_secs()
                    ),
                )));
            }
        }
        let candidate = SyncInput::read(&tmp_out, video_path)?;
        let (aligned, median_offset) =
            crate::sync_timeline::align_external(&original.text, &candidate.text, max_offset_ms)?;
        let pending = SyncOutcome {
            synced: true,
            sync_engine: if is_alass {
                "alass".to_string()
            } else {
                "ffsubsync".to_string()
            },
            sync_offset_ms: Some(median_offset),
            confidence: None,
            error: None,
        };
        original
            .commit(video_path, sidecar_path, &aligned, Some(&pending))
            .await?;
        Ok(median_offset)
    }

    pub fn ffmpeg_bin(&self) -> &str {
        &self.ffmpeg_bin
    }
}

// ---------------------------------------------------------------------------
// PostProcessJobHandler implementations for Worker Pool
// ---------------------------------------------------------------------------

#[cfg(test)]
type AfterSyncInstallHook =
    Arc<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

/// `PostProcessJobHandler` executing Bazarr subtitle fetch, sync, and upgrade-sweep jobs.
#[derive(Clone)]
pub struct SubtitlePostProcessHandler {
    db: Database,
    providers: Vec<Arc<dyn SubtitleProvider>>,
    sync_engine: SubtitleSyncEngine,
    auto_live_check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    #[cfg(test)]
    after_sync_install_hook: Option<AfterSyncInstallHook>,
}

struct LoadedMediaContext {
    // Bind a provider result to the same input through the eventual installation.
    media_sha256: String,
    catalog_item_id: String,
    video_path: PathBuf,
    media_kind: MediaKind,
    title: String,
    year: Option<u16>,
    season: Option<i32>,
    episode: Option<i32>,
    quality_label: Option<String>,
    release_group: Option<String>,
    scene_name: Option<String>,
    edition: Option<String>,
    tmdb_id: Option<u64>,
    tvdb_id: Option<u64>,
    imdb_id: Option<String>,
    cached_probe: Option<(String, monarr_core::MediaInfoSummary)>,
}

pub(crate) use crate::subtitles::unambiguous_audio;

fn decode_base64_standard(raw: &str) -> Result<Vec<u8>> {
    let clean: String = raw
        .trim()
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once("base64,").map(|(_, b)| b))
        .unwrap_or(raw.trim())
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if clean.is_empty() {
        return Err(MonarrError::Parse("empty base64 subtitle payload".into()));
    }
    if clean.len() > MAX_SUBTITLE_BYTES * 2 {
        return Err(MonarrError::Policy(
            "uploaded subtitle exceeds 4 MiB cap".into(),
        ));
    }
    let val_of = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    };
    let bytes = clean.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(MonarrError::Parse("invalid base64 length".into()));
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.as_chunks::<4>().0 {
        let a = val_of(chunk[0]).ok_or_else(|| MonarrError::Parse("invalid base64 byte".into()))?;
        let b = val_of(chunk[1]).ok_or_else(|| MonarrError::Parse("invalid base64 byte".into()))?;
        let c = if chunk[2] == b'=' {
            None
        } else {
            Some(val_of(chunk[2]).ok_or_else(|| MonarrError::Parse("invalid base64 byte".into()))?)
        };
        let d = if chunk[3] == b'=' {
            None
        } else {
            Some(val_of(chunk[3]).ok_or_else(|| MonarrError::Parse("invalid base64 byte".into()))?)
        };
        out.push((a << 2) | (b >> 4));
        if let Some(cv) = c {
            out.push((b << 4) | (cv >> 2));
            if let Some(dv) = d {
                out.push((cv << 6) | dv);
            }
        }
    }
    Ok(out)
}

fn parse_season_episode_from_filename(path: &Path) -> (Option<i32>, Option<i32>) {
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let bytes = fname.as_bytes();
    let mut matched: Option<(i32, i32)> = None;
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'S' | b's') && i + 4 < bytes.len() {
            let mut j = i + 1;
            let mut s_num = 0i32;
            let mut s_digits = 0;
            while j < bytes.len() && bytes[j].is_ascii_digit() && s_digits < 3 {
                s_num = s_num * 10 + i32::from(bytes[j] - b'0');
                s_digits += 1;
                j += 1;
            }
            if s_digits > 0 && j < bytes.len() && matches!(bytes[j], b'E' | b'e') {
                j += 1;
                let mut e_num = 0i32;
                let mut e_digits = 0;
                while j < bytes.len() && bytes[j].is_ascii_digit() && e_digits < 4 {
                    e_num = e_num * 10 + i32::from(bytes[j] - b'0');
                    e_digits += 1;
                    j += 1;
                }
                if e_digits > 0 {
                    // Reject multi-episode pack markers like S01E01E02 or S01E01-E02
                    // and filenames with multiple distinct SxxEyy tokens.
                    let is_multi_ep = (j + 1 < bytes.len()
                        && matches!(bytes[j], b'E' | b'e')
                        && bytes[j + 1].is_ascii_digit())
                        || (j + 2 < bytes.len()
                            && bytes[j] == b'-'
                            && matches!(bytes[j + 1], b'E' | b'e')
                            && bytes[j + 2].is_ascii_digit());
                    if is_multi_ep || matched.is_some() {
                        return (None, None);
                    }
                    matched = Some((s_num, e_num));
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }
    matched.map_or((None, None), |(s, e)| (Some(s), Some(e)))
}

impl SubtitlePostProcessHandler {
    pub fn new(
        db: Database,
        providers: Vec<Arc<dyn SubtitleProvider>>,
        sync_engine: SubtitleSyncEngine,
        admission: SharedAdmissionController,
        ffmpeg_bin: impl Into<String>,
    ) -> Self {
        let extractor = EmbeddedTrackExtractor::new(db.clone(), admission, ffmpeg_bin.into());
        Self {
            db,
            providers,
            sync_engine: sync_engine.with_embedded_extractor(extractor),
            auto_live_check: None,
            #[cfg(test)]
            after_sync_install_hook: None,
        }
    }

    #[cfg(test)]
    fn with_after_sync_install_hook(mut self, hook: AfterSyncInstallHook) -> Self {
        self.after_sync_install_hook = Some(hook);
        self
    }

    pub fn with_auto_live_check(mut self, check: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.auto_live_check = Some(check);
        self
    }

    fn is_auto_subtitle_job(job: &PostProcessJobRecord) -> bool {
        if job.dry_run {
            return false;
        }
        let is_auto_id =
            job.id.starts_with("bazarr:fetch:") || job.id.starts_with("bazarr:upgrade:");
        if !is_auto_id {
            return false;
        }
        !Self::is_manual_action(job)
    }

    fn is_manual_action(job: &PostProcessJobRecord) -> bool {
        job.detail_json
            .get("blacklist_track_id")
            .and_then(Value::as_str)
            .is_some()
            || job
                .detail_json
                .get("delete_track_id")
                .and_then(Value::as_str)
                .is_some()
            || job.detail_json.get("action").and_then(Value::as_str) == Some("blacklist_track")
            || job.detail_json.get("action").and_then(Value::as_str) == Some("delete_track")
            || job.detail_json.get("source").and_then(Value::as_str) == Some("manual_upload")
            || job.detail_json.get("action").and_then(Value::as_str) == Some("manual_upload")
            || captions::is_caption_job(&job.detail_json)
            || job.detail_json.get("candidate").is_some()
    }

    fn is_auto_live_permitted(&self, job: &PostProcessJobRecord) -> bool {
        !Self::is_auto_subtitle_job(job)
            || self.auto_live_check.as_ref().is_none_or(|check| check())
    }

    fn auto_live_disabled_outcome(acquired: Vec<String>, errors: Vec<String>) -> JobOutcome {
        if acquired.is_empty() && errors.is_empty() {
            JobOutcome::Succeeded {
                result_json: json!({ "skipped": "auto_live_disabled" }),
            }
        } else {
            JobOutcome::Succeeded {
                result_json: json!({
                    "acquired": acquired,
                    "errors": errors,
                    "skipped": "auto_live_disabled",
                }),
            }
        }
    }

    fn claim_lost_outcome() -> JobOutcome {
        JobOutcome::Retry {
            reason: "postprocess claim no longer active or cancelled".into(),
            retry_after: Some(Duration::from_secs(5)),
        }
    }

    async fn verify_context(&self, id: &str, context: &LoadedMediaContext) -> bool {
        matches!(self.db.verified_media_file_revision(id).await, Ok(Some((file, revision)))
            if file.path == context.video_path && file.catalog_item_id == context.catalog_item_id
            && revision.sha256() == context.media_sha256)
    }

    async fn search_context_current(&self, id: &str, context: &LoadedMediaContext) -> bool {
        matches!(self.db.subtitle_search_candidate(id).await, Ok(Some((file, sha)))
            if file.path == context.video_path && file.catalog_item_id == context.catalog_item_id
            && sha == context.media_sha256)
    }

    async fn verified_track_source(
        &self,
        job: &PostProcessJobRecord,
        track: &SubtitleTrackRow,
    ) -> Option<PathBuf> {
        let file = self
            .db
            .verified_media_file(&track.media_file_id)
            .await
            .ok()??;
        if file.catalog_item_id != track.catalog_item_id
            || job.media_file_id.as_ref().is_some_and(|id| id != &file.id)
            || job
                .catalog_item_id
                .as_ref()
                .is_some_and(|id| id != &file.catalog_item_id)
            || job.detail_json["video_path"]
                .as_str()
                .is_some_and(|p| Path::new(p) != file.path)
            || validate_sidecar_target_path(&file.path, Path::new(&track.path)).is_err()
        {
            return None;
        }
        Some(file.path)
    }

    async fn load_media_context(
        &self,
        media_file_id: &str,
        search: bool,
    ) -> Result<Option<LoadedMediaContext>> {
        let input = if search {
            self.db.subtitle_search_candidate(media_file_id).await?
        } else {
            self.db
                .verified_media_file_revision(media_file_id)
                .await?
                .map(|(file, revision)| (file, revision.sha256()))
        };
        let Some((file, media_sha256)) = input else {
            return Ok(None);
        };
        let id = media_file_id.to_string();
        self.db
            .with_conn(move |conn| {
                #[allow(clippy::type_complexity)]
                let row: Option<(
                    String,
                    String,
                    String,
                    String,
                    Option<i64>,
                    String,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                )> = conn
                    .query_row(
                        "SELECT mf.catalog_item_id, mf.path, ci.kind, ci.title, ci.year,
                                mf.quality_label, mfd.release_group, mfd.scene_name,
                                mfd.edition, mfd.mediainfo_json, mfd.node_ids_json,
                                mfd.mediainfo_fingerprint
                         FROM media_files mf
                         INNER JOIN catalog_items ci ON ci.id = mf.catalog_item_id
                         LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                         WHERE mf.id = ?1 AND mf.superseded = 0 AND mf.path=?2 AND mf.catalog_item_id=?3",
                        params![id, file.path.to_string_lossy(), file.catalog_item_id],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                                r.get(6)?,
                                r.get(7)?,
                                r.get(8)?,
                                r.get(9)?,
                                r.get(10)?,
                                r.get(11)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let Some((
                    catalog_item_id,
                    path_s,
                    kind_s,
                    title,
                    year_i,
                    quality_label,
                    release_group,
                    scene_name,
                    edition,
                    mi_json,
                    node_ids_json,
                    mi_fingerprint,
                )) = row
                else {
                    return Ok(None);
                };

                let mut imdb_id: Option<String> = None;
                let mut tmdb_id: Option<u64> = None;
                let mut tvdb_id: Option<u64> = None;
                let mut stmt = conn
                    .prepare("SELECT scheme, value FROM external_ids WHERE catalog_item_id = ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let ext_rows = stmt
                    .query_map(params![catalog_item_id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for er in ext_rows {
                    let (scheme, val) = er.map_err(|e| MonarrError::Database(e.to_string()))?;
                    match scheme.to_ascii_lowercase().as_str() {
                        "imdb" if imdb_id.is_none() => imdb_id = Some(val),
                        "tmdb" if tmdb_id.is_none() => tmdb_id = val.trim().parse().ok(),
                        "tvdb" if tvdb_id.is_none() => tvdb_id = val.trim().parse().ok(),
                        _ => {}
                    }
                }

                let kind = MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie);
                let video_path = PathBuf::from(&path_s);

                // Resolve season/episode from catalog_nodes linked to this media_file_id
                // (via domain_meta_json or media_file_details.node_ids_json).
                // In TV domain, catalog_nodes stores season in index_number and episode in secondary_index.
                let (season, episode) = if kind == MediaKind::Tv {
                    let detail_node_ids: Vec<String> = node_ids_json
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
                        .unwrap_or_default()
                        .into_iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();

                    let mut matched_nodes: Vec<(String, Option<i32>, Option<i32>)> = Vec::new();
                    let mut seen_node_ids: HashSet<String> = HashSet::new();

                    let mut ep_stmt = conn
                        .prepare_cached(
                            "SELECT id, index_number, secondary_index
                             FROM catalog_nodes
                             WHERE catalog_item_id = ?1
                               AND node_kind = 'episode'
                               AND (json_extract(domain_meta_json, '$.episode_file_id') = ?2
                                    OR json_extract(domain_meta_json, '$.media_file_id') = ?2)",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let ep_rows = ep_stmt
                        .query_map(params![&catalog_item_id, &id], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<i64>>(1)?,
                                r.get::<_, Option<i64>>(2)?,
                            ))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for er in ep_rows {
                        let (nid, s, e) = er.map_err(|err| MonarrError::Database(err.to_string()))?;
                        if seen_node_ids.insert(nid.clone()) {
                            matched_nodes.push((
                                nid,
                                s.and_then(|v| i32::try_from(v).ok()),
                                e.and_then(|v| i32::try_from(v).ok()),
                            ));
                        }
                    }

                    let mut missing_or_non_episode_detail_node = false;
                    if !detail_node_ids.is_empty() {
                        let mut by_id_stmt = conn
                            .prepare_cached(
                                "SELECT id, index_number, secondary_index
                                 FROM catalog_nodes
                                 WHERE catalog_item_id = ?1
                                   AND node_kind = 'episode'
                                   AND id = ?2",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for nid in &detail_node_ids {
                            let row_opt = by_id_stmt
                                .query_row(params![&catalog_item_id, nid], |r| {
                                    Ok((
                                        r.get::<_, String>(0)?,
                                        r.get::<_, Option<i64>>(1)?,
                                        r.get::<_, Option<i64>>(2)?,
                                    ))
                                })
                                .optional()
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            match row_opt {
                                Some((found_id, s, e)) => {
                                    if seen_node_ids.insert(found_id.clone()) {
                                        matched_nodes.push((
                                            found_id,
                                            s.and_then(|v| i32::try_from(v).ok()),
                                            e.and_then(|v| i32::try_from(v).ok()),
                                        ));
                                    }
                                }
                                None => {
                                    missing_or_non_episode_detail_node = true;
                                }
                            }
                        }
                    }

                    if matched_nodes.len() == 1 && !missing_or_non_episode_detail_node {
                        let (_, auth_s, auth_e) = matched_nodes[0];
                        if auth_s.is_some() && auth_e.is_some() {
                            (auth_s, auth_e)
                        } else {
                            let (fs, fe) = parse_season_episode_from_filename(&video_path);
                            match (fs, fe) {
                                (Some(s_val), Some(e_val))
                                    if auth_s.is_none_or(|s| s == s_val)
                                        && auth_e.is_none_or(|e| e == e_val) =>
                                {
                                    (auth_s.or(Some(s_val)), auth_e.or(Some(e_val)))
                                }
                                _ => (auth_s, auth_e),
                            }
                        }
                    } else if matched_nodes.len() > 1 {
                        // Multi-episode pack or conflicting episode nodes: never pick one episode.
                        let common_season = matched_nodes
                            .first()
                            .and_then(|(_, s, _)| *s)
                            .filter(|s| matched_nodes.iter().all(|(_, ns, _)| *ns == Some(*s)));
                        (common_season, None)
                    } else if missing_or_non_episode_detail_node {
                        (None, None)
                    } else {
                        let (fs, fe) = parse_season_episode_from_filename(&video_path);
                        match (fs, fe) {
                            (Some(s_val), Some(e_val)) => {
                                let conflicting_owner: bool = conn
                                    .query_row(
                                        "SELECT EXISTS(
                                             SELECT 1 FROM catalog_nodes
                                             WHERE catalog_item_id = ?1
                                               AND node_kind = 'episode'
                                               AND index_number = ?2
                                               AND secondary_index = ?3
                                               AND (
                                                   (json_extract(domain_meta_json, '$.episode_file_id') IS NOT NULL
                                                    AND json_extract(domain_meta_json, '$.episode_file_id') != ?4)
                                                   OR
                                                   (json_extract(domain_meta_json, '$.media_file_id') IS NOT NULL
                                                    AND json_extract(domain_meta_json, '$.media_file_id') != ?4)
                                               )
                                         )",
                                        params![
                                            &catalog_item_id,
                                            i64::from(s_val),
                                            i64::from(e_val),
                                            &id
                                        ],
                                        |r| r.get(0),
                                    )
                                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                                if conflicting_owner {
                                    (None, None)
                                } else {
                                    (Some(s_val), Some(e_val))
                                }
                            }
                            _ => (None, None),
                        }
                    }
                } else {
                    (None, None)
                };

                let summary = mi_json
                    .as_deref()
                    .and_then(|j| serde_json::from_str::<monarr_core::MediaInfoSummary>(j).ok());

                let year = year_i.and_then(|y| u16::try_from(y).ok());

                Ok(Some(LoadedMediaContext {
                    media_sha256,
                    catalog_item_id,
                    video_path,
                    media_kind: kind,
                    title,
                    year,
                    season,
                    episode,
                    quality_label: Some(quality_label),
                    release_group,
                    scene_name,
                    edition,
                    tmdb_id,
                    tvdb_id,
                    imdb_id,
                    cached_probe: mi_fingerprint.zip(summary),
                }))
            })
            .await
    }

    async fn execute_blacklist_track(
        &self,
        ctx: &JobContext,
        job: &PostProcessJobRecord,
    ) -> JobOutcome {
        let Some(track_id) = job
            .detail_json
            .get("blacklist_track_id")
            .or_else(|| job.detail_json.get("track_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return JobOutcome::PermanentFail {
                reason: "blacklist_track job missing blacklist_track_id / track_id".into(),
            };
        };

        let track = match get_subtitle_track(&self.db, track_id).await {
            Ok(Some(t)) => t,
            Ok(None) => {
                return JobOutcome::PermanentFail {
                    reason: format!("subtitle track '{track_id}' not found"),
                };
            }
            Err(e) => {
                return JobOutcome::Retry {
                    reason: e.to_string(),
                    retry_after: None,
                };
            }
        };

        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        let Some(video_path) = self.verified_track_source(job, &track).await else {
            return JobOutcome::Blocked {
                reason: "unverified subtitle source".into(),
            };
        };
        let dest = match validate_sidecar_target_path(&video_path, Path::new(&track.path)) {
            Ok(p) => p,
            Err(e) => {
                return JobOutcome::Blocked {
                    reason: e.to_string(),
                };
            }
        };
        if job.dry_run {
            return JobOutcome::Succeeded {
                result_json: json!({
                    "dry_run": true,
                    "blacklisted": false,
                    "track_id": track_id,
                    "path": track.path,
                }),
            };
        }

        match recover_interrupted_sidecar_for_key(ctx, &subtitle_publication_key(&dest)).await {
            Ok(RecoveryVerdict::Held(reason)) => return JobOutcome::Blocked { reason },
            Ok(RecoveryVerdict::PreservedManualEdit) => {
                return JobOutcome::Blocked {
                    reason: "preserved later manual subtitle edit".into(),
                };
            }
            Ok(RecoveryVerdict::ActiveOwner) => return Self::claim_lost_outcome(),
            Ok(
                RecoveryVerdict::None
                | RecoveryVerdict::RecoveredOriginal
                | RecoveryVerdict::RestoredOriginal,
            ) => {}
            Err(e) => {
                return JobOutcome::Retry {
                    reason: format!("blacklist recovery check failed: {e}"),
                    retry_after: Some(Duration::from_secs(10)),
                };
            }
        }

        let Some(video_revision) = subtitle_file_revision(&video_path) else {
            return JobOutcome::Blocked {
                reason: "media missing before subtitle blacklist removal".into(),
            };
        };
        let expected_dest: Option<(String, String)> = match std::fs::symlink_metadata(&dest) {
            Ok(meta) => {
                if !meta.file_type().is_file() {
                    return JobOutcome::Blocked {
                        reason: "sidecar target must be a regular file".into(),
                    };
                }
                let unambiguous = discover_all_sidecars(&video_path)
                    .iter()
                    .any(|sc| canonical_publication_path(&sc.path) == dest);
                if !unambiguous {
                    return JobOutcome::Blocked {
                        reason: "ambiguous or unrelated sidecar path".into(),
                    };
                }
                let disk_bytes = match read_subtitle_bytes_bounded(&dest) {
                    Ok(b) => b,
                    Err(e) => {
                        return JobOutcome::Blocked {
                            reason: e.to_string(),
                        };
                    }
                };
                let disk_sha = sha256_hex(&disk_bytes);
                if track.synced {
                    if let Ok(Some(val)) = ctx.db.get_kv(&subtitle_publication_key(&dest)).await {
                        if let Ok(receipt) =
                            serde_json::from_value::<SubtitlePublicationReceipt>(val)
                        {
                            if receipt.state == "committed" && disk_sha != receipt.staged_sha256 {
                                return JobOutcome::Blocked {
                                    reason: "subtitle content changed on disk".into(),
                                };
                            }
                        }
                    }
                } else if let Some(expected_sha) = track.sha256.as_deref() {
                    if disk_sha != expected_sha {
                        return JobOutcome::Blocked {
                            reason: "subtitle content changed on disk".into(),
                        };
                    }
                }
                let Some(rev) = subtitle_file_revision(&dest) else {
                    return JobOutcome::Blocked {
                        reason: "sidecar missing revision before blacklist removal".into(),
                    };
                };
                Some((rev, disk_sha))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return JobOutcome::Blocked {
                    reason: e.to_string(),
                };
            }
        };

        let reason = job
            .detail_json
            .pointer("/options/reason")
            .or_else(|| job.detail_json.get("reason"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("blacklisted by operator")
            .to_string();

        let bl = SubtitleBlacklistRow {
            id: format!(
                "bl-{}-{}",
                track.media_file_id,
                Utc::now().timestamp_millis()
            ),
            media_file_id: track.media_file_id.clone(),
            catalog_item_id: track.catalog_item_id.clone(),
            provider: track
                .provider
                .clone()
                .unwrap_or_else(|| "manual".to_string()),
            provider_sub_id: track
                .provider_sub_id
                .clone()
                .unwrap_or_else(|| track.id.clone()),
            language: track.language.clone(),
            release_name: track.release_name.clone(),
            reason: reason.clone(),
            created_at: Utc::now(),
        };
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        if self.verified_track_source(job, &track).await.is_none() {
            return JobOutcome::Blocked {
                reason: "subtitle source changed".into(),
            };
        }

        let video_for_remove = video_path.clone();
        let dest_for_remove = dest.clone();
        let video_rev_for_remove = video_revision.clone();
        if let Err(e) = ctx
            .install_if_claimed(move || {
                let _guard = crate::subtitles::sidecar_commit_lock();
                if subtitle_file_revision(&video_for_remove).as_deref()
                    != Some(video_rev_for_remove.as_str())
                {
                    return Err(MonarrError::Policy(
                        "media changed before subtitle blacklist removal".into(),
                    ));
                }
                if validate_sidecar_target_path(&video_for_remove, &dest_for_remove)
                    .ok()
                    .as_ref()
                    != Some(&dest_for_remove)
                {
                    return Err(MonarrError::Policy(
                        "sidecar path validation failed before blacklist removal".into(),
                    ));
                }
                if let Some((ref expected_rev, ref expected_sha)) = expected_dest {
                    let meta = std::fs::symlink_metadata(&dest_for_remove)?;
                    if !meta.file_type().is_file() {
                        return Err(MonarrError::Policy(
                            "sidecar target must be a regular file".into(),
                        ));
                    }
                    if subtitle_file_revision(&dest_for_remove).as_deref()
                        != Some(expected_rev.as_str())
                    {
                        return Err(MonarrError::Policy(
                            "subtitle changed before blacklist removal".into(),
                        ));
                    }
                    let cur_bytes = read_subtitle_bytes_bounded(&dest_for_remove)?;
                    if sha256_hex(&cur_bytes) != *expected_sha {
                        return Err(MonarrError::Policy(
                            "subtitle content changed before blacklist removal".into(),
                        ));
                    }
                    let unambiguous = discover_all_sidecars(&video_for_remove)
                        .iter()
                        .any(|sc| canonical_publication_path(&sc.path) == dest_for_remove);
                    if !unambiguous {
                        return Err(MonarrError::Policy(
                            "ambiguous sidecar path before blacklist removal".into(),
                        ));
                    }
                    std::fs::remove_file(&dest_for_remove)?;
                } else if std::fs::symlink_metadata(&dest_for_remove).is_ok()
                    || dest_for_remove.try_exists().unwrap_or(true)
                {
                    return Err(MonarrError::Policy(
                        "subtitle appeared before blacklist removal".into(),
                    ));
                }
                Ok(())
            })
            .await
        {
            if !ctx.is_claim_active().await {
                return Self::claim_lost_outcome();
            }
            return JobOutcome::Blocked {
                reason: e.to_string(),
            };
        }

        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        if let Err(e) = add_to_subtitle_blacklist(&self.db, &bl).await {
            return JobOutcome::Retry {
                reason: e.to_string(),
                retry_after: None,
            };
        }
        let removed_path = track.path.clone();
        let track_id_for_rm = track.id.clone();
        let hist_row = SubtitleHistoryRow {
            id: format!("sh-bl-{}-{}", track.id, Utc::now().timestamp_millis()),
            catalog_item_id: Some(track.catalog_item_id),
            media_file_id: Some(track.media_file_id),
            action: "blacklisted".into(),
            language: track.language,
            forced: track.forced,
            hearing_impaired: track.hearing_impaired,
            provider: track.provider,
            provider_sub_id: track.provider_sub_id,
            score: track.score,
            sync_engine: Some(track.sync_engine),
            detail_json: json!({
                "track_id": track.id,
                "path": removed_path,
                "reason": reason,
            }),
            created_at: Utc::now(),
        };
        if let Err(e) = ctx
            .install_in_claim(move |tx| {
                delete_subtitle_track_tx(tx, &track_id_for_rm)?;
                insert_subtitle_history_row(tx, &hist_row)?;
                Ok(())
            })
            .await
        {
            if !ctx.is_claim_active().await {
                return Self::claim_lost_outcome();
            }
            return JobOutcome::Retry {
                reason: format!("failed to persist blacklisted subtitle removal: {e}"),
                retry_after: Some(Duration::from_secs(10)),
            };
        }

        JobOutcome::Succeeded {
            result_json: json!({
                "blacklisted": true,
                "track_id": track_id,
                "removed_path": removed_path,
            }),
        }
    }

    async fn execute_delete_track(
        &self,
        ctx: &JobContext,
        job: &PostProcessJobRecord,
    ) -> JobOutcome {
        let Some(track_id) = job
            .detail_json
            .get("delete_track_id")
            .or_else(|| job.detail_json.get("track_id"))
            .or_else(|| job.detail_json.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return JobOutcome::PermanentFail {
                reason: "delete_track job missing delete_track_id / track_id".into(),
            };
        };

        let expected_track_path = match job.detail_json.get("expected_track_path") {
            None | Some(Value::Null) => None,
            Some(val) => match val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                Some(p) => Some(p),
                None => {
                    return JobOutcome::Blocked {
                        reason: "malformed expected_track_path in delete_track job".into(),
                    };
                }
            },
        };
        let expected_track_updated_at = match job.detail_json.get("expected_track_updated_at") {
            None | Some(Value::Null) => None,
            Some(val) => match val
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            {
                Some(dt) => Some(dt.with_timezone(&Utc)),
                None => {
                    return JobOutcome::Blocked {
                        reason: "malformed expected_track_updated_at in delete_track job".into(),
                    };
                }
            },
        };
        let expected_track_revision = match job.detail_json.get("expected_track_revision") {
            None | Some(Value::Null) => None,
            Some(val) => match val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                Some(r) => Some(r),
                None => {
                    return JobOutcome::Blocked {
                        reason: "malformed expected_track_revision in delete_track job".into(),
                    };
                }
            },
        };
        let expected_media_sha256 = match job.detail_json.get("expected_media_sha256") {
            None | Some(Value::Null) => None,
            Some(val) => match val
                .as_str()
                .map(str::trim)
                .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                Some(sha) => Some(sha),
                None => {
                    return JobOutcome::Blocked {
                        reason: "malformed expected_media_sha256 in delete_track job".into(),
                    };
                }
            },
        };
        let expected_track_sha256 = match job.detail_json.get("expected_track_sha256") {
            None | Some(Value::Null) => None,
            Some(val) => match val.as_str().filter(|s| {
                s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            }) {
                Some(sha) => Some(sha),
                None => {
                    return JobOutcome::Blocked {
                        reason: "malformed expected_track_sha256 in delete_track job".into(),
                    };
                }
            },
        };

        let track = match get_subtitle_track(&self.db, track_id).await {
            Ok(Some(t)) => t,
            Ok(None) => {
                return JobOutcome::PermanentFail {
                    reason: format!("subtitle track '{track_id}' not found"),
                };
            }
            Err(e) => {
                return JobOutcome::Retry {
                    reason: e.to_string(),
                    retry_after: None,
                };
            }
        };

        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        let Some(video_path) = self.verified_track_source(job, &track).await else {
            return JobOutcome::Blocked {
                reason: "unverified subtitle source".into(),
            };
        };
        if let Some(exp_path) = expected_track_path {
            if Path::new(exp_path) != Path::new(&track.path) {
                return JobOutcome::Blocked {
                    reason: "subtitle track path changed before delete".into(),
                };
            }
        }
        if let Some(exp_updated_at) = expected_track_updated_at {
            if track.updated_at != exp_updated_at {
                return JobOutcome::Blocked {
                    reason: "subtitle track updated_at changed before delete".into(),
                };
            }
        }
        if let (Some(exp_sha), Some(stored_sha)) = (expected_track_sha256, track.sha256.as_deref())
        {
            if stored_sha != exp_sha {
                return JobOutcome::Blocked {
                    reason: "subtitle track stored digest mismatch before delete".into(),
                };
            }
        }
        if let Some(exp_sha) = expected_media_sha256 {
            let actual_sha = match self
                .db
                .verified_media_file_revision(&track.media_file_id)
                .await
            {
                Ok(Some((_, revision))) => revision.sha256(),
                Ok(None) => {
                    return JobOutcome::Blocked {
                        reason: "unverified subtitle source".into(),
                    };
                }
                Err(e) => {
                    return JobOutcome::Retry {
                        reason: e.to_string(),
                        retry_after: None,
                    };
                }
            };
            if !actual_sha.eq_ignore_ascii_case(exp_sha) {
                return JobOutcome::Blocked {
                    reason: "media digest changed before delete".into(),
                };
            }
        }

        let dest = match validate_sidecar_target_path(&video_path, Path::new(&track.path)) {
            Ok(p) => p,
            Err(e) => {
                return JobOutcome::Blocked {
                    reason: e.to_string(),
                };
            }
        };
        let pub_key = subtitle_publication_key(&dest);
        match recover_interrupted_sidecar_for_key(ctx, &pub_key).await {
            Ok(RecoveryVerdict::Held(reason)) => return JobOutcome::Blocked { reason },
            Ok(RecoveryVerdict::PreservedManualEdit) => {
                return JobOutcome::Blocked {
                    reason: "preserved later manual subtitle edit".into(),
                };
            }
            Ok(RecoveryVerdict::ActiveOwner) => return Self::claim_lost_outcome(),
            Ok(
                RecoveryVerdict::None
                | RecoveryVerdict::RecoveredOriginal
                | RecoveryVerdict::RestoredOriginal,
            ) => {}
            Err(e) => {
                return JobOutcome::Retry {
                    reason: format!("delete_track recovery check failed: {e}"),
                    retry_after: Some(Duration::from_secs(10)),
                };
            }
        }

        // Manual-lock check: refuse deleting tracks protected by an explicit manual lock,
        // preserved manual edit receipt, or respect_manual_lock/allow_manual=false policy.
        let lock_key = format!("subtitle.manual_lock.v1.{}", track.id);
        let explicit_lock = match ctx.db.get_kv(&lock_key).await {
            Ok(Some(v)) => v
                .as_bool()
                .or_else(|| v.get("locked").and_then(Value::as_bool))
                .unwrap_or(true),
            Ok(None) => false,
            Err(e) => {
                return JobOutcome::Retry {
                    reason: format!("manual lock lookup failed: {e}"),
                    retry_after: Some(Duration::from_secs(5)),
                };
            }
        };
        if explicit_lock {
            return JobOutcome::Blocked {
                reason: "subtitle track is manually locked".into(),
            };
        }
        let allow_manual = job.detail_json.get("allow_manual").and_then(Value::as_bool);
        let respect_manual_lock = job
            .detail_json
            .get("respect_manual_lock")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if (allow_manual == Some(false) || respect_manual_lock)
            && matches!(
                track.provider.as_deref(),
                Some("manual" | "manual_upload" | "disk")
            )
        {
            return JobOutcome::Blocked {
                reason: "subtitle track is manually locked".into(),
            };
        }
        if let Ok(Some(val)) = ctx.db.get_kv(&pub_key).await {
            if let Ok(receipt) = serde_json::from_value::<SubtitlePublicationReceipt>(val) {
                if receipt.state == "preserved_manual_edit" {
                    return JobOutcome::Blocked {
                        reason: "preserved later manual subtitle edit".into(),
                    };
                }
            }
        }

        if job.dry_run {
            return JobOutcome::Succeeded {
                result_json: json!({
                    "dry_run": true,
                    "deleted": false,
                    "track_id": track_id,
                    "path": track.path,
                    "file_removed": false,
                }),
            };
        }

        let Some(video_revision) = subtitle_file_revision(&video_path) else {
            return JobOutcome::Blocked {
                reason: "media missing before subtitle track delete".into(),
            };
        };

        let expected_dest: Option<(String, String)> = match std::fs::symlink_metadata(&dest) {
            Ok(meta) => {
                if !meta.file_type().is_file() {
                    return JobOutcome::Blocked {
                        reason: "sidecar target must be a regular file".into(),
                    };
                }
                let unambiguous = discover_all_sidecars(&video_path)
                    .iter()
                    .any(|sc| canonical_publication_path(&sc.path) == dest);
                if !unambiguous {
                    return JobOutcome::Blocked {
                        reason: "ambiguous or unrelated sidecar path".into(),
                    };
                }
                let Some(rev) = subtitle_file_revision(&dest) else {
                    return JobOutcome::Blocked {
                        reason: "sidecar missing revision before delete".into(),
                    };
                };
                if let Some(exp_rev) = expected_track_revision {
                    if rev != exp_rev {
                        return JobOutcome::Blocked {
                            reason: "subtitle revision changed before delete".into(),
                        };
                    }
                }
                let disk_bytes = match read_subtitle_bytes_bounded(&dest) {
                    Ok(b) => b,
                    Err(e) => {
                        return JobOutcome::Blocked {
                            reason: e.to_string(),
                        };
                    }
                };
                let disk_sha = sha256_hex(&disk_bytes);
                if let Some(exp_sha) = expected_track_sha256 {
                    if disk_sha != exp_sha {
                        return JobOutcome::Blocked {
                            reason: "subtitle digest changed before delete".into(),
                        };
                    }
                }
                if track.synced {
                    if let Ok(Some(val)) = ctx.db.get_kv(&pub_key).await {
                        if let Ok(receipt) =
                            serde_json::from_value::<SubtitlePublicationReceipt>(val)
                        {
                            if receipt.state == "committed" && disk_sha != receipt.staged_sha256 {
                                return JobOutcome::Blocked {
                                    reason: "subtitle content changed on disk".into(),
                                };
                            }
                        }
                    }
                } else if let Some(expected_sha) = track.sha256.as_deref() {
                    if disk_sha != expected_sha {
                        return JobOutcome::Blocked {
                            reason: "subtitle content changed on disk".into(),
                        };
                    }
                }
                Some((rev, disk_sha))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if expected_track_revision.is_some() || expected_track_sha256.is_some() {
                    return JobOutcome::Blocked {
                        reason: "subtitle sidecar missing before delete".into(),
                    };
                }
                None
            }
            Err(e) => {
                return JobOutcome::Blocked {
                    reason: e.to_string(),
                };
            }
        };

        let is_sub_ext = dest
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx"
                )
            });
        let file_removed = expected_dest.is_some() && is_sub_ext;
        let now = Utc::now();
        let history_row = SubtitleHistoryRow {
            id: format!("sh-del-{}-{}", track.id, now.timestamp_millis()),
            catalog_item_id: Some(track.catalog_item_id.clone()),
            media_file_id: Some(track.media_file_id.clone()),
            action: "deleted".into(),
            language: track.language.clone(),
            forced: track.forced,
            hearing_impaired: track.hearing_impaired,
            provider: track.provider.clone(),
            provider_sub_id: track.provider_sub_id.clone(),
            score: track.score,
            sync_engine: Some(track.sync_engine.clone()),
            detail_json: json!({
                "track_id": track.id,
                "path": track.path,
                "file_removed": file_removed,
            }),
            created_at: now,
        };

        let track_for_tx = track.clone();
        let expected_updated_at_s = track
            .updated_at
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let video_for_remove = video_path.clone();
        let dest_for_remove = dest.clone();
        let video_rev_for_remove = video_revision.clone();
        let lock_key_for_tx = lock_key.clone();
        let pub_key_for_tx = pub_key.clone();

        if let Err(e) = ctx
            .install_in_claim(move |tx| {
                let lock_val: Option<String> = tx
                    .query_row(
                        "SELECT value_json FROM kv_settings WHERE key = ?1",
                        params![&lock_key_for_tx],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if let Some(raw) = lock_val {
                    let is_locked = serde_json::from_str::<Value>(&raw)
                        .ok()
                        .and_then(|v| {
                            v.as_bool()
                                .or_else(|| v.get("locked").and_then(Value::as_bool))
                        })
                        .unwrap_or(true);
                    if is_locked {
                        return Err(MonarrError::Policy(
                            "subtitle track is manually locked".into(),
                        ));
                    }
                }
                if let Some(raw_pub) = tx
                    .query_row(
                        "SELECT value_json FROM kv_settings WHERE key = ?1",
                        params![&pub_key_for_tx],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                {
                    if let Ok(receipt) = serde_json::from_str::<SubtitlePublicationReceipt>(&raw_pub)
                    {
                        if receipt.state == "preserved_manual_edit" || receipt.state == "held" {
                            return Err(MonarrError::Policy(
                                receipt
                                    .hold_reason
                                    .unwrap_or_else(|| "preserved later manual subtitle edit".into()),
                            ));
                        }
                    }
                }

                let row_updated_at: Option<String> = tx
                    .query_row(
                        "SELECT updated_at FROM subtitle_tracks
                         WHERE id = ?1 AND media_file_id = ?2 AND catalog_item_id = ?3 AND path = ?4",
                        params![
                            &track_for_tx.id,
                            &track_for_tx.media_file_id,
                            &track_for_tx.catalog_item_id,
                            &track_for_tx.path
                        ],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some(raw_ts) = row_updated_at else {
                    return Err(MonarrError::Policy(
                        "subtitle track missing before delete".into(),
                    ));
                };
                let parsed_ts = chrono::DateTime::parse_from_rfc3339(&raw_ts)
                    .map(|dt| dt.with_timezone(&Utc))
                    .map_err(|_| MonarrError::Policy("subtitle track has invalid updated_at".into()))?;
                if parsed_ts != track_for_tx.updated_at {
                    return Err(MonarrError::Policy(
                        "subtitle track updated_at changed before delete".into(),
                    ));
                }

                let deleted_rows = tx
                    .execute(
                        "DELETE FROM subtitle_tracks
                         WHERE id = ?1 AND media_file_id = ?2 AND catalog_item_id = ?3
                           AND path = ?4 AND updated_at = ?5",
                        params![
                            &track_for_tx.id,
                            &track_for_tx.media_file_id,
                            &track_for_tx.catalog_item_id,
                            &track_for_tx.path,
                            &raw_ts,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if deleted_rows != 1 {
                    let _ = expected_updated_at_s;
                    return Err(MonarrError::Policy(
                        "subtitle track changed during delete".into(),
                    ));
                }

                insert_subtitle_history_row(tx, &history_row)?;

                let _guard = crate::subtitles::sidecar_commit_lock();
                if subtitle_file_revision(&video_for_remove).as_deref()
                    != Some(video_rev_for_remove.as_str())
                {
                    return Err(MonarrError::Policy(
                        "media changed before subtitle delete".into(),
                    ));
                }
                if validate_sidecar_target_path(&video_for_remove, &dest_for_remove)
                    .ok()
                    .as_ref()
                    != Some(&dest_for_remove)
                {
                    return Err(MonarrError::Policy(
                        "sidecar path validation failed before delete".into(),
                    ));
                }
                if let Some((ref expected_rev, ref expected_sha)) = expected_dest {
                    let meta = std::fs::symlink_metadata(&dest_for_remove)?;
                    if !meta.file_type().is_file() {
                        return Err(MonarrError::Policy(
                            "sidecar target must be a regular file".into(),
                        ));
                    }
                    if subtitle_file_revision(&dest_for_remove).as_deref()
                        != Some(expected_rev.as_str())
                    {
                        return Err(MonarrError::Policy(
                            "subtitle changed before delete".into(),
                        ));
                    }
                    let cur_bytes = read_subtitle_bytes_bounded(&dest_for_remove)?;
                    if sha256_hex(&cur_bytes) != *expected_sha {
                        return Err(MonarrError::Policy(
                            "subtitle content changed before delete".into(),
                        ));
                    }
                    let unambiguous = discover_all_sidecars(&video_for_remove)
                        .iter()
                        .any(|sc| canonical_publication_path(&sc.path) == dest_for_remove);
                    if !unambiguous {
                        return Err(MonarrError::Policy(
                            "ambiguous sidecar path before delete".into(),
                        ));
                    }
                    if is_sub_ext {
                        std::fs::remove_file(&dest_for_remove)?;
                    }
                } else if std::fs::symlink_metadata(&dest_for_remove).is_ok()
                    || dest_for_remove.try_exists().unwrap_or(true)
                {
                    return Err(MonarrError::Policy(
                        "subtitle appeared before delete".into(),
                    ));
                }
                Ok(())
            })
            .await
        {
            if !ctx.is_claim_active().await {
                return Self::claim_lost_outcome();
            }
            return match e {
                MonarrError::Policy(_) | MonarrError::NotFound(_) => JobOutcome::Blocked {
                    reason: e.to_string(),
                },
                other => JobOutcome::Retry {
                    reason: other.to_string(),
                    retry_after: None,
                },
            };
        }

        JobOutcome::Succeeded {
            result_json: json!({
                "deleted": true,
                "track_id": track_id,
                "file_removed": file_removed,
            }),
        }
    }

    async fn execute_manual_upload(
        &self,
        ctx: &JobContext,
        job: &PostProcessJobRecord,
        media_file_id: &str,
        ctx_data: &LoadedMediaContext,
        auto_sync_enabled: bool,
    ) -> JobOutcome {
        let generated = captions::is_caption_job(&job.detail_json);
        let mut provider = "manual_upload";
        let raw_bytes: Vec<u8> = if generated {
            match captions::generate(ctx, job, ctx_data, media_file_id).await {
                Ok((bytes, source)) => {
                    provider = source;
                    bytes
                }
                Err(e) => {
                    if ctx.cancel.is_cancelled() || !ctx.is_claim_active().await {
                        return Self::claim_lost_outcome();
                    }
                    return JobOutcome::PermanentFail {
                        reason: e.to_string(),
                    };
                }
            }
        } else if let Some(b64) = job
            .detail_json
            .get("content_base64")
            .and_then(Value::as_str)
        {
            match decode_base64_standard(b64) {
                Ok(b) => b,
                Err(e) => {
                    return JobOutcome::PermanentFail {
                        reason: format!("invalid manual_upload base64 payload: {e}"),
                    };
                }
            }
        } else if let Some(txt) = job
            .detail_json
            .get("content")
            .or_else(|| job.detail_json.get("subtitle_text"))
            .and_then(Value::as_str)
        {
            if txt.len() > MAX_SUBTITLE_BYTES {
                return JobOutcome::PermanentFail {
                    reason: "manual_upload subtitle exceeds 4 MiB cap".into(),
                };
            }
            txt.as_bytes().to_vec()
        } else {
            return JobOutcome::PermanentFail {
                reason: "manual_upload job missing detail_json.content_base64 or content".into(),
            };
        };

        let lang = job
            .detail_json
            .get("language")
            .and_then(Value::as_str)
            .map(normalize_lang_code)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "en".to_string());
        let forced = job
            .detail_json
            .get("forced")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let hearing_impaired = job
            .detail_json
            .get("hearing_impaired")
            .or_else(|| job.detail_json.get("hi"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let decoded = match decode_subtitle_bytes_to_utf8(&raw_bytes, Some(&lang)) {
            Ok(v) => v,
            Err(e) => {
                return JobOutcome::PermanentFail {
                    reason: format!("manual_upload encoding decode failed: {e}"),
                };
            }
        };
        let utf8_content = decoded.content;
        let detected_enc = decoded.detected_encoding;

        let fmt = job
            .detail_json
            .get("format")
            .and_then(Value::as_str)
            .and_then(SidecarSubtitleFormat::parse_extension)
            .or_else(|| {
                if utf8_content.trim_start().starts_with("WEBVTT") {
                    Some(SidecarSubtitleFormat::Vtt)
                } else if utf8_content.contains("[Script Info]") {
                    Some(SidecarSubtitleFormat::Ass)
                } else {
                    Some(SidecarSubtitleFormat::Srt)
                }
            })
            .unwrap_or(SidecarSubtitleFormat::Srt);

        if let Err(e) = validate_subtitle_content(&utf8_content, fmt) {
            return JobOutcome::PermanentFail {
                reason: format!("invalid uploaded subtitle content: {e}"),
            };
        }

        let video_stem = ctx_data
            .video_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video");
        let parent = ctx_data
            .video_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let fname =
            canonical_sidecar_filename(video_stem, &lang, forced, hearing_impaired, fmt.as_str());
        let dest = parent.join(&fname);
        let track_id = format!("{media_file_id}:{fname}");
        match recover_interrupted_sidecar_for_key(ctx, &subtitle_publication_key(&dest)).await {
            Ok(RecoveryVerdict::Held(reason)) => return JobOutcome::Blocked { reason },
            Ok(RecoveryVerdict::PreservedManualEdit) => {
                return JobOutcome::Blocked {
                    reason: "preserved later manual subtitle edit".into(),
                };
            }
            Ok(RecoveryVerdict::ActiveOwner) => return Self::claim_lost_outcome(),
            Ok(
                RecoveryVerdict::None
                | RecoveryVerdict::RecoveredOriginal
                | RecoveryVerdict::RestoredOriginal,
            ) => {}
            Err(e) => {
                return JobOutcome::Retry {
                    reason: format!("manual_upload recovery check failed: {e}"),
                    retry_after: Some(Duration::from_secs(10)),
                };
            }
        }
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        if !self.verify_context(media_file_id, ctx_data).await {
            return JobOutcome::Blocked {
                reason: "media revision changed before sidecar write".into(),
            };
        }
        let target = SidecarInstallTarget {
            media_file_id: media_file_id.to_string(),
            catalog_item_id: ctx_data.catalog_item_id.clone(),
            track_id: Some(track_id.clone()),
        };
        if let Err(e) = install_sidecar_claimed_with_guard(
            ctx,
            &target,
            None,
            None,
            &ctx_data.video_path,
            &dest,
            utf8_content.as_bytes(),
            None,
            generated,
        )
        .await
        {
            if !ctx.is_claim_active().await {
                return Self::claim_lost_outcome();
            }
            if generated {
                return JobOutcome::PermanentFail {
                    reason: e.to_string(),
                };
            }
            return JobOutcome::Retry {
                reason: format!("manual_upload sidecar write failed: {e}"),
                retry_after: Some(Duration::from_secs(10)),
            };
        }
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        if !self.verify_context(media_file_id, ctx_data).await {
            return JobOutcome::Blocked {
                reason: "media revision changed before track install".into(),
            };
        }

        let content_sha = sha256_hex(utf8_content.as_bytes());
        let now = Utc::now();
        let track_row = SubtitleTrackRow {
            id: track_id.clone(),
            media_file_id: media_file_id.to_string(),
            catalog_item_id: ctx_data.catalog_item_id.clone(),
            path: dest.to_string_lossy().to_string(),
            language: lang.clone(),
            format: fmt.as_str().to_string(),
            forced,
            hearing_impaired,
            provider: Some(provider.to_string()),
            provider_sub_id: Some(job.id.clone()),
            release_name: job
                .detail_json
                .get("filename")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            score: (!generated).then_some(100),
            hash_matched: false,
            synced: false,
            sync_engine: "none".to_string(),
            sync_offset_ms: None,
            sync_error: None,
            size_bytes: utf8_content.len() as i64,
            sha256: Some(content_sha),
            created_at: now,
            updated_at: now,
        };
        let hist_row = SubtitleHistoryRow {
            id: format!("sh-up-{}-{}", track_id, now.timestamp_millis()),
            catalog_item_id: Some(ctx_data.catalog_item_id.clone()),
            media_file_id: Some(media_file_id.to_string()),
            action: if generated { "downloaded" } else { "uploaded" }.into(),
            language: lang.clone(),
            forced,
            hearing_impaired,
            provider: Some(provider.into()),
            provider_sub_id: Some(job.id.clone()),
            score: (!generated).then_some(100),
            sync_engine: Some("none".into()),
            detail_json: json!({
                "path": dest,
                "encoding": detected_enc,
                "bytes": utf8_content.len(),
            }),
            created_at: now,
        };
        if let Err(e) = ctx
            .install_in_claim(move |tx| {
                upsert_subtitle_track_tx(tx, &track_row)?;
                insert_subtitle_history_row(tx, &hist_row)?;
                Ok(())
            })
            .await
        {
            if !ctx.is_claim_active().await {
                return Self::claim_lost_outcome();
            }
            return JobOutcome::Retry {
                reason: format!("failed to persist manual_upload subtitle track: {e}"),
                retry_after: Some(Duration::from_secs(10)),
            };
        }

        if auto_sync_enabled {
            let _ = self
                .run_sync_for_track(
                    ctx,
                    &ctx_data.video_path,
                    &dest,
                    &target,
                    utf8_content.as_bytes(),
                )
                .await;
        }

        JobOutcome::Succeeded {
            result_json: json!({
                "uploaded": true,
                "provider": provider,
                "track_id": track_id,
                "path": dest,
                "language": lang,
                "format": fmt.as_str(),
            }),
        }
    }

    async fn execute_manual_candidate(
        &self,
        ctx: &JobContext,
        job: &PostProcessJobRecord,
        media_file_id: &str,
        ctx_data: &LoadedMediaContext,
        cand_val: &Value,
        auto_sync_enabled: bool,
    ) -> JobOutcome {
        let cand: SubtitleCandidate = match serde_json::from_value(cand_val.clone()) {
            Ok(c) => c,
            Err(e) => {
                return JobOutcome::PermanentFail {
                    reason: format!("invalid detail_json.candidate payload: {e}"),
                };
            }
        };
        let Some(prov) = self.providers.iter().find(|p| p.id() == cand.provider) else {
            return JobOutcome::PermanentFail {
                reason: format!("subtitle provider '{}' not registered", cand.provider),
            };
        };

        let season = job
            .detail_json
            .get("season")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .or(cand.season)
            .or(ctx_data.season);
        let episode = job
            .detail_json
            .get("episode")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .or(cand.episode)
            .or(ctx_data.episode);

        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        let dl = match prov.download(&cand, season, episode).await {
            Ok(d) => d,
            Err(ProviderError::NotConfigured(reason)) => {
                return JobOutcome::PermanentFail {
                    reason: format!(
                        "subtitle provider '{}' is not configured: {reason}",
                        cand.provider
                    ),
                };
            }
            Err(e) => {
                return JobOutcome::Retry {
                    reason: format!("manual candidate download failed ({}): {e}", cand.provider),
                    retry_after: None,
                };
            }
        };

        let video_stem = ctx_data
            .video_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video");
        let parent = ctx_data
            .video_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let norm_lang = normalize_lang_code(&cand.language);
        let fname = canonical_sidecar_filename(
            video_stem,
            &norm_lang,
            cand.forced,
            cand.hearing_impaired,
            dl.format.as_str(),
        );
        let dest = parent.join(&fname);
        let track_id = format!("{media_file_id}:{fname}");
        match recover_interrupted_sidecar_for_key(ctx, &subtitle_publication_key(&dest)).await {
            Ok(RecoveryVerdict::Held(reason)) => return JobOutcome::Blocked { reason },
            Ok(RecoveryVerdict::PreservedManualEdit) => {
                return JobOutcome::Blocked {
                    reason: "preserved later manual subtitle edit".into(),
                };
            }
            Ok(RecoveryVerdict::ActiveOwner) => return Self::claim_lost_outcome(),
            Ok(
                RecoveryVerdict::None
                | RecoveryVerdict::RecoveredOriginal
                | RecoveryVerdict::RestoredOriginal,
            ) => {}
            Err(e) => {
                return JobOutcome::Retry {
                    reason: format!("manual candidate recovery check failed: {e}"),
                    retry_after: Some(Duration::from_secs(10)),
                };
            }
        }
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        if !self.verify_context(media_file_id, ctx_data).await {
            return JobOutcome::Blocked {
                reason: "media revision changed before sidecar write".into(),
            };
        }
        let target = SidecarInstallTarget {
            media_file_id: media_file_id.to_string(),
            catalog_item_id: ctx_data.catalog_item_id.clone(),
            track_id: Some(track_id.clone()),
        };
        if let Err(e) = install_sidecar_claimed(
            ctx,
            &target,
            &ctx_data.video_path,
            &dest,
            dl.content.as_bytes(),
            None,
        )
        .await
        {
            if !ctx.is_claim_active().await {
                return Self::claim_lost_outcome();
            }
            return JobOutcome::Retry {
                reason: format!("manual candidate sidecar write failed: {e}"),
                retry_after: Some(Duration::from_secs(10)),
            };
        }
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        if !self.verify_context(media_file_id, ctx_data).await {
            return JobOutcome::Blocked {
                reason: "media revision changed before track install".into(),
            };
        }

        let content_sha = sha256_hex(dl.content.as_bytes());
        let now = Utc::now();
        let track_row = SubtitleTrackRow {
            id: track_id.clone(),
            media_file_id: media_file_id.to_string(),
            catalog_item_id: ctx_data.catalog_item_id.clone(),
            path: dest.to_string_lossy().to_string(),
            language: norm_lang.clone(),
            format: dl.format.as_str().to_string(),
            forced: cand.forced,
            hearing_impaired: cand.hearing_impaired,
            provider: Some(dl.provider.clone()),
            provider_sub_id: Some(dl.provider_sub_id.clone()),
            release_name: Some(cand.release_name.clone()),
            score: None,
            hash_matched: cand.moviehash_match,
            synced: false,
            sync_engine: "none".to_string(),
            sync_offset_ms: None,
            sync_error: None,
            size_bytes: dl.content.len() as i64,
            sha256: Some(content_sha),
            created_at: now,
            updated_at: now,
        };
        let hist_row = SubtitleHistoryRow {
            id: format!("sh-man-{}-{}", track_id, now.timestamp_millis()),
            catalog_item_id: Some(ctx_data.catalog_item_id.clone()),
            media_file_id: Some(media_file_id.to_string()),
            action: "downloaded".into(),
            language: norm_lang.clone(),
            forced: cand.forced,
            hearing_impaired: cand.hearing_impaired,
            provider: Some(dl.provider.clone()),
            provider_sub_id: Some(dl.provider_sub_id.clone()),
            score: None,
            sync_engine: Some("none".into()),
            detail_json: json!({ "path": dest, "manual_candidate": true }),
            created_at: now,
        };
        if let Err(e) = ctx
            .install_in_claim(move |tx| {
                upsert_subtitle_track_tx(tx, &track_row)?;
                insert_subtitle_history_row(tx, &hist_row)?;
                Ok(())
            })
            .await
        {
            if !ctx.is_claim_active().await {
                return Self::claim_lost_outcome();
            }
            return JobOutcome::Retry {
                reason: format!("failed to persist manual candidate subtitle track: {e}"),
                retry_after: Some(Duration::from_secs(10)),
            };
        }

        if auto_sync_enabled {
            let _ = self
                .run_sync_for_track(
                    ctx,
                    &ctx_data.video_path,
                    &dest,
                    &target,
                    dl.content.as_bytes(),
                )
                .await;
        }

        JobOutcome::Succeeded {
            result_json: json!({
                "acquired": [fname],
                "track_id": track_id,
                "provider": dl.provider,
                "manual_candidate": true,
            }),
        }
    }

    async fn execute_fetch(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
        if job
            .detail_json
            .get("blacklist_track_id")
            .and_then(Value::as_str)
            .is_some()
            || job.detail_json.get("action").and_then(Value::as_str) == Some("blacklist_track")
        {
            return self.execute_blacklist_track(ctx, job).await;
        }
        if job
            .detail_json
            .get("delete_track_id")
            .and_then(Value::as_str)
            .is_some()
            || job.detail_json.get("action").and_then(Value::as_str) == Some("delete_track")
        {
            return self.execute_delete_track(ctx, job).await;
        }

        let Some(ref media_file_id) = job.media_file_id else {
            return JobOutcome::PermanentFail {
                reason: "subtitle_fetch job missing media_file_id".into(),
            };
        };

        let ctx_data = match self
            .load_media_context(media_file_id, self.is_subtitle_search(job))
            .await
        {
            Ok(Some(v)) => v,
            Ok(None) => {
                return JobOutcome::PermanentFail {
                    reason: format!("media_file '{media_file_id}' not found"),
                };
            }
            Err(e) => {
                return JobOutcome::Retry {
                    reason: e.to_string(),
                    retry_after: None,
                };
            }
        };

        let upgrade_only = matches!(job.parsed_kind(), PostProcessJobKind::SubtitleUpgradeSweep);
        let scheduled_revision = job.detail_json["file_revision"].as_str();
        if upgrade_only
            && (scheduled_revision.is_none()
                || subtitle_file_revision(&ctx_data.video_path).as_deref() != scheduled_revision)
        {
            return JobOutcome::Succeeded {
                result_json: json!({"skipped": "media_revision_changed"}),
            };
        }
        if !upgrade_only && Self::is_auto_subtitle_job(job) {
            if let Some(expected_rev) = scheduled_revision {
                if subtitle_file_revision(&ctx_data.video_path).as_deref() != Some(expected_rev) {
                    return JobOutcome::Succeeded {
                        result_json: json!({"skipped": "media_revision_changed"}),
                    };
                }
            }
        }

        if captions::is_caption_job(&job.detail_json) {
            // Serialize the check and publication too. A second claim must
            // observe subtitles written while it was waiting for Whisper.
            let _transcript = if job.detail_json["action"] == "transcribe_audio" {
                Some(tokio::select! {
                    _ = ctx.cancel.cancelled() => return Self::claim_lost_outcome(),
                    lock = captions::ONE_TRANSCRIPT.lock() => lock,
                })
            } else {
                None
            };
            if job.detail_json["series"] == true {
                if !ctx.is_claim_active().await {
                    return Self::claim_lost_outcome();
                }
                match captions::series::already_covered(
                    &ctx.db,
                    media_file_id,
                    &ctx_data.video_path,
                    job.detail_json["language"].as_str().unwrap_or_default(),
                )
                .await
                {
                    Ok(true) => {
                        return JobOutcome::Succeeded {
                            result_json: json!({"skipped": "already_subtitled"}),
                        }
                    }
                    Ok(false) => {}
                    Err(e) => {
                        return JobOutcome::Blocked {
                            reason: e.to_string(),
                        }
                    }
                }
            }
            return self
                .execute_manual_upload(ctx, job, media_file_id, &ctx_data, false)
                .await;
        }
        if job.detail_json.get("source").and_then(Value::as_str) == Some("manual_upload")
            || job.detail_json.get("action").and_then(Value::as_str) == Some("manual_upload")
        {
            let auto_sync = resolve_effective_profile_for_item(&self.db, &ctx_data.catalog_item_id)
                .await
                .ok()
                .flatten()
                .is_some_and(|p| p.auto_sync_enabled);
            return self
                .execute_manual_upload(ctx, job, media_file_id, &ctx_data, auto_sync)
                .await;
        }

        if let Some(cand_val) = job.detail_json.get("candidate") {
            let auto_sync = resolve_effective_profile_for_item(&self.db, &ctx_data.catalog_item_id)
                .await
                .ok()
                .flatten()
                .is_some_and(|p| p.auto_sync_enabled);
            return self
                .execute_manual_candidate(ctx, job, media_file_id, &ctx_data, cand_val, auto_sync)
                .await;
        }

        if !self.is_auto_live_permitted(job) {
            return Self::auto_live_disabled_outcome(Vec::new(), Vec::new());
        }
        let orig_ctx = ctx;
        let guarded_ctx;
        let ctx = if Self::is_auto_subtitle_job(job) {
            if let Some(ref check) = self.auto_live_check {
                guarded_ctx = ctx.with_publish_check(Arc::clone(check));
                &guarded_ctx
            } else {
                ctx
            }
        } else {
            ctx
        };

        // Skip ChannelFeed unless item explicitly has a non-disabled profile.
        if ctx_data.media_kind == MediaKind::ChannelFeed {
            let item_prof =
                crate::providers::get_item_subtitle_profile(&self.db, &ctx_data.catalog_item_id)
                    .await
                    .ok()
                    .flatten();
            if item_prof.is_none_or(|p| p.disabled || p.profile_id.is_none()) {
                return JobOutcome::Succeeded {
                    result_json: json!({ "skipped": "channel_feed_without_explicit_profile" }),
                };
            }
        }

        let Some(profile) = resolve_effective_profile_for_item(&self.db, &ctx_data.catalog_item_id)
            .await
            .ok()
            .flatten()
        else {
            return JobOutcome::Succeeded {
                result_json: json!({ "skipped": "subtitle_profile_disabled" }),
            };
        };

        if !self.is_auto_live_permitted(job) {
            return Self::auto_live_disabled_outcome(Vec::new(), Vec::new());
        }
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        if !self.search_context_current(media_file_id, &ctx_data).await {
            return JobOutcome::Blocked {
                reason: "media revision changed before subtitle recovery".into(),
            };
        }
        match recover_interrupted_sidecars_for_media_file(orig_ctx, media_file_id).await {
            Ok(RecoveryVerdict::Held(reason)) => return JobOutcome::Blocked { reason },
            Ok(RecoveryVerdict::PreservedManualEdit) => {
                return JobOutcome::Blocked {
                    reason: "preserved later manual subtitle edit".into(),
                };
            }
            Ok(RecoveryVerdict::ActiveOwner) => return Self::claim_lost_outcome(),
            Ok(
                RecoveryVerdict::None
                | RecoveryVerdict::RecoveredOriginal
                | RecoveryVerdict::RestoredOriginal,
            ) => {}
            Err(e) => {
                return JobOutcome::Retry {
                    reason: format!("subtitle recovery check failed: {e}"),
                    retry_after: Some(Duration::from_secs(10)),
                };
            }
        }
        if !self.is_auto_live_permitted(job) {
            return Self::auto_live_disabled_outcome(Vec::new(), Vec::new());
        }
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        if !self.search_context_current(media_file_id, &ctx_data).await {
            return JobOutcome::Blocked {
                reason: "media revision changed during subtitle recovery".into(),
            };
        }
        let needs_audio = !profile.only_forced
            && profile
                .items
                .iter()
                .any(|item| item.audio_exclude && !item.forced);
        // Use one verified probe for audio and subtitles. The header fallback
        // has no audio information and would replace a stale FFprobe record.
        let (audio_languages, embedded_tracks) = if needs_audio {
            let path = ctx_data.video_path.clone();
            let current = tokio::task::spawn_blocking(move || file_mediainfo_fingerprint(&path))
                .await
                .ok()
                .flatten();
            let Some((_, summary)) = ctx_data
                .cached_probe
                .as_ref()
                .filter(|(fp, summary)| Some(fp) == current.as_ref() && unambiguous_audio(summary))
            else {
                return JobOutcome::Blocked {
                    reason: "audio exclusion requires current, unambiguous FFprobe languages"
                        .into(),
                };
            };
            (
                summary.audio_languages.as_slice(),
                summary.subtitle_tracks.clone(),
            )
        } else {
            let tracks =
                probe_embedded_tracks_for_search(&self.db, media_file_id, &ctx_data.video_path)
                    .await
                    .map(|probe| probe.tracks)
                    .unwrap_or_default();
            (&[][..], tracks)
        };

        // Account for local subtitles without mutating track ownership during a search.
        let path_for_scan = ctx_data.video_path.clone();
        let disk_sidecars =
            tokio::task::spawn_blocking(move || discover_all_sidecars(&path_for_scan))
                .await
                .unwrap_or_default();
        let now = Utc::now();
        if !self.is_auto_live_permitted(job) {
            return Self::auto_live_disabled_outcome(Vec::new(), Vec::new());
        }
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        if !self.search_context_current(media_file_id, &ctx_data).await {
            return JobOutcome::Blocked {
                reason: "media revision changed during sidecar scan".into(),
            };
        }
        let stored = list_subtitle_tracks_for_file(&self.db, media_file_id)
            .await
            .unwrap_or_default();
        let sidecars = merge_sidecar_rows(
            media_file_id,
            &ctx_data.catalog_item_id,
            &disk_sidecars,
            &stored,
            now,
        );
        let is_movie = matches!(ctx_data.media_kind, MediaKind::Movie);
        let mut wanted = dedupe_wanted_slots(evaluate_profile_for_file(
            &profile,
            audio_languages,
            &embedded_tracks,
            &sidecars,
            is_movie,
            now,
        ));
        if upgrade_only {
            // An upgrade sweep must never acquire a newly missing slot or
            // replace a track that changed since this job was scheduled.
            let slots = job.detail_json["upgrade_slots"].as_array();
            wanted
                .retain(|slot| slot.is_upgrade && slots.is_some_and(|s| s.contains(&json!(slot))));
        }
        if wanted.is_empty() {
            return JobOutcome::Succeeded {
                result_json: json!({ "acquired": 0, "status": "all_slots_satisfied" }),
            };
        }

        let hash_path = ctx_data.video_path.clone();
        let (moviehash, moviebytesize) =
            tokio::task::spawn_blocking(move || compute_opensubtitles_moviehash(&hash_path))
                .await
                .ok()
                .and_then(std::result::Result::ok)
                .map(|(h, sz)| (Some(h), Some(sz)))
                .unwrap_or((None, None));

        let mut acquired = Vec::new();
        let mut errors = Vec::new();
        let mut earliest_cooldown: Option<chrono::DateTime<Utc>> = None;
        let mut total_searched = 0usize;
        let mut unfilled_until = None;
        let mut evaluated_languages = Vec::new();
        let video_stem = ctx_data
            .video_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video")
            .to_string();
        let parent = ctx_data
            .video_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();

        let eff_season = job
            .detail_json
            .get("season")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .or(ctx_data.season);
        let eff_episode = job
            .detail_json
            .get("episode")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .or(ctx_data.episode);

        for (slot_idx, slot) in wanted.iter().enumerate() {
            if !self.is_auto_live_permitted(job) {
                return Self::auto_live_disabled_outcome(acquired, errors);
            }
            if !ctx.is_claim_active().await {
                return Self::claim_lost_outcome();
            }
            let _ = ctx
                .update_progress(json!({
                    "step": "searching",
                    "lang": slot.lang,
                    "slot": slot_idx + 1,
                    "total": wanted.len(),
                }))
                .await;

            if !self.search_context_current(media_file_id, &ctx_data).await {
                return JobOutcome::Blocked {
                    reason: "media revision changed before subtitle search".into(),
                };
            }
            let q = SubtitleSearchQuery {
                media_file_id: media_file_id.clone(),
                catalog_item_id: ctx_data.catalog_item_id.clone(),
                media_kind: ctx_data.media_kind,
                title: ctx_data.title.clone(),
                year: ctx_data.year,
                season: eff_season,
                episode: eff_episode,
                imdb_id: ctx_data.imdb_id.clone(),
                tmdb_id: ctx_data.tmdb_id,
                tvdb_id: ctx_data.tvdb_id,
                language: slot.lang.clone(),
                forced: slot.forced,
                hi_policy: slot.hi,
                moviehash: moviehash.clone(),
                moviebytesize,
                video_path: Some(ctx_data.video_path.clone()),
                release_name: ctx_data.scene_name.clone(),
                release_group: ctx_data.release_group.clone(),
                edition: ctx_data.edition.clone(),
                quality_label: ctx_data.quality_label.clone(),
            };

            let search_summary = search_providers_parallel_with_status(
                &self.db,
                &self.providers,
                &q,
                Some(&profile),
            )
            .await;
            if !evaluated_languages.contains(&slot.lang) {
                evaluated_languages.push(slot.lang.clone());
            }
            let mut wait_until = search_summary.opensubtitles_wait_until;
            let before = acquired.len();
            total_searched += search_summary.searched_count;
            if let Some(until) = search_summary.deferred_backoff_until {
                earliest_cooldown = Some(earliest_cooldown.map_or(until, |cur| cur.min(until)));
            }
            for (pid, err) in search_summary.diagnostics {
                errors.push(format!("{pid}: {err}"));
            }
            let scored = search_summary.candidates;

            let eligible = scored.into_iter().filter(|s| {
                if !s.meets_threshold {
                    return false;
                }
                if slot.is_upgrade {
                    let old_score = slot.existing_score.unwrap_or(0);
                    let hash_upgrade = !slot.existing_hash_matched && s.candidate.moviehash_match;
                    let delta_upgrade = s.breakdown.score_pct
                        >= old_score.saturating_add(profile.upgrade_min_delta.max(1));
                    hash_upgrade || delta_upgrade
                } else {
                    true
                }
            });

            let mut seen = HashSet::new();
            let mut limited = HashSet::new();
            let mut attempts = 0;
            for chosen in eligible {
                let c = &chosen.candidate;
                if attempts >= 3 {
                    break;
                }
                if limited.contains(&c.provider)
                    || !seen.insert((c.provider.clone(), c.provider_sub_id.clone()))
                {
                    continue;
                }
                let Some(prov) = self
                    .providers
                    .iter()
                    .find(|p| p.id() == chosen.candidate.provider)
                else {
                    continue;
                };
                if !self.is_auto_live_permitted(job) {
                    return Self::auto_live_disabled_outcome(acquired, errors);
                }
                if !ctx.is_claim_active().await {
                    return Self::claim_lost_outcome();
                }
                attempts += 1;
                match prov.download(&chosen.candidate, q.season, q.episode).await {
                    Ok(dl) => {
                        let fname = canonical_sidecar_filename(
                            &video_stem,
                            &slot.lang,
                            chosen.candidate.forced,
                            chosen.candidate.hearing_impaired,
                            dl.format.as_str(),
                        );
                        let dest = parent.join(&fname);
                        if validate_subtitle_content(&dl.content, dl.format).is_err() {
                            continue;
                        }
                        let mut expected_old_bytes: Option<Vec<u8>> = None;
                        let mut replaced_old_track: Option<(String, PathBuf, Option<String>)> =
                            None;
                        if slot.is_upgrade {
                            let Some(track_id) = slot.existing_track_id.as_deref() else {
                                continue;
                            };
                            let Ok(Some(track)) = get_subtitle_track(&self.db, track_id).await
                            else {
                                continue;
                            };
                            if upgrade_only {
                                let revision =
                                    job.detail_json["track_revisions"][track_id].as_str();
                                if revision.is_none()
                                    || subtitle_file_revision(Path::new(&track.path)).as_deref()
                                        != revision
                                {
                                    continue;
                                }
                            }
                            if let Some(expected_sha) = track.sha256.as_deref() {
                                let disk_sha = read_subtitle_bytes_bounded(Path::new(&track.path))
                                    .ok()
                                    .map(|b| sha256_hex(&b));
                                if disk_sha.as_deref() != Some(expected_sha) {
                                    continue;
                                }
                            }
                            if track.score != slot.existing_score
                                || track.hash_matched
                                || track.media_file_id != *media_file_id
                                || matches!(
                                    track.provider.as_deref(),
                                    Some("manual_upload" | "manual" | "disk")
                                )
                                || (upgrade_only
                                    && subtitle_file_revision(&ctx_data.video_path).as_deref()
                                        != scheduled_revision)
                            {
                                continue;
                            }
                            // Do not replace another variant or an untracked file when
                            // a provider returns a different format or HI flag.
                            if dest != Path::new(&track.path) && dest.try_exists().unwrap_or(true) {
                                continue;
                            }
                            if dest == Path::new(&track.path) {
                                expected_old_bytes = read_subtitle_bytes_bounded(&dest).ok();
                            } else {
                                replaced_old_track = Some((
                                    track.id.clone(),
                                    PathBuf::from(&track.path),
                                    track.sha256.clone(),
                                ));
                            }
                        }
                        if !self.is_auto_live_permitted(job) {
                            return Self::auto_live_disabled_outcome(acquired, errors);
                        }
                        if !ctx.is_claim_active().await {
                            return Self::claim_lost_outcome();
                        }
                        if !self.verify_context(media_file_id, &ctx_data).await {
                            return JobOutcome::Blocked {
                                reason: "media revision changed before sidecar write".into(),
                            };
                        }
                        if !self.is_auto_live_permitted(job) {
                            return Self::auto_live_disabled_outcome(acquired, errors);
                        }
                        let track_id = format!("{media_file_id}:{fname}");
                        let install_target = SidecarInstallTarget {
                            media_file_id: media_file_id.clone(),
                            catalog_item_id: ctx_data.catalog_item_id.clone(),
                            track_id: Some(track_id.clone()),
                        };
                        if let Err(e) = install_sidecar_claimed(
                            ctx,
                            &install_target,
                            &ctx_data.video_path,
                            &dest,
                            dl.content.as_bytes(),
                            expected_old_bytes.as_deref(),
                        )
                        .await
                        {
                            if !self.is_auto_live_permitted(job) {
                                let _ = recover_interrupted_sidecars_for_media_file(
                                    orig_ctx,
                                    media_file_id,
                                )
                                .await;
                                return Self::auto_live_disabled_outcome(acquired, errors);
                            }
                            if !ctx.is_claim_active().await {
                                return Self::claim_lost_outcome();
                            }
                            errors.push(format!("{}: {e}", dl.provider));
                            continue;
                        }
                        {
                            if !self.is_auto_live_permitted(job) {
                                return Self::auto_live_disabled_outcome(acquired, errors);
                            }
                            if !ctx.is_claim_active().await {
                                return Self::claim_lost_outcome();
                            }
                            if !self.verify_context(media_file_id, &ctx_data).await {
                                return JobOutcome::Blocked {
                                    reason: "media revision changed before track install".into(),
                                };
                            }
                            let content_sha = sha256_hex(dl.content.as_bytes());
                            let track_row = SubtitleTrackRow {
                                id: track_id.clone(),
                                media_file_id: media_file_id.clone(),
                                catalog_item_id: ctx_data.catalog_item_id.clone(),
                                path: dest.to_string_lossy().to_string(),
                                language: normalize_lang_code(&slot.lang),
                                format: dl.format.as_str().to_string(),
                                forced: chosen.candidate.forced,
                                hearing_impaired: chosen.candidate.hearing_impaired,
                                provider: Some(dl.provider.clone()),
                                provider_sub_id: Some(dl.provider_sub_id.clone()),
                                release_name: Some(chosen.candidate.release_name.clone()),
                                score: Some(chosen.breakdown.score_pct),
                                hash_matched: chosen.candidate.moviehash_match,
                                synced: false,
                                sync_engine: "none".to_string(),
                                sync_offset_ms: None,
                                sync_error: None,
                                size_bytes: dl.content.len() as i64,
                                sha256: Some(content_sha),
                                created_at: Utc::now(),
                                updated_at: Utc::now(),
                            };
                            let hist_row = SubtitleHistoryRow {
                                id: format!("sh-{}-{}", track_id, Utc::now().timestamp_millis()),
                                catalog_item_id: Some(ctx_data.catalog_item_id.clone()),
                                media_file_id: Some(media_file_id.clone()),
                                action: if slot.is_upgrade {
                                    "upgraded".into()
                                } else {
                                    "downloaded".into()
                                },
                                language: normalize_lang_code(&slot.lang),
                                forced: chosen.candidate.forced,
                                hearing_impaired: chosen.candidate.hearing_impaired,
                                provider: Some(dl.provider.clone()),
                                provider_sub_id: Some(dl.provider_sub_id.clone()),
                                score: Some(chosen.breakdown.score_pct),
                                sync_engine: Some("none".into()),
                                detail_json: json!({ "path": dest }),
                                created_at: Utc::now(),
                            };
                            let video_path_for_old = ctx_data.video_path.clone();
                            let old_to_remove = replaced_old_track.clone();
                            if let Err(e) = ctx
                                .install_in_claim(move |tx| {
                                    upsert_subtitle_track_tx(tx, &track_row)?;
                                    insert_subtitle_history_row(tx, &hist_row)?;
                                    if let Some((old_tid, old_path, old_sha)) = old_to_remove {
                                        let safe_old = validate_sidecar_target_path(
                                            &video_path_for_old,
                                            &old_path,
                                        );
                                        if let Ok(validated_old) = safe_old {
                                            match std::fs::symlink_metadata(&validated_old) {
                                                Ok(meta) if meta.file_type().is_file() => {
                                                    let sha_ok = old_sha.as_deref().is_none_or(
                                                        |exp| {
                                                            read_subtitle_bytes_bounded(
                                                                &validated_old,
                                                            )
                                                            .ok()
                                                            .map(|b| sha256_hex(&b))
                                                            .as_deref()
                                                                == Some(exp)
                                                        },
                                                    );
                                                    if sha_ok {
                                                        match std::fs::remove_file(&validated_old) {
                                                            Ok(()) => {
                                                                delete_subtitle_track_tx(
                                                                    tx, &old_tid,
                                                                )?;
                                                            }
                                                            Err(err)
                                                                if err.kind()
                                                                    == std::io::ErrorKind::NotFound =>
                                                            {
                                                                delete_subtitle_track_tx(
                                                                    tx, &old_tid,
                                                                )?;
                                                            }
                                                            Err(err) => {
                                                                tracing::warn!(
                                                                    error = %err,
                                                                    "failed to remove superseded subtitle variant"
                                                                );
                                                            }
                                                        }
                                                    } else {
                                                        tracing::warn!(
                                                            "preserving concurrently modified superseded subtitle variant"
                                                        );
                                                    }
                                                }
                                                Err(err)
                                                    if err.kind()
                                                        == std::io::ErrorKind::NotFound =>
                                                {
                                                    delete_subtitle_track_tx(tx, &old_tid)?;
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                    Ok(())
                                })
                                .await
                            {
                                if !ctx.is_claim_active().await {
                                    return Self::claim_lost_outcome();
                                }
                                return JobOutcome::Retry {
                                    reason: format!("failed to persist fetched subtitle track: {e}"),
                                    retry_after: Some(Duration::from_secs(10)),
                                };
                            }

                            if profile.auto_sync_enabled {
                                let _ = self
                                    .run_sync_for_track(
                                        ctx,
                                        &ctx_data.video_path,
                                        &dest,
                                        &install_target,
                                        dl.content.as_bytes(),
                                    )
                                    .await;
                                if !self.is_auto_live_permitted(job) {
                                    let _ = recover_interrupted_sidecars_for_media_file(
                                        orig_ctx,
                                        media_file_id,
                                    )
                                    .await;
                                    acquired.push(fname);
                                    return Self::auto_live_disabled_outcome(acquired, errors);
                                }
                            }
                            acquired.push(fname);
                            break;
                        }
                    }
                    Err(ProviderError::NotConfigured(_)) => {}
                    Err(e) => {
                        let pid = &chosen.candidate.provider;
                        let msg = e.to_string();
                        let explicit = match &e {
                            ProviderError::RateLimited {
                                retry_after,
                                daily_reset_at,
                                ..
                            } => {
                                limited.insert(pid.clone());
                                let until = (*daily_reset_at)
                                    .or_else(|| {
                                        retry_after
                                            .and_then(|d| chrono::Duration::from_std(d).ok())
                                            .and_then(|d| Utc::now().checked_add_signed(d))
                                    })
                                    .unwrap_or_else(|| Utc::now() + chrono::Duration::minutes(15));
                                if pid == "opensubtitles" {
                                    wait_until = Some(until);
                                }
                                Some(until)
                            }
                            _ => None,
                        };
                        if !(pid == "opensubtitles" && explicit.is_some()) {
                            if let Ok(until) =
                                record_subtitle_provider_failure(&self.db, pid, &msg, explicit)
                                    .await
                            {
                                earliest_cooldown =
                                    Some(earliest_cooldown.map_or(until, |cur| cur.min(until)));
                            }
                        }
                        errors.push(format!("{pid}: {msg}"));
                    }
                }
            }
            // A different provider can still fill this slot during a quota hold.
            if before == acquired.len() && !slot.is_upgrade {
                unfilled_until = unfilled_until.max(wait_until);
            }
        }

        // Preserve the claim's retry allowance across daily resets, including
        // partial success. The next pass re-evaluates audio and existing tracks.
        if let Some(until) = unfilled_until {
            return JobOutcome::Defer {
                reason: "opensubtitles: waiting for provider cooldown on missing languages".into(),
                retry_after: (until - Utc::now())
                    .to_std()
                    .unwrap_or(Duration::from_secs(1))
                    .saturating_add(compute_job_stagger_secs(&job.id, 15)),
            };
        }
        if acquired.is_empty() && !errors.is_empty() {
            let retry_after = earliest_cooldown.map(|until| {
                let remaining = (until - Utc::now())
                    .to_std()
                    .unwrap_or(Duration::from_secs(1));
                remaining.saturating_add(compute_job_stagger_secs(&job.id, 15))
            });
            return JobOutcome::Retry {
                reason: errors.join("; "),
                retry_after,
            };
        }

        if acquired.is_empty() {
            if let Some(until) = earliest_cooldown {
                let remaining = (until - Utc::now())
                    .to_std()
                    .unwrap_or(Duration::from_secs(1));
                let delay = remaining.saturating_add(compute_job_stagger_secs(&job.id, 15));
                return JobOutcome::Defer {
                    reason: if total_searched == 0 {
                        "all configured subtitle providers in cooldown".to_string()
                    } else {
                        "configured subtitle provider in cooldown".to_string()
                    },
                    retry_after: delay,
                };
            }
        }

        JobOutcome::Succeeded {
            result_json: json!({
                "acquired": acquired,
                "errors": errors,
                "evaluated_languages": evaluated_languages,
            }),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_sync_for_track_with_options(
        &self,
        ctx: &JobContext,
        video_path: &Path,
        sidecar_path: &Path,
        install_target: &SidecarInstallTarget,
        track_guard: Option<&TrackInstallGuard>,
        expected_pre_sync_bytes: Option<&[u8]>,
        audio_stream_index: Option<u32>,
    ) -> Option<SyncOutcome> {
        if !ctx.is_claim_active().await {
            return None;
        }
        let engine = match audio_stream_index {
            Some(index) => self.sync_engine.clone().with_audio_stream_index(index),
            None => self.sync_engine.clone(),
        };
        let outcome = engine
            .sync_sidecar_with_claim_and_target(
                video_path,
                sidecar_path,
                None,
                Some(ctx),
                Some(install_target),
                track_guard,
                expected_pre_sync_bytes,
            )
            .await;
        if !ctx.is_claim_active().await {
            return None;
        }
        Some(outcome)
    }

    async fn run_sync_for_track(
        &self,
        ctx: &JobContext,
        video_path: &Path,
        sidecar_path: &Path,
        install_target: &SidecarInstallTarget,
        fetched_bytes: &[u8],
    ) -> Option<SyncOutcome> {
        let outcome = self
            .run_sync_for_track_with_options(
                ctx,
                video_path,
                sidecar_path,
                install_target,
                None,
                Some(fetched_bytes),
                None,
            )
            .await?;
        // A replacement already saved its result and changed the hash. Record
        // unchanged or failed timing only if the originally fetched row remains.
        let sync = FetchedSubtitleSync {
            target: install_target.clone(),
            path: sidecar_path.to_string_lossy().into_owned(),
            input_sha256: sha256_hex(fetched_bytes),
            outcome: outcome.clone(),
        };
        ctx.install_in_claim(move |tx| sync.record(tx, None))
            .await
            .ok()?;
        Some(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    async fn verify_sync_assertions(
        &self,
        job: &PostProcessJobRecord,
        track: &SubtitleTrackRow,
        expected_track_path: Option<&str>,
        expected_track_updated_at: Option<chrono::DateTime<Utc>>,
        expected_media_sha256: Option<&str>,
        expected_track_sha256: Option<&str>,
        check_disk_bytes: bool,
    ) -> std::result::Result<(PathBuf, Option<Vec<u8>>), JobOutcome> {
        let Some(video_path) = self.verified_track_source(job, track).await else {
            return Err(JobOutcome::Blocked {
                reason: "unverified subtitle source".into(),
            });
        };
        if let Some(exp_path) = expected_track_path {
            if Path::new(exp_path) != Path::new(&track.path) {
                return Err(JobOutcome::Blocked {
                    reason: "subtitle track path changed before sync".into(),
                });
            }
        }
        if let Some(exp_updated_at) = expected_track_updated_at {
            if track.updated_at != exp_updated_at {
                return Err(JobOutcome::Blocked {
                    reason: "subtitle track updated_at changed before sync".into(),
                });
            }
        }
        if let (Some(exp_sha), Some(stored_sha)) = (expected_track_sha256, track.sha256.as_deref())
        {
            if stored_sha != exp_sha {
                return Err(JobOutcome::Blocked {
                    reason: "subtitle track stored digest mismatch before sync".into(),
                });
            }
        }
        if let Some(exp_sha) = expected_media_sha256 {
            let actual_sha = match self
                .db
                .verified_media_file_revision(&track.media_file_id)
                .await
            {
                Ok(Some((_, revision))) => revision.sha256(),
                Ok(None) => {
                    return Err(JobOutcome::Blocked {
                        reason: "unverified subtitle source".into(),
                    });
                }
                Err(e) => {
                    return Err(JobOutcome::Retry {
                        reason: e.to_string(),
                        retry_after: None,
                    });
                }
            };
            if !actual_sha.eq_ignore_ascii_case(exp_sha) {
                return Err(JobOutcome::Blocked {
                    reason: "media digest changed before sync".into(),
                });
            }
        }
        if check_disk_bytes {
            let sidecar_path = Path::new(&track.path);
            let meta = match std::fs::symlink_metadata(sidecar_path) {
                Ok(m) => m,
                Err(e) => {
                    return Err(JobOutcome::Blocked {
                        reason: format!("subtitle sidecar unavailable before sync: {e}"),
                    });
                }
            };
            if !meta.file_type().is_file() {
                return Err(JobOutcome::Blocked {
                    reason: "sidecar target must be a regular file".into(),
                });
            }
            let disk_bytes = match read_subtitle_bytes_bounded(sidecar_path) {
                Ok(b) => b,
                Err(e) => {
                    return Err(JobOutcome::Blocked {
                        reason: e.to_string(),
                    });
                }
            };
            let disk_sha = sha256_hex(&disk_bytes);
            if let Some(exp_sha) = expected_track_sha256 {
                if disk_sha != exp_sha {
                    return Err(JobOutcome::Blocked {
                        reason: "subtitle track digest changed before sync".into(),
                    });
                }
            }
            if let Some(stored_sha) = track.sha256.as_deref() {
                if disk_sha != stored_sha {
                    return Err(JobOutcome::Blocked {
                        reason: "subtitle content changed on disk before sync".into(),
                    });
                }
            }
            return Ok((video_path, Some(disk_bytes)));
        }
        Ok((video_path, None))
    }

    async fn record_sync_outcome_in_claim(
        ctx: &JobContext,
        pub_key: &str,
        verify_dest: Option<(&Path, &str)>,
        track: &SubtitleTrackRow,
        outcome: &SyncOutcome,
        installed: Option<(String, i64)>,
        require_unrecorded_sync_receipt: bool,
    ) -> std::result::Result<(), JobOutcome> {
        let now = Utc::now();
        let history_row = SubtitleHistoryRow {
            id: format!("sh-sync-{}-{}", track.id, now.timestamp_millis()),
            catalog_item_id: Some(track.catalog_item_id.clone()),
            media_file_id: Some(track.media_file_id.clone()),
            action: if outcome.synced {
                "synced".into()
            } else {
                "sync_failed".into()
            },
            language: track.language.clone(),
            forced: track.forced,
            hearing_impaired: track.hearing_impaired,
            provider: track.provider.clone(),
            provider_sub_id: track.provider_sub_id.clone(),
            score: track.score,
            sync_engine: Some(outcome.sync_engine.clone()),
            detail_json: json!({
                "offset_ms": outcome.sync_offset_ms,
                "error": outcome.error,
            }),
            created_at: now,
        };
        let pub_key_for_tx = pub_key.to_string();
        let job_id_for_tx = ctx.job_id.clone();
        let track_for_tx = track.clone();
        let outcome_for_tx = outcome.clone();
        let installed_for_tx = installed;
        let verify_dest_for_tx = verify_dest.map(|(p, r)| (p.to_path_buf(), r.to_string()));
        if let Err(e) = ctx
            .install_in_claim(move |tx| {
                let _lock = verify_dest_for_tx
                    .as_ref()
                    .map(|_| crate::subtitles::sidecar_commit_lock());
                if let Some((ref dest_p, ref expected_rev)) = verify_dest_for_tx {
                    if subtitle_file_revision(dest_p).as_deref() != Some(expected_rev.as_str()) {
                        return Err(MonarrError::Policy(
                            "subtitle sidecar revision changed before sync record".into(),
                        ));
                    }
                    let bytes = read_subtitle_bytes_bounded(dest_p)?;
                    let expected_sha = installed_for_tx
                        .as_ref()
                        .map(|(sha, _)| sha.as_str())
                        .ok_or_else(|| {
                            MonarrError::Policy("missing installed digest for sync recovery".into())
                        })?;
                    if sha256_hex(&bytes) != expected_sha {
                        return Err(MonarrError::Policy(
                            "subtitle sidecar digest changed before sync record".into(),
                        ));
                    }
                }
                let mut receipt_to_mark: Option<SubtitlePublicationReceipt> = None;
                if let Some((ref expected_sha, _)) = installed_for_tx {
                    let key_json: Option<String> = tx
                        .query_row(
                            "SELECT value_json FROM kv_settings WHERE key = ?1",
                            params![&pub_key_for_tx],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(raw) = key_json {
                        let receipt: SubtitlePublicationReceipt = serde_json::from_str(&raw)
                            .map_err(|_| {
                                MonarrError::Policy("corrupt subtitle publication receipt".into())
                            })?;
                        if receipt.job_id == job_id_for_tx {
                            if receipt.state != "committed"
                                || receipt.staged_sha256 != *expected_sha
                            {
                                return Err(MonarrError::Policy(
                                    "subtitle output does not match committed receipt".into(),
                                ));
                            }
                            if require_unrecorded_sync_receipt {
                                let Some(ref sync_rec) = receipt.sync_record else {
                                    return Err(MonarrError::Policy(
                                        "committed subtitle receipt missing sync recovery metadata"
                                            .into(),
                                    ));
                                };
                                if sync_rec.recorded {
                                    return Err(MonarrError::Policy(
                                        "subtitle sync result already recorded".into(),
                                    ));
                                }
                            }
                            if receipt.sync_record.is_some() {
                                receipt_to_mark = Some(receipt);
                            }
                        } else if require_unrecorded_sync_receipt {
                            return Err(MonarrError::Policy(
                                "subtitle publication receipt owner changed before sync record"
                                    .into(),
                            ));
                        }
                    } else if require_unrecorded_sync_receipt {
                        return Err(MonarrError::Policy(
                            "missing committed subtitle publication receipt".into(),
                        ));
                    }
                }
                record_track_sync_result_tx(
                    tx,
                    &track_for_tx,
                    &outcome_for_tx,
                    &history_row,
                    installed_for_tx
                        .as_ref()
                        .map(|(sha, sz)| (sha.as_str(), *sz)),
                )?;
                if let Some(mut receipt) = receipt_to_mark {
                    if let Some(ref mut sync_rec) = receipt.sync_record {
                        sync_rec.recorded = true;
                    }
                    let now_s = Utc::now().to_rfc3339();
                    receipt.updated_at = now_s.clone();
                    let val_s = serde_json::to_string(&receipt)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.execute(
                        "UPDATE kv_settings SET value_json = ?1, updated_at = ?2 WHERE key = ?3",
                        params![val_s, now_s, &pub_key_for_tx],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                Ok(())
            })
            .await
        {
            if !ctx.is_claim_active().await {
                return Err(Self::claim_lost_outcome());
            }
            return Err(match e {
                MonarrError::Policy(_) | MonarrError::NotFound(_) => JobOutcome::Blocked {
                    reason: e.to_string(),
                },
                other => JobOutcome::Retry {
                    reason: other.to_string(),
                    retry_after: None,
                },
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn resume_committed_sync(
        &self,
        ctx: &JobContext,
        job: &PostProcessJobRecord,
        track: &SubtitleTrackRow,
        sidecar_path: &Path,
        pub_key: &str,
        receipt: SubtitlePublicationReceipt,
        expected_track_path: Option<&str>,
        expected_track_updated_at: Option<chrono::DateTime<Utc>>,
        expected_media_sha256: Option<&str>,
        expected_track_sha256: Option<&str>,
    ) -> JobOutcome {
        let Some(video_path) = self.verified_track_source(job, track).await else {
            return JobOutcome::Blocked {
                reason: "unverified subtitle source".into(),
            };
        };
        if let Some(exp_path) = expected_track_path {
            if Path::new(exp_path) != Path::new(&track.path) {
                return JobOutcome::Blocked {
                    reason: "subtitle track path changed before sync recovery".into(),
                };
            }
        }
        if let Some(exp_sha) = expected_media_sha256 {
            let actual_sha = match self
                .db
                .verified_media_file_revision(&track.media_file_id)
                .await
            {
                Ok(Some((_, revision))) => revision.sha256(),
                Ok(None) => {
                    return JobOutcome::Blocked {
                        reason: "unverified subtitle source".into(),
                    };
                }
                Err(e) => {
                    return JobOutcome::Retry {
                        reason: e.to_string(),
                        retry_after: None,
                    };
                }
            };
            if !actual_sha.eq_ignore_ascii_case(exp_sha) {
                return JobOutcome::Blocked {
                    reason: "media digest changed before sync recovery".into(),
                };
            }
        }
        if receipt.media_file_id != track.media_file_id
            || receipt.catalog_item_id != track.catalog_item_id
            || receipt.track_id.as_deref() != Some(track.id.as_str())
            || Path::new(&receipt.video_path) != video_path
            || canonical_publication_path(Path::new(&receipt.dest_path))
                != canonical_publication_path(sidecar_path)
            || subtitle_file_revision(&video_path).as_deref()
                != Some(receipt.video_revision.as_str())
        {
            return JobOutcome::Blocked {
                reason: "committed subtitle receipt ownership or media mismatch".into(),
            };
        }
        let Some(expected_dest_rev) = receipt
            .dest_revision
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return JobOutcome::Blocked {
                reason: "committed subtitle receipt missing destination revision".into(),
            };
        };
        let Some(sync_rec) = receipt.sync_record.as_ref() else {
            return JobOutcome::Blocked {
                reason: "committed subtitle receipt missing sync recovery metadata".into(),
            };
        };
        let is_lower_sha =
            |s: &str| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !sync_rec.outcome.synced
            || sync_rec.installed_sha256 != receipt.staged_sha256
            || !is_lower_sha(&sync_rec.installed_sha256)
            || !is_lower_sha(&sync_rec.expected_input_sha256)
            || sync_rec.installed_size_bytes < 0
        {
            return JobOutcome::Blocked {
                reason: "committed subtitle sync metadata invalid".into(),
            };
        }
        let Ok(rec_track_updated_at) =
            chrono::DateTime::parse_from_rfc3339(&sync_rec.expected_track_updated_at)
                .map(|dt| dt.with_timezone(&Utc))
        else {
            return JobOutcome::Blocked {
                reason: "committed subtitle sync metadata has invalid track version".into(),
            };
        };
        if let Some(exp_ts) = expected_track_updated_at {
            if exp_ts != rec_track_updated_at {
                return JobOutcome::Blocked {
                    reason: "subtitle track updated_at assertion mismatch during sync recovery"
                        .into(),
                };
            }
        }
        if let Some(exp_sha) = expected_track_sha256 {
            if exp_sha != sync_rec.expected_input_sha256 {
                return JobOutcome::Blocked {
                    reason: "subtitle track digest assertion mismatch during sync recovery".into(),
                };
            }
        }

        let meta = match std::fs::symlink_metadata(sidecar_path) {
            Ok(m) => m,
            Err(e) => {
                return JobOutcome::Blocked {
                    reason: format!("committed subtitle unavailable during sync recovery: {e}"),
                };
            }
        };
        if !meta.file_type().is_file() {
            return JobOutcome::Blocked {
                reason: "committed subtitle must be a regular file".into(),
            };
        }
        if subtitle_file_revision(sidecar_path).as_deref() != Some(expected_dest_rev) {
            return JobOutcome::Blocked {
                reason: "subtitle sidecar revision changed after sync commit".into(),
            };
        }
        let disk_bytes = match read_subtitle_bytes_bounded(sidecar_path) {
            Ok(b) => b,
            Err(e) => {
                return JobOutcome::Blocked {
                    reason: format!("committed subtitle unreadable during sync recovery: {e}"),
                };
            }
        };
        if sha256_hex(&disk_bytes) != sync_rec.installed_sha256
            || i64::try_from(disk_bytes.len()) != Ok(sync_rec.installed_size_bytes)
        {
            return JobOutcome::Blocked {
                reason: "subtitle sidecar content changed after sync commit".into(),
            };
        }

        if sync_rec.recorded {
            if track.synced != sync_rec.outcome.synced
                || track.sync_engine != sync_rec.outcome.sync_engine
                || track.sync_offset_ms != sync_rec.outcome.sync_offset_ms
                || track.sha256.as_deref() != Some(sync_rec.installed_sha256.as_str())
                || track.size_bytes != sync_rec.installed_size_bytes
            {
                return JobOutcome::Blocked {
                    reason: "subtitle track state diverged from recorded sync receipt".into(),
                };
            }
            return JobOutcome::Succeeded {
                result_json: serde_json::to_value(&sync_rec.outcome).unwrap_or_else(|_| json!({})),
            };
        }

        if track.updated_at != rec_track_updated_at {
            return JobOutcome::Blocked {
                reason: "subtitle track updated_at changed before sync recovery".into(),
            };
        }
        if let Some(stored_sha) = track.sha256.as_deref() {
            if stored_sha != sync_rec.expected_input_sha256 {
                return JobOutcome::Blocked {
                    reason: "subtitle track stored digest mismatch before sync recovery".into(),
                };
            }
        }

        if let Err(outcome) = Self::record_sync_outcome_in_claim(
            ctx,
            pub_key,
            Some((sidecar_path, expected_dest_rev)),
            track,
            &sync_rec.outcome,
            Some((
                sync_rec.installed_sha256.clone(),
                sync_rec.installed_size_bytes,
            )),
            true,
        )
        .await
        {
            return outcome;
        }
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        JobOutcome::Succeeded {
            result_json: serde_json::to_value(&sync_rec.outcome).unwrap_or_else(|_| json!({})),
        }
    }
    async fn execute_sync_paths(
        &self,
        ctx: &JobContext,
        job: &PostProcessJobRecord,
        video_path_raw: &str,
        sidecar_path_raw: &str,
        audio_stream_index: Option<u32>,
    ) -> JobOutcome {
        let video_path = PathBuf::from(video_path_raw);
        let sidecar_path = PathBuf::from(sidecar_path_raw);
        let expected_media_sha256 = match job.detail_json.get("expected_media_sha256") {
            None | Some(Value::Null) => None,
            Some(val) => match val
                .as_str()
                .map(str::trim)
                .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                Some(sha) => Some(sha),
                None => {
                    return JobOutcome::Blocked {
                        reason: "malformed expected_media_sha256 in subtitle_sync job".into(),
                    };
                }
            },
        };
        let expected_sidecar_sha256 = match job
            .detail_json
            .get("expected_sidecar_sha256")
            .or_else(|| job.detail_json.get("expected_track_sha256"))
        {
            None | Some(Value::Null) => None,
            Some(val) => match val.as_str().filter(|s| {
                s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            }) {
                Some(sha) => Some(sha),
                None => {
                    return JobOutcome::Blocked {
                        reason: "malformed expected_sidecar_sha256 in subtitle_sync job".into(),
                    };
                }
            },
        };
        let expected_sidecar_revision = match job
            .detail_json
            .get("expected_sidecar_revision")
            .or_else(|| job.detail_json.get("expected_track_revision"))
        {
            None | Some(Value::Null) => None,
            Some(val) => match val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                Some(r) => Some(r),
                None => {
                    return JobOutcome::Blocked {
                        reason: "malformed expected_sidecar_revision in subtitle_sync job".into(),
                    };
                }
            },
        };

        let (mf, revision) = if let Some(ref mf_id) = job.media_file_id {
            match self.db.verified_media_file_revision(mf_id).await {
                Ok(Some((mf, revision))) if mf.path == video_path => (mf, revision),
                Ok(_) => {
                    return JobOutcome::Blocked {
                        reason: "unverified subtitle source".into(),
                    };
                }
                Err(e) => {
                    return JobOutcome::Retry {
                        reason: e.to_string(),
                        retry_after: None,
                    };
                }
            }
        } else {
            let vp_s = video_path.to_string_lossy().to_string();
            let resolved_id: Option<String> = match self
                .db
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT id FROM media_files WHERE path = ?1 AND superseded = 0 LIMIT 1",
                        params![vp_s],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await
            {
                Ok(id) => id,
                Err(e) => {
                    return JobOutcome::Retry {
                        reason: e.to_string(),
                        retry_after: None,
                    };
                }
            };
            let Some(mf_id) = resolved_id else {
                return JobOutcome::Blocked {
                    reason: "unverified subtitle source".into(),
                };
            };
            match self.db.verified_media_file_revision(&mf_id).await {
                Ok(Some((mf, revision))) if mf.path == video_path => (mf, revision),
                Ok(_) => {
                    return JobOutcome::Blocked {
                        reason: "unverified subtitle source".into(),
                    };
                }
                Err(e) => {
                    return JobOutcome::Retry {
                        reason: e.to_string(),
                        retry_after: None,
                    };
                }
            }
        };

        if job
            .catalog_item_id
            .as_ref()
            .is_some_and(|cid| cid != &mf.catalog_item_id)
        {
            return JobOutcome::Blocked {
                reason: "unverified subtitle source".into(),
            };
        }
        let is_restricted: bool = {
            let cid = mf.catalog_item_id.clone();
            match self
                .db
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM catalog_items WHERE id = ?1 AND monarr_restricted_kind(kind))",
                        params![cid],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    return JobOutcome::Retry {
                        reason: e.to_string(),
                        retry_after: None,
                    };
                }
            }
        };
        if is_restricted {
            return JobOutcome::Blocked {
                reason: "subtitle sync is not permitted for restricted catalog items".into(),
            };
        }
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        if let Err(e) = validate_sidecar_target_path(&video_path, &sidecar_path) {
            return JobOutcome::Blocked {
                reason: e.to_string(),
            };
        }
        if let Some(exp_sha) = expected_media_sha256 {
            let actual_sha = match revision.check_current(&mf) {
                Ok(()) => revision.sha256(),
                Err(e) => {
                    return JobOutcome::Blocked {
                        reason: format!("media revision unavailable before sync: {e}"),
                    };
                }
            };
            if !actual_sha.eq_ignore_ascii_case(exp_sha) {
                return JobOutcome::Blocked {
                    reason: "media digest changed before sync".into(),
                };
            }
        }

        let pub_key = subtitle_publication_key(&sidecar_path);
        match recover_interrupted_sidecar_for_key(ctx, &pub_key).await {
            Ok(RecoveryVerdict::Held(reason)) => return JobOutcome::Blocked { reason },
            Ok(RecoveryVerdict::PreservedManualEdit) => {
                return JobOutcome::Blocked {
                    reason: "preserved later manual subtitle edit".into(),
                };
            }
            Ok(RecoveryVerdict::ActiveOwner) => return Self::claim_lost_outcome(),
            Ok(
                RecoveryVerdict::None
                | RecoveryVerdict::RecoveredOriginal
                | RecoveryVerdict::RestoredOriginal,
            ) => {}
            Err(e) => {
                return JobOutcome::Retry {
                    reason: format!("subtitle recovery check failed: {e}"),
                    retry_after: Some(Duration::from_secs(10)),
                };
            }
        }
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }

        let sidecar_meta = match std::fs::symlink_metadata(&sidecar_path) {
            Ok(m) => m,
            Err(e) => {
                return JobOutcome::Blocked {
                    reason: format!("subtitle sidecar unavailable before sync: {e}"),
                };
            }
        };
        if !sidecar_meta.file_type().is_file() {
            return JobOutcome::Blocked {
                reason: "sidecar target must be a regular file".into(),
            };
        }
        if let Some(exp_rev) = expected_sidecar_revision {
            if subtitle_file_revision(&sidecar_path).as_deref() != Some(exp_rev) {
                return JobOutcome::Blocked {
                    reason: "subtitle sidecar revision changed before sync".into(),
                };
            }
        }
        let pre_sync_bytes = match read_subtitle_bytes_bounded(&sidecar_path) {
            Ok(b) => b,
            Err(e) => {
                return JobOutcome::Blocked {
                    reason: e.to_string(),
                };
            }
        };
        if let Some(exp_sha) = expected_sidecar_sha256 {
            if sha256_hex(&pre_sync_bytes) != exp_sha {
                return JobOutcome::Blocked {
                    reason: "subtitle sidecar digest changed before sync".into(),
                };
            }
        }

        let matching_track = list_subtitle_tracks_for_file(&self.db, &mf.id)
            .await
            .unwrap_or_default()
            .into_iter()
            .find(|t| Path::new(&t.path) == sidecar_path);
        let track_guard = matching_track.as_ref().map(|t| TrackInstallGuard {
            track_id: t.id.clone(),
            media_file_id: t.media_file_id.clone(),
            catalog_item_id: t.catalog_item_id.clone(),
            expected_path: t.path.clone(),
            expected_updated_at: t.updated_at,
        });
        let install_target = SidecarInstallTarget {
            media_file_id: mf.id.clone(),
            catalog_item_id: mf.catalog_item_id.clone(),
            track_id: matching_track.as_ref().map(|t| t.id.clone()),
        };

        let Some(outcome) = self
            .run_sync_for_track_with_options(
                ctx,
                &video_path,
                &sidecar_path,
                &install_target,
                track_guard.as_ref(),
                Some(&pre_sync_bytes),
                audio_stream_index,
            )
            .await
        else {
            return Self::claim_lost_outcome();
        };

        if !outcome.synced {
            if let Ok(Some(val)) = ctx.db.get_kv(&pub_key).await {
                if let Ok(receipt) = serde_json::from_value::<SubtitlePublicationReceipt>(val) {
                    if receipt.state == "preserved_manual_edit" && receipt.job_id == ctx.job_id {
                        return JobOutcome::Blocked {
                            reason: "preserved later manual subtitle edit".into(),
                        };
                    }
                }
            }
        }

        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        if !matches!(
            self.db.verified_media_file(&mf.id).await,
            Ok(Some(ref active)) if active.path == video_path && active.catalog_item_id == mf.catalog_item_id
        ) {
            return JobOutcome::Blocked {
                reason: "media changed during subtitle sync".into(),
            };
        }

        let installed = if outcome.synced {
            let meta = match std::fs::symlink_metadata(&sidecar_path) {
                Ok(m) => m,
                Err(e) => {
                    return JobOutcome::Blocked {
                        reason: format!("installed subtitle unavailable after sync: {e}"),
                    };
                }
            };
            if !meta.file_type().is_file() {
                return JobOutcome::Blocked {
                    reason: "installed subtitle must be a regular file".into(),
                };
            }
            let bytes = match read_subtitle_bytes_bounded(&sidecar_path) {
                Ok(b) => b,
                Err(e) => {
                    return JobOutcome::Blocked {
                        reason: format!("installed subtitle unreadable after sync: {e}"),
                    };
                }
            };
            let size = match i64::try_from(bytes.len()) {
                Ok(sz) => sz,
                Err(_) => {
                    return JobOutcome::Blocked {
                        reason: "installed subtitle size out of range".into(),
                    };
                }
            };
            Some((sha256_hex(&bytes), size))
        } else {
            None
        };

        if let Some(ref track) = matching_track {
            if let Err(err_outcome) = Self::record_sync_outcome_in_claim(
                ctx, &pub_key, None, track, &outcome, installed, false,
            )
            .await
            {
                return err_outcome;
            }
        } else {
            let video_stem = video_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("video");
            let sidecar_fname = sidecar_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("sidecar.srt");
            let parsed_sc = parse_sidecar_filename(video_stem, sidecar_fname);
            let now = Utc::now();
            let history_row = SubtitleHistoryRow {
                id: format!("sh-psync-{}-{}", mf.id, now.timestamp_millis()),
                catalog_item_id: Some(mf.catalog_item_id.clone()),
                media_file_id: Some(mf.id.clone()),
                action: if outcome.synced {
                    "synced".into()
                } else {
                    "sync_failed".into()
                },
                language: parsed_sc
                    .as_ref()
                    .and_then(|p| p.language.clone())
                    .unwrap_or_else(|| "und".to_string()),
                forced: parsed_sc.as_ref().is_some_and(|p| p.forced),
                hearing_impaired: parsed_sc.as_ref().is_some_and(|p| p.hearing_impaired),
                provider: Some("paths".into()),
                provider_sub_id: None,
                score: None,
                sync_engine: Some(outcome.sync_engine.clone()),
                detail_json: json!({
                    "path": sidecar_path,
                    "offset_ms": outcome.sync_offset_ms,
                    "error": outcome.error,
                }),
                created_at: now,
            };
            if let Err(e) = ctx
                .install_in_claim(move |tx| insert_subtitle_history_row(tx, &history_row))
                .await
            {
                if !ctx.is_claim_active().await {
                    return Self::claim_lost_outcome();
                }
                return JobOutcome::Retry {
                    reason: e.to_string(),
                    retry_after: None,
                };
            }
        }

        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        JobOutcome::Succeeded {
            result_json: serde_json::to_value(&outcome).unwrap_or_else(|_| json!({})),
        }
    }

    async fn execute_sync(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
        let audio_stream_index = match job.detail_json.get("audio_stream_index") {
            None | Some(Value::Null) => None,
            Some(val) => match val.as_u64().and_then(|v| u32::try_from(v).ok()) {
                Some(idx) => Some(idx),
                None => {
                    return JobOutcome::Blocked {
                        reason: "malformed audio_stream_index in subtitle_sync job".into(),
                    };
                }
            },
        };
        let track_id_opt = job
            .detail_json
            .get("track_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(track_id) = track_id_opt else {
            let video_path = job
                .detail_json
                .get("video_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let sidecar_path = job
                .detail_json
                .get("sidecar_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let (Some(vp), Some(sp)) = (video_path, sidecar_path) {
                return self
                    .execute_sync_paths(ctx, job, vp, sp, audio_stream_index)
                    .await;
            }
            return JobOutcome::PermanentFail {
                reason: "subtitle_sync job missing detail_json.track_id".into(),
            };
        };
        let expected_track_path = match job.detail_json.get("expected_track_path") {
            None | Some(Value::Null) => None,
            Some(val) => match val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                Some(p) => Some(p),
                None => {
                    return JobOutcome::Blocked {
                        reason: "malformed expected_track_path in subtitle_sync job".into(),
                    };
                }
            },
        };
        let expected_track_updated_at = match job.detail_json.get("expected_track_updated_at") {
            None | Some(Value::Null) => None,
            Some(val) => match val
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            {
                Some(dt) => Some(dt.with_timezone(&Utc)),
                None => {
                    return JobOutcome::Blocked {
                        reason: "malformed expected_track_updated_at in subtitle_sync job".into(),
                    };
                }
            },
        };
        let expected_media_sha256 = match job.detail_json.get("expected_media_sha256") {
            None | Some(Value::Null) => None,
            Some(val) => match val
                .as_str()
                .map(str::trim)
                .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                Some(sha) => Some(sha),
                None => {
                    return JobOutcome::Blocked {
                        reason: "malformed expected_media_sha256 in subtitle_sync job".into(),
                    };
                }
            },
        };
        let expected_track_sha256 = match job.detail_json.get("expected_track_sha256") {
            None | Some(Value::Null) => None,
            Some(val) => match val.as_str().filter(|s| {
                s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            }) {
                Some(sha) => Some(sha),
                None => {
                    return JobOutcome::Blocked {
                        reason: "malformed expected_track_sha256 in subtitle_sync job".into(),
                    };
                }
            },
        };

        let track = match get_subtitle_track(&self.db, track_id).await {
            Ok(Some(t)) => t,
            Ok(None) => {
                return JobOutcome::PermanentFail {
                    reason: format!("subtitle track '{track_id}' not found"),
                };
            }
            Err(e) => {
                return JobOutcome::Retry {
                    reason: e.to_string(),
                    retry_after: None,
                };
            }
        };
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        let sidecar_path = PathBuf::from(&track.path);
        let pub_key = subtitle_publication_key(&sidecar_path);
        match recover_interrupted_sidecar_for_key(ctx, &pub_key).await {
            Ok(RecoveryVerdict::Held(reason)) => return JobOutcome::Blocked { reason },
            Ok(RecoveryVerdict::PreservedManualEdit) => {
                return JobOutcome::Blocked {
                    reason: "preserved later manual subtitle edit".into(),
                };
            }
            Ok(RecoveryVerdict::ActiveOwner) => return Self::claim_lost_outcome(),
            Ok(
                RecoveryVerdict::None
                | RecoveryVerdict::RecoveredOriginal
                | RecoveryVerdict::RestoredOriginal,
            ) => {}
            Err(e) => {
                return JobOutcome::Retry {
                    reason: format!("subtitle recovery check failed: {e}"),
                    retry_after: Some(Duration::from_secs(10)),
                };
            }
        }
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        match ctx.db.get_kv(&pub_key).await {
            Ok(Some(val)) => {
                if let Ok(receipt) = serde_json::from_value::<SubtitlePublicationReceipt>(val) {
                    if receipt.state == "committed" && receipt.job_id == ctx.job_id {
                        return self
                            .resume_committed_sync(
                                ctx,
                                job,
                                &track,
                                &sidecar_path,
                                &pub_key,
                                receipt,
                                expected_track_path,
                                expected_track_updated_at,
                                expected_media_sha256,
                                expected_track_sha256,
                            )
                            .await;
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                return JobOutcome::Retry {
                    reason: format!("subtitle receipt lookup failed: {e}"),
                    retry_after: Some(Duration::from_secs(10)),
                };
            }
        }
        let (video_path, pre_sync_bytes) = match self
            .verify_sync_assertions(
                job,
                &track,
                expected_track_path,
                expected_track_updated_at,
                expected_media_sha256,
                expected_track_sha256,
                true,
            )
            .await
        {
            Ok((p, Some(bytes))) => (p, bytes),
            Ok((_, None)) => {
                return JobOutcome::Blocked {
                    reason: "subtitle sidecar bytes missing before sync".into(),
                };
            }
            Err(outcome) => return outcome,
        };
        let sidecar_path = PathBuf::from(&track.path);
        let install_target = SidecarInstallTarget {
            media_file_id: track.media_file_id.clone(),
            catalog_item_id: track.catalog_item_id.clone(),
            track_id: Some(track.id.clone()),
        };
        let track_guard = TrackInstallGuard {
            track_id: track.id.clone(),
            media_file_id: track.media_file_id.clone(),
            catalog_item_id: track.catalog_item_id.clone(),
            expected_path: track.path.clone(),
            expected_updated_at: track.updated_at,
        };

        let Some(outcome) = self
            .run_sync_for_track_with_options(
                ctx,
                &video_path,
                &sidecar_path,
                &install_target,
                Some(&track_guard),
                Some(&pre_sync_bytes),
                audio_stream_index,
            )
            .await
        else {
            return Self::claim_lost_outcome();
        };

        if !outcome.synced {
            if let Ok(Some(val)) = ctx.db.get_kv(&pub_key).await {
                if let Ok(receipt) = serde_json::from_value::<SubtitlePublicationReceipt>(val) {
                    if receipt.state == "preserved_manual_edit" && receipt.job_id == ctx.job_id {
                        return JobOutcome::Blocked {
                            reason: "preserved later manual subtitle edit".into(),
                        };
                    }
                }
            }
        }

        #[cfg(test)]
        if outcome.synced {
            if let Some(ref hook) = self.after_sync_install_hook {
                hook().await;
            }
        }

        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }
        if self.verified_track_source(job, &track).await.is_none() {
            return JobOutcome::Blocked {
                reason: "media changed during subtitle sync".into(),
            };
        }
        let installed = if outcome.synced {
            let meta = match std::fs::symlink_metadata(&sidecar_path) {
                Ok(m) => m,
                Err(e) => {
                    return JobOutcome::Blocked {
                        reason: format!("installed subtitle unavailable after sync: {e}"),
                    };
                }
            };
            if !meta.file_type().is_file() {
                return JobOutcome::Blocked {
                    reason: "installed subtitle must be a regular file".into(),
                };
            }
            let bytes = match read_subtitle_bytes_bounded(&sidecar_path) {
                Ok(b) => b,
                Err(e) => {
                    return JobOutcome::Blocked {
                        reason: format!("installed subtitle unreadable after sync: {e}"),
                    };
                }
            };
            let size = match i64::try_from(bytes.len()) {
                Ok(sz) => sz,
                Err(_) => {
                    return JobOutcome::Blocked {
                        reason: "installed subtitle size out of range".into(),
                    };
                }
            };
            Some((sha256_hex(&bytes), size))
        } else {
            None
        };
        if let Err(err_outcome) = Self::record_sync_outcome_in_claim(
            ctx, &pub_key, None, &track, &outcome, installed, false,
        )
        .await
        {
            return err_outcome;
        }
        if !ctx.is_claim_active().await {
            return Self::claim_lost_outcome();
        }

        JobOutcome::Succeeded {
            result_json: serde_json::to_value(&outcome).unwrap_or_else(|_| json!({})),
        }
    }
}

#[async_trait]
impl PostProcessJobHandler for SubtitlePostProcessHandler {
    fn module_id(&self) -> &'static str {
        "subtitles"
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        &["subtitle_fetch", "subtitle_sync", "subtitle_upgrade_sweep"]
    }

    fn capabilities(&self) -> &'static [&'static str] {
        &["subtitles"]
    }

    fn max_concurrency(&self) -> usize {
        2
    }

    fn is_subtitle_search(&self, job: &PostProcessJobRecord) -> bool {
        matches!(
            job.parsed_kind(),
            PostProcessJobKind::SubtitleFetch | PostProcessJobKind::SubtitleUpgradeSweep
        ) && !Self::is_manual_action(job)
            && job.detail_json.get("recipe").is_none()
            && job.detail_json.get("_recipe_state").is_none()
            && matches!(job.stage_provenance(), Ok(None))
    }

    fn timeout_for(&self, job: &PostProcessJobRecord) -> Duration {
        if self.is_subtitle_search(job) {
            // A successful download or an interrupted install can now require a
            // full movie verification inside execute(). Provider timeouts still
            // apply independently and the worker renews the lease throughout.
            self.default_timeout() + Duration::from_secs(4 * 60 * 60)
        } else if job.detail_json["action"] == "transcribe_audio" {
            // The two worker slots can share one Whisper slot. Include time
            // spent waiting behind the other transcript plus publication.
            Duration::from_secs(2 * (900 + 14_400) + 600)
        } else {
            self.default_timeout()
        }
    }

    fn defer_during_plex_streams(&self) -> bool {
        true
    }

    async fn cooldown_before_verification(
        &self,
        job: &PostProcessJobRecord,
    ) -> Option<(Duration, &'static str)> {
        if !matches!(
            job.parsed_kind(),
            PostProcessJobKind::SubtitleFetch | PostProcessJobKind::SubtitleUpgradeSweep
        ) || !Self::is_auto_subtitle_job(job)
            || !self.is_auto_live_permitted(job)
            || job.detail_json.get("recipe").is_some()
            || job.stage_provenance().ok()?.is_some()
        {
            return None;
        }
        // Never delay a local sidecar recovery. Missing, ambiguous or
        // restricted rows go through the ordinary verification path.
        let file = job.media_file_id.clone()?;
        let owner = job.catalog_item_id.clone()?;
        let kind = self.db.with_conn(move |conn| {
            conn.query_row(
                "SELECT c.kind FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
                 JOIN media_file_revisions r ON r.media_file_id=f.id
                 WHERE f.id=?1 AND f.catalog_item_id=?2 AND f.superseded=0 AND c.kind IN ('movie','tv')
                 AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key GLOB 'publication.subtitle.v1.*'
                                AND json_extract(value_json,'$.media_file_id')=f.id)",
                params![file,owner], |r| r.get::<_,String>(0),
            ).optional().map_err(|e| MonarrError::Database(e.to_string()))
        }).await.ok()??;
        let until = crate::providers::all_providers_deferred_until(
            &self.db,
            &self.providers,
            kind == "movie",
        )
        .await?;
        Some((
            (until - Utc::now())
                .to_std()
                .ok()?
                .saturating_add(compute_job_stagger_secs(&job.id, 15)),
            "all configured subtitle providers in cooldown",
        ))
    }

    async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
        let _ = list_subtitle_blacklist_for_file;
        match job.parsed_kind() {
            PostProcessJobKind::SubtitleFetch | PostProcessJobKind::SubtitleUpgradeSweep => {
                self.execute_fetch(ctx, job).await
            }
            PostProcessJobKind::SubtitleSync => self.execute_sync(ctx, job).await,
            other => JobOutcome::PermanentFail {
                reason: format!("unsupported subtitle job kind '{}'", other.as_str()),
            },
        }
    }
}

/// Generic admission-gated handler adapter supporting non-subtitle `PostProcessJobKind` variants
/// (`OverlayRender`, `ThumbnailGenerate`, `MediaTranscode`, `MediaAudit`, `LibraryScan`, etc.)
/// so Stage 3 / peer modules can plug into `PostProcessWorker` cleanly.
#[async_trait]
pub trait MediaPostProcessExecutor: Send + Sync {
    async fn run_job(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome;
}

#[derive(Clone)]
pub struct MediaTaskPostProcessHandler {
    module_id: &'static str,
    job_kinds: &'static [&'static str],
    admission_kind: AdmissionKind,
    defer_during_plex: bool,
    executor: Arc<dyn MediaPostProcessExecutor>,
}

impl MediaTaskPostProcessHandler {
    pub fn new(
        module_id: &'static str,
        job_kinds: &'static [&'static str],
        admission_kind: AdmissionKind,
        defer_during_plex: bool,
        executor: Arc<dyn MediaPostProcessExecutor>,
    ) -> Self {
        Self {
            module_id,
            job_kinds,
            admission_kind,
            defer_during_plex,
            executor,
        }
    }
}

#[async_trait]
impl PostProcessJobHandler for MediaTaskPostProcessHandler {
    fn module_id(&self) -> &'static str {
        self.module_id
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        self.job_kinds
    }

    fn capabilities(&self) -> &'static [&'static str] {
        &["media_tasks"]
    }

    fn defer_during_plex_streams(&self) -> bool {
        self.defer_during_plex
    }

    async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
        let _permit = match ctx.acquire_admission(self.admission_kind).await {
            Ok(p) => p,
            Err(e) => {
                return JobOutcome::Retry {
                    reason: e.to_string(),
                    retry_after: Some(Duration::from_secs(10)),
                };
            }
        };
        if !ctx.is_claim_active().await {
            return JobOutcome::Retry {
                reason: "postprocess claim no longer active or cancelled".into(),
                retry_after: Some(Duration::from_secs(5)),
            };
        }
        let _supported = HashSet::<&str>::from_iter(self.job_kinds.iter().copied());
        self.executor.run_job(ctx, job).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::upsert_subtitle_track;
    use crate::subtitles::{parse_srt_cues, parse_srt_timestamp_ms, read_subtitle_bounded};
    use tempfile::tempdir;

    #[test]
    fn pure_rust_reference_alignment_recovers_2500ms_shift() {
        let ref_srt = "\
1
00:00:02,000 --> 00:00:04,500
Hello there, general.

2
00:00:06,000 --> 00:00:08,500
How are you doing today?

3
00:00:11,000 --> 00:00:14,000
We need to move out immediately.

4
00:00:16,500 --> 00:00:19,000
Copy that, standing by.
";
        // Target shifted -2500ms early; alignment should recover ~ +2500ms.
        let shifted = shift_srt_timestamps(ref_srt, -2500);
        let (aligned, offset_ms, confidence) =
            align_srt_to_reference(&shifted, ref_srt, 60_000).unwrap();
        assert!((offset_ms - 2500).abs() <= 150, "offset_ms={offset_ms}");
        assert!(confidence >= 0.65, "confidence={confidence}");

        let cues = parse_srt_cues(&aligned);
        let cue2_start = cues[1].start_ms;
        assert!((cue2_start - 6000).abs() <= 150, "cue2_start={cue2_start}");
        assert_eq!(parse_srt_timestamp_ms("00:00:06,000"), Some(6000));
    }

    #[tokio::test]
    async fn sync_engine_reports_honest_none_without_binaries_and_blocks_ffsubsync_on_256m() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("Movie.mkv");
        let sidecar = dir.path().join("Movie.en.srt");
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(
            &sidecar,
            "1\n00:00:01,000 --> 00:00:03,000\nHello\n\n2\n00:00:04,000 --> 00:00:06,000\nWorld\n",
        )
        .unwrap();

        let budget_256 = ContainerMemoryBudget::from_cgroup_limit(Some(256 * monarr_kernel::MIB));
        let engine = SubtitleSyncEngine::new(
            SharedAdmissionController::new(&budget_256),
            budget_256,
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_bins("nonexistent-alass-bin-monarr", "nonexistent-ffsubsync-bin")
        .with_ffsubsync_policy(true, false);

        assert!(!engine.is_ffsubsync_permitted());
        let outcome = engine.sync_sidecar(&video, &sidecar, None).await;
        assert!(!outcome.synced);
        assert_eq!(outcome.sync_engine, "none");
        assert!(outcome.sync_offset_ms.is_none());

        // Sanity guard rejects > 60s shift even with external tool simulation.
        let shifted =
            "1\n00:02:30,000 --> 00:02:32,000\nHello\n\n2\n00:02:35,000 --> 00:02:37,000\nWorld\n";
        let orig = read_subtitle_bounded(&sidecar).unwrap();
        assert!(crate::sync_timeline::align_external(&orig, shifted, 60_000).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sync_engine_external_stub_runs_under_admission_and_times_out_cleanly() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let video = dir.path().join("Show.mkv");
        let sidecar = dir.path().join("Show.en.srt");
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(
            &sidecar,
            "1\n00:00:01,000 --> 00:00:03,000\nLine 1\n\n2\n00:00:05,000 --> 00:00:07,000\nLine 2\n",
        )
        .unwrap();

        // Stub alass that shifts +1500ms into arg $3.
        let stub = dir.path().join("stub_alass.sh");
        std::fs::write(
            &stub,
            "#!/bin/sh\nout=\"$3\"\nprintf '1\\n00:00:02,500 --> 00:00:04,500\\nLine 1\\n\\n2\\n00:00:06,500 --> 00:00:08,500\\nLine 2\\n' > \"$out\"\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let engine = SubtitleSyncEngine::new(
            SharedAdmissionController::new(&budget),
            budget,
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::AlassOnly)
        .with_bins(stub.to_string_lossy().to_string(), "ffsubsync");

        let ok_res = engine.sync_sidecar(&video, &sidecar, None).await;
        assert!(ok_res.synced);
        assert_eq!(ok_res.sync_engine, "alass");
        assert_eq!(ok_res.sync_offset_ms, Some(1500));

        // The helper emits plain UTF-8. Keep the sidecar's own text,
        // encoding, cue identifiers, settings, tabs and line endings.
        let text = "\u{feff}19\r\n00:00:01,000 --> 00:00:03,000 X1:35\r\nLine  1\r\n\r\n21\r\n00:00:05,000 --> 00:00:07,000\r\n\tLine 2";
        let encode = |s: &str| {
            s.encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect::<Vec<_>>()
        };
        std::fs::write(&sidecar, encode(text)).unwrap();
        // Fail if ALASS sees the position suffix, and deliberately scribble
        // on the supplied input. Only the original dialogue may be published.
        let stub_body = std::fs::read_to_string(&stub).unwrap();
        std::fs::write(
            &stub,
            stub_body.replacen(
                "#!/bin/sh",
                r#"#!/bin/sh
grep -q 'X1:' "$2" && exit 1
echo changed > "$2""#,
                1,
            ),
        )
        .unwrap();
        let ok_res = engine.sync_sidecar(&video, &sidecar, None).await;
        assert_eq!(ok_res.sync_offset_ms, Some(1500), "{ok_res:?}");
        let expected = encode(
            &text
                .replace("01,000", "02,500")
                .replace("03,000", "04,500")
                .replace("05,000", "06,500")
                .replace("07,000", "08,500"),
        );
        assert_eq!(std::fs::read(&sidecar).unwrap(), expected);
        for candidate in [
            text.replace("Line 2", "Replaced"),
            text.split_once("\r\n\r\n").unwrap().0.to_owned(),
            text.replace("07,000", "67,000"),
            text.replace("00:00:07,000", "00:02:07,000"),
        ] {
            assert!(crate::sync_timeline::align_external(text, &candidate, 60_000).is_err());
        }
        std::fs::write(&stub, "#!/bin/sh\nprintf '\\377\\376\\000' > \"$3\"\n").unwrap();
        let invalid = engine.sync_sidecar(&video, &sidecar, None).await;
        assert!(!invalid.synced);
        assert_eq!(std::fs::read(&sidecar).unwrap(), expected);

        // Sleeping stub triggers timeout and keeps sidecar intact with synced=false, sync_engine="failed".
        let slow_stub = dir.path().join("slow_alass.sh");
        std::fs::write(&slow_stub, "#!/bin/sh\nsleep 5\n").unwrap();
        let mut perms2 = std::fs::metadata(&slow_stub).unwrap().permissions();
        perms2.set_mode(0o755);
        std::fs::set_permissions(&slow_stub, perms2).unwrap();

        let slow_engine = engine
            .with_bins(slow_stub.to_string_lossy().to_string(), "ffsubsync")
            .with_timeout(Duration::from_millis(100));
        let fail_res = slow_engine.sync_sidecar(&video, &sidecar, None).await;
        assert!(!fail_res.synced);
        assert_eq!(fail_res.sync_engine, "failed");
        assert!(fail_res.error.unwrap_or_default().contains("timed out"));
        assert_eq!(std::fs::read(&sidecar).unwrap(), expected);
    }

    #[tokio::test]
    #[ignore = "generated subtitle comparison requires ffsubsync 0.5.1 on PATH"]
    async fn ffsubsync_reference_matches_native_without_rewriting_sidecar_encoding() {
        compare_reference(SyncMode::FfsubsyncOptIn).await;
    }

    #[tokio::test]
    #[ignore = "generated subtitle comparison requires alass 2.0.0 on PATH"]
    async fn alass_reference_matches_native_without_losing_cue_settings() {
        compare_reference(SyncMode::AlassOnly).await;
    }

    async fn compare_reference(helper: SyncMode) {
        use crate::subtitles::format_srt_timestamp_ms as stamp;
        use std::fmt::Write;
        let tmp = tempdir().unwrap();
        // Both helpers accept an SRT reference as well as a media file. Use
        // known timings so this CLI regression is independent of VAD noise.
        let reference = tmp.path().join("Film.srt");
        let target = tmp.path().join("Film.en.srt");
        let track = |offset: i64| {
            let mut start = 4000_i64;
            let mut text = String::new();
            for i in 0_i64..15 {
                let end = start + 950 + 50 * ((i * 19 + 3) % 17);
                write!(
                    text,
                    "{}\r\n{} --> {} X1:77\r\n  <i>¿Qué? 你好 🐈</i>  \r\n\r\n",
                    i + 11,
                    stamp(start + offset),
                    stamp(end + offset),
                )
                .unwrap();
                start += 4200 + 50 * ((i * i * 37 + 21) % 107);
            }
            text
        };
        let expected = track(1250);
        std::fs::write(&reference, expected.replace(" X1:77", "")).unwrap();
        let encode = |s: &str| {
            format!("\u{feff}{s}")
                .encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect::<Vec<_>>()
        };
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let engine = SubtitleSyncEngine::new(
            SharedAdmissionController::new(&budget),
            budget,
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_ffsubsync_policy(true, false);
        for mode in [SyncMode::RustRefOnly, helper] {
            std::fs::write(&target, encode(&track(0))).unwrap();
            let result = engine
                .clone()
                .with_mode(mode)
                .sync_sidecar(&reference, &target, Some(&expected))
                .await;
            assert_eq!(result.sync_offset_ms, Some(1250), "{result:?}");
            assert_eq!(std::fs::read(&target).unwrap(), encode(&expected));
        }
    }

    #[tokio::test]
    async fn postprocess_worker_dispatches_subtitle_and_media_handlers() {
        use crate::worker::{EnqueuePostprocessJob, PostProcessJobStatus, PostProcessWorker};
        use monarr_core::config::PostProcessWorkerConfig;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio_util::sync::CancellationToken;

        struct StubExecutor(Arc<AtomicUsize>);
        #[async_trait]
        impl MediaPostProcessExecutor for StubExecutor {
            async fn run_job(&self, _ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
                self.0.fetch_add(1, Ordering::SeqCst);
                JobOutcome::Succeeded {
                    result_json: json!({ "handled_kind": job.parsed_kind().as_str() }),
                }
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("dispatch.db")).unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        );
        let count = Arc::new(AtomicUsize::new(0));
        worker.register_handler(Arc::new(MediaTaskPostProcessHandler::new(
            "collections",
            &[
                "overlay_render",
                "thumbnail_generate",
                "media_transcode",
                "media_audit",
                "library_scan",
            ],
            AdmissionKind::OverlayRender,
            false,
            Arc::new(StubExecutor(Arc::clone(&count))),
        )));

        for (idx, kind) in [
            PostProcessJobKind::Custom("overlay_render".into()),
            PostProcessJobKind::Custom("thumbnail_generate".into()),
            PostProcessJobKind::Custom("media_transcode".into()),
            PostProcessJobKind::Custom("media_audit".into()),
            PostProcessJobKind::Custom("library_scan".into()),
        ]
        .into_iter()
        .enumerate()
        {
            worker
                .enqueue(&EnqueuePostprocessJob::new(
                    format!("job-{idx}"),
                    "collections",
                    kind,
                    false,
                ))
                .await
                .unwrap();
        }

        let cancel = CancellationToken::new();
        for _ in 0..5 {
            assert!(worker.process_once(&cancel).await.unwrap());
        }
        assert_eq!(count.load(Ordering::SeqCst), 5);
        let j0 = crate::worker::get_postprocess_job(&db, "job-0")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(j0.status, PostProcessJobStatus::Succeeded);
        assert_eq!(j0.result_json["handled_kind"], "kometa_overlay_render");
    }

    // Keep tool overrides in a private child process so parallel tests never see
    // the fake executables. No network access, video decoder or model required.
    #[cfg(unix)]
    #[test]
    fn caption_jobs_use_only_the_selected_source_and_protect_tracks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            path
        };
        let yt = script(
            "youtube",
            r#"case " $* " in *" --skip-download "*) ;; *) exit 2;; esac
    case " $* " in
      *" --dump-single-json "*) echo '{"id":"abcdefghijk","subtitles":{"es":[{"ext":"vtt"}]}}' ;;
      *" --write-subs --sub-langs es "*) printf 'WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHola\n\n' > captions.es.vtt ;;
      *) exit 3 ;;
    esac"#,
        );
        let audio = script(
            "audio",
            r#"case " $* " in *" 0:a:1 "*) echo decoded > speech.wav;; *) exit 1;; esac"#,
        );
        let speech = script(
            "speech",
            r#"test -s speech.wav
    printf '1\n00:00:01,000 --> 00:00:02,000\nBonjour\n\n' > captions.srt"#,
        );
        std::fs::write(dir.path().join("ggml-base.bin"), b"test").unwrap();
        let result=std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact","postprocess::tests::subtitle_handler_supports_manual_upload_sync_from_track_id_and_blacklist"])
                .env("MONARR_TEST_CAPTIONS","1").env("MONARR_CAPTION_YTDLP",yt)
                .env("MONARR_CAPTION_FFMPEG",audio).env("MONARR_WHISPER_CLI",speech)
                .env("MONARR_WHISPER_MODELS",dir.path()).output().unwrap();
        let output = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && output.contains("1 passed"),
            "{output} {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[tokio::test]
    async fn subtitle_handler_supports_manual_upload_sync_from_track_id_and_blacklist() {
        use crate::providers::{
            get_subtitle_track, list_subtitle_blacklist_for_file, SubtitleLanguageProfile,
        };
        use crate::worker::{EnqueuePostprocessJob, PostProcessJobStatus, PostProcessWorker};
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::{
            CatalogItem, CatalogNode, CatalogNodeKind, ExternalIdRef, ExternalIdScheme, NodeStatus,
        };
        use monarr_db::MediaFileEntry;
        use tokio_util::sync::CancellationToken;

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("subs.db")).unwrap();
        let now = Utc::now();
        let video_path = dir.path().join("Severance.S02E01.mkv");
        std::fs::write(&video_path, b"video-bytes").unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "tv-1".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: "tv-1".into(),
            scheme: ExternalIdScheme::Tvdb,
            value: "371980".into(),
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-tv-1".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "tv-1",
                video_path.clone(),
                &std::fs::metadata(&video_path).unwrap(),
            )
        })
        .await
        .unwrap();
        db.upsert_catalog_node(&CatalogNode {
            id: "tv-1:s02e01".into(),
            catalog_item_id: "tv-1".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(1),
            title: "Hello Ms Cobel".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({ "episode_file_id": "mf-tv-1" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        crate::providers::upsert_subtitle_language_profile(
            &db,
            &SubtitleLanguageProfile::default(),
        )
        .await
        .unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_bins("nonexistent-alass", "nonexistent-ffsubsync");
        let handler = SubtitlePostProcessHandler::new(
            db.clone(),
            Vec::new(),
            sync_engine,
            admission.clone(),
            "ffmpeg",
        );

        let ctx_loaded = handler
            .load_media_context("mf-tv-1", false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ctx_loaded.season, Some(2));
        assert_eq!(ctx_loaded.episode, Some(1));
        assert_eq!(ctx_loaded.tvdb_id, Some(371980));

        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        );
        worker.register_handler(Arc::new(handler));

        if std::env::var_os("MONARR_TEST_CAPTIONS").is_some() {
            let cancel = CancellationToken::new();
            let yt = json!({"action":"youtube_captions","video_id":"abcdefghijk","language":"es"});
            let local =
                json!({"action":"transcribe_audio","audio_track":2,"model":"base","language":"fr"});
            let admission =
                SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(None));
            let info = captions::languages(&db, &admission, "tv-1", "mf-tv-1", &yt)
                .await
                .unwrap();
            assert_eq!(info["creator"], json!(["es"]));
            for (input, provider, content) in [
                (yt, "youtube_creator", "Hola"),
                (local, "whisper", "Bonjour"),
            ] {
                assert!(captions::prepare(&db, "wrong", "mf-tv-1", &input)
                    .await
                    .is_err());
                let mut job = EnqueuePostprocessJob::new(
                    provider,
                    "subtitles",
                    PostProcessJobKind::SubtitleFetch,
                    false,
                );
                job.catalog_item_id = Some("tv-1".into());
                job.media_file_id = Some("mf-tv-1".into());
                job.detail_json = captions::prepare(&db, "tv-1", "mf-tv-1", &input)
                    .await
                    .unwrap();
                worker.enqueue(&job).await.unwrap();
                assert!(worker.process_once(&cancel).await.unwrap());
                let result = crate::worker::get_postprocess_job(&db, provider)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    result.status,
                    PostProcessJobStatus::Succeeded,
                    "{:?}",
                    result.last_error
                );
                assert_eq!(result.result_json["provider"], provider);
                assert!(
                    std::fs::read_to_string(result.result_json["path"].as_str().unwrap())
                        .unwrap()
                        .contains(content)
                );
                assert!(captions::prepare(&db, "tv-1", "mf-tv-1", &input)
                    .await
                    .is_err());
            }
            assert_eq!(std::fs::read(&video_path).unwrap(), b"video-bytes");
            // The child has real queue/worker semantics and isolated fake tools.
            // Add a second season, a special, and one unavailable file.
            for name in ["S02E02", "S03E01", "S00E01", "S03E02"] {
                let path = dir.path().join(format!("Series.{name}.mkv"));
                std::fs::write(&path, b"sample").unwrap();
                db.insert_media_file(&MediaFileEntry {
                    id: name.to_string(),
                    ..MediaFileEntry::discovered(
                        "tv-1",
                        path.clone(),
                        &std::fs::metadata(&path).unwrap(),
                    )
                })
                .await
                .unwrap();
                if name == "S03E02" {
                    std::fs::remove_file(path).unwrap();
                }
            }
            let preview = json!({"action":"transcribe_show","audio_track":2,
                "model":"base","language":"fr","dry_run":true});
            let review = captions::transcribe_show(&db, "tv-1", &preview)
                .await
                .unwrap();
            assert_eq!(review["eligible"], 3);
            assert_eq!(review["unavailable"], 1);
            assert_eq!(review["existing"], 1);
            assert_eq!(review["unchecked"], 3);
            assert!(!worker.process_once(&cancel).await.unwrap());
            let mut confirm = preview.clone();
            confirm["dry_run"] = json!(false);
            confirm["selection"] = review["selection"].clone();
            assert!(captions::transcribe_show(&db, "tv-1", &confirm)
                .await
                .is_err());
            confirm["confirm"] = json!(true);
            let prior = dir.path().join("Series.S02E02.fr.srt");
            std::fs::write(&prior, b"prior").unwrap();
            assert!(captions::transcribe_show(&db, "tv-1", &confirm)
                .await
                .is_err());
            assert!(!worker.process_once(&cancel).await.unwrap());
            let review = captions::transcribe_show(&db, "tv-1", &preview)
                .await
                .unwrap();
            confirm["selection"] = review["selection"].clone();
            let (a, b) = tokio::join!(
                captions::transcribe_show(&db, "tv-1", &confirm),
                captions::transcribe_show(&db, "tv-1", &confirm)
            );
            assert_ne!(a.is_ok(), b.is_ok());
            assert_eq!(a.or(b).unwrap()["queued"], 2);
            let review = captions::transcribe_show(&db, "tv-1", &preview)
                .await
                .unwrap();
            assert_eq!(review["pending"], 2);
            assert_eq!(review["eligible"], 0);
            let mut duplicate = EnqueuePostprocessJob::new(
                "manual-duplicate",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            );
            duplicate.catalog_item_id = Some("tv-1".into());
            duplicate.media_file_id = Some("S03E01".into());
            duplicate.detail_json = json!({"action":"transcribe_audio","language":"fr"});
            assert!(worker.enqueue(&duplicate).await.is_err());
            let late = dir.path().join("Series.S03E01.fr.srt");
            std::fs::write(&late, b"late").unwrap();
            for _ in 0..2 {
                assert!(worker.process_once(&cancel).await.unwrap());
            }
            assert!(!worker.process_once(&cancel).await.unwrap());
            assert_eq!(std::fs::read(prior).unwrap(), b"prior");
            assert_eq!(std::fs::read(late).unwrap(), b"late");
            assert!(
                std::fs::read_to_string(dir.path().join("Series.S00E01.fr.srt"))
                    .unwrap()
                    .contains("Bonjour")
            );
            return;
        }

        // 1. manual_upload writes sidecar and records subtitle_tracks
        let mut up_job = EnqueuePostprocessJob::new(
            "job-upload-1",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        up_job.catalog_item_id = Some("tv-1".into());
        up_job.media_file_id = Some("mf-tv-1".into());
        up_job.detail_json = json!({
            "source": "manual_upload",
            "language": "en",
            "format": "srt",
            "content": "1\n00:00:01,000 --> 00:00:03,000\nManual line\n\n2\n00:00:05,000 --> 00:00:07,000\nNext line\n"
        });
        worker.enqueue(&up_job).await.unwrap();

        let cancel = CancellationToken::new();
        assert!(worker.process_once(&cancel).await.unwrap());
        let done_up = crate::worker::get_postprocess_job(&db, "job-upload-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_up.status, PostProcessJobStatus::Succeeded);
        let track_id = done_up.result_json["track_id"]
            .as_str()
            .unwrap()
            .to_string();
        let sidecar_path = PathBuf::from(done_up.result_json["path"].as_str().unwrap());
        assert!(sidecar_path.exists());

        // 2. subtitle_sync resolves media_files.path from track_id when video_path is omitted
        let mut sync_job = EnqueuePostprocessJob::new(
            "job-sync-1",
            "subtitles",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        sync_job.detail_json = json!({ "track_id": track_id });
        worker.enqueue(&sync_job).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let done_sync = crate::worker::get_postprocess_job(&db, "job-sync-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_sync.status, PostProcessJobStatus::Succeeded);

        // A second worker loses the claim while the external tool is preparing
        // a valid new timeline. The result must not replace the user's file.
        #[cfg(unix)]
        {
            use crate::worker::retry_postprocess_job_manual;
            use std::os::unix::fs::PermissionsExt;
            let tool = dir.path().join("gated-align");
            let ready = dir.path().join("gated-align.ready");
            let go = dir.path().join("gated-align.go");
            std::fs::write(&tool, r#"#!/bin/sh
: > "$0.ready"
while [ ! -e "$0.go" ]; do sleep 0.02; done
printf '1\n00:00:02,500 --> 00:00:04,500\nManual line\n\n2\n00:00:06,500 --> 00:00:08,500\nNext line\n' > "$3"
"#).unwrap();
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(&sidecar_path, std::fs::Permissions::from_mode(0o640))
                .unwrap();
            let before = std::fs::read(&sidecar_path).unwrap();
            let sync_budget = ContainerMemoryBudget::from_cgroup_limit(None);
            let sync_admission = SharedAdmissionController::new(&sync_budget);
            let engine = SubtitleSyncEngine::new(
                sync_admission.clone(),
                sync_budget.clone(),
                &SubtitlesModuleConfig::default(),
                "ffmpeg",
            )
            .with_mode(SyncMode::AlassOnly)
            .with_bins(tool.to_string_lossy().to_string(), "unused");
            let gated = PostProcessWorker::new(
                db.clone(),
                PostProcessWorkerConfig::default(),
                sync_admission.clone(),
                sync_budget,
            );
            gated.register_handler(Arc::new(SubtitlePostProcessHandler::new(
                db.clone(),
                Vec::new(),
                engine,
                sync_admission,
                "ffmpeg",
            )));
            retry_postprocess_job_manual(&db, "job-sync-1")
                .await
                .unwrap();
            let revoke = async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !ready.exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("sync tool should start");
                retry_postprocess_job_manual(&db, "job-sync-1")
                    .await
                    .unwrap();
                std::fs::write(&go, b"go").unwrap();
            };
            let (ran, ()) = tokio::join!(gated.process_once(&cancel), revoke);
            assert!(ran.unwrap());
            assert_eq!(
                std::fs::read(&sidecar_path).unwrap(),
                before,
                "stale sync installed its output"
            );
            assert_eq!(
                crate::worker::get_postprocess_job(&db, "job-sync-1")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                PostProcessJobStatus::Queued
            );
            assert!(gated.process_once(&cancel).await.unwrap());
            let aligned = std::fs::read_to_string(&sidecar_path).unwrap();
            assert!(
                aligned.contains("00:00:02,500"),
                "current claim must install the aligned output"
            );
            assert_eq!(
                sidecar_path.metadata().unwrap().permissions().mode() & 0o777,
                0o640
            );

            // Even the current claimant must preserve an edit made during alignment.
            std::fs::remove_file(&ready).unwrap();
            std::fs::remove_file(&go).unwrap();
            let mut sync_job_2 = EnqueuePostprocessJob::new(
                "job-sync-2",
                "subtitles",
                PostProcessJobKind::SubtitleSync,
                false,
            );
            sync_job_2.detail_json = json!({ "track_id": track_id });
            gated.enqueue(&sync_job_2).await.unwrap();
            let edited = b"1\n00:00:01,000 --> 00:00:03,000\nOperator edit\n";
            let edit = async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !ready.exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("manual edit must race the sync tool");
                std::fs::write(&sidecar_path, edited).unwrap();
                std::fs::write(&go, b"go").unwrap();
            };
            let (ran, ()) = tokio::join!(gated.process_once(&cancel), edit);
            assert!(ran.unwrap());
            assert_eq!(std::fs::read(&sidecar_path).unwrap(), edited);

            // Blacklisting must not delete an operator's unrecorded manual edit on disk.
            let mut blocked_bl = EnqueuePostprocessJob::new(
                "job-bl-blocked",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            );
            blocked_bl.detail_json = json!({ "blacklist_track_id": track_id });
            worker.enqueue(&blocked_bl).await.unwrap();
            assert!(worker.process_once(&cancel).await.unwrap());
            let done_blocked_bl = crate::worker::get_postprocess_job(&db, "job-bl-blocked")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(done_blocked_bl.status, PostProcessJobStatus::Blocked);
            assert_eq!(std::fs::read(&sidecar_path).unwrap(), edited);

            std::fs::write(&sidecar_path, aligned.as_bytes()).unwrap();
        }

        // 3. blacklist_track inserts into subtitle_blacklist, deletes subtitle_tracks & removes sidecar
        let mut bl_job = EnqueuePostprocessJob::new(
            "job-bl-1",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        bl_job.detail_json = json!({ "blacklist_track_id": track_id });
        worker.enqueue(&bl_job).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let done_bl = crate::worker::get_postprocess_job(&db, "job-bl-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_bl.status, PostProcessJobStatus::Succeeded);
        assert!(get_subtitle_track(&db, &track_id).await.unwrap().is_none());
        assert!(!sidecar_path.exists());
        assert_eq!(
            list_subtitle_blacklist_for_file(&db, "mf-tv-1")
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn subtitle_handler_skips_unconfigured_providers_and_defers_during_network_cooldown() {
        use crate::providers::{
            get_subtitle_provider_state, OpenSubtitlesV1Provider, PodnapisiProvider, SubdlProvider,
            SubtitleLanguageProfile,
        };
        use crate::worker::{EnqueuePostprocessJob, PostProcessJobStatus, PostProcessWorker};
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::{CatalogItem, EventBus, MonarrEvent};
        use monarr_db::MediaFileEntry;
        use monarr_kernel::HttpClientPool;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_util::sync::CancellationToken;

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("subs_cooldown.db")).unwrap();
        let now = Utc::now();

        for (cid, mfid, fname) in [
            ("mv-1", "mf-mv-1", "Dune.2021.mkv"),
            ("mv-2", "mf-mv-2", "Arrival.2016.mkv"),
        ] {
            let vp = dir.path().join(fname);
            std::fs::write(&vp, b"video-bytes").unwrap();
            db.upsert_catalog_item(&CatalogItem {
                id: cid.into(),
                kind: MediaKind::Movie,
                title: fname.into(),
                year: Some(2021),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: dir.path().to_path_buf(),
                status: "available".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
            db.insert_media_file(&MediaFileEntry {
                id: mfid.into(),
                quality_label: "1080p".into(),
                score: 100,
                ..MediaFileEntry::discovered(cid, vp.clone(), &std::fs::metadata(&vp).unwrap())
            })
            .await
            .unwrap();
        }
        crate::providers::upsert_subtitle_language_profile(
            &db,
            &SubtitleLanguageProfile::default(),
        )
        .await
        .unwrap();

        // Cold restart: the import's watched digest is gone. Neither the
        // first provider failure nor a successful empty retry may hash a video.
        drop(db);
        let db = Database::open(&dir.path().join("subs_cooldown.db")).unwrap();
        crate::subtitle_module::deny_individual_checks(&db);
        assert!(db.verified_media_file("mf-mv-1").await.is_err());

        let hits = Arc::new(AtomicUsize::new(0));
        let fail_mode = Arc::new(AtomicBool::new(true));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits_srv = Arc::clone(&hits);
        let fail_srv = Arc::clone(&fail_mode);
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let resp = if fail_srv.load(Ordering::SeqCst) {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else {
                    let xml = "<results></results>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        xml.len(),
                        xml
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let pool = HttpClientPool::new().unwrap();
        let providers: Vec<Arc<dyn SubtitleProvider>> = vec![
            Arc::new(OpenSubtitlesV1Provider::new(db.clone(), pool.clone())),
            Arc::new(SubdlProvider::new(pool.clone())),
            Arc::new(PodnapisiProvider::new(pool).with_base_url(format!("http://{addr}"), true)),
        ];

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_bins("nonexistent-alass", "nonexistent-ffsubsync");
        let handler = SubtitlePostProcessHandler::new(
            db.clone(),
            providers,
            sync_engine,
            admission.clone(),
            "ffmpeg",
        );

        let events = EventBus::default();
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        )
        .with_events(events.clone());
        let handler = Arc::new(handler);
        worker.register_handler(handler.clone());

        for (jid, cid, mfid, prio) in [
            ("bazarr:fetch:mf-mv-1", "mv-1", "mf-mv-1", 80),
            ("bazarr:fetch:mf-mv-2", "mv-2", "mf-mv-2", 70),
        ] {
            let mut job = EnqueuePostprocessJob::new(
                jid,
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            );
            job.catalog_item_id = Some(cid.into());
            job.media_file_id = Some(mfid.into());
            job.priority = prio;
            worker.enqueue(&job).await.unwrap();
        }

        let cancel = CancellationToken::new();
        // 1. Job 1 tries podnapisi (skips unconfigured opensubtitles/subdl) -> RetryWait with >=60s backoff.
        assert!(worker.process_once(&cancel).await.unwrap());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let j1 = crate::worker::get_postprocess_job(&db, "bazarr:fetch:mf-mv-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(j1.status, PostProcessJobStatus::RetryWait);
        assert_eq!(j1.attempts, 1);
        let j1_err = j1.last_error.as_deref().unwrap_or("");
        assert!(j1_err.contains("podnapisi"));
        assert!(!j1_err.contains("opensubtitles"));
        assert!(!j1_err.contains("subdl"));
        assert!(
            j1.next_run_at
                .signed_duration_since(Utc::now())
                .num_seconds()
                >= 50
        );

        // During a full cooldown, even an unavailable volume must not cost
        // a read, a failed attempt, or an identity hold.
        let video = dir.path().join("Arrival.2016.mkv");
        let offline = dir.path().join("temporarily-offline");
        std::fs::rename(&video, &offline).unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        std::fs::rename(&offline, &video).unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let j2 = crate::worker::get_postprocess_job(&db, "bazarr:fetch:mf-mv-2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(j2.status, PostProcessJobStatus::RetryWait);
        assert_eq!(j2.attempts, 0);
        assert!(
            j2.next_run_at
                .signed_duration_since(Utc::now())
                .num_seconds()
                >= 50
        );

        // A provider delay must not postpone a local upload or a pending
        // recovery. These go through full normal admission.
        let mut manual = j2.clone();
        manual.detail_json = json!({"action": "manual_upload"});
        assert!(handler
            .cooldown_before_verification(&manual)
            .await
            .is_none());
        db.set_kv(
            "publication.subtitle.v1.pending",
            &json!({"media_file_id": "mf-mv-2"}),
        )
        .await
        .unwrap();
        assert!(handler.cooldown_before_verification(&j2).await.is_none());

        // Neither job emitted PostProcessCompleted error spam.
        assert!(
            !events.recent(20).iter().any(|ev| matches!(
                ev,
                MonarrEvent::PostProcessCompleted { summary, .. } if summary.contains("exhausted") || summary.contains("error")
            )),
            "transient provider cooldown must not spam PostProcessCompleted error events"
        );

        // 3. Once podnapisi recovers (returning 0 results), job succeeds cleanly without retrying unconfigured keys.
        fail_mode.store(false, Ordering::SeqCst);
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE subtitle_provider_state SET backoff_until = '2020-01-01T00:00:00Z' WHERE provider = 'podnapisi'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "UPDATE postprocess_jobs SET next_run_at = '2020-01-01T00:00:00Z' WHERE id = 'bazarr:fetch:mf-mv-1'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        assert!(worker.process_once(&cancel).await.unwrap());
        let j1_done = crate::worker::get_postprocess_job(&db, "bazarr:fetch:mf-mv-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(j1_done.status, PostProcessJobStatus::Succeeded);
        let pst = get_subtitle_provider_state(&db, "podnapisi")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pst.consecutive_fails, 0);
        assert!(pst.backoff_until.is_none());

        srv.abort();
    }

    #[test]
    fn sync_temp_path_is_unique_and_created_exclusively() {
        let dir = tempfile::tempdir().unwrap();
        let sc = dir.path().join("Movie.2025.en.srt");
        let t1 = sync_temp_file(&sc).unwrap().into_temp_path();
        let t2 = sync_temp_file(&sc).unwrap().into_temp_path();
        assert_ne!(t1.as_os_str(), t2.as_os_str());
        assert!(t1.exists());
        assert!(t2.exists());
        assert!(t1
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".tmp.srt"));
        assert_eq!(t1.parent(), Some(dir.path()));
        drop((t1, t2));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn subtitle_handler_race_fences_stale_claim_before_sidecar_install() {
        use crate::providers::{
            DownloadedSubtitle, ProviderError, ProviderHealth, ProviderSearchOutput,
            SubtitleLanguageProfile,
        };
        use crate::worker::{
            get_postprocess_job, retry_postprocess_job_manual, EnqueuePostprocessJob,
            PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;
        use tokio_util::sync::CancellationToken;

        struct GatedSubtitleProvider {
            downloads: Arc<AtomicUsize>,
            first_started: Arc<Notify>,
            release_first: Arc<Notify>,
        }

        #[async_trait]
        impl SubtitleProvider for GatedSubtitleProvider {
            fn id(&self) -> &'static str {
                "gated_mock"
            }

            fn display_name(&self) -> &'static str {
                "Gated Mock"
            }

            async fn search(
                &self,
                q: &SubtitleSearchQuery,
            ) -> std::result::Result<ProviderSearchOutput, ProviderError> {
                Ok(ProviderSearchOutput {
                    provider: self.id().to_string(),
                    candidates: vec![SubtitleCandidate {
                        provider: self.id().to_string(),
                        provider_sub_id: "sub-1".to_string(),
                        language: q.language.clone(),
                        format: "srt".to_string(),
                        forced: q.forced,
                        hearing_impaired: false,
                        release_name: "Race.2025.1080p.WEB-DL.x264-GRP".to_string(),
                        uploader: Some("tester".to_string()),
                        download_count: 1000,
                        moviehash_match: true,
                        imdb_match: true,
                        tmdb_match: true,
                        season: q.season,
                        episode: q.episode,
                        year: q.year,
                        download_ref: "ref-1".to_string(),
                        metadata_json: json!({}),
                    }],
                    rate_limited_until: None,
                })
            }

            async fn download(
                &self,
                _candidate: &SubtitleCandidate,
                _target_season: Option<i32>,
                _target_episode: Option<i32>,
            ) -> std::result::Result<DownloadedSubtitle, ProviderError> {
                let idx = self.downloads.fetch_add(1, Ordering::SeqCst);
                let label = if idx == 0 {
                    self.first_started.notify_one();
                    self.release_first.notified().await;
                    "Stale claim line"
                } else {
                    "Current claim line"
                };
                Ok(DownloadedSubtitle {
                    content: format!("1\n00:00:01,000 --> 00:00:03,000\n{label}\n"),
                    format: SidecarSubtitleFormat::Srt,
                    detected_encoding: "utf-8".to_string(),
                    provider: self.id().to_string(),
                    provider_sub_id: format!("sub-{idx}"),
                })
            }

            async fn test_connection(&self) -> std::result::Result<ProviderHealth, ProviderError> {
                Ok(ProviderHealth {
                    provider: self.id().to_string(),
                    ok: true,
                    detail: "ok".to_string(),
                    authenticated: false,
                })
            }
        }

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("race.db");
        let db = Database::open(&db_path).unwrap();
        let video_path = dir.path().join("Race.2025.mkv");
        std::fs::write(&video_path, b"video-bytes-for-race").unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "movie-race".into(),
            kind: MediaKind::Movie,
            title: "Race".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let file = MediaFileEntry {
            id: "mf-race".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "movie-race",
                video_path.clone(),
                &std::fs::metadata(&video_path).unwrap(),
            )
        };
        db.insert_media_file(&file).await.unwrap();
        crate::providers::upsert_subtitle_language_profile(
            &db,
            &SubtitleLanguageProfile::default(),
        )
        .await
        .unwrap();

        let downloads = Arc::new(AtomicUsize::new(0));
        let first_started = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());
        let provider: Arc<dyn SubtitleProvider> = Arc::new(GatedSubtitleProvider {
            downloads: Arc::clone(&downloads),
            first_started: Arc::clone(&first_started),
            release_first: Arc::clone(&release_first),
        });

        let make_worker = |boot_id: &str| {
            let budget = ContainerMemoryBudget::from_cgroup_limit(None);
            let admission = SharedAdmissionController::new(&budget);
            let sync_engine = SubtitleSyncEngine::new(
                admission.clone(),
                budget.clone(),
                &SubtitlesModuleConfig::default(),
                "ffmpeg",
            )
            .with_mode(SyncMode::Disabled);
            let handler = SubtitlePostProcessHandler::new(
                db.clone(),
                vec![Arc::clone(&provider)],
                sync_engine,
                admission.clone(),
                "ffmpeg",
            );
            let worker = PostProcessWorker::new(
                db.clone(),
                PostProcessWorkerConfig::default(),
                admission,
                budget,
            )
            .with_boot_id(boot_id);
            worker.register_handler(Arc::new(handler));
            worker
        };

        let worker_a = make_worker("boot-a");
        let worker_b = make_worker("boot-b");

        let mut spec = EnqueuePostprocessJob::new(
            "job-race",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        spec.catalog_item_id = Some("movie-race".into());
        spec.media_file_id = Some("mf-race".into());
        worker_a.enqueue(&spec).await.unwrap();

        let cancel = CancellationToken::new();
        let task_a = {
            let w = worker_a.clone();
            let c = cancel.clone();
            tokio::spawn(async move { w.process_once(&c).await })
        };
        tokio::time::timeout(Duration::from_secs(2), first_started.notified())
            .await
            .expect("claim A should reach download");

        // Supersede claim A and complete the job on worker B while claim A is paused.
        retry_postprocess_job_manual(&db, "job-race").await.unwrap();
        assert!(worker_b.process_once(&cancel).await.unwrap());

        // Release claim A; it must not overwrite the sidecar or DB track.
        release_first.notify_one();
        assert!(task_a.await.unwrap().unwrap());

        drop(worker_a);
        drop(worker_b);
        drop(db);

        let reopened = Database::open(&db_path).unwrap();
        let job = get_postprocess_job(&reopened, "job-race")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.status, PostProcessJobStatus::Succeeded);

        let sidecar_path = dir.path().join("Race.2025.en.srt");
        let on_disk = std::fs::read_to_string(&sidecar_path).unwrap();
        assert!(
            on_disk.contains("Current claim line"),
            "sidecar on disk must reflect current claim: {on_disk}"
        );
        assert!(
            !on_disk.contains("Stale claim line"),
            "stale claim must not overwrite sidecar: {on_disk}"
        );

        let tracks = list_subtitle_tracks_for_file(&reopened, "mf-race")
            .await
            .unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].provider_sub_id.as_deref(), Some("sub-1"));
    }

    #[tokio::test]
    async fn interrupted_sidecar_replacement_recovery_preserves_manual_edit_and_replays_idempotently(
    ) {
        use crate::providers::{upsert_subtitle_track, SubtitleLanguageProfile, SubtitleTrackRow};
        use crate::worker::{
            get_postprocess_job, retry_postprocess_job_manual, EnqueuePostprocessJob,
            PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use tokio_util::sync::CancellationToken;

        struct StageThenCancelHandler {
            video_path: PathBuf,
            sidecar_path: PathBuf,
            cancel: CancellationToken,
            new_bytes: Vec<u8>,
        }

        #[async_trait]
        impl PostProcessJobHandler for StageThenCancelHandler {
            fn module_id(&self) -> &'static str {
                "stage_test"
            }

            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_sync"]
            }

            async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
                let target = SidecarInstallTarget {
                    media_file_id: job.media_file_id.clone().unwrap(),
                    catalog_item_id: job.catalog_item_id.clone().unwrap(),
                    track_id: Some("mf-rec:Rec.2025.en.srt".into()),
                };
                let staged = stage_and_record_sidecar_replacement(
                    ctx,
                    &target,
                    &self.video_path,
                    &self.sidecar_path,
                    &self.new_bytes,
                    None,
                )
                .await
                .unwrap()
                .expect("staged replacement");

                // Cancel after stage and before install.
                self.cancel.cancel();
                let err = install_staged_sidecar_replacement(ctx, staged)
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains("lost its claim"), "{err}");
                JobOutcome::Retry {
                    reason: "cancelled after stage".into(),
                    retry_after: None,
                }
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("recovery_manual.db")).unwrap();
        let video_path = dir.path().join("Rec.2025.mkv");
        let sidecar_path = dir.path().join("Rec.2025.en.srt");
        let old_trusted = b"1\n00:00:01,000 --> 00:00:03,000\nTrusted line 01\n";
        let staged_new = b"1\n00:00:02,000 --> 00:00:04,000\nStaged line 002\n";
        let manual_edit = b"1\n00:00:01,000 --> 00:00:03,000\nManual  edit 01\n";
        assert_eq!(old_trusted.len(), manual_edit.len());

        std::fs::write(&video_path, b"video-rec").unwrap();
        std::fs::write(&sidecar_path, old_trusted).unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "mov-rec".into(),
            kind: MediaKind::Movie,
            title: "Rec".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-rec".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "mov-rec",
                video_path.clone(),
                &std::fs::metadata(&video_path).unwrap(),
            )
        })
        .await
        .unwrap();
        crate::providers::upsert_subtitle_language_profile(
            &db,
            &SubtitleLanguageProfile::default(),
        )
        .await
        .unwrap();
        upsert_subtitle_track(
            &db,
            &SubtitleTrackRow {
                id: "mf-rec:Rec.2025.en.srt".into(),
                media_file_id: "mf-rec".into(),
                catalog_item_id: "mov-rec".into(),
                path: sidecar_path.to_string_lossy().to_string(),
                language: "en".into(),
                format: "srt".into(),
                forced: false,
                hearing_impaired: false,
                provider: Some("podnapisi".into()),
                provider_sub_id: Some("sub-old".into()),
                release_name: None,
                score: Some(85),
                hash_matched: false,
                synced: false,
                sync_engine: "none".into(),
                sync_offset_ms: None,
                sync_error: None,
                size_bytes: old_trusted.len() as i64,
                sha256: Some(sha256_hex(old_trusted)),
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let stage_worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission.clone(),
            budget.clone(),
        )
        .with_boot_id("boot-stage");
        let stage_cancel = CancellationToken::new();
        stage_worker.register_handler(Arc::new(StageThenCancelHandler {
            video_path: video_path.clone(),
            sidecar_path: sidecar_path.clone(),
            cancel: stage_cancel.clone(),
            new_bytes: staged_new.to_vec(),
        }));

        let mut job = EnqueuePostprocessJob::new(
            "job-rec-stage",
            "stage_test",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        job.catalog_item_id = Some("mov-rec".into());
        job.media_file_id = Some("mf-rec".into());
        job.detail_json = json!({ "track_id": "mf-rec:Rec.2025.en.srt" });
        stage_worker.enqueue(&job).await.unwrap();

        assert!(stage_worker.process_once(&stage_cancel).await.unwrap());
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), old_trusted);

        // Apply a same-inode, same-length manual edit while the staged receipt is pending.
        #[cfg(unix)]
        let ino_before = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&sidecar_path).unwrap().ino()
        };
        std::fs::write(&sidecar_path, manual_edit).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&sidecar_path).unwrap().ino(), ino_before);
        }

        // Switch job module to subtitles handler and replay twice.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET module_id = 'subtitles' WHERE id = 'job-rec-stage'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::Disabled);
        let replay_worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission.clone(),
            budget,
        )
        .with_boot_id("boot-replay");
        replay_worker.register_handler(Arc::new(SubtitlePostProcessHandler::new(
            db.clone(),
            Vec::new(),
            sync_engine,
            admission,
            "ffmpeg",
        )));

        let replay_cancel = CancellationToken::new();
        for _ in 0..2 {
            retry_postprocess_job_manual(&db, "job-rec-stage")
                .await
                .unwrap();
            assert!(replay_worker.process_once(&replay_cancel).await.unwrap());
            let rec = get_postprocess_job(&db, "job-rec-stage")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(rec.status, PostProcessJobStatus::Blocked);
            assert_eq!(std::fs::read(&sidecar_path).unwrap(), manual_edit);
        }

        // A later, distinct job on the same file can still proceed without overwriting the edit.
        let mut later_job = EnqueuePostprocessJob::new(
            "job-rec-later",
            "subtitles",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        later_job.catalog_item_id = Some("mov-rec".into());
        later_job.media_file_id = Some("mf-rec".into());
        later_job.detail_json = json!({ "track_id": "mf-rec:Rec.2025.en.srt" });
        replay_worker.enqueue(&later_job).await.unwrap();
        assert!(replay_worker.process_once(&replay_cancel).await.unwrap());
        let later_rec = get_postprocess_job(&db, "job-rec-later")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(later_rec.status, PostProcessJobStatus::Succeeded);
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), manual_edit);
    }

    #[tokio::test]
    async fn interrupted_sidecar_replacement_restores_trusted_version_and_holds_when_identity_missing(
    ) {
        use crate::providers::{upsert_subtitle_track, SubtitleLanguageProfile, SubtitleTrackRow};
        use crate::worker::{
            get_postprocess_job, retry_postprocess_job_manual, EnqueuePostprocessJob,
            PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use tokio_util::sync::CancellationToken;

        struct StageAndInterruptAfterRename {
            video_path: PathBuf,
            sidecar_path: PathBuf,
            new_bytes: Vec<u8>,
        }

        #[async_trait]
        impl PostProcessJobHandler for StageAndInterruptAfterRename {
            fn module_id(&self) -> &'static str {
                "stage_rename_test"
            }

            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_sync"]
            }

            async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
                let target = SidecarInstallTarget {
                    media_file_id: job.media_file_id.clone().unwrap(),
                    catalog_item_id: job.catalog_item_id.clone().unwrap(),
                    track_id: Some("mf-rst:Restore.2025.en.srt".into()),
                };
                let staged = stage_and_record_sidecar_replacement(
                    ctx,
                    &target,
                    &self.video_path,
                    &self.sidecar_path,
                    &self.new_bytes,
                    None,
                )
                .await
                .unwrap()
                .expect("staged replacement");
                // Simulate crash right after rename and before DB commit.
                std::fs::rename(&staged.receipt.staged_path, &self.sidecar_path).unwrap();
                JobOutcome::Retry {
                    reason: "interrupted after rename".into(),
                    retry_after: None,
                }
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("recovery_restore.db")).unwrap();
        let video_path = dir.path().join("Restore.2025.mkv");
        let sidecar_path = dir.path().join("Restore.2025.en.srt");
        let old_trusted = b"1\n00:00:01,000 --> 00:00:03,000\nOld trusted\n";
        let staged_new = b"1\n00:00:02,000 --> 00:00:04,000\nUncommitted new\n";

        std::fs::write(&video_path, b"video-restore").unwrap();
        std::fs::write(&sidecar_path, old_trusted).unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "mov-rst".into(),
            kind: MediaKind::Movie,
            title: "Restore".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-rst".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "mov-rst",
                video_path.clone(),
                &std::fs::metadata(&video_path).unwrap(),
            )
        })
        .await
        .unwrap();
        crate::providers::upsert_subtitle_language_profile(
            &db,
            &SubtitleLanguageProfile::default(),
        )
        .await
        .unwrap();
        upsert_subtitle_track(
            &db,
            &SubtitleTrackRow {
                id: "mf-rst:Restore.2025.en.srt".into(),
                media_file_id: "mf-rst".into(),
                catalog_item_id: "mov-rst".into(),
                path: sidecar_path.to_string_lossy().to_string(),
                language: "en".into(),
                format: "srt".into(),
                forced: false,
                hearing_impaired: false,
                provider: Some("podnapisi".into()),
                provider_sub_id: Some("sub-old".into()),
                release_name: None,
                score: Some(85),
                hash_matched: false,
                synced: false,
                sync_engine: "none".into(),
                sync_offset_ms: None,
                sync_error: None,
                size_bytes: old_trusted.len() as i64,
                sha256: Some(sha256_hex(old_trusted)),
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let stage_worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission.clone(),
            budget.clone(),
        );
        let cancel = CancellationToken::new();
        stage_worker.register_handler(Arc::new(StageAndInterruptAfterRename {
            video_path: video_path.clone(),
            sidecar_path: sidecar_path.clone(),
            new_bytes: staged_new.to_vec(),
        }));

        let mut job = EnqueuePostprocessJob::new(
            "job-rst",
            "stage_rename_test",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        job.catalog_item_id = Some("mov-rst".into());
        job.media_file_id = Some("mf-rst".into());
        job.detail_json = json!({ "track_id": "mf-rst:Restore.2025.en.srt" });
        stage_worker.enqueue(&job).await.unwrap();
        assert!(stage_worker.process_once(&cancel).await.unwrap());
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), staged_new);

        // Replay twice on the real SubtitlePostProcessHandler: restores old_trusted and stays idempotent.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET module_id = 'subtitles' WHERE id = 'job-rst'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::Disabled);
        let replay_worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission.clone(),
            budget,
        );
        replay_worker.register_handler(Arc::new(SubtitlePostProcessHandler::new(
            db.clone(),
            Vec::new(),
            sync_engine,
            admission,
            "ffmpeg",
        )));

        for _ in 0..2 {
            retry_postprocess_job_manual(&db, "job-rst").await.unwrap();
            assert!(replay_worker.process_once(&cancel).await.unwrap());
            assert_eq!(std::fs::read(&sidecar_path).unwrap(), old_trusted);
        }

        // Missing identity in receipt must default to hold (Blocked) without touching sidecar.
        let bad_receipt = json!({
            "job_id": "job-rst",
            "owner": "",
            "media_file_id": "mf-rst",
            "catalog_item_id": "mov-rst",
            "video_path": video_path.to_string_lossy(),
            "video_revision": "",
            "dest_path": sidecar_path.to_string_lossy(),
            "state": "staged",
            "old_existed": true,
            "staged_path": "",
            "staged_revision": "",
            "staged_sha256": "deadbeef",
            "updated_at": Utc::now().to_rfc3339()
        });
        db.set_kv(&subtitle_publication_key(&sidecar_path), &bad_receipt)
            .await
            .unwrap();
        retry_postprocess_job_manual(&db, "job-rst").await.unwrap();
        assert!(replay_worker.process_once(&cancel).await.unwrap());
        let held_job = get_postprocess_job(&db, "job-rst").await.unwrap().unwrap();
        assert_eq!(held_job.status, PostProcessJobStatus::Blocked);
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), old_trusted);
    }

    #[tokio::test]
    async fn blacklist_track_fences_stale_claim_and_protects_symlink_swapped_and_ambiguous_sidecars(
    ) {
        use crate::providers::{
            get_subtitle_track, list_subtitle_blacklist_for_file, upsert_subtitle_track,
            SubtitleLanguageProfile, SubtitleTrackRow,
        };
        use crate::worker::{
            get_postprocess_job, retry_postprocess_job_manual, EnqueuePostprocessJob,
            PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use tokio_util::sync::CancellationToken;

        struct StaleClaimBlacklistHandler {
            db: Database,
            inner: SubtitlePostProcessHandler,
        }

        #[async_trait]
        impl PostProcessJobHandler for StaleClaimBlacklistHandler {
            fn module_id(&self) -> &'static str {
                "stale_bl_test"
            }

            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }

            async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
                retry_postprocess_job_manual(&self.db, &job.id)
                    .await
                    .unwrap();
                self.inner.execute(ctx, job).await
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("bl_fence.db")).unwrap();
        let video_path = dir.path().join("Fence.2025.mkv");
        let sidecar_path = dir.path().join("Fence.2025.en.srt");
        let sub_bytes = b"1\n00:00:01,000 --> 00:00:03,000\nTrusted sub\n";
        std::fs::write(&video_path, b"video-fence").unwrap();
        std::fs::write(&sidecar_path, sub_bytes).unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "mov-bl".into(),
            kind: MediaKind::Movie,
            title: "Fence".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-bl".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "mov-bl",
                video_path.clone(),
                &std::fs::metadata(&video_path).unwrap(),
            )
        })
        .await
        .unwrap();
        crate::providers::upsert_subtitle_language_profile(
            &db,
            &SubtitleLanguageProfile::default(),
        )
        .await
        .unwrap();

        let track_id = "mf-bl:Fence.2025.en.srt".to_string();
        upsert_subtitle_track(
            &db,
            &SubtitleTrackRow {
                id: track_id.clone(),
                media_file_id: "mf-bl".into(),
                catalog_item_id: "mov-bl".into(),
                path: sidecar_path.to_string_lossy().to_string(),
                language: "en".into(),
                format: "srt".into(),
                forced: false,
                hearing_impaired: false,
                provider: Some("podnapisi".into()),
                provider_sub_id: Some("sub-fence".into()),
                release_name: None,
                score: Some(85),
                hash_matched: false,
                synced: false,
                sync_engine: "none".into(),
                sync_offset_ms: None,
                sync_error: None,
                size_bytes: sub_bytes.len() as i64,
                sha256: Some(sha256_hex(sub_bytes)),
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::Disabled);
        let real_handler = SubtitlePostProcessHandler::new(
            db.clone(),
            Vec::new(),
            sync_engine,
            admission.clone(),
            "ffmpeg",
        );

        let stale_worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission.clone(),
            budget.clone(),
        );
        stale_worker.register_handler(Arc::new(StaleClaimBlacklistHandler {
            db: db.clone(),
            inner: real_handler.clone(),
        }));

        let cancel = CancellationToken::new();
        let mut stale_job = EnqueuePostprocessJob::new(
            "job-bl-stale",
            "stale_bl_test",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        stale_job.catalog_item_id = Some("mov-bl".into());
        stale_job.media_file_id = Some("mf-bl".into());
        stale_job.detail_json = json!({ "blacklist_track_id": track_id });
        stale_worker.enqueue(&stale_job).await.unwrap();
        assert!(stale_worker.process_once(&cancel).await.unwrap());

        assert!(sidecar_path.exists(), "stale claim must not delete sidecar");
        assert!(
            get_subtitle_track(&db, &track_id).await.unwrap().is_some(),
            "stale claim must not delete subtitle_tracks row"
        );
        assert!(
            list_subtitle_blacklist_for_file(&db, "mf-bl")
                .await
                .unwrap()
                .is_empty(),
            "stale claim must not insert blacklist row"
        );

        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        );
        worker.register_handler(Arc::new(real_handler));

        // Swapped / manually edited sidecar must be blocked and preserved.
        let manual_bytes = b"1\n00:00:01,000 --> 00:00:03,000\nManual edit\n";
        std::fs::write(&sidecar_path, manual_bytes).unwrap();
        let mut edit_job = EnqueuePostprocessJob::new(
            "job-bl-edited",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        edit_job.catalog_item_id = Some("mov-bl".into());
        edit_job.media_file_id = Some("mf-bl".into());
        edit_job.detail_json = json!({ "blacklist_track_id": track_id });
        worker.enqueue(&edit_job).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        assert_eq!(
            get_postprocess_job(&db, "job-bl-edited")
                .await
                .unwrap()
                .unwrap()
                .status,
            PostProcessJobStatus::Blocked
        );
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), manual_bytes);

        // Restore trusted content, then test ambiguous path (second video sharing stem).
        std::fs::write(&sidecar_path, sub_bytes).unwrap();
        let sibling_video = dir.path().join("Fence.2025.mp4");
        std::fs::write(&sibling_video, b"sibling-video").unwrap();
        let mut amb_job = EnqueuePostprocessJob::new(
            "job-bl-ambiguous",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        amb_job.catalog_item_id = Some("mov-bl".into());
        amb_job.media_file_id = Some("mf-bl".into());
        amb_job.detail_json = json!({ "blacklist_track_id": track_id });
        worker.enqueue(&amb_job).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        assert_eq!(
            get_postprocess_job(&db, "job-bl-ambiguous")
                .await
                .unwrap()
                .unwrap()
                .status,
            PostProcessJobStatus::Blocked
        );
        assert!(sidecar_path.exists());
        std::fs::remove_file(&sibling_video).unwrap();

        // Symlink sidecar must be blocked and neither symlink nor target deleted.
        #[cfg(unix)]
        {
            std::fs::remove_file(&sidecar_path).unwrap();
            let target = dir.path().join("unrelated.txt");
            std::fs::write(&target, b"keep-me").unwrap();
            std::os::unix::fs::symlink(&target, &sidecar_path).unwrap();
            let mut sym_job = EnqueuePostprocessJob::new(
                "job-bl-symlink",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            );
            sym_job.catalog_item_id = Some("mov-bl".into());
            sym_job.media_file_id = Some("mf-bl".into());
            sym_job.detail_json = json!({ "blacklist_track_id": track_id });
            worker.enqueue(&sym_job).await.unwrap();
            assert!(worker.process_once(&cancel).await.unwrap());
            assert_eq!(
                get_postprocess_job(&db, "job-bl-symlink")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                PostProcessJobStatus::Blocked
            );
            assert!(std::fs::symlink_metadata(&sidecar_path).is_ok());
            assert_eq!(std::fs::read(&target).unwrap(), b"keep-me");
            std::fs::remove_file(&sidecar_path).unwrap();
            std::fs::write(&sidecar_path, sub_bytes).unwrap();
        }

        // Finally, a valid active claim on the real handler succeeds and removes the sidecar.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET module_id = 'subtitles' WHERE id = 'job-bl-stale'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        assert_eq!(
            get_postprocess_job(&db, "job-bl-stale")
                .await
                .unwrap()
                .unwrap()
                .status,
            PostProcessJobStatus::Succeeded
        );
        assert!(!sidecar_path.exists());
        assert!(get_subtitle_track(&db, &track_id).await.unwrap().is_none());
        assert_eq!(
            list_subtitle_blacklist_for_file(&db, "mf-bl")
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn two_job_conflicting_sidecar_receipt_defers_foreign_job_and_preserves_original_owner() {
        use crate::providers::{upsert_subtitle_track, SubtitleLanguageProfile, SubtitleTrackRow};
        use crate::worker::{
            get_postprocess_job, EnqueuePostprocessJob, PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use tokio::sync::Notify;
        use tokio_util::sync::CancellationToken;

        struct OwnerAHandler {
            video_path: PathBuf,
            sidecar_path: PathBuf,
            old_bytes: Vec<u8>,
            new_bytes: Vec<u8>,
            staged_notify: Arc<Notify>,
            allow_install: Arc<Notify>,
        }

        #[async_trait]
        impl PostProcessJobHandler for OwnerAHandler {
            fn module_id(&self) -> &'static str {
                "conflict_owner_a"
            }

            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_sync"]
            }

            async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
                let target = SidecarInstallTarget {
                    media_file_id: job.media_file_id.clone().unwrap(),
                    catalog_item_id: job.catalog_item_id.clone().unwrap(),
                    track_id: Some("mf-conf:Conflict.2025.en.srt".into()),
                };
                let staged = stage_and_record_sidecar_replacement(
                    ctx,
                    &target,
                    &self.video_path,
                    &self.sidecar_path,
                    &self.new_bytes,
                    Some(&self.old_bytes),
                )
                .await
                .unwrap()
                .expect("owner A should stage replacement");

                self.staged_notify.notify_one();
                self.allow_install.notified().await;

                install_staged_sidecar_replacement(ctx, staged)
                    .await
                    .unwrap();
                JobOutcome::Succeeded {
                    result_json: json!({ "owner": "a" }),
                }
            }
        }

        struct ConflictingJobBHandler {
            video_path: PathBuf,
            sidecar_path: PathBuf,
            old_bytes: Vec<u8>,
            new_bytes: Vec<u8>,
        }

        #[async_trait]
        impl PostProcessJobHandler for ConflictingJobBHandler {
            fn module_id(&self) -> &'static str {
                "conflict_owner_b"
            }

            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_sync"]
            }

            async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
                let target = SidecarInstallTarget {
                    media_file_id: job.media_file_id.clone().unwrap(),
                    catalog_item_id: job.catalog_item_id.clone().unwrap(),
                    track_id: Some("mf-conf:Conflict.2025.en.srt".into()),
                };
                match install_sidecar_claimed(
                    ctx,
                    &target,
                    &self.video_path,
                    &self.sidecar_path,
                    &self.new_bytes,
                    Some(&self.old_bytes),
                )
                .await
                {
                    Ok(()) => panic!("conflicting job B must not overwrite active staged receipt"),
                    Err(e) => JobOutcome::Retry {
                        reason: e.to_string(),
                        retry_after: Some(Duration::from_secs(5)),
                    },
                }
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("conflict_receipt.db")).unwrap();
        let video_path = dir.path().join("Conflict.2025.mkv");
        let sidecar_path = dir.path().join("Conflict.2025.en.srt");
        let old_bytes = b"1\n00:00:01,000 --> 00:00:03,000\nOriginal trusted\n";
        let owner_a_bytes = b"1\n00:00:02,000 --> 00:00:04,000\nOwner A aligned\n";
        let owner_b_bytes = b"1\n00:00:05,000 --> 00:00:07,000\nOwner B conflicting\n";

        std::fs::write(&video_path, b"video-conflict").unwrap();
        std::fs::write(&sidecar_path, old_bytes).unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "mov-conf".into(),
            kind: MediaKind::Movie,
            title: "Conflict".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-conf".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "mov-conf",
                video_path.clone(),
                &std::fs::metadata(&video_path).unwrap(),
            )
        })
        .await
        .unwrap();
        crate::providers::upsert_subtitle_language_profile(
            &db,
            &SubtitleLanguageProfile::default(),
        )
        .await
        .unwrap();
        upsert_subtitle_track(
            &db,
            &SubtitleTrackRow {
                id: "mf-conf:Conflict.2025.en.srt".into(),
                media_file_id: "mf-conf".into(),
                catalog_item_id: "mov-conf".into(),
                path: sidecar_path.to_string_lossy().to_string(),
                language: "en".into(),
                format: "srt".into(),
                forced: false,
                hearing_impaired: false,
                provider: Some("podnapisi".into()),
                provider_sub_id: Some("sub-orig".into()),
                release_name: None,
                score: Some(85),
                hash_matched: false,
                synced: false,
                sync_engine: "none".into(),
                sync_offset_ms: None,
                sync_error: None,
                size_bytes: old_bytes.len() as i64,
                sha256: Some(sha256_hex(old_bytes)),
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .unwrap();

        let staged_notify = Arc::new(Notify::new());
        let allow_install = Arc::new(Notify::new());

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let worker_a = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission.clone(),
            budget.clone(),
        )
        .with_boot_id("boot-owner-a");
        worker_a.register_handler(Arc::new(OwnerAHandler {
            video_path: video_path.clone(),
            sidecar_path: sidecar_path.clone(),
            old_bytes: old_bytes.to_vec(),
            new_bytes: owner_a_bytes.to_vec(),
            staged_notify: Arc::clone(&staged_notify),
            allow_install: Arc::clone(&allow_install),
        }));

        let worker_b = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        )
        .with_boot_id("boot-owner-b");
        worker_b.register_handler(Arc::new(ConflictingJobBHandler {
            video_path: video_path.clone(),
            sidecar_path: sidecar_path.clone(),
            old_bytes: old_bytes.to_vec(),
            new_bytes: owner_b_bytes.to_vec(),
        }));

        let mut job_a = EnqueuePostprocessJob::new(
            "job-conflict-a",
            "conflict_owner_a",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        job_a.catalog_item_id = Some("mov-conf".into());
        job_a.media_file_id = Some("mf-conf".into());
        job_a.detail_json = json!({ "track_id": "mf-conf:Conflict.2025.en.srt" });
        worker_a.enqueue(&job_a).await.unwrap();

        let mut job_b = EnqueuePostprocessJob::new(
            "job-conflict-b",
            "conflict_owner_b",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        job_b.catalog_item_id = Some("mov-conf".into());
        job_b.media_file_id = Some("mf-conf".into());
        job_b.detail_json = json!({ "track_id": "mf-conf:Conflict.2025.en.srt" });
        worker_b.enqueue(&job_b).await.unwrap();

        let cancel = CancellationToken::new();
        let task_a = {
            let w = worker_a.clone();
            let c = cancel.clone();
            tokio::spawn(async move { w.process_once(&c).await })
        };

        tokio::time::timeout(Duration::from_secs(5), staged_notify.notified())
            .await
            .expect("owner A should reach staged state");

        let pub_key = subtitle_publication_key(&sidecar_path);
        let receipt_before: SubtitlePublicationReceipt =
            serde_json::from_value(db.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
        assert_eq!(receipt_before.job_id, "job-conflict-a");
        assert_eq!(receipt_before.state, "staged");
        let backup_path = PathBuf::from(receipt_before.backup_path.as_ref().unwrap());
        let staged_path = PathBuf::from(&receipt_before.staged_path);
        assert_eq!(std::fs::read(&backup_path).unwrap(), old_bytes);
        assert_eq!(std::fs::read(&staged_path).unwrap(), owner_a_bytes);

        // Conflicting job B with a distinct active lease attempts to stage & install.
        assert!(worker_b.process_once(&cancel).await.unwrap());
        let rec_b = get_postprocess_job(&db, "job-conflict-b")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec_b.status, PostProcessJobStatus::RetryWait);
        assert!(
            rec_b
                .last_error
                .as_deref()
                .unwrap_or("")
                .contains("active owner"),
            "unexpected error for job B: {:?}",
            rec_b.last_error
        );

        // Original owner's staged receipt, backup, staged file, and sidecar bytes are untouched,
        // and job B cleaned up its own uncommitted private staging files.
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), old_bytes);
        assert_eq!(std::fs::read(&backup_path).unwrap(), old_bytes);
        assert_eq!(std::fs::read(&staged_path).unwrap(), owner_a_bytes);
        let receipt_after_b: SubtitlePublicationReceipt =
            serde_json::from_value(db.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
        assert_eq!(receipt_after_b.job_id, "job-conflict-a");
        assert_eq!(receipt_after_b.owner, receipt_before.owner);
        assert_eq!(receipt_after_b.state, "staged");
        let scratch_files: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(".monarr-sub-"))
            .collect();
        assert_eq!(
            scratch_files.len(),
            2,
            "only owner A's stage+backup should remain: {scratch_files:?}"
        );

        // Release owner A to finish committing its replacement.
        allow_install.notify_one();
        assert!(task_a.await.unwrap().unwrap());
        let rec_a = get_postprocess_job(&db, "job-conflict-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec_a.status, PostProcessJobStatus::Succeeded);
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), owner_a_bytes);
        assert!(!backup_path.exists());
        assert!(!staged_path.exists());
        let receipt_committed: SubtitlePublicationReceipt =
            serde_json::from_value(db.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
        assert_eq!(receipt_committed.job_id, "job-conflict-a");
        assert_eq!(receipt_committed.state, "committed");
    }

    #[tokio::test]
    async fn retry_after_non_destination_install_failure_never_marks_manual_edit_or_overwrites_real_edit(
    ) {
        use crate::providers::{upsert_subtitle_track, SubtitleLanguageProfile, SubtitleTrackRow};
        use crate::worker::{
            get_postprocess_job, retry_postprocess_job_manual, EnqueuePostprocessJob,
            PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use tokio_util::sync::CancellationToken;

        struct StageThenTamperStagedHandler {
            video_path: PathBuf,
            sidecar_path: PathBuf,
            old_bytes: Vec<u8>,
            new_bytes: Vec<u8>,
        }

        #[async_trait]
        impl PostProcessJobHandler for StageThenTamperStagedHandler {
            fn module_id(&self) -> &'static str {
                "stage_tamper_test"
            }

            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_sync"]
            }

            async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
                let target = SidecarInstallTarget {
                    media_file_id: job.media_file_id.clone().unwrap(),
                    catalog_item_id: job.catalog_item_id.clone().unwrap(),
                    track_id: Some("mf-nondest:RetryNonDest.2025.en.srt".into()),
                };
                let staged = stage_and_record_sidecar_replacement(
                    ctx,
                    &target,
                    &self.video_path,
                    &self.sidecar_path,
                    &self.new_bytes,
                    Some(&self.old_bytes),
                )
                .await
                .unwrap()
                .expect("staged replacement");

                // Mutate staged temp file (non-destination failure) while lease is still active.
                std::fs::write(&staged.receipt.staged_path, b"tampered-staged-temp").unwrap();
                let err = install_staged_sidecar_replacement(ctx, staged)
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains("staged subtitle"), "{err}");
                JobOutcome::Retry {
                    reason: err.to_string(),
                    retry_after: None,
                }
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("retry_nondest.db")).unwrap();
        let video_path = dir.path().join("RetryNonDest.2025.mkv");
        let sidecar_path = dir.path().join("RetryNonDest.2025.en.srt");
        let old_trusted = b"1\n00:00:01,000 --> 00:00:03,000\nTrusted original\n";
        let staged_new = b"1\n00:00:02,000 --> 00:00:04,000\nStaged aligned\n";
        let manual_edit = b"1\n00:00:01,000 --> 00:00:03,000\nReal manual edit\n";

        std::fs::write(&video_path, b"video-nondest").unwrap();
        std::fs::write(&sidecar_path, old_trusted).unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "mov-nondest".into(),
            kind: MediaKind::Movie,
            title: "RetryNonDest".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-nondest".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "mov-nondest",
                video_path.clone(),
                &std::fs::metadata(&video_path).unwrap(),
            )
        })
        .await
        .unwrap();
        crate::providers::upsert_subtitle_language_profile(
            &db,
            &SubtitleLanguageProfile::default(),
        )
        .await
        .unwrap();
        upsert_subtitle_track(
            &db,
            &SubtitleTrackRow {
                id: "mf-nondest:RetryNonDest.2025.en.srt".into(),
                media_file_id: "mf-nondest".into(),
                catalog_item_id: "mov-nondest".into(),
                path: sidecar_path.to_string_lossy().to_string(),
                language: "en".into(),
                format: "srt".into(),
                forced: false,
                hearing_impaired: false,
                provider: Some("podnapisi".into()),
                provider_sub_id: Some("sub-orig".into()),
                release_name: None,
                score: Some(85),
                hash_matched: false,
                synced: false,
                sync_engine: "none".into(),
                sync_offset_ms: None,
                sync_error: None,
                size_bytes: old_trusted.len() as i64,
                sha256: Some(sha256_hex(old_trusted)),
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let stage_worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission.clone(),
            budget.clone(),
        )
        .with_boot_id("boot-nondest");
        stage_worker.register_handler(Arc::new(StageThenTamperStagedHandler {
            video_path: video_path.clone(),
            sidecar_path: sidecar_path.clone(),
            old_bytes: old_trusted.to_vec(),
            new_bytes: staged_new.to_vec(),
        }));

        let cancel = CancellationToken::new();
        let mut job_a = EnqueuePostprocessJob::new(
            "job-retry-nondest",
            "stage_tamper_test",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        job_a.catalog_item_id = Some("mov-nondest".into());
        job_a.media_file_id = Some("mf-nondest".into());
        job_a.detail_json = json!({ "track_id": "mf-nondest:RetryNonDest.2025.en.srt" });
        stage_worker.enqueue(&job_a).await.unwrap();

        assert!(stage_worker.process_once(&cancel).await.unwrap());
        let rec_a = get_postprocess_job(&db, "job-retry-nondest")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec_a.status, PostProcessJobStatus::RetryWait);

        // Non-destination failure must preserve the original staged receipt and scratch files,
        // and must NOT label it preserved_manual_edit.
        let pub_key = subtitle_publication_key(&sidecar_path);
        let receipt_after_fail: SubtitlePublicationReceipt =
            serde_json::from_value(db.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
        assert_eq!(receipt_after_fail.state, "staged");
        assert_eq!(receipt_after_fail.job_id, "job-retry-nondest");
        assert!(Path::new(&receipt_after_fail.staged_path).exists());
        assert!(Path::new(receipt_after_fail.backup_path.as_ref().unwrap()).exists());
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), old_trusted);

        // Retry on the real SubtitlePostProcessHandler: recovers cleanly and succeeds.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET module_id = 'subtitles' WHERE id = 'job-retry-nondest'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::Disabled);
        let replay_worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission.clone(),
            budget,
        )
        .with_boot_id("boot-replay-nondest");
        replay_worker.register_handler(Arc::new(SubtitlePostProcessHandler::new(
            db.clone(),
            Vec::new(),
            sync_engine,
            admission,
            "ffmpeg",
        )));

        retry_postprocess_job_manual(&db, "job-retry-nondest")
            .await
            .unwrap();
        assert!(replay_worker.process_once(&cancel).await.unwrap());
        let done_a = get_postprocess_job(&db, "job-retry-nondest")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_a.status, PostProcessJobStatus::Succeeded);
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), old_trusted);

        // Now trigger another non-destination failure, then apply a real manual edit before retry.
        // Recovery must preserve the real manual edit and block the job without overwriting it.
        let mut job_b = EnqueuePostprocessJob::new(
            "job-retry-real-edit",
            "stage_tamper_test",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        job_b.catalog_item_id = Some("mov-nondest".into());
        job_b.media_file_id = Some("mf-nondest".into());
        job_b.detail_json = json!({ "track_id": "mf-nondest:RetryNonDest.2025.en.srt" });
        stage_worker.enqueue(&job_b).await.unwrap();
        assert!(stage_worker.process_once(&cancel).await.unwrap());

        std::fs::write(&sidecar_path, manual_edit).unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET module_id = 'subtitles' WHERE id = 'job-retry-real-edit'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        retry_postprocess_job_manual(&db, "job-retry-real-edit")
            .await
            .unwrap();
        assert!(replay_worker.process_once(&cancel).await.unwrap());
        let done_b = get_postprocess_job(&db, "job-retry-real-edit")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_b.status, PostProcessJobStatus::Blocked);
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), manual_edit);
        let receipt_b: SubtitlePublicationReceipt =
            serde_json::from_value(db.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
        assert_eq!(receipt_b.state, "preserved_manual_edit");
        assert_eq!(receipt_b.job_id, "job-retry-real-edit");
    }

    #[tokio::test]
    async fn sidecar_abort_before_receipt_cleans_scratch_preserves_original_and_allows_fenced_retry(
    ) {
        use crate::providers::{upsert_subtitle_track, SubtitleLanguageProfile, SubtitleTrackRow};
        use crate::worker::{
            get_postprocess_job, retry_postprocess_job_manual, EnqueuePostprocessJob,
            PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use std::sync::Mutex;
        use tokio::sync::Notify;
        use tokio_util::sync::CancellationToken;

        struct AbortBeforeReceiptHandler {
            db: Database,
            video_path: PathBuf,
            sidecar_path: PathBuf,
            old_bytes: Vec<u8>,
            new_bytes: Vec<u8>,
            cancel: CancellationToken,
            captured_ctx: Arc<Mutex<Option<JobContext>>>,
            pause_instead_of_error: bool,
            staged_ready: Arc<Notify>,
            never_release: Arc<Notify>,
        }

        #[async_trait]
        impl PostProcessJobHandler for AbortBeforeReceiptHandler {
            fn module_id(&self) -> &'static str {
                "abort_before_receipt_test"
            }

            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_sync"]
            }

            async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
                *self.captured_ctx.lock().unwrap() = Some(ctx.clone());
                let target = SidecarInstallTarget {
                    media_file_id: job.media_file_id.clone().unwrap(),
                    catalog_item_id: job.catalog_item_id.clone().unwrap(),
                    track_id: Some("mf-abr:AbortBeforeReceipt.2025.en.srt".into()),
                };
                let db = self.db.clone();
                let pub_key = subtitle_publication_key(&self.sidecar_path);
                let expected_old = self.old_bytes.clone();
                let expected_new = self.new_bytes.clone();
                let cancel = self.cancel.clone();
                let pause = self.pause_instead_of_error;
                let staged_ready = Arc::clone(&self.staged_ready);
                let never_release = Arc::clone(&self.never_release);

                let hook: BeforeReceiptHook =
                    Box::new(move |preview: &StagedSidecarReplacement| {
                        let staged_path = PathBuf::from(&preview.receipt.staged_path);
                        let backup_path = preview.receipt.backup_path.as_ref().map(PathBuf::from);
                        Box::pin(async move {
                            assert_eq!(std::fs::read(&staged_path).unwrap(), expected_new);
                            let bp = backup_path.expect("backup should be staged when dest exists");
                            assert_eq!(std::fs::read(&bp).unwrap(), expected_old);
                            assert!(
                                db.get_kv(&pub_key).await.unwrap().is_none(),
                                "receipt must not exist before DB commit"
                            );
                            if pause {
                                staged_ready.notify_one();
                                never_release.notified().await;
                                Ok(())
                            } else {
                                cancel.cancel();
                                Err(MonarrError::Policy(
                                    "injected abort after staged bytes before receipt".into(),
                                ))
                            }
                        })
                    });

                let err = stage_and_record_sidecar_replacement_with_hook(
                    ctx,
                    &target,
                    &self.video_path,
                    &self.sidecar_path,
                    &self.new_bytes,
                    Some(&self.old_bytes),
                    hook,
                )
                .await
                .unwrap_err();
                JobOutcome::Retry {
                    reason: err.to_string(),
                    retry_after: None,
                }
            }
        }

        struct InstallOnRetryHandler {
            video_path: PathBuf,
            sidecar_path: PathBuf,
            old_bytes: Option<Vec<u8>>,
            new_bytes: Vec<u8>,
        }

        #[async_trait]
        impl PostProcessJobHandler for InstallOnRetryHandler {
            fn module_id(&self) -> &'static str {
                "install_retry_test"
            }

            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_sync"]
            }

            async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
                let pub_key = subtitle_publication_key(&self.sidecar_path);
                let verdict = recover_interrupted_sidecar_for_key(ctx, &pub_key)
                    .await
                    .unwrap();
                assert_eq!(verdict, RecoveryVerdict::None);
                let target = SidecarInstallTarget {
                    media_file_id: job.media_file_id.clone().unwrap(),
                    catalog_item_id: job.catalog_item_id.clone().unwrap(),
                    track_id: Some("mf-abr:AbortBeforeReceipt.2025.en.srt".into()),
                };
                install_sidecar_claimed(
                    ctx,
                    &target,
                    &self.video_path,
                    &self.sidecar_path,
                    &self.new_bytes,
                    self.old_bytes.as_deref(),
                )
                .await
                .unwrap();
                JobOutcome::Succeeded {
                    result_json: json!({ "installed": true }),
                }
            }
        }

        async fn count_receipts(db: &Database) -> i64 {
            db.with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM kv_settings WHERE key GLOB 'publication.subtitle.v1.*'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap()
        }

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("abort_before_receipt.db");
        let video_path = dir.path().join("AbortBeforeReceipt.2025.mkv");
        let sidecar_path = dir.path().join("AbortBeforeReceipt.2025.en.srt");
        let old_bytes = b"1\n00:00:01,000 --> 00:00:03,000\nOriginal trusted bytes\n";
        let new_bytes = b"1\n00:00:02,000 --> 00:00:04,000\nValidated staged bytes\n";

        std::fs::write(&video_path, b"video-abr").unwrap();
        std::fs::write(&sidecar_path, old_bytes).unwrap();
        let list_scratch = || -> Vec<String> {
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|name| name.starts_with(".monarr-sub-"))
                .collect()
        };
        let pub_key = subtitle_publication_key(&sidecar_path);

        {
            let db = Database::open(&db_path).unwrap();
            let now = Utc::now();

            db.upsert_catalog_item(&CatalogItem {
                id: "mov-abr".into(),
                kind: MediaKind::Movie,
                title: "AbortBeforeReceipt".into(),
                year: Some(2025),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: dir.path().to_path_buf(),
                status: "available".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
            db.insert_media_file(&MediaFileEntry {
                id: "mf-abr".into(),
                quality_label: "1080p".into(),
                score: 100,
                ..MediaFileEntry::discovered(
                    "mov-abr",
                    video_path.clone(),
                    &std::fs::metadata(&video_path).unwrap(),
                )
            })
            .await
            .unwrap();
            crate::providers::upsert_subtitle_language_profile(
                &db,
                &SubtitleLanguageProfile::default(),
            )
            .await
            .unwrap();
            upsert_subtitle_track(
                &db,
                &SubtitleTrackRow {
                    id: "mf-abr:AbortBeforeReceipt.2025.en.srt".into(),
                    media_file_id: "mf-abr".into(),
                    catalog_item_id: "mov-abr".into(),
                    path: sidecar_path.to_string_lossy().to_string(),
                    language: "en".into(),
                    format: "srt".into(),
                    forced: false,
                    hearing_impaired: false,
                    provider: Some("podnapisi".into()),
                    provider_sub_id: Some("sub-orig".into()),
                    release_name: None,
                    score: Some(85),
                    hash_matched: false,
                    synced: false,
                    sync_engine: "none".into(),
                    sync_offset_ms: None,
                    sync_error: None,
                    size_bytes: old_bytes.len() as i64,
                    sha256: Some(sha256_hex(old_bytes)),
                    created_at: now,
                    updated_at: now,
                },
            )
            .await
            .unwrap();

            let budget = ContainerMemoryBudget::from_cgroup_limit(None);
            let admission = SharedAdmissionController::new(&budget);

            // 1. Controlled cancel + error right after validated staged bytes, before receipt.
            let cancel_err = CancellationToken::new();
            let captured_ctx = Arc::new(Mutex::new(None));
            let worker_old_err = PostProcessWorker::new(
                db.clone(),
                PostProcessWorkerConfig::default(),
                admission.clone(),
                budget.clone(),
            )
            .with_boot_id("boot-old");
            worker_old_err.register_handler(Arc::new(AbortBeforeReceiptHandler {
                db: db.clone(),
                video_path: video_path.clone(),
                sidecar_path: sidecar_path.clone(),
                old_bytes: old_bytes.to_vec(),
                new_bytes: new_bytes.to_vec(),
                cancel: cancel_err.clone(),
                captured_ctx: Arc::clone(&captured_ctx),
                pause_instead_of_error: false,
                staged_ready: Arc::new(Notify::new()),
                never_release: Arc::new(Notify::new()),
            }));

            let mut job = EnqueuePostprocessJob::new(
                "job-abort-before-receipt",
                "abort_before_receipt_test",
                PostProcessJobKind::SubtitleSync,
                false,
            );
            job.catalog_item_id = Some("mov-abr".into());
            job.media_file_id = Some("mf-abr".into());
            job.detail_json = json!({ "track_id": "mf-abr:AbortBeforeReceipt.2025.en.srt" });
            worker_old_err.enqueue(&job).await.unwrap();

            assert!(worker_old_err.process_once(&cancel_err).await.unwrap());
            assert_eq!(std::fs::read(&sidecar_path).unwrap(), old_bytes);
            assert!(
                list_scratch().is_empty(),
                "scratch must be cleaned on abort"
            );
            assert!(db.get_kv(&pub_key).await.unwrap().is_none());
            assert_eq!(count_receipts(&db).await, 0);

            let stale_ctx = captured_ctx.lock().unwrap().take().unwrap();

            // 2. Future drop / task abort while paused after validated staged bytes, before receipt.
            let staged_ready = Arc::new(Notify::new());
            let never_release = Arc::new(Notify::new());
            let cancel_drop = CancellationToken::new();
            let worker_old_drop = PostProcessWorker::new(
                db.clone(),
                PostProcessWorkerConfig::default(),
                admission.clone(),
                budget.clone(),
            )
            .with_boot_id("boot-old");
            worker_old_drop.register_handler(Arc::new(AbortBeforeReceiptHandler {
                db: db.clone(),
                video_path: video_path.clone(),
                sidecar_path: sidecar_path.clone(),
                old_bytes: old_bytes.to_vec(),
                new_bytes: new_bytes.to_vec(),
                cancel: cancel_drop.clone(),
                captured_ctx: Arc::new(Mutex::new(None)),
                pause_instead_of_error: true,
                staged_ready: Arc::clone(&staged_ready),
                never_release: Arc::clone(&never_release),
            }));

            retry_postprocess_job_manual(&db, "job-abort-before-receipt")
                .await
                .unwrap();
            let handle = {
                let w = worker_old_drop.clone();
                let c = cancel_drop.clone();
                tokio::spawn(async move { w.process_once(&c).await })
            };
            tokio::time::timeout(Duration::from_secs(5), staged_ready.notified())
                .await
                .expect("worker should reach staged bytes before receipt");
            handle.abort();
            let _ = handle.await;
            // Cancel the worker's token and yield so the detached lease-heartbeat task
            // spawned by `execute_claimed_job` exits and drops its `Database` clone
            // before the DB is reopened later in this test.
            cancel_drop.cancel();
            tokio::task::yield_now().await;

            assert_eq!(std::fs::read(&sidecar_path).unwrap(), old_bytes);
            assert!(
                list_scratch().is_empty(),
                "future drop before receipt must not leave unowned scratch"
            );
            assert!(db.get_kv(&pub_key).await.unwrap().is_none());
            assert_eq!(count_receipts(&db).await, 0);

            // 3. Safe restart/retry on a new boot with the old boot fenced and no duplicate receipts.
            db.with_conn(|conn| {
                conn.execute(
                    "UPDATE postprocess_jobs SET module_id = 'install_retry_test' WHERE id = 'job-abort-before-receipt'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();

            let worker_new = PostProcessWorker::new(
                db.clone(),
                PostProcessWorkerConfig::default(),
                admission,
                budget,
            )
            .with_boot_id("boot-new");
            worker_new.register_handler(Arc::new(InstallOnRetryHandler {
                video_path: video_path.clone(),
                sidecar_path: sidecar_path.clone(),
                old_bytes: Some(old_bytes.to_vec()),
                new_bytes: new_bytes.to_vec(),
            }));

            retry_postprocess_job_manual(&db, "job-abort-before-receipt")
                .await
                .unwrap();
            let cancel_new = CancellationToken::new();
            assert!(worker_new.process_once(&cancel_new).await.unwrap());

            let done = get_postprocess_job(&db, "job-abort-before-receipt")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(done.status, PostProcessJobStatus::Succeeded);
            assert_eq!(std::fs::read(&sidecar_path).unwrap(), new_bytes);
            assert!(list_scratch().is_empty());
            assert_eq!(count_receipts(&db).await, 1);

            let receipt: SubtitlePublicationReceipt =
                serde_json::from_value(db.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
            assert_eq!(receipt.state, "committed");
            assert!(
                receipt.owner.starts_with("boot-new#"),
                "receipt owner should belong to new boot: {}",
                receipt.owner
            );

            // Old boot's stale context is fenced and cannot stage or mutate destination.
            let target = SidecarInstallTarget {
                media_file_id: "mf-abr".into(),
                catalog_item_id: "mov-abr".into(),
                track_id: Some("mf-abr:AbortBeforeReceipt.2025.en.srt".into()),
            };
            let stale_res = stage_and_record_sidecar_replacement(
                &stale_ctx,
                &target,
                &video_path,
                &sidecar_path,
                b"stale-old-boot-bytes",
                None,
            )
            .await;
            assert!(stale_res.is_err(), "old boot claim must be fenced");
            assert_eq!(std::fs::read(&sidecar_path).unwrap(), new_bytes);
            assert!(list_scratch().is_empty());
            assert_eq!(count_receipts(&db).await, 1);
        }

        // 4. Drop and reopen file-backed DB from disk; verify receipt/sidecar content,
        //    no scratch, and no duplicate publication on worker replay.
        let db_reopened = Database::open(&db_path).unwrap();
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), new_bytes);
        assert!(list_scratch().is_empty());
        assert_eq!(count_receipts(&db_reopened).await, 1);

        let reopened_job = get_postprocess_job(&db_reopened, "job-abort-before-receipt")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reopened_job.status, PostProcessJobStatus::Succeeded);

        let reopened_receipt: SubtitlePublicationReceipt =
            serde_json::from_value(db_reopened.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
        assert_eq!(reopened_receipt.state, "committed");
        assert_eq!(reopened_receipt.job_id, "job-abort-before-receipt");
        assert!(
            reopened_receipt.owner.starts_with("boot-new#"),
            "reopened receipt owner should belong to new boot: {}",
            reopened_receipt.owner
        );
        assert_eq!(reopened_receipt.media_file_id, "mf-abr");
        assert_eq!(reopened_receipt.catalog_item_id, "mov-abr");
        assert_eq!(
            reopened_receipt.track_id.as_deref(),
            Some("mf-abr:AbortBeforeReceipt.2025.en.srt")
        );
        assert_eq!(
            reopened_receipt.dest_path,
            canonical_publication_path(&sidecar_path).to_string_lossy()
        );
        assert!(reopened_receipt.old_existed);
        assert_eq!(
            reopened_receipt.old_sha256.as_deref(),
            Some(sha256_hex(old_bytes).as_str())
        );
        assert_eq!(reopened_receipt.staged_sha256, sha256_hex(new_bytes));
        assert_eq!(
            sha256_hex(&std::fs::read(&sidecar_path).unwrap()),
            reopened_receipt.staged_sha256
        );
        assert!(reopened_receipt.hold_reason.is_none());

        let budget_replay = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission_replay = SharedAdmissionController::new(&budget_replay);
        let worker_replay = PostProcessWorker::new(
            db_reopened.clone(),
            PostProcessWorkerConfig::default(),
            admission_replay,
            budget_replay,
        )
        .with_boot_id("boot-replay");
        worker_replay.register_handler(Arc::new(InstallOnRetryHandler {
            video_path: video_path.clone(),
            sidecar_path: sidecar_path.clone(),
            old_bytes: None,
            new_bytes: new_bytes.to_vec(),
        }));

        let cancel_replay = CancellationToken::new();
        assert!(
            !worker_replay.process_once(&cancel_replay).await.unwrap(),
            "completed job must not replay after DB reopen"
        );

        let mut replay_job = EnqueuePostprocessJob::new(
            "job-abort-before-receipt-replay",
            "install_retry_test",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        replay_job.catalog_item_id = Some("mov-abr".into());
        replay_job.media_file_id = Some("mf-abr".into());
        replay_job.detail_json = json!({ "track_id": "mf-abr:AbortBeforeReceipt.2025.en.srt" });
        worker_replay.enqueue(&replay_job).await.unwrap();
        assert!(worker_replay.process_once(&cancel_replay).await.unwrap());

        let replay_done = get_postprocess_job(&db_reopened, "job-abort-before-receipt-replay")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replay_done.status, PostProcessJobStatus::Succeeded);
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), new_bytes);
        assert!(list_scratch().is_empty());
        assert_eq!(count_receipts(&db_reopened).await, 1);

        let receipt_after_replay: SubtitlePublicationReceipt =
            serde_json::from_value(db_reopened.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
        assert_eq!(receipt_after_replay.job_id, "job-abort-before-receipt");
        assert_eq!(receipt_after_replay.owner, reopened_receipt.owner);
        assert_eq!(receipt_after_replay.updated_at, reopened_receipt.updated_at);
        assert_eq!(receipt_after_replay.state, "committed");
        assert_eq!(receipt_after_replay.staged_sha256, sha256_hex(new_bytes));
    }

    #[tokio::test]
    async fn load_media_context_resolves_authoritative_episode_without_sxxeyy_filename() {
        use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, NodeStatus};
        use monarr_db::{MediaFileDetailsRow, MediaFileEntry};

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("ctx_auth.db")).unwrap();
        let now = Utc::now();

        let ep_a_path = dir.path().join("Show.Special.Episode.Title.1080p.mkv");
        let ep_b_path = dir.path().join("Show.S09E99.WrongName.1080p.mkv");
        let ep_c_path = dir.path().join("Show.NoToken.DetailsOnly.mkv");
        std::fs::write(&ep_a_path, b"video-a").unwrap();
        std::fs::write(&ep_b_path, b"video-b").unwrap();
        std::fs::write(&ep_c_path, b"video-c").unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "tv-auth".into(),
            kind: MediaKind::Tv,
            title: "Authoritative Show".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        for (mfid, path) in [
            ("mf-a", &ep_a_path),
            ("mf-b", &ep_b_path),
            ("mf-c", &ep_c_path),
        ] {
            db.insert_media_file(&MediaFileEntry {
                id: mfid.into(),
                quality_label: "1080p".into(),
                score: 100,
                ..MediaFileEntry::discovered(
                    "tv-auth",
                    path.clone(),
                    &std::fs::metadata(path).unwrap(),
                )
            })
            .await
            .unwrap();
        }

        // 1. Authoritative episode via domain_meta_json.episode_file_id with no SxxEyy in filename.
        db.upsert_catalog_node(&CatalogNode {
            id: "tv-auth:s03e07".into(),
            catalog_item_id: "tv-auth".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(3),
            secondary_index: Some(7),
            title: "Episode Seven".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({ "episode_file_id": "mf-a" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // 2. Authoritative episode via domain_meta_json.media_file_id overriding conflicting filename.
        db.upsert_catalog_node(&CatalogNode {
            id: "tv-auth:s01e04".into(),
            catalog_item_id: "tv-auth".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(4),
            title: "Episode Four".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({ "media_file_id": "mf-b" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // 3. Authoritative episode via media_file_details.node_ids_json with no SxxEyy in filename.
        db.upsert_catalog_node(&CatalogNode {
            id: "tv-auth:s02e11".into(),
            catalog_item_id: "tv-auth".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(11),
            title: "Episode Eleven".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: "mf-c".into(),
            node_ids: vec!["tv-auth:s02e11".into()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: json!([]),
            original_file_path: None,
            updated_at: now,
        })
        .await
        .unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget,
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::Disabled);
        let handler =
            SubtitlePostProcessHandler::new(db, Vec::new(), sync_engine, admission, "ffmpeg");

        let ctx_a = handler
            .load_media_context("mf-a", false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ctx_a.season, Some(3));
        assert_eq!(ctx_a.episode, Some(7));

        let ctx_b = handler
            .load_media_context("mf-b", false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ctx_b.season, Some(1));
        assert_eq!(ctx_b.episode, Some(4));

        let ctx_c = handler
            .load_media_context("mf-c", false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ctx_c.season, Some(2));
        assert_eq!(ctx_c.episode, Some(11));
    }

    #[tokio::test]
    async fn load_media_context_handles_missing_conflicting_and_pack_nodes() {
        use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, NodeStatus};
        use monarr_db::{MediaFileDetailsRow, MediaFileEntry};

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("ctx_conflict.db")).unwrap();
        let now = Utc::now();

        let pack_path = dir.path().join("Show.S02E01.1080p.mkv");
        let conflict_path = dir.path().join("Show.S01E03.1080p.mkv");
        let missing_detail_path = dir.path().join("Show.S04E05.1080p.mkv");
        let legacy_ok_path = dir.path().join("Show.S05E08.1080p.mkv");
        let legacy_pack_path = dir.path().join("Show.S05E09-E10.1080p.mkv");
        let legacy_taken_path = dir.path().join("Show.S06E01.1080p.mkv");
        let owner_path = dir.path().join("Show.RealOwner.mkv");
        for p in [
            &pack_path,
            &conflict_path,
            &missing_detail_path,
            &legacy_ok_path,
            &legacy_pack_path,
            &legacy_taken_path,
            &owner_path,
        ] {
            std::fs::write(p, b"video").unwrap();
        }

        db.upsert_catalog_item(&CatalogItem {
            id: "tv-conf".into(),
            kind: MediaKind::Tv,
            title: "Conflict Show".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        for (mfid, path) in [
            ("mf-pack", &pack_path),
            ("mf-conflict", &conflict_path),
            ("mf-missing-detail", &missing_detail_path),
            ("mf-legacy-ok", &legacy_ok_path),
            ("mf-legacy-pack", &legacy_pack_path),
            ("mf-legacy-taken", &legacy_taken_path),
            ("mf-owner", &owner_path),
        ] {
            db.insert_media_file(&MediaFileEntry {
                id: mfid.into(),
                quality_label: "1080p".into(),
                score: 100,
                ..MediaFileEntry::discovered(
                    "tv-conf",
                    path.clone(),
                    &std::fs::metadata(path).unwrap(),
                )
            })
            .await
            .unwrap();
        }

        // Same-season multi-episode pack: must not assign a single wrong episode.
        for (nid, ep) in [("tv-conf:s02e01", 1), ("tv-conf:s02e02", 2)] {
            db.upsert_catalog_node(&CatalogNode {
                id: nid.into(),
                catalog_item_id: "tv-conf".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(2),
                secondary_index: Some(ep),
                title: format!("Pack Ep {ep}"),
                monitored: true,
                air_or_release_at: Some(now),
                status: NodeStatus::Available,
                cutoff_met: true,
                domain_meta: json!({ "episode_file_id": "mf-pack" }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }

        // Conflicting nodes across different seasons linked to one file.
        for (nid, s, e) in [("tv-conf:s01e03", 1, 3), ("tv-conf:s02e04", 2, 4)] {
            db.upsert_catalog_node(&CatalogNode {
                id: nid.into(),
                catalog_item_id: "tv-conf".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(s),
                secondary_index: Some(e),
                title: "Conflict".into(),
                monitored: true,
                air_or_release_at: Some(now),
                status: NodeStatus::Available,
                cutoff_met: true,
                domain_meta: json!({ "episode_file_id": "mf-conflict" }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }

        // File with media_file_details pointing to a missing node ID.
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: "mf-missing-detail".into(),
            node_ids: vec!["tv-conf:does-not-exist".into()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: json!([]),
            original_file_path: None,
            updated_at: now,
        })
        .await
        .unwrap();

        // Episode S06E01 is already owned by mf-owner, so mf-legacy-taken cannot claim it via filename.
        db.upsert_catalog_node(&CatalogNode {
            id: "tv-conf:s06e01".into(),
            catalog_item_id: "tv-conf".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(6),
            secondary_index: Some(1),
            title: "Owned Elsewhere".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({ "episode_file_id": "mf-owner" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget,
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::Disabled);
        let handler =
            SubtitlePostProcessHandler::new(db, Vec::new(), sync_engine, admission, "ffmpeg");

        let pack = handler
            .load_media_context("mf-pack", false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pack.season, Some(2));
        assert_eq!(pack.episode, None);

        let conflict = handler
            .load_media_context("mf-conflict", false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(conflict.season, None);
        assert_eq!(conflict.episode, None);

        let missing_detail = handler
            .load_media_context("mf-missing-detail", false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(missing_detail.season, None);
        assert_eq!(missing_detail.episode, None);

        let legacy_ok = handler
            .load_media_context("mf-legacy-ok", false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(legacy_ok.season, Some(5));
        assert_eq!(legacy_ok.episode, Some(8));

        let legacy_pack = handler
            .load_media_context("mf-legacy-pack", false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(legacy_pack.season, None);
        assert_eq!(legacy_pack.episode, None);

        let legacy_taken = handler
            .load_media_context("mf-legacy-taken", false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(legacy_taken.season, None);
        assert_eq!(legacy_taken.episode, None);

        assert!(handler
            .load_media_context("mf-nonexistent", false)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn subtitle_handler_auto_live_check_gates_auto_jobs_and_preserves_manual_and_active_paths(
    ) {
        use crate::providers::{
            DownloadedSubtitle, ProviderError, ProviderHealth, ProviderSearchOutput,
            SubtitleLanguageProfile,
        };
        use crate::worker::{
            get_postprocess_job, EnqueuePostprocessJob, PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::sync::Notify;
        use tokio_util::sync::CancellationToken;

        struct PolicyMockProvider {
            throttle_ru: Arc<AtomicBool>,
            search_calls: Arc<AtomicUsize>,
            download_calls: Arc<AtomicUsize>,
            gate_downloads: Arc<AtomicBool>,
            download_started: Arc<Notify>,
            release_download: Arc<Notify>,
        }

        #[async_trait]
        impl SubtitleProvider for PolicyMockProvider {
            fn id(&self) -> &'static str {
                "opensubtitles"
            }

            fn display_name(&self) -> &'static str {
                "Policy Mock"
            }

            async fn search(
                &self,
                q: &SubtitleSearchQuery,
            ) -> std::result::Result<ProviderSearchOutput, ProviderError> {
                self.search_calls.fetch_add(1, Ordering::SeqCst);
                Ok(ProviderSearchOutput {
                    provider: self.id().to_string(),
                    candidates: vec![SubtitleCandidate {
                        provider: self.id().to_string(),
                        provider_sub_id: format!("sub-{}", q.media_file_id),
                        language: q.language.clone(),
                        format: "srt".to_string(),
                        forced: q.forced,
                        hearing_impaired: false,
                        release_name: "AutoPolicy.2025.1080p.WEB-DL.x264-GRP".to_string(),
                        uploader: Some("tester".to_string()),
                        download_count: 1000,
                        moviehash_match: true,
                        imdb_match: true,
                        tmdb_match: true,
                        season: q.season,
                        episode: q.episode,
                        year: q.year,
                        download_ref: "ref-1".to_string(),
                        metadata_json: json!({}),
                    }],
                    rate_limited_until: None,
                })
            }

            async fn download(
                &self,
                candidate: &SubtitleCandidate,
                _target_season: Option<i32>,
                _target_episode: Option<i32>,
            ) -> std::result::Result<DownloadedSubtitle, ProviderError> {
                self.download_calls.fetch_add(1, Ordering::SeqCst);
                if candidate.language == "ru" && self.throttle_ru.load(Ordering::SeqCst) {
                    return Err(ProviderError::RateLimited {
                        provider: self.id().into(),
                        retry_after: None,
                        daily_reset_at: Some(Utc::now() + chrono::Duration::hours(2)),
                        message: "daily limit reached".into(),
                    });
                }
                if self.gate_downloads.load(Ordering::SeqCst) {
                    self.download_started.notify_one();
                    self.release_download.notified().await;
                }
                Ok(DownloadedSubtitle {
                    content: "1\n00:00:01,000 --> 00:00:03,000\nPolicy mock subtitle\n".to_string(),
                    format: SidecarSubtitleFormat::Srt,
                    detected_encoding: "utf-8".to_string(),
                    provider: self.id().to_string(),
                    provider_sub_id: candidate.provider_sub_id.clone(),
                })
            }

            async fn test_connection(&self) -> std::result::Result<ProviderHealth, ProviderError> {
                Ok(ProviderHealth {
                    provider: self.id().to_string(),
                    ok: true,
                    detail: "ok".to_string(),
                    authenticated: false,
                })
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("auto_live_policy.db")).unwrap();
        let now = Utc::now();

        let auto_video = dir.path().join("AutoDisabled.2025.mkv");
        let manual_video = dir.path().join("ManualAuthorized.2025.mkv");
        let midflight_video = dir.path().join("MidflightDisabled.2025.mkv");
        for (cid, mfid, vp, title) in [
            ("mov-auto", "mf-auto", &auto_video, "AutoDisabled"),
            ("mov-manual", "mf-manual", &manual_video, "ManualAuthorized"),
            (
                "mov-midflight",
                "mf-midflight",
                &midflight_video,
                "MidflightDisabled",
            ),
        ] {
            std::fs::write(vp, b"video-bytes").unwrap();
            db.upsert_catalog_item(&CatalogItem {
                id: cid.into(),
                kind: MediaKind::Movie,
                title: title.into(),
                year: Some(2025),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: dir.path().to_path_buf(),
                status: "available".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
            db.insert_media_file(&MediaFileEntry {
                id: mfid.into(),
                quality_label: "1080p".into(),
                score: 100,
                ..MediaFileEntry::discovered(cid, vp.clone(), &std::fs::metadata(vp).unwrap())
            })
            .await
            .unwrap();
        }
        crate::providers::upsert_subtitle_language_profile(
            &db,
            &SubtitleLanguageProfile::default(),
        )
        .await
        .unwrap();

        let search_calls = Arc::new(AtomicUsize::new(0));
        let download_calls = Arc::new(AtomicUsize::new(0));
        let gate_downloads = Arc::new(AtomicBool::new(false));
        let download_started = Arc::new(Notify::new());
        let release_download = Arc::new(Notify::new());
        let throttle_ru = Arc::new(AtomicBool::new(false));
        let provider: Arc<dyn SubtitleProvider> = Arc::new(PolicyMockProvider {
            throttle_ru: Arc::clone(&throttle_ru),
            search_calls: Arc::clone(&search_calls),
            download_calls: Arc::clone(&download_calls),
            gate_downloads: Arc::clone(&gate_downloads),
            download_started: Arc::clone(&download_started),
            release_download: Arc::clone(&release_download),
        });

        let auto_live = Arc::new(AtomicBool::new(false));
        let auto_live_flag = Arc::clone(&auto_live);
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::Disabled);
        let handler = SubtitlePostProcessHandler::new(
            db.clone(),
            vec![provider],
            sync_engine,
            admission.clone(),
            "ffmpeg",
        )
        .with_auto_live_check(Arc::new(move || auto_live_flag.load(Ordering::SeqCst)));

        let install_admission = admission.clone();
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        );
        worker.register_handler(Arc::new(handler));
        let cancel = CancellationToken::new();

        // 1. Disabled auto fetch does not contact providers or write.
        let mut auto_fetch = EnqueuePostprocessJob::new(
            "bazarr:fetch:mf-auto",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        auto_fetch.catalog_item_id = Some("mov-auto".into());
        auto_fetch.media_file_id = Some("mf-auto".into());
        worker.enqueue(&auto_fetch).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let done_auto_fetch = get_postprocess_job(&db, "bazarr:fetch:mf-auto")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_auto_fetch.status, PostProcessJobStatus::Succeeded);
        assert_eq!(done_auto_fetch.result_json["skipped"], "auto_live_disabled");
        assert_eq!(search_calls.load(Ordering::SeqCst), 0);
        assert_eq!(download_calls.load(Ordering::SeqCst), 0);
        let auto_sidecar = dir.path().join("AutoDisabled.2025.en.srt");
        assert!(!auto_sidecar.exists());
        assert!(list_subtitle_tracks_for_file(&db, "mf-auto")
            .await
            .unwrap()
            .is_empty());
        assert!(db
            .get_kv(&subtitle_publication_key(&auto_sidecar))
            .await
            .unwrap()
            .is_none());

        // 2. Disabled auto upgrade sweep does not contact providers or write.
        let mut auto_upgrade = EnqueuePostprocessJob::new(
            "bazarr:upgrade:mf-auto",
            "subtitles",
            PostProcessJobKind::SubtitleUpgradeSweep,
            false,
        );
        auto_upgrade.catalog_item_id = Some("mov-auto".into());
        auto_upgrade.media_file_id = Some("mf-auto".into());
        auto_upgrade.detail_json = json!({
            "file_revision": subtitle_file_revision(&auto_video).unwrap(),
            "upgrade_slots": [],
        });
        worker.enqueue(&auto_upgrade).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let done_auto_upgrade = get_postprocess_job(&db, "bazarr:upgrade:mf-auto")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_auto_upgrade.status, PostProcessJobStatus::Succeeded);
        assert_eq!(
            done_auto_upgrade.result_json["skipped"],
            "auto_live_disabled"
        );
        assert_eq!(search_calls.load(Ordering::SeqCst), 0);
        assert_eq!(download_calls.load(Ordering::SeqCst), 0);
        assert!(!auto_sidecar.exists());
        assert!(list_subtitle_tracks_for_file(&db, "mf-auto")
            .await
            .unwrap()
            .is_empty());

        // 3. Explicit authorized manual candidate action still succeeds while auto_live is false.
        let mut manual_job = EnqueuePostprocessJob::new(
            "manual:cand:mf-manual",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        manual_job.catalog_item_id = Some("mov-manual".into());
        manual_job.media_file_id = Some("mf-manual".into());
        manual_job.detail_json = json!({
            "candidate": {
                "provider": "opensubtitles",
                "provider_sub_id": "sub-manual-1",
                "language": "en",
                "format": "srt",
                "forced": false,
                "hearing_impaired": false,
                "release_name": "ManualAuthorized.2025.1080p.WEB-DL.x264-GRP",
                "uploader": "tester",
                "download_count": 500,
                "moviehash_match": true,
                "imdb_match": true,
                "tmdb_match": true,
                "season": null,
                "episode": null,
                "year": 2025,
                "download_ref": "ref-manual",
                "metadata_json": {}
            }
        });
        worker.enqueue(&manual_job).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let done_manual = get_postprocess_job(&db, "manual:cand:mf-manual")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_manual.status, PostProcessJobStatus::Succeeded);
        assert_eq!(download_calls.load(Ordering::SeqCst), 1);
        let manual_sidecar = dir.path().join("ManualAuthorized.2025.en.srt");
        assert!(manual_sidecar.exists());
        assert_eq!(
            list_subtitle_tracks_for_file(&db, "mf-manual")
                .await
                .unwrap()
                .len(),
            1
        );

        // 4. Auto fetch disabled after queueing / during awaited provider download does not publish.
        auto_live.store(true, Ordering::SeqCst);
        gate_downloads.store(true, Ordering::SeqCst);
        let mut midflight_job = EnqueuePostprocessJob::new(
            "bazarr:fetch:mf-midflight",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        midflight_job.catalog_item_id = Some("mov-midflight".into());
        midflight_job.media_file_id = Some("mf-midflight".into());
        worker.enqueue(&midflight_job).await.unwrap();
        let mid_task = {
            let w = worker.clone();
            let c = cancel.clone();
            tokio::spawn(async move { w.process_once(&c).await })
        };
        tokio::time::timeout(Duration::from_secs(2), download_started.notified())
            .await
            .expect("midflight job should reach provider download");
        auto_live.store(false, Ordering::SeqCst);
        release_download.notify_one();
        assert!(mid_task.await.unwrap().unwrap());
        let done_midflight = get_postprocess_job(&db, "bazarr:fetch:mf-midflight")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_midflight.status, PostProcessJobStatus::Succeeded);
        assert_eq!(done_midflight.result_json["skipped"], "auto_live_disabled");
        let midflight_sidecar = dir.path().join("MidflightDisabled.2025.en.srt");
        assert!(!midflight_sidecar.exists());
        assert!(list_subtitle_tracks_for_file(&db, "mf-midflight")
            .await
            .unwrap()
            .is_empty());
        assert!(db
            .get_kv(&subtitle_publication_key(&midflight_sidecar))
            .await
            .unwrap()
            .is_none());

        // 5. A valid provider result still needs byte verification before installation.
        crate::subtitle_module::deny_individual_checks(&db);
        gate_downloads.store(false, Ordering::SeqCst);
        auto_live.store(true, Ordering::SeqCst);
        auto_fetch.force_requeue = true;
        worker.enqueue(&auto_fetch).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let without_proof = get_postprocess_job(&db, "bazarr:fetch:mf-auto")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(without_proof.status, PostProcessJobStatus::Blocked);
        assert!(without_proof
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("before sidecar write"));
        assert!(!auto_sidecar.exists());

        db.set_byte_verification_admission(Arc::new(install_admission));
        worker.enqueue(&auto_fetch).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let done_active = get_postprocess_job(&db, "bazarr:fetch:mf-auto")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_active.status, PostProcessJobStatus::Succeeded);
        assert_eq!(
            done_active.result_json["acquired"],
            json!(["AutoDisabled.2025.en.srt"])
        );
        assert!(auto_sidecar.exists());
        assert_eq!(
            list_subtitle_tracks_for_file(&db, "mf-auto")
                .await
                .unwrap()
                .len(),
            1
        );
        let receipt: SubtitlePublicationReceipt = serde_json::from_value(
            db.get_kv(&subtitle_publication_key(&auto_sidecar))
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(receipt.state, "committed");

        // 6. Retrying an automatic job must use fresh audio evidence before
        // contacting even the mock provider. The previous attempt cached only
        // the container header and left this file without a sidecar.
        let profile = SubtitleLanguageProfile {
            items: ["en", "es", "ru", "fr"]
                .into_iter()
                .map(|lang| crate::providers::LanguageProfileItem {
                    lang: lang.into(),
                    audio_exclude: true,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        crate::providers::upsert_subtitle_language_profile(&db, &profile)
            .await
            .unwrap();
        let mut probe = monarr_core::MediaInfoSummary {
            probe_source: "ffprobe".into(),
            audio_languages: vec!["eng".into(), "spa".into(), "rus".into(), "fra".into()],
            audio_tracks: ["EN-us", "es_419", "RU", "fr-CA"]
                .into_iter()
                .enumerate()
                .map(|(idx, lang)| monarr_core::MediaAudioTrack {
                    stream_index: idx as u32 + 1,
                    language: Some(lang.into()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let fp = file_mediainfo_fingerprint(&midflight_video).unwrap();
        let searches = search_calls.load(Ordering::SeqCst);
        let downloads = download_calls.load(Ordering::SeqCst);
        midflight_job.force_requeue = true;
        let mut wrong_source = probe.clone();
        wrong_source.probe_source = "container_header".into();
        let mut ambiguous = probe.clone();
        ambiguous.audio_tracks[0].language = None;
        let mut conflicting = probe.clone();
        conflicting.audio_languages.pop();
        let mut unknown = probe.clone();
        unknown.audio_languages[0] = "und".into();
        unknown.audio_tracks[0].language = Some("und".into());
        for evidence in [
            None,
            Some((&probe, "stale")),
            Some((&wrong_source, &fp)),
            Some((&ambiguous, &fp)),
            Some((&conflicting, &fp)),
            Some((&unknown, &fp)),
        ] {
            if let Some((summary, stamp)) = evidence {
                db.save_verified_mediainfo("mf-midflight", summary, stamp)
                    .await
                    .unwrap();
            }
            worker.enqueue(&midflight_job).await.unwrap();
            assert!(worker.process_once(&cancel).await.unwrap());
            let held = get_postprocess_job(&db, &midflight_job.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(held.status, PostProcessJobStatus::Blocked);
            assert!(held.last_error.unwrap().contains("audio exclusion"));
        }
        db.save_verified_mediainfo("mf-midflight", &probe, &fp)
            .await
            .unwrap();
        worker.enqueue(&midflight_job).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let covered = get_postprocess_job(&db, &midflight_job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(covered.status, PostProcessJobStatus::Succeeded);
        assert_eq!(covered.result_json["status"], "all_slots_satisfied");
        assert_eq!(search_calls.load(Ordering::SeqCst), searches);
        assert_eq!(download_calls.load(Ordering::SeqCst), downloads);

        // The old job must evaluate newly requested French even when it was absent at enqueue time.
        probe.audio_languages.pop();
        probe.audio_tracks.pop();
        db.save_verified_mediainfo("mf-midflight", &probe, &fp)
            .await
            .unwrap();
        worker.enqueue(&midflight_job).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        assert_eq!(search_calls.load(Ordering::SeqCst), searches + 1);
        assert_eq!(download_calls.load(Ordering::SeqCst), downloads + 1);
        assert!(dir.path().join("MidflightDisabled.2025.fr.srt").exists());
        let filled = get_postprocess_job(&db, &midflight_job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(filled.result_json["evaluated_languages"], json!(["fr"]));

        // A reset between languages keeps a partial job eligible. The fresh
        // claim skips the sidecars already installed and finishes Russian.
        probe.audio_languages.truncate(1);
        probe.audio_tracks.truncate(1);
        db.save_verified_mediainfo("mf-midflight", &probe, &fp)
            .await
            .unwrap();
        throttle_ru.store(true, Ordering::SeqCst);
        worker.enqueue(&midflight_job).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let deferred = get_postprocess_job(&db, &midflight_job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(deferred.status, PostProcessJobStatus::RetryWait);
        assert_eq!(deferred.attempts, 0);
        assert!(deferred.next_run_at > Utc::now() + chrono::Duration::minutes(119));
        assert!(dir.path().join("MidflightDisabled.2025.es.srt").exists());
        assert!(!dir.path().join("MidflightDisabled.2025.ru.srt").exists());
        let before_reset = download_calls.load(Ordering::SeqCst);
        throttle_ru.store(false, Ordering::SeqCst);
        let retry_id = midflight_job.id.clone();
        db.with_conn(move |conn| {
            conn.execute("UPDATE postprocess_jobs SET next_run_at='2020-01-01T00:00:00Z' WHERE id=?1 AND status='retry_wait'", [retry_id]).unwrap();
            Ok(())
        }).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let done = get_postprocess_job(&db, &midflight_job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.status, PostProcessJobStatus::Succeeded);
        assert_eq!(done.result_json["evaluated_languages"], json!(["ru"]));
        assert_eq!(download_calls.load(Ordering::SeqCst), before_reset + 1);
        assert!(dir.path().join("MidflightDisabled.2025.ru.srt").exists());
    }

    #[tokio::test]
    async fn auto_live_withdrawn_mid_publication_prevents_write_cleans_scratch_and_recovers() {
        use crate::providers::SubtitleLanguageProfile;
        use crate::worker::{
            get_postprocess_job, EnqueuePostprocessJob, PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio_util::sync::CancellationToken;

        struct MidPubWithdrawHandler {
            db: Database,
            video_path: PathBuf,
            sidecar_path: PathBuf,
            old_bytes: Vec<u8>,
            new_bytes: Vec<u8>,
            live: Arc<AtomicBool>,
        }

        #[async_trait]
        impl PostProcessJobHandler for MidPubWithdrawHandler {
            fn module_id(&self) -> &'static str {
                "midpub_withdraw_test"
            }

            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }

            async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
                let mf_id = job.media_file_id.clone().unwrap();
                let target = SidecarInstallTarget {
                    media_file_id: mf_id.clone(),
                    catalog_item_id: job.catalog_item_id.clone().unwrap(),
                    track_id: Some("mf-midpub:MidPub.2025.en.srt".into()),
                };
                let live_flag = Arc::clone(&self.live);
                let guarded =
                    ctx.with_publish_check(Arc::new(move || live_flag.load(Ordering::SeqCst)));

                let list_scratch = || -> Vec<String> {
                    std::fs::read_dir(self.sidecar_path.parent().unwrap())
                        .unwrap()
                        .filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .filter(|n| n.starts_with(".monarr-sub-"))
                        .collect()
                };

                // 1. Policy withdrawn before receipt commit: stage fails, no receipt, no leaked scratch.
                let live_hook = Arc::clone(&self.live);
                let hook: BeforeReceiptHook = Box::new(move |_preview| {
                    Box::pin(async move {
                        live_hook.store(false, Ordering::SeqCst);
                        Ok(())
                    })
                });
                let err_stage = stage_and_record_sidecar_replacement_with_hook(
                    &guarded,
                    &target,
                    &self.video_path,
                    &self.sidecar_path,
                    &self.new_bytes,
                    Some(&self.old_bytes),
                    hook,
                )
                .await
                .unwrap_err();
                assert!(
                    err_stage.to_string().contains("lost its claim"),
                    "{err_stage}"
                );
                assert!(self
                    .db
                    .get_kv(&subtitle_publication_key(&self.sidecar_path))
                    .await
                    .unwrap()
                    .is_none());
                assert!(list_scratch().is_empty());
                assert_eq!(std::fs::read(&self.sidecar_path).unwrap(), self.old_bytes);

                // 2. Policy withdrawn after staged receipt commit, before final install:
                // final install rejects write, and recovery with original claim rules cleans scratch.
                self.live.store(true, Ordering::SeqCst);
                let staged = stage_and_record_sidecar_replacement(
                    &guarded,
                    &target,
                    &self.video_path,
                    &self.sidecar_path,
                    &self.new_bytes,
                    Some(&self.old_bytes),
                )
                .await
                .unwrap()
                .expect("should stage while live");

                self.live.store(false, Ordering::SeqCst);
                let err_install = install_staged_sidecar_replacement(&guarded, staged)
                    .await
                    .unwrap_err();
                assert!(
                    err_install.to_string().contains("lost its claim"),
                    "{err_install}"
                );
                assert_eq!(std::fs::read(&self.sidecar_path).unwrap(), self.old_bytes);

                let verdict = recover_interrupted_sidecars_for_media_file(ctx, &mf_id)
                    .await
                    .unwrap();
                assert_eq!(verdict, RecoveryVerdict::None);
                assert!(list_scratch().is_empty());
                assert_eq!(std::fs::read(&self.sidecar_path).unwrap(), self.old_bytes);

                let receipt: SubtitlePublicationReceipt = serde_json::from_value(
                    self.db
                        .get_kv(&subtitle_publication_key(&self.sidecar_path))
                        .await
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(receipt.state, "recovered_original");

                JobOutcome::Succeeded {
                    result_json: json!({ "ok": true }),
                }
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("midpub_withdraw.db")).unwrap();
        let video_path = dir.path().join("MidPub.2025.mkv");
        let sidecar_path = dir.path().join("MidPub.2025.en.srt");
        let old_bytes = b"1\n00:00:01,000 --> 00:00:03,000\nOriginal\n";
        let new_bytes = b"1\n00:00:02,000 --> 00:00:04,000\nNew auto\n";
        std::fs::write(&video_path, b"video-midpub").unwrap();
        std::fs::write(&sidecar_path, old_bytes).unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "mov-midpub".into(),
            kind: MediaKind::Movie,
            title: "MidPub".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-midpub".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "mov-midpub",
                video_path.clone(),
                &std::fs::metadata(&video_path).unwrap(),
            )
        })
        .await
        .unwrap();
        crate::providers::upsert_subtitle_language_profile(
            &db,
            &SubtitleLanguageProfile::default(),
        )
        .await
        .unwrap();

        let live = Arc::new(AtomicBool::new(true));
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission.clone(),
            budget.clone(),
        );
        worker.register_handler(Arc::new(MidPubWithdrawHandler {
            db: db.clone(),
            video_path: video_path.clone(),
            sidecar_path: sidecar_path.clone(),
            old_bytes: old_bytes.to_vec(),
            new_bytes: new_bytes.to_vec(),
            live: Arc::clone(&live),
        }));

        let cancel = CancellationToken::new();
        let mut job = EnqueuePostprocessJob::new(
            "bazarr:fetch:mf-midpub",
            "midpub_withdraw_test",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        job.catalog_item_id = Some("mov-midpub".into());
        job.media_file_id = Some("mf-midpub".into());
        worker.enqueue(&job).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let done = get_postprocess_job(&db, "bazarr:fetch:mf-midpub")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.status, PostProcessJobStatus::Succeeded);

        // 3. Retry of auto job on SubtitlePostProcessHandler while disabled causes no writes.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET module_id = 'subtitles' WHERE id = 'bazarr:fetch:mf-midpub'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let live_for_handler = Arc::clone(&live);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::Disabled);
        let real_handler = SubtitlePostProcessHandler::new(
            db.clone(),
            Vec::new(),
            sync_engine,
            admission.clone(),
            "ffmpeg",
        )
        .with_auto_live_check(Arc::new(move || live_for_handler.load(Ordering::SeqCst)));

        let real_worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        );
        real_worker.register_handler(Arc::new(real_handler));

        job.module_id = "subtitles".into();
        job.force_requeue = true;
        real_worker.enqueue(&job).await.unwrap();
        assert!(real_worker.process_once(&cancel).await.unwrap());
        let retry_done = get_postprocess_job(&db, "bazarr:fetch:mf-midpub")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retry_done.status, PostProcessJobStatus::Succeeded);
        assert_eq!(retry_done.result_json["skipped"], "auto_live_disabled");
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), old_bytes);
    }

    #[tokio::test]
    async fn p09a_bazarr_race_supersedes_lease_and_replaces_same_name_input_before_current_publish()
    {
        use crate::providers::{
            DownloadedSubtitle, ProviderError, ProviderHealth, ProviderSearchOutput,
            SubtitleLanguageProfile,
        };
        use crate::worker::{
            get_postprocess_job, retry_postprocess_job_manual, EnqueuePostprocessJob,
            PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;
        use tokio::sync::Notify;
        use tokio_util::sync::CancellationToken;

        struct BoundedBarrierSubtitleProvider {
            downloads: Arc<AtomicUsize>,
            seen_media_files: Arc<Mutex<Vec<String>>>,
            first_started: Arc<Notify>,
            release_first: Arc<Notify>,
        }

        #[async_trait]
        impl SubtitleProvider for BoundedBarrierSubtitleProvider {
            fn id(&self) -> &'static str {
                "p09a_barrier_mock"
            }

            fn display_name(&self) -> &'static str {
                "P09-A Barrier Mock"
            }

            async fn search(
                &self,
                q: &SubtitleSearchQuery,
            ) -> std::result::Result<ProviderSearchOutput, ProviderError> {
                self.seen_media_files
                    .lock()
                    .unwrap()
                    .push(q.media_file_id.clone());
                Ok(ProviderSearchOutput {
                    provider: self.id().to_string(),
                    candidates: vec![SubtitleCandidate {
                        provider: self.id().to_string(),
                        provider_sub_id: format!("sub-{}", q.media_file_id),
                        language: q.language.clone(),
                        format: "srt".to_string(),
                        forced: q.forced,
                        hearing_impaired: false,
                        release_name: "BazarrRaceP09A.2025.1080p.WEB-DL.x264-GRP".to_string(),
                        uploader: Some("tester".to_string()),
                        download_count: 1000,
                        moviehash_match: true,
                        imdb_match: true,
                        tmdb_match: true,
                        season: q.season,
                        episode: q.episode,
                        year: q.year,
                        download_ref: format!("ref-{}", q.media_file_id),
                        metadata_json: json!({}),
                    }],
                    rate_limited_until: None,
                })
            }

            async fn download(
                &self,
                candidate: &SubtitleCandidate,
                _target_season: Option<i32>,
                _target_episode: Option<i32>,
            ) -> std::result::Result<DownloadedSubtitle, ProviderError> {
                let idx = self.downloads.fetch_add(1, Ordering::SeqCst);
                let label = if idx == 0 {
                    self.first_started.notify_one();
                    tokio::time::timeout(Duration::from_secs(5), self.release_first.notified())
                        .await
                        .expect("bounded barrier inside provider call timed out");
                    "Stale claim line"
                } else {
                    "Current claim line"
                };
                Ok(DownloadedSubtitle {
                    content: format!("1\n00:00:01,000 --> 00:00:03,000\n{label}\n"),
                    format: SidecarSubtitleFormat::Srt,
                    detected_encoding: "utf-8".to_string(),
                    provider: self.id().to_string(),
                    provider_sub_id: candidate.provider_sub_id.clone(),
                })
            }

            async fn test_connection(&self) -> std::result::Result<ProviderHealth, ProviderError> {
                Ok(ProviderHealth {
                    provider: self.id().to_string(),
                    ok: true,
                    detail: "ok".to_string(),
                    authenticated: false,
                })
            }
        }

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("p09a_race.db");
        let db = Database::open(&db_path).unwrap();
        let video_path = dir.path().join("BazarrRaceP09A.2025.mkv");
        let old_video_bytes = b"video-bytes-v1-old";
        let new_video_bytes = b"video-bytes-v2-new";
        assert_eq!(old_video_bytes.len(), new_video_bytes.len());
        std::fs::write(&video_path, old_video_bytes).unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "mov-p09a".into(),
            kind: MediaKind::Movie,
            title: "BazarrRaceP09A".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let mf_old = MediaFileEntry {
            id: "mf-p09a-old".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "mov-p09a",
                video_path.clone(),
                &std::fs::metadata(&video_path).unwrap(),
            )
        };
        db.insert_media_file(&mf_old).await.unwrap();
        crate::providers::upsert_subtitle_language_profile(
            &db,
            &SubtitleLanguageProfile::default(),
        )
        .await
        .unwrap();

        let downloads = Arc::new(AtomicUsize::new(0));
        let seen_media_files = Arc::new(Mutex::new(Vec::new()));
        let first_started = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());
        let provider: Arc<dyn SubtitleProvider> = Arc::new(BoundedBarrierSubtitleProvider {
            downloads: Arc::clone(&downloads),
            seen_media_files: Arc::clone(&seen_media_files),
            first_started: Arc::clone(&first_started),
            release_first: Arc::clone(&release_first),
        });

        let make_worker = |boot_id: &str| {
            let budget = ContainerMemoryBudget::from_cgroup_limit(None);
            let admission = SharedAdmissionController::new(&budget);
            let sync_engine = SubtitleSyncEngine::new(
                admission.clone(),
                budget.clone(),
                &SubtitlesModuleConfig::default(),
                "ffmpeg",
            )
            .with_mode(SyncMode::Disabled);
            let handler = SubtitlePostProcessHandler::new(
                db.clone(),
                vec![Arc::clone(&provider)],
                sync_engine,
                admission.clone(),
                "ffmpeg",
            );
            let worker = PostProcessWorker::new(
                db.clone(),
                PostProcessWorkerConfig::default(),
                admission,
                budget,
            )
            .with_boot_id(boot_id);
            worker.register_handler(Arc::new(handler));
            worker
        };

        let worker_a = make_worker("boot-p09a-a");
        let worker_b = make_worker("boot-p09a-b");

        let mut old_job = EnqueuePostprocessJob::new(
            "job-p09a-old",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        old_job.catalog_item_id = Some("mov-p09a".into());
        old_job.media_file_id = Some("mf-p09a-old".into());
        old_job.priority = 50;
        worker_a.enqueue(&old_job).await.unwrap();

        let cancel = CancellationToken::new();
        let task_a = {
            let w = worker_a.clone();
            let c = cancel.clone();
            tokio::spawn(async move { w.process_once(&c).await })
        };
        tokio::time::timeout(Duration::from_secs(2), first_started.notified())
            .await
            .expect("worker A should reach bounded provider barrier");

        // Supersede worker A's lease while it is blocked in the provider call.
        retry_postprocess_job_manual(&db, "job-p09a-old")
            .await
            .unwrap();
        let superseded = get_postprocess_job(&db, "job-p09a-old")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(superseded.status, PostProcessJobStatus::Queued);
        assert!(superseded.lease_owner.is_none());

        // Replace input under the exact same name with same-size new valid bytes.
        let tmp_video = dir.path().join(".tmp-BazarrRaceP09A.2025.mkv");
        std::fs::write(&tmp_video, new_video_bytes).unwrap();
        std::fs::rename(&tmp_video, &video_path).unwrap();
        assert_eq!(
            std::fs::metadata(&video_path).unwrap().len() as usize,
            old_video_bytes.len()
        );
        let superseded_path = format!("{}.superseded", video_path.display());
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_files SET superseded = 1, path = ?1 WHERE id = 'mf-p09a-old'",
                params![superseded_path],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let mf_new = MediaFileEntry {
            id: "mf-p09a-new".into(),
            quality_label: "1080p".into(),
            score: 110,
            ..MediaFileEntry::discovered(
                "mov-p09a",
                video_path.clone(),
                &std::fs::metadata(&video_path).unwrap(),
            )
        };
        db.insert_media_file(&mf_new).await.unwrap();

        // Drive current worker B on the new valid input while worker A is still blocked.
        let mut new_job = EnqueuePostprocessJob::new(
            "job-p09a-new",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        new_job.catalog_item_id = Some("mov-p09a".into());
        new_job.media_file_id = Some("mf-p09a-new".into());
        new_job.priority = 60;
        worker_b.enqueue(&new_job).await.unwrap();
        assert!(worker_b.process_once(&cancel).await.unwrap());

        // Release stale worker A from the bounded barrier; it must not publish or overwrite.
        release_first.notify_one();
        assert!(task_a.await.unwrap().unwrap());

        let expected_video_rev = subtitle_file_revision(&video_path).unwrap();
        drop(worker_a);
        drop(worker_b);
        drop(db);

        let reopened = Database::open(&db_path).unwrap();
        let done_new = get_postprocess_job(&reopened, "job-p09a-new")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_new.status, PostProcessJobStatus::Succeeded);

        let stale_old = get_postprocess_job(&reopened, "job-p09a-old")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stale_old.status, PostProcessJobStatus::Queued);
        assert!(stale_old.lease_owner.is_none());

        let sidecar_path = dir.path().join("BazarrRaceP09A.2025.en.srt");
        let on_disk = std::fs::read_to_string(&sidecar_path).unwrap();
        assert!(
            on_disk.contains("Current claim line"),
            "sidecar on disk must reflect current worker output: {on_disk}"
        );
        assert!(
            !on_disk.contains("Stale claim line"),
            "stale worker must not publish or overwrite sidecar: {on_disk}"
        );

        assert!(
            list_subtitle_tracks_for_file(&reopened, "mf-p09a-old")
                .await
                .unwrap()
                .is_empty(),
            "stale input must not receive a subtitle track"
        );
        let new_tracks = list_subtitle_tracks_for_file(&reopened, "mf-p09a-new")
            .await
            .unwrap();
        assert_eq!(new_tracks.len(), 1);
        assert_eq!(
            new_tracks[0].provider_sub_id.as_deref(),
            Some("sub-mf-p09a-new")
        );
        assert_eq!(
            new_tracks[0].sha256.as_deref(),
            Some(sha256_hex(on_disk.as_bytes()).as_str())
        );

        let receipt: SubtitlePublicationReceipt = serde_json::from_value(
            reopened
                .get_kv(&subtitle_publication_key(&sidecar_path))
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(receipt.state, "committed");
        assert_eq!(receipt.job_id, "job-p09a-new");
        assert_eq!(receipt.media_file_id, "mf-p09a-new");
        assert_eq!(receipt.staged_sha256, sha256_hex(on_disk.as_bytes()));
        assert_eq!(receipt.video_revision, expected_video_rev);

        let leftover_scratch: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(".monarr-sub-"))
            .collect();
        assert!(
            leftover_scratch.is_empty(),
            "no scratch files should remain: {leftover_scratch:?}"
        );

        assert_eq!(downloads.load(Ordering::SeqCst), 2);
        assert_eq!(
            *seen_media_files.lock().unwrap(),
            vec!["mf-p09a-old".to_string(), "mf-p09a-new".to_string()]
        );
    }

    #[tokio::test]
    async fn recipe_subtitle_integrated_preflight_publish_receipt_and_replay_dedup() {
        use crate::providers::{
            DownloadedSubtitle, ProviderError, ProviderHealth, ProviderSearchOutput,
            SubtitleLanguageProfile,
        };
        use crate::worker::{
            get_postprocess_job, retry_postprocess_job_manual, EnqueuePostprocessJob,
            PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;
        use tokio_util::sync::CancellationToken;

        struct OrderedRecipeSubtitleProvider {
            db: Database,
            job_id: String,
            sidecar_path: PathBuf,
            searches: Arc<AtomicUsize>,
            downloads: Arc<AtomicUsize>,
            events: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl SubtitleProvider for OrderedRecipeSubtitleProvider {
            fn id(&self) -> &'static str {
                "recipe_synthetic_local"
            }

            fn display_name(&self) -> &'static str {
                "Recipe Synthetic Local"
            }

            async fn search(
                &self,
                q: &SubtitleSearchQuery,
            ) -> std::result::Result<ProviderSearchOutput, ProviderError> {
                self.searches.fetch_add(1, Ordering::SeqCst);
                let job = get_postprocess_job(&self.db, &self.job_id)
                    .await
                    .unwrap()
                    .expect("job should exist during handler search");
                let steps = job.detail_json["_recipe_state"]["steps"]
                    .as_array()
                    .expect("_recipe_state.steps must be persisted before handler runs");
                assert_eq!(
                    steps.last().and_then(|s| s["outcome"].as_str()),
                    Some("claimed"),
                    "dispatch step must be claimed before handler execution"
                );
                assert!(
                    !self.sidecar_path.exists(),
                    "sidecar must not exist before publish"
                );
                self.events
                    .lock()
                    .unwrap()
                    .push("provider_search_after_preflight".to_string());

                Ok(ProviderSearchOutput {
                    provider: self.id().to_string(),
                    candidates: vec![SubtitleCandidate {
                        provider: self.id().to_string(),
                        provider_sub_id: format!("sub-{}", q.media_file_id),
                        language: q.language.clone(),
                        format: "srt".to_string(),
                        forced: q.forced,
                        hearing_impaired: false,
                        release_name: "RecipeIntegrated.2025.1080p.WEB-DL.x264-GRP".to_string(),
                        uploader: Some("tester".to_string()),
                        download_count: 1000,
                        moviehash_match: true,
                        imdb_match: true,
                        tmdb_match: true,
                        season: q.season,
                        episode: q.episode,
                        year: q.year,
                        download_ref: format!("ref-{}", q.media_file_id),
                        metadata_json: json!({}),
                    }],
                    rate_limited_until: None,
                })
            }

            async fn download(
                &self,
                candidate: &SubtitleCandidate,
                _target_season: Option<i32>,
                _target_episode: Option<i32>,
            ) -> std::result::Result<DownloadedSubtitle, ProviderError> {
                self.downloads.fetch_add(1, Ordering::SeqCst);
                assert!(
                    !self.sidecar_path.exists(),
                    "sidecar must not exist before publish"
                );
                self.events
                    .lock()
                    .unwrap()
                    .push("provider_download_before_publish".to_string());

                Ok(DownloadedSubtitle {
                    content: "1\n00:00:01,000 --> 00:00:03,000\nRecipe integrated subtitle line\n"
                        .to_string(),
                    format: SidecarSubtitleFormat::Srt,
                    detected_encoding: "utf-8".to_string(),
                    provider: self.id().to_string(),
                    provider_sub_id: candidate.provider_sub_id.clone(),
                })
            }

            async fn test_connection(&self) -> std::result::Result<ProviderHealth, ProviderError> {
                Ok(ProviderHealth {
                    provider: self.id().to_string(),
                    ok: true,
                    detail: "ok".to_string(),
                    authenticated: false,
                })
            }
        }

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("recipe_subtitle_integrated.db");
        let db = Database::open(&db_path).unwrap();
        let video_path = dir.path().join("RecipeIntegrated.2025.mkv");
        std::fs::write(
            &video_path,
            b"synthetic-video-payload-for-recipe-subtitle-integration",
        )
        .unwrap();
        let sidecar_path = dir.path().join("RecipeIntegrated.2025.en.srt");
        let now = Utc::now();

        let item = CatalogItem {
            id: "mov-recipe-int".into(),
            kind: MediaKind::Movie,
            title: "RecipeIntegrated".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let mut file = MediaFileEntry::discovered(
            "mov-recipe-int",
            video_path.clone(),
            &std::fs::metadata(&video_path).unwrap(),
        );
        file.id = "mf-recipe-int".into();
        file.quality_label = "1080p".into();
        file.score = 100;
        db.register_discovered_media(&[item], vec![file.clone()])
            .await
            .unwrap();
        let expected_sha256 = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();
        let expected_video_rev = subtitle_file_revision(&video_path).unwrap();

        crate::providers::upsert_subtitle_language_profile(
            &db,
            &SubtitleLanguageProfile::default(),
        )
        .await
        .unwrap();

        let searches = Arc::new(AtomicUsize::new(0));
        let downloads = Arc::new(AtomicUsize::new(0));
        let events = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn SubtitleProvider> = Arc::new(OrderedRecipeSubtitleProvider {
            db: db.clone(),
            job_id: "job-recipe-int-1".into(),
            sidecar_path: sidecar_path.clone(),
            searches: Arc::clone(&searches),
            downloads: Arc::clone(&downloads),
            events: Arc::clone(&events),
        });

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::Disabled);
        let handler = SubtitlePostProcessHandler::new(
            db.clone(),
            vec![provider],
            sync_engine,
            admission.clone(),
            "ffmpeg",
        );
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        )
        .with_boot_id("boot-recipe-int");
        worker.register_handler(Arc::new(handler));

        let recipe = json!({
            "version": 1,
            "steps": [
                {"id": "min", "op": "min_bytes", "bytes": 10, "after": []},
                {"id": "kind", "op": "media_kind", "kind": "movie", "after": ["min"]},
                {"id": "max", "op": "max_bytes", "bytes": 4096, "after": ["kind"]},
                {"id": "run", "op": "dispatch", "after": ["max"]}
            ]
        });

        // Recipe enqueue validation rejects pre-populated reserved _recipe_state.
        let mut invalid_spec = EnqueuePostprocessJob::new(
            "job-recipe-int-invalid",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        invalid_spec.catalog_item_id = Some("mov-recipe-int".into());
        invalid_spec.media_file_id = Some("mf-recipe-int".into());
        invalid_spec.detail_json = json!({
            "recipe": recipe.clone(),
            "_recipe_state": {"version": 1}
        });
        assert!(worker.enqueue(&invalid_spec).await.is_err());

        let mut spec = EnqueuePostprocessJob::new(
            "job-recipe-int-1",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        spec.catalog_item_id = Some("mov-recipe-int".into());
        spec.media_file_id = Some("mf-recipe-int".into());
        spec.detail_json = json!({ "recipe": recipe });
        let enqueued = worker.enqueue(&spec).await.unwrap();
        assert_eq!(enqueued.status, PostProcessJobStatus::Queued);

        let cancel = CancellationToken::new();
        assert!(worker.process_once(&cancel).await.unwrap());

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "provider_search_after_preflight".to_string(),
                "provider_download_before_publish".to_string(),
            ]
        );

        let done = get_postprocess_job(&db, "job-recipe-int-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.status, PostProcessJobStatus::Succeeded);
        assert_eq!(done.attempts, 1);
        assert_eq!(done.detail_json["_recipe_state"]["version"], 1);
        assert_eq!(
            done.detail_json["_recipe_state"]["source_sha256"].as_str(),
            Some(expected_sha256.as_str())
        );
        assert_eq!(
            done.detail_json["_recipe_state"]["steps"],
            json!([
                {"id": "min", "outcome": "passed"},
                {"id": "kind", "outcome": "passed"},
                {"id": "max", "outcome": "passed"},
                {"id": "run", "outcome": "claimed"}
            ])
        );

        let subtitle_files: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| matches!(ext, "srt" | "vtt" | "ass" | "ssa" | "sub"))
            })
            .collect();
        assert_eq!(subtitle_files, vec![sidecar_path.clone()]);

        let on_disk = std::fs::read_to_string(&sidecar_path).unwrap();
        assert!(on_disk.contains("Recipe integrated subtitle line"));
        validate_subtitle_content(&on_disk, SidecarSubtitleFormat::Srt).unwrap();

        let leftover_scratch: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(".monarr-sub-"))
            .collect();
        assert!(
            leftover_scratch.is_empty(),
            "no scratch files should remain: {leftover_scratch:?}"
        );

        let receipt: SubtitlePublicationReceipt = serde_json::from_value(
            db.get_kv(&subtitle_publication_key(&sidecar_path))
                .await
                .unwrap()
                .expect("publication receipt should be recorded"),
        )
        .unwrap();
        assert_eq!(receipt.state, "committed");
        assert_eq!(receipt.job_id, "job-recipe-int-1");
        assert_eq!(receipt.media_file_id, "mf-recipe-int");
        assert_eq!(receipt.catalog_item_id, "mov-recipe-int");
        assert_eq!(receipt.video_revision, expected_video_rev);
        assert_eq!(receipt.staged_sha256, sha256_hex(on_disk.as_bytes()));

        let tracks = list_subtitle_tracks_for_file(&db, "mf-recipe-int")
            .await
            .unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0].sha256.as_deref(),
            Some(sha256_hex(on_disk.as_bytes()).as_str())
        );

        // Replay of the same recipe job coalesces/dedups without re-running or overwriting.
        let replayed = worker.enqueue(&spec).await.unwrap();
        assert_eq!(replayed.status, PostProcessJobStatus::Succeeded);
        assert_eq!(replayed.attempts, 1);
        assert!(!worker.process_once(&cancel).await.unwrap());

        let mut force_spec = spec.clone();
        force_spec.force_requeue = true;
        assert!(worker.enqueue(&force_spec).await.is_err());
        assert!(retry_postprocess_job_manual(&db, "job-recipe-int-1")
            .await
            .is_err());

        assert_eq!(searches.load(Ordering::SeqCst), 1);
        assert_eq!(downloads.load(Ordering::SeqCst), 1);
        assert_eq!(
            list_subtitle_tracks_for_file(&db, "mf-recipe-int")
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(std::fs::read_to_string(&sidecar_path).unwrap(), on_disk);
    }

    #[tokio::test]
    async fn subtitle_sync_job_holds_malformed_and_stale_assertions() {
        use crate::providers::list_subtitle_history;
        use crate::worker::{
            get_postprocess_job, EnqueuePostprocessJob, PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use tokio_util::sync::CancellationToken;

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("sync_assertions.db")).unwrap();
        let video_path = dir.path().join("SyncHold.2025.mkv");
        std::fs::write(&video_path, b"synthetic-video-payload-for-sync-hold").unwrap();
        let sidecar_path = dir.path().join("SyncHold.2025.en.srt");
        let orig_srt = "1\n00:00:01,000 --> 00:00:03,000\nHold test\n";
        std::fs::write(&sidecar_path, orig_srt).unwrap();
        let now = Utc::now();

        let item = CatalogItem {
            id: "mov-sync-hold".into(),
            kind: MediaKind::Movie,
            title: "SyncHold".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let mut file = MediaFileEntry::discovered(
            "mov-sync-hold",
            video_path.clone(),
            &std::fs::metadata(&video_path).unwrap(),
        );
        file.id = "mf-sync-hold".into();
        db.register_discovered_media(&[item], vec![file.clone()])
            .await
            .unwrap();
        let media_sha = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();

        let track_id = "mf-sync-hold:SyncHold.2025.en.srt";
        upsert_subtitle_track(
            &db,
            &SubtitleTrackRow {
                id: track_id.into(),
                media_file_id: "mf-sync-hold".into(),
                catalog_item_id: "mov-sync-hold".into(),
                path: sidecar_path.to_string_lossy().to_string(),
                language: "en".into(),
                format: "srt".into(),
                forced: false,
                hearing_impaired: false,
                provider: Some("manual".into()),
                provider_sub_id: None,
                release_name: None,
                score: None,
                hash_matched: false,
                synced: false,
                sync_engine: "none".into(),
                sync_offset_ms: None,
                sync_error: None,
                size_bytes: orig_srt.len() as i64,
                sha256: Some(sha256_hex(orig_srt.as_bytes())),
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .unwrap();
        let track = get_subtitle_track(&db, track_id).await.unwrap().unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::Disabled);
        let handler = SubtitlePostProcessHandler::new(
            db.clone(),
            Vec::new(),
            sync_engine,
            admission.clone(),
            "ffmpeg",
        );
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        );
        worker.register_handler(Arc::new(handler));

        let stale_updated_at = (track.updated_at - chrono::Duration::seconds(60)).to_rfc3339();
        let stale_sha = "0".repeat(64);
        let cases = [
            (
                "job-sync-bad-audio",
                json!({ "track_id": track_id, "audio_stream_index": "bad" }),
            ),
            (
                "job-sync-neg-audio",
                json!({ "track_id": track_id, "audio_stream_index": -1 }),
            ),
            (
                "job-sync-bad-ts",
                json!({ "track_id": track_id, "expected_track_updated_at": "not-rfc3339" }),
            ),
            (
                "job-sync-bad-sha",
                json!({ "track_id": track_id, "expected_media_sha256": "short" }),
            ),
            (
                "job-sync-stale-path",
                json!({
                    "track_id": track_id,
                    "expected_track_path": dir.path().join("Other.en.srt"),
                    "expected_track_updated_at": track.updated_at.to_rfc3339(),
                    "expected_media_sha256": media_sha,
                }),
            ),
            (
                "job-sync-stale-ts",
                json!({
                    "track_id": track_id,
                    "expected_track_path": sidecar_path,
                    "expected_track_updated_at": stale_updated_at,
                    "expected_media_sha256": media_sha,
                }),
            ),
            (
                "job-sync-stale-sha",
                json!({
                    "track_id": track_id,
                    "expected_track_path": sidecar_path,
                    "expected_track_updated_at": track.updated_at.to_rfc3339(),
                    "expected_media_sha256": stale_sha,
                }),
            ),
        ];

        let cancel = CancellationToken::new();
        for (job_id, detail_json) in cases {
            let mut spec = EnqueuePostprocessJob::new(
                job_id,
                "subtitles",
                PostProcessJobKind::SubtitleSync,
                false,
            );
            spec.catalog_item_id = Some("mov-sync-hold".into());
            spec.media_file_id = Some("mf-sync-hold".into());
            spec.detail_json = detail_json;
            worker.enqueue(&spec).await.unwrap();
            assert!(worker.process_once(&cancel).await.unwrap());
            let job = get_postprocess_job(&db, job_id).await.unwrap().unwrap();
            assert_eq!(
                job.status,
                PostProcessJobStatus::Blocked,
                "expected {job_id} to be held/blocked, got {job:?}"
            );
        }

        assert_eq!(std::fs::read_to_string(&sidecar_path).unwrap(), orig_srt);
        assert!(list_subtitle_history(&db, Some("mov-sync-hold"), 10, 0)
            .await
            .unwrap()
            .is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subtitle_sync_job_succeeds_with_assertions_and_passes_audio_stream_index() {
        use crate::providers::list_subtitle_history;
        use crate::worker::{
            get_postprocess_job, EnqueuePostprocessJob, PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use std::os::unix::fs::PermissionsExt;
        use tokio_util::sync::CancellationToken;

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("sync_success.db")).unwrap();
        let video_path = dir.path().join("SyncSuccess.2025.mkv");
        std::fs::write(&video_path, b"synthetic-video-payload-for-sync-success").unwrap();
        let sidecar_path = dir.path().join("SyncSuccess.2025.en.srt");
        let orig_srt = "1\n00:00:01,000 --> 00:00:03,000\nLine 1\n\n2\n00:00:05,000 --> 00:00:07,000\nLine 2\n";
        std::fs::write(&sidecar_path, orig_srt).unwrap();
        let now = Utc::now();

        let stub = dir.path().join("stub_alass.sh");
        std::fs::write(
            &stub,
            "#!/bin/sh\nout=\"$3\"\nprintf '1\\n00:00:02,500 --> 00:00:04,500\\nLine 1\\n\\n2\\n00:00:06,500 --> 00:00:08,500\\nLine 2\\n' > \"$out\"\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();

        let item = CatalogItem {
            id: "mov-sync-ok".into(),
            kind: MediaKind::Movie,
            title: "SyncSuccess".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let mut file = MediaFileEntry::discovered(
            "mov-sync-ok",
            video_path.clone(),
            &std::fs::metadata(&video_path).unwrap(),
        );
        file.id = "mf-sync-ok".into();
        db.register_discovered_media(&[item], vec![file.clone()])
            .await
            .unwrap();
        let media_sha = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();

        let track_id = "mf-sync-ok:SyncSuccess.2025.en.srt";
        upsert_subtitle_track(
            &db,
            &SubtitleTrackRow {
                id: track_id.into(),
                media_file_id: "mf-sync-ok".into(),
                catalog_item_id: "mov-sync-ok".into(),
                path: sidecar_path.to_string_lossy().to_string(),
                language: "en".into(),
                format: "srt".into(),
                forced: false,
                hearing_impaired: false,
                provider: Some("manual".into()),
                provider_sub_id: None,
                release_name: None,
                score: None,
                hash_matched: false,
                synced: false,
                sync_engine: "none".into(),
                sync_offset_ms: None,
                sync_error: None,
                size_bytes: orig_srt.len() as i64,
                sha256: Some(sha256_hex(orig_srt.as_bytes())),
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .unwrap();
        let track = get_subtitle_track(&db, track_id).await.unwrap().unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::AlassOnly)
        .with_bins(stub.to_string_lossy().to_string(), "ffsubsync");
        let handler = SubtitlePostProcessHandler::new(
            db.clone(),
            Vec::new(),
            sync_engine,
            admission.clone(),
            "ffmpeg",
        );
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        );
        worker.register_handler(Arc::new(handler));

        let mut ok_spec = EnqueuePostprocessJob::new(
            "job-sync-ok",
            "subtitles",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        ok_spec.catalog_item_id = Some("mov-sync-ok".into());
        ok_spec.media_file_id = Some("mf-sync-ok".into());
        ok_spec.detail_json = json!({
            "track_id": track_id,
            "expected_track_path": sidecar_path,
            "expected_track_updated_at": track.updated_at.to_rfc3339(),
            "expected_media_sha256": media_sha,
        });
        worker.enqueue(&ok_spec).await.unwrap();

        let cancel = CancellationToken::new();
        assert!(worker.process_once(&cancel).await.unwrap());

        let done = get_postprocess_job(&db, "job-sync-ok")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.status, PostProcessJobStatus::Succeeded);
        assert_eq!(done.result_json["synced"], true);
        assert_eq!(done.result_json["sync_engine"], "alass");
        assert_eq!(done.result_json["sync_offset_ms"], 1500);

        let updated_track = get_subtitle_track(&db, track_id).await.unwrap().unwrap();
        assert!(updated_track.synced);
        assert_eq!(updated_track.sync_engine, "alass");
        assert_eq!(updated_track.sync_offset_ms, Some(1500));

        let history = list_subtitle_history(&db, Some("mov-sync-ok"), 10, 0)
            .await
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].action, "synced");
        assert_eq!(history[0].sync_engine.as_deref(), Some("alass"));

        // Passing a valid u32 audio_stream_index clones the engine with it set.
        let mut audio_spec = EnqueuePostprocessJob::new(
            "job-sync-audio-idx",
            "subtitles",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        audio_spec.catalog_item_id = Some("mov-sync-ok".into());
        audio_spec.media_file_id = Some("mf-sync-ok".into());
        audio_spec.detail_json = json!({
            "track_id": track_id,
            "audio_stream_index": 2,
            "expected_track_path": sidecar_path,
            "expected_track_updated_at": updated_track.updated_at.to_rfc3339(),
            "expected_media_sha256": media_sha,
        });
        worker.enqueue(&audio_spec).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());

        let audio_done = get_postprocess_job(&db, "job-sync-audio-idx")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(audio_done.status, PostProcessJobStatus::Succeeded);
        assert_eq!(audio_done.result_json["synced"], false);
        assert_eq!(audio_done.result_json["sync_engine"], "failed");
        assert_eq!(
            audio_done.result_json["error"].as_str(),
            Some("an explicit audio stream requires rust_audio mode")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subtitle_sync_job_rejects_wrong_explicit_audio_stream_without_fallback() {
        use crate::worker::{
            get_postprocess_job, EnqueuePostprocessJob, PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use std::os::unix::fs::PermissionsExt;
        use tokio_util::sync::CancellationToken;

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("sync_wrong_audio.db")).unwrap();
        let video_path = dir.path().join("WrongAudio.2025.mkv");
        std::fs::write(&video_path, b"synthetic-video-payload-for-wrong-audio").unwrap();
        let sidecar_path = dir.path().join("WrongAudio.2025.en.srt");
        let orig_srt =
            "1\n00:00:01,000 --> 00:00:03,000\nLine 1\n\n2\n00:00:05,000 --> 00:00:07,000\nLine 2\n";
        std::fs::write(&sidecar_path, orig_srt).unwrap();
        let now = Utc::now();

        let stub_ffprobe = dir.path().join("stub_ffprobe.sh");
        std::fs::write(
            &stub_ffprobe,
            "#!/bin/sh\nprintf '{\"streams\":[{\"index\":0,\"codec_type\":\"audio\",\"tags\":{\"language\":\"eng\"},\"disposition\":{\"default\":1}},{\"index\":1,\"codec_type\":\"subtitle\",\"codec_name\":\"subrip\",\"tags\":{\"language\":\"eng\"}}]}'\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub_ffprobe).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub_ffprobe, perms).unwrap();

        let ffmpeg_called = dir.path().join("ffmpeg_called");
        let stub_ffmpeg = dir.path().join("stub_ffmpeg.sh");
        std::fs::write(
            &stub_ffmpeg,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", ffmpeg_called.display()),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub_ffmpeg).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub_ffmpeg, perms).unwrap();

        let item = CatalogItem {
            id: "mov-wrong-audio".into(),
            kind: MediaKind::Movie,
            title: "WrongAudio".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let mut file = MediaFileEntry::discovered(
            "mov-wrong-audio",
            video_path.clone(),
            &std::fs::metadata(&video_path).unwrap(),
        );
        file.id = "mf-wrong-audio".into();
        db.register_discovered_media(&[item], vec![file.clone()])
            .await
            .unwrap();
        let media_sha = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();

        let track_id = "mf-wrong-audio:WrongAudio.2025.en.srt";
        upsert_subtitle_track(
            &db,
            &SubtitleTrackRow {
                id: track_id.into(),
                media_file_id: "mf-wrong-audio".into(),
                catalog_item_id: "mov-wrong-audio".into(),
                path: sidecar_path.to_string_lossy().to_string(),
                language: "en".into(),
                format: "srt".into(),
                forced: false,
                hearing_impaired: false,
                provider: Some("manual".into()),
                provider_sub_id: None,
                release_name: None,
                score: None,
                hash_matched: false,
                synced: false,
                sync_engine: "none".into(),
                sync_offset_ms: None,
                sync_error: None,
                size_bytes: orig_srt.len() as i64,
                sha256: Some(sha256_hex(orig_srt.as_bytes())),
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let ffmpeg_bin = stub_ffmpeg.to_string_lossy().to_string();
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            ffmpeg_bin.clone(),
        )
        .with_mode(SyncMode::RustAudioOnly)
        .with_ffprobe_bin(&stub_ffprobe);
        let handler = SubtitlePostProcessHandler::new(
            db.clone(),
            Vec::new(),
            sync_engine,
            admission.clone(),
            ffmpeg_bin,
        );
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        );
        worker.register_handler(Arc::new(handler));

        let cancel = CancellationToken::new();
        for (job_id, bad_index) in [
            ("job-wrong-audio-subtitle", 1_u32),
            ("job-wrong-audio-oob", 99_u32),
        ] {
            let track = get_subtitle_track(&db, track_id).await.unwrap().unwrap();
            let mut spec = EnqueuePostprocessJob::new(
                job_id,
                "subtitles",
                PostProcessJobKind::SubtitleSync,
                false,
            );
            spec.catalog_item_id = Some("mov-wrong-audio".into());
            spec.media_file_id = Some("mf-wrong-audio".into());
            spec.detail_json = json!({
                "track_id": track_id,
                "audio_stream_index": bad_index,
                "expected_track_path": sidecar_path,
                "expected_track_updated_at": track.updated_at.to_rfc3339(),
                "expected_media_sha256": media_sha,
            });
            worker.enqueue(&spec).await.unwrap();
            assert!(worker.process_once(&cancel).await.unwrap());

            let done = get_postprocess_job(&db, job_id).await.unwrap().unwrap();
            assert_eq!(done.status, PostProcessJobStatus::Succeeded);
            assert_eq!(done.result_json["synced"], false);
            assert_eq!(done.result_json["sync_engine"], "failed");
            assert_eq!(
                done.result_json["error"].as_str(),
                Some("protocol/policy violation: no eligible sync audio stream")
            );
        }

        assert!(
            !ffmpeg_called.exists(),
            "wrong explicit audio_stream_index must not fall back to another audio stream"
        );
        assert_eq!(std::fs::read_to_string(&sidecar_path).unwrap(), orig_srt);
    }

    #[tokio::test]
    async fn subtitle_sync_job_holds_changed_sidecar_after_queue_and_stale_stored_hash() {
        use crate::providers::list_subtitle_history;
        use crate::worker::{
            get_postprocess_job, EnqueuePostprocessJob, PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use tokio_util::sync::CancellationToken;

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("sync_changed_sidecar.db")).unwrap();
        let video_path = dir.path().join("ChangedSidecar.2025.mkv");
        std::fs::write(&video_path, b"synthetic-video-payload-for-changed-sidecar").unwrap();
        let sidecar_path = dir.path().join("ChangedSidecar.2025.en.srt");
        let orig_srt = "1\n00:00:01,000 --> 00:00:03,000\nOriginal line\n";
        std::fs::write(&sidecar_path, orig_srt).unwrap();
        let orig_sha = sha256_hex(orig_srt.as_bytes());
        let now = Utc::now();

        let item = CatalogItem {
            id: "mov-changed-sidecar".into(),
            kind: MediaKind::Movie,
            title: "ChangedSidecar".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let mut file = MediaFileEntry::discovered(
            "mov-changed-sidecar",
            video_path.clone(),
            &std::fs::metadata(&video_path).unwrap(),
        );
        file.id = "mf-changed-sidecar".into();
        db.register_discovered_media(&[item], vec![file.clone()])
            .await
            .unwrap();
        let media_sha = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();

        let track_id = "mf-changed-sidecar:ChangedSidecar.2025.en.srt";
        upsert_subtitle_track(
            &db,
            &SubtitleTrackRow {
                id: track_id.into(),
                media_file_id: "mf-changed-sidecar".into(),
                catalog_item_id: "mov-changed-sidecar".into(),
                path: sidecar_path.to_string_lossy().to_string(),
                language: "en".into(),
                format: "srt".into(),
                forced: false,
                hearing_impaired: false,
                provider: Some("manual".into()),
                provider_sub_id: None,
                release_name: None,
                score: None,
                hash_matched: false,
                synced: false,
                sync_engine: "none".into(),
                sync_offset_ms: None,
                sync_error: None,
                size_bytes: orig_srt.len() as i64,
                sha256: Some(orig_sha.clone()),
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .unwrap();
        let track = get_subtitle_track(&db, track_id).await.unwrap().unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::Disabled);
        let handler = SubtitlePostProcessHandler::new(
            db.clone(),
            Vec::new(),
            sync_engine,
            admission.clone(),
            "ffmpeg",
        );
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        );
        worker.register_handler(Arc::new(handler));

        let cancel = CancellationToken::new();

        // 1. Malformed expected_track_sha256 (non-hex or uppercase) is held/blocked.
        for (job_id, bad_sha) in [
            ("job-sync-bad-track-sha", "not-a-sha".to_string()),
            ("job-sync-upper-track-sha", orig_sha.to_ascii_uppercase()),
        ] {
            let mut spec = EnqueuePostprocessJob::new(
                job_id,
                "subtitles",
                PostProcessJobKind::SubtitleSync,
                false,
            );
            spec.catalog_item_id = Some("mov-changed-sidecar".into());
            spec.media_file_id = Some("mf-changed-sidecar".into());
            spec.detail_json = json!({
                "track_id": track_id,
                "expected_track_path": sidecar_path,
                "expected_track_updated_at": track.updated_at.to_rfc3339(),
                "expected_media_sha256": media_sha,
                "expected_track_sha256": bad_sha,
            });
            worker.enqueue(&spec).await.unwrap();
            assert!(worker.process_once(&cancel).await.unwrap());
            let job = get_postprocess_job(&db, job_id).await.unwrap().unwrap();
            assert_eq!(job.status, PostProcessJobStatus::Blocked);
        }

        // 2. Sidecar edited on disk after job was queued -> held/blocked.
        let mut queued_spec = EnqueuePostprocessJob::new(
            "job-sync-edited-after-queue",
            "subtitles",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        queued_spec.catalog_item_id = Some("mov-changed-sidecar".into());
        queued_spec.media_file_id = Some("mf-changed-sidecar".into());
        queued_spec.detail_json = json!({
            "track_id": track_id,
            "expected_track_path": sidecar_path,
            "expected_track_updated_at": track.updated_at.to_rfc3339(),
            "expected_media_sha256": media_sha,
            "expected_track_sha256": orig_sha,
        });
        worker.enqueue(&queued_spec).await.unwrap();

        let edited_srt = "1\n00:00:01,000 --> 00:00:03,000\nManual edit after queue\n";
        std::fs::write(&sidecar_path, edited_srt).unwrap();

        assert!(worker.process_once(&cancel).await.unwrap());
        let done_edited = get_postprocess_job(&db, "job-sync-edited-after-queue")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_edited.status, PostProcessJobStatus::Blocked);
        assert_eq!(std::fs::read_to_string(&sidecar_path).unwrap(), edited_srt);

        // 3. Older job lacking expected_track_sha256 must still hold when stored track.sha256 is stale.
        let mut legacy_spec = EnqueuePostprocessJob::new(
            "job-sync-legacy-stale-stored",
            "subtitles",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        legacy_spec.catalog_item_id = Some("mov-changed-sidecar".into());
        legacy_spec.media_file_id = Some("mf-changed-sidecar".into());
        legacy_spec.detail_json = json!({
            "track_id": track_id,
            "expected_track_path": sidecar_path,
            "expected_track_updated_at": track.updated_at.to_rfc3339(),
            "expected_media_sha256": media_sha,
        });
        worker.enqueue(&legacy_spec).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let done_legacy = get_postprocess_job(&db, "job-sync-legacy-stale-stored")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_legacy.status, PostProcessJobStatus::Blocked);
        assert_eq!(std::fs::read_to_string(&sidecar_path).unwrap(), edited_srt);
        assert!(
            list_subtitle_history(&db, Some("mov-changed-sidecar"), 10, 0)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subtitle_sync_job_updates_track_sha256_and_size_on_active_sync() {
        use crate::providers::list_subtitle_history;
        use crate::worker::{
            get_postprocess_job, EnqueuePostprocessJob, PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use std::os::unix::fs::PermissionsExt;
        use tokio_util::sync::CancellationToken;

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("sync_digest_update.db")).unwrap();
        let video_path = dir.path().join("DigestUpdate.2025.mkv");
        std::fs::write(&video_path, b"synthetic-video-payload-for-digest-update").unwrap();
        let sidecar_path = dir.path().join("DigestUpdate.2025.en.srt");
        let orig_srt = "1\n00:00:01,000 --> 00:00:03,000\nLine 1\n\n2\n00:00:05,000 --> 00:00:07,000\nLine 2\n";
        std::fs::write(&sidecar_path, orig_srt).unwrap();
        let orig_sha = sha256_hex(orig_srt.as_bytes());
        let now = Utc::now();

        let stub = dir.path().join("stub_alass.sh");
        std::fs::write(
            &stub,
            "#!/bin/sh\nout=\"$3\"\nprintf '1\\n00:00:02,500 --> 00:00:04,500\\nLine 1\\n\\n2\\n00:00:06,500 --> 00:00:08,500\\nLine 2\\n' > \"$out\"\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();

        let item = CatalogItem {
            id: "mov-digest-upd".into(),
            kind: MediaKind::Movie,
            title: "DigestUpdate".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let mut file = MediaFileEntry::discovered(
            "mov-digest-upd",
            video_path.clone(),
            &std::fs::metadata(&video_path).unwrap(),
        );
        file.id = "mf-digest-upd".into();
        db.register_discovered_media(&[item], vec![file.clone()])
            .await
            .unwrap();
        let media_sha = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();

        let track_id = "mf-digest-upd:DigestUpdate.2025.en.srt";
        upsert_subtitle_track(
            &db,
            &SubtitleTrackRow {
                id: track_id.into(),
                media_file_id: "mf-digest-upd".into(),
                catalog_item_id: "mov-digest-upd".into(),
                path: sidecar_path.to_string_lossy().to_string(),
                language: "en".into(),
                format: "srt".into(),
                forced: false,
                hearing_impaired: false,
                provider: Some("manual".into()),
                provider_sub_id: None,
                release_name: None,
                score: None,
                hash_matched: false,
                synced: false,
                sync_engine: "none".into(),
                sync_offset_ms: None,
                sync_error: None,
                size_bytes: orig_srt.len() as i64,
                sha256: Some(orig_sha.clone()),
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .unwrap();
        let track = get_subtitle_track(&db, track_id).await.unwrap().unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::AlassOnly)
        .with_bins(stub.to_string_lossy().to_string(), "ffsubsync");
        let handler = SubtitlePostProcessHandler::new(
            db.clone(),
            Vec::new(),
            sync_engine,
            admission.clone(),
            "ffmpeg",
        );
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        );
        worker.register_handler(Arc::new(handler));

        let mut spec = EnqueuePostprocessJob::new(
            "job-sync-digest-upd",
            "subtitles",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        spec.catalog_item_id = Some("mov-digest-upd".into());
        spec.media_file_id = Some("mf-digest-upd".into());
        spec.detail_json = json!({
            "track_id": track_id,
            "expected_track_path": sidecar_path,
            "expected_track_updated_at": track.updated_at.to_rfc3339(),
            "expected_media_sha256": media_sha,
            "expected_track_sha256": orig_sha,
        });
        worker.enqueue(&spec).await.unwrap();

        let cancel = CancellationToken::new();
        assert!(worker.process_once(&cancel).await.unwrap());

        let done = get_postprocess_job(&db, "job-sync-digest-upd")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.status, PostProcessJobStatus::Succeeded);
        assert_eq!(done.result_json["synced"], true);

        let synced_bytes = std::fs::read(&sidecar_path).unwrap();
        let synced_sha = sha256_hex(&synced_bytes);
        assert_ne!(synced_sha, orig_sha);

        let updated_track = get_subtitle_track(&db, track_id).await.unwrap().unwrap();
        assert!(updated_track.synced);
        assert_eq!(updated_track.sha256.as_deref(), Some(synced_sha.as_str()));
        assert_eq!(updated_track.size_bytes, synced_bytes.len() as i64);

        let receipt: SubtitlePublicationReceipt = serde_json::from_value(
            db.get_kv(&subtitle_publication_key(&sidecar_path))
                .await
                .unwrap()
                .expect("committed receipt should exist"),
        )
        .unwrap();
        assert_eq!(receipt.state, "committed");
        assert_eq!(receipt.job_id, "job-sync-digest-upd");
        assert_eq!(receipt.staged_sha256, synced_sha);

        let history = list_subtitle_history(&db, Some("mov-digest-upd"), 10, 0)
            .await
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].action, "synced");

        // A fetch can adjust timing directly, without a separate SubtitleSync job.
        // Its output must pass the same later review as the explicit sync above.
        crate::providers::upsert_subtitle_language_profile(
            &db,
            &crate::providers::SubtitleLanguageProfile {
                auto_sync_enabled: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut fetch = EnqueuePostprocessJob::new(
            "job-auto-sync-digest",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        fetch.catalog_item_id = Some("mov-digest-upd".into());
        fetch.media_file_id = Some("mf-digest-upd".into());
        fetch.detail_json = json!({
            "source": "manual_upload", "language": "es", "format": "srt", "content": orig_srt
        });
        worker.enqueue(&fetch).await.unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let auto = get_subtitle_track(&db, "mf-digest-upd:DigestUpdate.2025.es.srt")
            .await
            .unwrap()
            .unwrap();
        assert!(auto.synced);
        assert_eq!(std::fs::read(&auto.path).unwrap(), synced_bytes);
        assert_eq!(auto.sha256.as_deref(), Some(synced_sha.as_str()));
        assert_eq!(auto.size_bytes, synced_bytes.len() as i64);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subtitle_sync_recovers_committed_install_after_claim_loss_and_replays_idempotently() {
        use crate::providers::list_subtitle_history;
        use crate::worker::{
            get_postprocess_job, retry_postprocess_job_manual, EnqueuePostprocessJob,
            PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio_util::sync::CancellationToken;

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("sync_crash_win.db")).unwrap();
        let video_path = dir.path().join("CrashWin.2025.mkv");
        std::fs::write(&video_path, b"synthetic-video-payload-for-crash-win").unwrap();
        let sidecar_path = dir.path().join("CrashWin.2025.en.srt");
        let orig_srt =
            "1\n00:00:01,000 --> 00:00:03,000\nLine 1\n\n2\n00:00:05,000 --> 00:00:07,000\nLine 2\n";
        std::fs::write(&sidecar_path, orig_srt).unwrap();
        let orig_sha = sha256_hex(orig_srt.as_bytes());
        let now = Utc::now();

        let call_log = dir.path().join("alass_calls.log");
        let stub = dir.path().join("stub_alass.sh");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\necho x >> '{}'\nout=\"$3\"\nprintf '1\\n00:00:02,500 --> 00:00:04,500\\nLine 1\\n\\n2\\n00:00:06,500 --> 00:00:08,500\\nLine 2\\n' > \"$out\"\n",
                call_log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();

        let item = CatalogItem {
            id: "mov-crash-win".into(),
            kind: MediaKind::Movie,
            title: "CrashWin".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let mut file = MediaFileEntry::discovered(
            "mov-crash-win",
            video_path.clone(),
            &std::fs::metadata(&video_path).unwrap(),
        );
        file.id = "mf-crash-win".into();
        db.register_discovered_media(&[item], vec![file.clone()])
            .await
            .unwrap();
        let media_sha = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();

        let track_id = "mf-crash-win:CrashWin.2025.en.srt";
        upsert_subtitle_track(
            &db,
            &SubtitleTrackRow {
                id: track_id.into(),
                media_file_id: "mf-crash-win".into(),
                catalog_item_id: "mov-crash-win".into(),
                path: sidecar_path.to_string_lossy().to_string(),
                language: "en".into(),
                format: "srt".into(),
                forced: false,
                hearing_impaired: false,
                provider: Some("manual".into()),
                provider_sub_id: None,
                release_name: None,
                score: None,
                hash_matched: false,
                synced: false,
                sync_engine: "none".into(),
                sync_offset_ms: None,
                sync_error: None,
                size_bytes: orig_srt.len() as i64,
                sha256: Some(orig_sha.clone()),
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .unwrap();
        let track = get_subtitle_track(&db, track_id).await.unwrap().unwrap();

        let revoke_once = Arc::new(AtomicBool::new(true));
        let db_hook = db.clone();
        let revoke_flag = Arc::clone(&revoke_once);
        let hook: AfterSyncInstallHook = Arc::new(move || {
            let db = db_hook.clone();
            let flag = Arc::clone(&revoke_flag);
            Box::pin(async move {
                if flag.swap(false, Ordering::SeqCst) {
                    retry_postprocess_job_manual(&db, "job-sync-crash-win")
                        .await
                        .unwrap();
                }
            })
        });

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::AlassOnly)
        .with_bins(stub.to_string_lossy().to_string(), "ffsubsync");
        let handler = SubtitlePostProcessHandler::new(
            db.clone(),
            Vec::new(),
            sync_engine,
            admission.clone(),
            "ffmpeg",
        )
        .with_after_sync_install_hook(hook);
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        );
        worker.register_handler(Arc::new(handler));

        let mut spec = EnqueuePostprocessJob::new(
            "job-sync-crash-win",
            "subtitles",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        spec.catalog_item_id = Some("mov-crash-win".into());
        spec.media_file_id = Some("mf-crash-win".into());
        spec.detail_json = json!({
            "track_id": track_id,
            "expected_track_path": sidecar_path,
            "expected_track_updated_at": track.updated_at.to_rfc3339(),
            "expected_media_sha256": media_sha,
            "expected_track_sha256": orig_sha,
        });
        worker.enqueue(&spec).await.unwrap();

        let cancel = CancellationToken::new();
        // 1. First run installs synced file + committed receipt, then loses claim before SQL update.
        assert!(worker.process_once(&cancel).await.unwrap());
        assert_eq!(
            std::fs::read_to_string(&call_log).unwrap().lines().count(),
            1
        );

        let synced_bytes = std::fs::read(&sidecar_path).unwrap();
        let synced_sha = sha256_hex(&synced_bytes);
        assert_ne!(synced_sha, orig_sha);

        let mid_track = get_subtitle_track(&db, track_id).await.unwrap().unwrap();
        assert!(!mid_track.synced);
        assert_eq!(mid_track.sha256.as_deref(), Some(orig_sha.as_str()));
        assert!(list_subtitle_history(&db, Some("mov-crash-win"), 10, 0)
            .await
            .unwrap()
            .is_empty());

        let mid_receipt: SubtitlePublicationReceipt = serde_json::from_value(
            db.get_kv(&subtitle_publication_key(&sidecar_path))
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(mid_receipt.state, "committed");
        assert!(mid_receipt.dest_revision.is_some());
        let mid_sync = mid_receipt.sync_record.as_ref().unwrap();
        assert!(!mid_sync.recorded);
        assert_eq!(mid_sync.outcome.sync_offset_ms, Some(1500));

        // 2. Retry recovers committed install and records SQL track + history WITHOUT rerunning sync.
        assert!(worker.process_once(&cancel).await.unwrap());
        assert_eq!(
            std::fs::read_to_string(&call_log).unwrap().lines().count(),
            1
        );

        let done = get_postprocess_job(&db, "job-sync-crash-win")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.status, PostProcessJobStatus::Succeeded);
        assert_eq!(done.result_json["synced"], true);
        assert_eq!(done.result_json["sync_engine"], "alass");
        assert_eq!(done.result_json["sync_offset_ms"], 1500);

        let updated_track = get_subtitle_track(&db, track_id).await.unwrap().unwrap();
        assert!(updated_track.synced);
        assert_eq!(updated_track.sync_engine, "alass");
        assert_eq!(updated_track.sync_offset_ms, Some(1500));
        assert_eq!(updated_track.sha256.as_deref(), Some(synced_sha.as_str()));
        assert_eq!(updated_track.size_bytes, synced_bytes.len() as i64);

        let history = list_subtitle_history(&db, Some("mov-crash-win"), 10, 0)
            .await
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].action, "synced");

        // 3. Replaying the already-recorded job is idempotent without rerunning sync or duplicating history.
        retry_postprocess_job_manual(&db, "job-sync-crash-win")
            .await
            .unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        assert_eq!(
            std::fs::read_to_string(&call_log).unwrap().lines().count(),
            1
        );
        let replayed = get_postprocess_job(&db, "job-sync-crash-win")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replayed.status, PostProcessJobStatus::Succeeded);
        assert_eq!(replayed.result_json["sync_offset_ms"], 1500);
        assert_eq!(
            list_subtitle_history(&db, Some("mov-crash-win"), 10, 0)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subtitle_sync_blocks_manual_edit_after_committed_install_and_legacy_receipt() {
        use crate::providers::list_subtitle_history;
        use crate::worker::{
            get_postprocess_job, retry_postprocess_job_manual, EnqueuePostprocessJob,
            PostProcessJobStatus, PostProcessWorker,
        };
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio_util::sync::CancellationToken;

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("sync_crash_edit.db")).unwrap();
        let video_path = dir.path().join("CrashEdit.2025.mkv");
        std::fs::write(&video_path, b"synthetic-video-payload-for-crash-edit").unwrap();
        let sidecar_path = dir.path().join("CrashEdit.2025.en.srt");
        let orig_srt =
            "1\n00:00:01,000 --> 00:00:03,000\nLine 1\n\n2\n00:00:05,000 --> 00:00:07,000\nLine 2\n";
        std::fs::write(&sidecar_path, orig_srt).unwrap();
        let orig_sha = sha256_hex(orig_srt.as_bytes());
        let now = Utc::now();

        let call_log = dir.path().join("alass_calls.log");
        let stub = dir.path().join("stub_alass.sh");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\necho x >> '{}'\nout=\"$3\"\nprintf '1\\n00:00:02,500 --> 00:00:04,500\\nLine 1\\n\\n2\\n00:00:06,500 --> 00:00:08,500\\nLine 2\\n' > \"$out\"\n",
                call_log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();

        let item = CatalogItem {
            id: "mov-crash-edit".into(),
            kind: MediaKind::Movie,
            title: "CrashEdit".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let mut file = MediaFileEntry::discovered(
            "mov-crash-edit",
            video_path.clone(),
            &std::fs::metadata(&video_path).unwrap(),
        );
        file.id = "mf-crash-edit".into();
        db.register_discovered_media(&[item], vec![file.clone()])
            .await
            .unwrap();
        let media_sha = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();

        let track_id = "mf-crash-edit:CrashEdit.2025.en.srt";
        upsert_subtitle_track(
            &db,
            &SubtitleTrackRow {
                id: track_id.into(),
                media_file_id: "mf-crash-edit".into(),
                catalog_item_id: "mov-crash-edit".into(),
                path: sidecar_path.to_string_lossy().to_string(),
                language: "en".into(),
                format: "srt".into(),
                forced: false,
                hearing_impaired: false,
                provider: Some("manual".into()),
                provider_sub_id: None,
                release_name: None,
                score: None,
                hash_matched: false,
                synced: false,
                sync_engine: "none".into(),
                sync_offset_ms: None,
                sync_error: None,
                size_bytes: orig_srt.len() as i64,
                sha256: Some(orig_sha.clone()),
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .unwrap();
        let track = get_subtitle_track(&db, track_id).await.unwrap().unwrap();

        let revoke_once = Arc::new(AtomicBool::new(true));
        let db_hook = db.clone();
        let revoke_flag = Arc::clone(&revoke_once);
        let hook: AfterSyncInstallHook = Arc::new(move || {
            let db = db_hook.clone();
            let flag = Arc::clone(&revoke_flag);
            Box::pin(async move {
                if flag.swap(false, Ordering::SeqCst) {
                    retry_postprocess_job_manual(&db, "job-sync-crash-edit")
                        .await
                        .unwrap();
                }
            })
        });

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let sync_engine = SubtitleSyncEngine::new(
            admission.clone(),
            budget.clone(),
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::AlassOnly)
        .with_bins(stub.to_string_lossy().to_string(), "ffsubsync");
        let handler = SubtitlePostProcessHandler::new(
            db.clone(),
            Vec::new(),
            sync_engine,
            admission.clone(),
            "ffmpeg",
        )
        .with_after_sync_install_hook(hook);
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        );
        worker.register_handler(Arc::new(handler));

        let mut spec = EnqueuePostprocessJob::new(
            "job-sync-crash-edit",
            "subtitles",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        spec.catalog_item_id = Some("mov-crash-edit".into());
        spec.media_file_id = Some("mf-crash-edit".into());
        spec.detail_json = json!({
            "track_id": track_id,
            "expected_track_path": sidecar_path,
            "expected_track_updated_at": track.updated_at.to_rfc3339(),
            "expected_media_sha256": media_sha,
            "expected_track_sha256": orig_sha,
        });
        worker.enqueue(&spec).await.unwrap();

        let cancel = CancellationToken::new();
        assert!(worker.process_once(&cancel).await.unwrap());
        assert_eq!(
            std::fs::read_to_string(&call_log).unwrap().lines().count(),
            1
        );

        // Operator edits the sidecar on disk before retry runs.
        let manual_edit = "1\n00:00:01,000 --> 00:00:03,000\nOperator manual edit\n";
        std::fs::write(&sidecar_path, manual_edit).unwrap();

        assert!(worker.process_once(&cancel).await.unwrap());
        assert_eq!(
            std::fs::read_to_string(&call_log).unwrap().lines().count(),
            1
        );
        let blocked = get_postprocess_job(&db, "job-sync-crash-edit")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(blocked.status, PostProcessJobStatus::Blocked);
        assert_eq!(std::fs::read_to_string(&sidecar_path).unwrap(), manual_edit);
        assert!(
            !get_subtitle_track(&db, track_id)
                .await
                .unwrap()
                .unwrap()
                .synced
        );
        assert!(list_subtitle_history(&db, Some("mov-crash-edit"), 10, 0)
            .await
            .unwrap()
            .is_empty());

        // Legacy/unrecognized committed receipt for the same job_id without sync_record fails closed.
        let mut legacy_receipt = db
            .get_kv(&subtitle_publication_key(&sidecar_path))
            .await
            .unwrap()
            .unwrap();
        if let Some(obj) = legacy_receipt.as_object_mut() {
            obj.remove("sync_record");
            obj.remove("dest_revision");
        }
        db.set_kv(&subtitle_publication_key(&sidecar_path), &legacy_receipt)
            .await
            .unwrap();
        retry_postprocess_job_manual(&db, "job-sync-crash-edit")
            .await
            .unwrap();
        assert!(worker.process_once(&cancel).await.unwrap());
        let legacy_blocked = get_postprocess_job(&db, "job-sync-crash-edit")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(legacy_blocked.status, PostProcessJobStatus::Blocked);
        assert_eq!(std::fs::read_to_string(&sidecar_path).unwrap(), manual_edit);
    }

    #[tokio::test]
    async fn recover_interrupted_sidecar_recognizes_already_restored_backup_inode() {
        use crate::worker::{EnqueuePostprocessJob, PostProcessWorker};
        use monarr_core::config::PostProcessWorkerConfig;
        use monarr_core::CatalogItem;
        use monarr_db::MediaFileEntry;
        use tokio_util::sync::CancellationToken;

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("p108.db")).unwrap();
        let video_path = dir.path().join("Crash108.mkv");
        let dest = dir.path().join("Crash108.en.srt");
        let backup = dir.path().join(".Crash108.en.srt.bak");
        let staged = dir.path().join(".Crash108.en.srt.stage");
        let old_bytes = b"1\n00:00:01,000 --> 00:00:02,000\nOriginal\n";
        let staged_bytes = b"1\n00:00:01,000 --> 00:00:02,000\nReplacement\n";
        std::fs::write(&video_path, b"video-108").unwrap();
        std::fs::write(&dest, old_bytes).unwrap();
        std::fs::write(&backup, old_bytes).unwrap();
        std::fs::write(&staged, staged_bytes).unwrap();

        let now = Utc::now();
        let item = CatalogItem {
            id: "mov-p108".into(),
            kind: MediaKind::Movie,
            title: "Crash108".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let mut file = MediaFileEntry::discovered(
            "mov-p108",
            video_path.clone(),
            &std::fs::metadata(&video_path).unwrap(),
        );
        file.id = "mf-p108".into();
        db.register_discovered_media(&[item], vec![file.clone()])
            .await
            .unwrap();

        let video_rev = subtitle_file_revision(&video_path).unwrap();
        let old_rev = subtitle_file_revision(&dest).unwrap();
        let backup_rev = subtitle_file_revision(&backup).unwrap();
        let staged_rev = subtitle_file_revision(&staged).unwrap();
        let pub_key = subtitle_publication_key(&dest);
        let receipt = SubtitlePublicationReceipt {
            job_id: "job-p108".into(),
            owner: "old-boot#1".into(),
            media_file_id: "mf-p108".into(),
            catalog_item_id: "mov-p108".into(),
            video_path: video_path.to_string_lossy().to_string(),
            video_revision: video_rev,
            dest_path: dest.to_string_lossy().to_string(),
            track_id: None,
            state: "staged".into(),
            old_existed: true,
            old_revision: Some(old_rev),
            old_mtime_ns: None,
            old_sha256: Some(sha256_hex(old_bytes)),
            backup_path: Some(backup.to_string_lossy().to_string()),
            backup_revision: Some(backup_rev),
            backup_mtime_ns: None,
            staged_path: staged.to_string_lossy().to_string(),
            staged_revision: staged_rev,
            staged_sha256: sha256_hex(staged_bytes),
            dest_revision: None,
            sync_record: None,
            hold_reason: None,
            updated_at: now.to_rfc3339(),
        };
        db.set_kv(&pub_key, &serde_json::to_value(&receipt).unwrap())
            .await
            .unwrap();

        // Simulate crash immediately after rename(bp, dest) before DB receipt commit.
        std::fs::rename(&backup, &dest).unwrap();

        struct RecoverHandler {
            pub_key: String,
            verdict: Arc<std::sync::Mutex<Option<RecoveryVerdict>>>,
        }
        #[async_trait]
        impl PostProcessJobHandler for RecoverHandler {
            fn module_id(&self) -> &'static str {
                "subtitles"
            }
            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }
            async fn execute(&self, ctx: &JobContext, _job: &PostProcessJobRecord) -> JobOutcome {
                let v = recover_interrupted_sidecar_for_key(ctx, &self.pub_key)
                    .await
                    .unwrap();
                *self.verdict.lock().unwrap() = Some(v);
                JobOutcome::Succeeded {
                    result_json: json!({ "recovered": true }),
                }
            }
        }

        let verdict_slot = Arc::new(std::sync::Mutex::new(None));
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            admission,
            budget,
        );
        worker.register_handler(Arc::new(RecoverHandler {
            pub_key: pub_key.clone(),
            verdict: Arc::clone(&verdict_slot),
        }));
        let mut spec = EnqueuePostprocessJob::new(
            "job-p108",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        spec.media_file_id = Some("mf-p108".into());
        spec.catalog_item_id = Some("mov-p108".into());
        worker.enqueue(&spec).await.unwrap();

        let cancel = CancellationToken::new();
        assert!(worker.process_once(&cancel).await.unwrap());
        assert_eq!(
            verdict_slot.lock().unwrap().take(),
            Some(RecoveryVerdict::RestoredOriginal)
        );
        let stored = db.get_kv(&pub_key).await.unwrap().unwrap();
        assert_eq!(stored["state"], "restored_original");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn external_sync_tool_receives_absolute_paths_after_double_dash() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let dash_dir = dir.path().join("-dashdir");
        let sub_dir = dir.path().join("sub");
        std::fs::create_dir_all(&dash_dir).unwrap();
        std::fs::create_dir_all(&sub_dir).unwrap();
        let video_path = dir.path().join("sub/../-dashdir/movie.mkv");
        let sidecar_path = dash_dir.join("movie.en.srt");
        let srt = "1\n00:00:01,000 --> 00:00:02,000\nOne\n\n2\n00:00:03,000 --> 00:00:04,000\nTwo\n\n3\n00:00:05,000 --> 00:00:06,000\nThree\n";
        std::fs::write(&video_path, b"video").unwrap();
        std::fs::write(&sidecar_path, srt).unwrap();

        let argv_log = dir.path().join("argv.log");
        let escaped_log = argv_log.to_string_lossy().replace('\'', "'\\''");
        let mock_alass = dir.path().join("mock-alass.sh");
        std::fs::write(
            &mock_alass,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{escaped_log}'\ncp \"$2\" \"$3\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&mock_alass, std::fs::Permissions::from_mode(0o700)).unwrap();

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let engine = SubtitleSyncEngine::new(
            admission,
            budget,
            &SubtitlesModuleConfig::default(),
            "ffmpeg",
        )
        .with_mode(SyncMode::AlassOnly)
        .with_bins(mock_alass.to_string_lossy().to_string(), "ffsubsync");

        let outcome = engine.sync_sidecar(&video_path, &sidecar_path, None).await;
        assert!(outcome.synced, "{outcome:?}");
        let lines: Vec<String> = std::fs::read_to_string(&argv_log)
            .unwrap()
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(lines.len(), 5, "{lines:?}");
        for path_arg in &lines[0..3] {
            assert!(
                path_arg.starts_with('/'),
                "expected absolute path, got {path_arg}"
            );
        }
        assert_eq!(lines[3], "--split-penalty");
        assert_eq!(lines[4], "7");
    }
}

#[cfg(test)]
mod crash_tests;
