use crate::providers::{
    compute_opensubtitles_moviehash, evaluate_profile_for_file, is_text_subtitle_codec,
    list_subtitle_blacklist_for_file, list_subtitle_tracks_for_file, record_subtitle_history,
    resolve_effective_profile_for_item, search_providers_parallel, update_subtitle_track_sync_state,
    upsert_subtitle_track, EmbeddedTrackExtractor, SubtitleHistoryRow, SubtitleProvider,
    SubtitleSearchQuery, SubtitleTrackRow,
};
use crate::subtitles::{
    canonical_sidecar_filename, clean_ocr_errors, discover_all_sidecars, normalize_lang_code,
    parse_srt_cues, probe_embedded_tracks_cached, read_subtitle_bounded, retime_srt_fps,
    shift_srt_timestamps, strip_sdh_hi_tags, validate_subtitle_content, write_sidecar_atomic,
    SidecarSubtitleFormat,
};
use crate::worker::{JobContext, JobOutcome, PostProcessJobHandler, PostProcessJobRecord};
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::SubtitlesModuleConfig;
use monarr_core::{MediaKind, MonarrError, PostProcessJobKind, Result};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::Database;
use monarr_kernel::{AdmissionKind, ContainerMemoryBudget, SharedAdmissionController};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    Disabled,
    #[default]
    Auto,
    AlassOnly,
    RustRefOnly,
    FfsubsyncOptIn,
}

impl SyncMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "disabled" | "none" | "off" => Self::Disabled,
            "alass" | "alass_only" => Self::AlassOnly,
            "rust_ref" | "rust_ref_only" => Self::RustRefOnly,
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

/// Pure-Rust reference timestamp alignment using 100ms speech-activity bitmaps + cross-correlation.
/// Searches `[-30s, +30s]` offsets (and optional standard FPS ratios) and applies alignment when
/// Dice overlap confidence `>= 0.65` and median shift `<= max_offset_ms`.
pub fn align_srt_to_reference(
    target_srt: &str,
    reference_srt: &str,
    max_offset_ms: i64,
) -> Result<(String, i64, f64)> {
    let target_cues = parse_srt_cues(target_srt);
    let ref_cues = parse_srt_cues(reference_srt);
    if target_cues.len() < 3 || ref_cues.len() < 3 {
        return Err(MonarrError::Parse(
            "insufficient cues (<3) for pure-rust reference alignment".into(),
        ));
    }

    const BUCKET_MS: i64 = 100;
    const MAX_BUCKETS: usize = 108_000; // 3 hours at 100ms = ~13.5 KiB bitmap!

    let max_ref_ms = ref_cues
        .iter()
        .map(|c| c.end_ms)
        .max()
        .unwrap_or(0)
        .min((MAX_BUCKETS as i64) * BUCKET_MS);
    let max_tgt_ms = target_cues
        .iter()
        .map(|c| c.end_ms)
        .max()
        .unwrap_or(0)
        .min((MAX_BUCKETS as i64) * BUCKET_MS);
    let num_buckets = (((max_ref_ms.max(max_tgt_ms) / BUCKET_MS) + 400) as usize).clamp(64, MAX_BUCKETS);

    let mut ref_bits = vec![false; num_buckets];
    let mut ref_active = 0usize;
    for c in &ref_cues {
        let s = (c.start_ms.max(0) / BUCKET_MS) as usize;
        let e = ((c.end_ms.max(c.start_ms) / BUCKET_MS) as usize).min(num_buckets.saturating_sub(1));
        for slot in ref_bits.iter_mut().take(e + 1).skip(s) {
            if !*slot {
                *slot = true;
                ref_active += 1;
            }
        }
    }

    if ref_active == 0 {
        return Err(MonarrError::Parse("reference subtitle has zero speech activity".into()));
    }

    let tgt_buckets: Vec<(i64, i64)> = target_cues
        .iter()
        .map(|c| (c.start_ms, c.end_ms.max(c.start_ms)))
        .collect();

    let eval_offset_and_ratio = |offset_ms: i64, fps_ratio: f64| -> f64 {
        let mut matches = 0usize;
        let mut tgt_buckets_count = 0usize;
        for &(s_ms, e_ms) in &tgt_buckets {
            let shifted_s = ((s_ms as f64) * fps_ratio).round() as i64 + offset_ms;
            let shifted_e = ((e_ms as f64) * fps_ratio).round() as i64 + offset_ms;
            if shifted_e < 0 {
                continue;
            }
            let bs = (shifted_s.max(0) / BUCKET_MS) as usize;
            let be = ((shifted_e.max(shifted_s) / BUCKET_MS) as usize).min(num_buckets.saturating_sub(1));
            if bs >= num_buckets {
                continue;
            }
            for b in bs..=be {
                tgt_buckets_count += 1;
                if ref_bits[b] {
                    matches += 1;
                }
            }
        }
        let denom = ref_active + tgt_buckets_count;
        if denom == 0 {
            0.0
        } else {
            (2.0 * (matches as f64)) / (denom as f64)
        }
    };

    let bound_ms = max_offset_ms.clamp(1_000, 60_000);
    let mut best_offset = 0i64;
    let mut best_ratio = 1.0f64;
    let mut best_score = -1.0f64;

    // Coarse 100ms scan over [-bound_ms, +bound_ms] at 1.0 FPS ratio.
    let mut off = -bound_ms;
    while off <= bound_ms {
        let score = eval_offset_and_ratio(off, 1.0);
        if score > best_score {
            best_score = score;
            best_offset = off;
            best_ratio = 1.0;
        }
        off += BUCKET_MS;
    }

    // Also test common PAL/NTSC framerate drift if 1.0 score is modest (< 0.75).
    if best_score < 0.75 {
        for ratio in [23.976 / 25.0, 25.0 / 23.976, 23.976 / 24.0, 24.0 / 23.976] {
            let mut o = -bound_ms;
            while o <= bound_ms {
                let score = eval_offset_and_ratio(o, ratio);
                if score > best_score {
                    best_score = score;
                    best_offset = o;
                    best_ratio = ratio;
                }
                o += 200;
            }
        }
    }

    // Fine refinement (+/- 250ms in 25ms increments) via direct cue-midpoint overlap.
    let mut fine_best_offset = best_offset;
    let mut fine_best_overlap_ms = -1i64;
    for delta in (-250..=250).step_by(25) {
        let cand_off = best_offset + delta;
        let mut overlap = 0i64;
        for &(s_ms, e_ms) in &tgt_buckets {
            let ss = ((s_ms as f64) * best_ratio).round() as i64 + cand_off;
            let ee = ((e_ms as f64) * best_ratio).round() as i64 + cand_off;
            for rc in &ref_cues {
                let lo = ss.max(rc.start_ms);
                let hi = ee.min(rc.end_ms);
                if hi > lo {
                    overlap += hi - lo;
                }
            }
        }
        if overlap > fine_best_overlap_ms {
            fine_best_overlap_ms = overlap;
            fine_best_offset = cand_off;
        }
    }

    if best_score < 0.65 {
        return Err(MonarrError::Parse(format!(
            "reference alignment confidence {:.2} below 0.65 threshold",
            best_score
        )));
    }
    if fine_best_offset.abs() > max_offset_ms {
        return Err(MonarrError::Policy(format!(
            "aligned offset {}ms exceeds max_offset_ms {}ms",
            fine_best_offset, max_offset_ms
        )));
    }

    let mut aligned = target_srt.to_string();
    if (best_ratio - 1.0).abs() > 1e-4 {
        let mut cues = parse_srt_cues(&aligned);
        for c in &mut cues {
            c.start_ms = ((c.start_ms as f64) * best_ratio).round().max(0.0) as i64;
            c.end_ms = ((c.end_ms as f64) * best_ratio).round().max(c.start_ms as f64) as i64;
        }
        aligned = crate::subtitles::format_srt_cues(&cues);
    }
    aligned = shift_srt_timestamps(&aligned, fine_best_offset);
    Ok((aligned, fine_best_offset, best_score))
}

/// Bounded subtitle sync engine (`alass` -> `rust_ref` -> opt-in cgroup-guarded `ffsubsync`),
/// preserving honest `synced = false` whenever alignment cannot run or fails sanity checks.
#[derive(Clone)]
pub struct SubtitleSyncEngine {
    admission: SharedAdmissionController,
    budget: ContainerMemoryBudget,
    mode: SyncMode,
    alass_bin: String,
    ffsubsync_bin: String,
    ffmpeg_bin: String,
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

    fn verify_synced_srt(original: &str, candidate: &str, max_offset_ms: i64) -> Result<i64> {
        validate_subtitle_content(candidate, SidecarSubtitleFormat::Srt)?;
        let orig_cues = parse_srt_cues(original);
        let new_cues = parse_srt_cues(candidate);
        if orig_cues.is_empty() || new_cues.is_empty() {
            return Err(MonarrError::Parse("synced SRT has zero cues".into()));
        }
        let min_cues = (orig_cues.len() * 80) / 100;
        if new_cues.len() < min_cues.max(1) {
            return Err(MonarrError::Policy(format!(
                "synced cue count {} dropped below 80% of input {}",
                new_cues.len(),
                orig_cues.len()
            )));
        }

        let mut deltas: Vec<i64> = orig_cues
            .iter()
            .zip(new_cues.iter())
            .map(|(a, b)| b.start_ms - a.start_ms)
            .collect();
        deltas.sort_unstable();
        let median = deltas[deltas.len() / 2];
        if median.abs() > max_offset_ms {
            return Err(MonarrError::Policy(format!(
                "synced median offset {}ms exceeds {}ms sanity bound",
                median, max_offset_ms
            )));
        }
        Ok(median)
    }

    /// Synchronize a sidecar `.srt` against a video file and/or reference SRT track.
    pub async fn sync_sidecar(
        &self,
        video_path: &Path,
        sidecar_path: &Path,
        reference_srt: Option<&str>,
    ) -> SyncOutcome {
        if self.mode == SyncMode::Disabled {
            return SyncOutcome::none("sync disabled");
        }
        let ext = sidecar_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("srt");
        if !ext.eq_ignore_ascii_case("srt") {
            return SyncOutcome::none("sync currently supports .srt sidecars only");
        }
        let original = match read_subtitle_bounded(sidecar_path) {
            Ok(s) => s,
            Err(e) => return SyncOutcome::failed(e.to_string()),
        };
        let max_offset_ms = self.max_offset_secs.saturating_mul(1000);

        // 1. Tier 1: external `alass` (preferred in Auto or AlassOnly).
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
                Err(e) => {
                    if self.mode == SyncMode::AlassOnly {
                        return SyncOutcome::failed(e.to_string());
                    }
                    // On explicit failure (not missing binary), still record error if fallback fails.
                    if let Some(ref_srt) = reference_srt {
                        if let Ok((aligned, off_ms, conf)) =
                            align_srt_to_reference(&original, ref_srt, max_offset_ms)
                        {
                            if write_sidecar_atomic(video_path, sidecar_path, &aligned).is_ok() {
                                return SyncOutcome {
                                    synced: true,
                                    sync_engine: "rust_ref".to_string(),
                                    sync_offset_ms: Some(off_ms),
                                    confidence: Some(conf),
                                    error: None,
                                };
                            }
                        }
                    }
                    return SyncOutcome::failed(e.to_string());
                }
            }
        }

        // 2. Tier 2: pure-Rust reference alignment (`rust_ref`).
        if matches!(self.mode, SyncMode::Auto | SyncMode::RustRefOnly) {
            if let Some(ref_srt) = reference_srt {
                match align_srt_to_reference(&original, ref_srt, max_offset_ms) {
                    Ok((aligned, off_ms, conf)) => {
                        return match write_sidecar_atomic(video_path, sidecar_path, &aligned) {
                            Ok(_) => SyncOutcome {
                                synced: true,
                                sync_engine: "rust_ref".to_string(),
                                sync_offset_ms: Some(off_ms),
                                confidence: Some(conf),
                                error: None,
                            },
                            Err(e) => SyncOutcome::failed(e.to_string()),
                        };
                    }
                    Err(e) if self.mode == SyncMode::RustRefOnly => {
                        return SyncOutcome::failed(e.to_string());
                    }
                    Err(_) => {}
                }
            } else if self.mode == SyncMode::RustRefOnly {
                return SyncOutcome::none("no embedded/reference subtitle track available for rust_ref");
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

    async fn run_external_sync_tool(
        &self,
        bin: &str,
        video_path: &Path,
        sidecar_path: &Path,
        original: &str,
        max_offset_ms: i64,
        is_alass: bool,
    ) -> Result<i64> {
        let _permit = self.admission.acquire_subtitle_transcode().await?;
        let tmp_out = sidecar_path.with_extension("sync.tmp.srt");

        let mut cmd = Command::new(bin);
        if is_alass {
            cmd.arg(video_path)
                .arg(sidecar_path)
                .arg(&tmp_out)
                .args(["--split-penalty", "7"]);
        } else {
            cmd.arg(video_path)
                .args(["-i"])
                .arg(sidecar_path)
                .args(["-o"])
                .arg(&tmp_out)
                .args(["--vad", "webrtcvad"]);
        }
        cmd.kill_on_drop(true);

        let child_res = tokio::time::timeout(self.timeout, cmd.output()).await;
        let output = match child_res {
            Ok(Ok(out)) => out,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = std::fs::remove_file(&tmp_out);
                return Err(MonarrError::NotFound(format!("sync binary '{bin}' not found")));
            }
            Ok(Err(e)) => {
                let _ = std::fs::remove_file(&tmp_out);
                return Err(MonarrError::Io(e));
            }
            Err(_) => {
                let _ = std::fs::remove_file(&tmp_out);
                return Err(MonarrError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "sync tool '{bin}' timed out after {}s",
                        self.timeout.as_secs()
                    ),
                )));
            }
        };

        if !output.status.success() {
            let _ = std::fs::remove_file(&tmp_out);
            let stderr_snip: String = String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(256)
                .collect();
            return Err(MonarrError::Internal(format!(
                "sync tool '{bin}' exited with {}: {}",
                output.status,
                stderr_snip.trim()
            )));
        }

        let synced_text = match read_subtitle_bounded(&tmp_out) {
            Ok(s) => s,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_out);
                return Err(e);
            }
        };
        let _ = std::fs::remove_file(&tmp_out);

        let median_offset = Self::verify_synced_srt(original, &synced_text, max_offset_ms)?;
        write_sidecar_atomic(video_path, sidecar_path, &synced_text)?;
        Ok(median_offset)
    }

    pub fn ffmpeg_bin(&self) -> &str {
        &self.ffmpeg_bin
    }
}

// ---------------------------------------------------------------------------
// PostProcessJobHandler implementations for Worker Pool
// ---------------------------------------------------------------------------

/// `PostProcessJobHandler` executing Bazarr subtitle fetch, sync, and upgrade-sweep jobs.
#[derive(Clone)]
pub struct SubtitlePostProcessHandler {
    db: Database,
    providers: Vec<Arc<dyn SubtitleProvider>>,
    sync_engine: SubtitleSyncEngine,
    extractor: EmbeddedTrackExtractor,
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
            sync_engine,
            extractor,
        }
    }

    async fn load_media_context(
        &self,
        media_file_id: &str,
    ) -> Result<
        Option<(
            String,
            PathBuf,
            MediaKind,
            String,
            Option<u16>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<u64>,
            Vec<String>,
        )>,
    > {
        let id = media_file_id.to_string();
        self.db
            .with_conn(move |conn| {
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
                )> = conn
                    .query_row(
                        "SELECT mf.catalog_item_id, mf.path, ci.kind, ci.title, ci.year,
                                mf.quality_label, mfd.release_group, mfd.scene_name,
                                mfd.edition, mfd.mediainfo_json
                         FROM media_files mf
                         INNER JOIN catalog_items ci ON ci.id = mf.catalog_item_id
                         LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                         WHERE mf.id = ?1",
                        params![id],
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
                )) = row
                else {
                    return Ok(None);
                };

                let mut imdb_id: Option<String> = None;
                let mut tmdb_id: Option<u64> = None;
                let mut stmt = conn
                    .prepare(
                        "SELECT scheme, value FROM external_ids WHERE catalog_item_id = ?1",
                    )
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
                        "tmdb" if tmdb_id.is_none() => tmdb_id = val.parse().ok(),
                        _ => {}
                    }
                }

                let audio_langs = mi_json
                    .as_deref()
                    .and_then(|j| serde_json::from_str::<monarr_core::MediaInfoSummary>(j).ok())
                    .map(|m| m.audio_languages)
                    .unwrap_or_default();

                let kind = MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie);
                let year = year_i.and_then(|y| u16::try_from(y).ok());

                Ok(Some((
                    catalog_item_id,
                    PathBuf::from(path_s),
                    kind,
                    title,
                    year,
                    Some(quality_label),
                    release_group,
                    scene_name,
                    edition,
                    tmdb_id,
                    {
                        let mut v = audio_langs;
                        if let Some(im) = imdb_id {
                            v.push(format!("__imdb:{im}"));
                        }
                        v
                    },
                )))
            })
            .await
    }

    async fn execute_fetch(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
        let Some(ref media_file_id) = job.media_file_id else {
            return JobOutcome::PermanentFail {
                reason: "subtitle_fetch job missing media_file_id".into(),
            };
        };

        let ctx_data = match self.load_media_context(media_file_id).await {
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

        let (
            catalog_item_id,
            video_path,
            media_kind,
            title,
            year,
            quality_label,
            release_group,
            scene_name,
            edition,
            tmdb_id,
            mut audio_plus_imdb,
        ) = ctx_data;

        let mut imdb_id = None;
        audio_plus_imdb.retain(|s| {
            if let Some(im) = s.strip_prefix("__imdb:") {
                imdb_id = Some(im.to_string());
                false
            } else {
                true
            }
        });

        // Skip ChannelFeed unless item explicitly has a non-disabled profile.
        if media_kind == MediaKind::ChannelFeed {
            let item_prof =
                crate::providers::get_item_subtitle_profile(&self.db, &catalog_item_id)
                    .await
                    .ok()
                    .flatten();
            if item_prof.is_none_or(|p| p.disabled || p.profile_id.is_none()) {
                return JobOutcome::Succeeded {
                    result_json: json!({ "skipped": "channel_feed_without_explicit_profile" }),
                };
            }
        }

        let Some(profile) = resolve_effective_profile_for_item(&self.db, &catalog_item_id)
            .await
            .ok()
            .flatten()
        else {
            return JobOutcome::Succeeded {
                result_json: json!({ "skipped": "subtitle_profile_disabled" }),
            };
        };

        let embedded_res = probe_embedded_tracks_cached(&self.db, media_file_id, &video_path)
            .await
            .ok();
        let embedded_tracks = embedded_res
            .as_ref()
            .map(|r| r.tracks.clone())
            .unwrap_or_default();

        // Reconcile disk sidecars into subtitle_tracks.
        let path_for_scan = video_path.clone();
        let disk_sidecars = tokio::task::spawn_blocking(move || discover_all_sidecars(&path_for_scan))
            .await
            .unwrap_or_default();
        let now = Utc::now();
        for sc in &disk_sidecars {
            let path_s = sc.path.to_string_lossy().to_string();
            let lang = sc
                .language
                .clone()
                .unwrap_or_else(|| "und".to_string());
            let id = format!("{media_file_id}:{}", sc.path.file_name().and_then(|n| n.to_str()).unwrap_or("sub"));
            let sz = std::fs::metadata(&sc.path).map(|m| m.len() as i64).unwrap_or(0);
            let _ = upsert_subtitle_track(
                &self.db,
                &SubtitleTrackRow {
                    id,
                    media_file_id: media_file_id.clone(),
                    catalog_item_id: catalog_item_id.clone(),
                    path: path_s,
                    language: lang,
                    format: sc.format.as_str().to_string(),
                    forced: sc.forced,
                    hearing_impaired: sc.hearing_impaired,
                    provider: Some("disk".into()),
                    provider_sub_id: None,
                    release_name: None,
                    score: None,
                    hash_matched: false,
                    synced: false,
                    sync_engine: "none".into(),
                    sync_offset_ms: None,
                    sync_error: None,
                    size_bytes: sz,
                    sha256: None,
                    created_at: now,
                    updated_at: now,
                },
            )
            .await;
        }

        let sidecars = list_subtitle_tracks_for_file(&self.db, media_file_id)
            .await
            .unwrap_or_default();
        let is_movie = matches!(media_kind, MediaKind::Movie);
        let wanted = evaluate_profile_for_file(
            &profile,
            &audio_plus_imdb,
            &embedded_tracks,
            &sidecars,
            is_movie,
            now,
        );
        if wanted.is_empty() {
            return JobOutcome::Succeeded {
                result_json: json!({ "acquired": 0, "status": "all_slots_satisfied" }),
            };
        }

        let hash_path = video_path.clone();
        let (moviehash, moviebytesize) =
            tokio::task::spawn_blocking(move || compute_opensubtitles_moviehash(&hash_path))
                .await
                .ok()
                .and_then(std::result::Result::ok)
                .map(|(h, sz)| (Some(h), Some(sz)))
                .unwrap_or((None, None));

        let mut acquired = Vec::new();
        let mut errors = Vec::new();
        let video_stem = video_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video")
            .to_string();
        let parent = video_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();

        for (slot_idx, slot) in wanted.iter().enumerate() {
            if ctx.cancel.is_cancelled() {
                return JobOutcome::Retry {
                    reason: "cancelled during subtitle fetch".into(),
                    retry_after: Some(Duration::from_secs(5)),
                };
            }
            let _ = ctx
                .update_progress(json!({
                    "step": "searching",
                    "lang": slot.lang,
                    "slot": slot_idx + 1,
                    "total": wanted.len(),
                }))
                .await;

            let q = SubtitleSearchQuery {
                media_file_id: media_file_id.clone(),
                catalog_item_id: catalog_item_id.clone(),
                media_kind,
                title: title.clone(),
                year,
                season: job
                    .detail_json
                    .get("season")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok()),
                episode: job
                    .detail_json
                    .get("episode")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok()),
                imdb_id: imdb_id.clone(),
                tmdb_id,
                tvdb_id: None,
                language: slot.lang.clone(),
                forced: slot.forced,
                hi_policy: slot.hi,
                moviehash: moviehash.clone(),
                moviebytesize,
                video_path: Some(video_path.clone()),
                release_name: scene_name.clone(),
                release_group: release_group.clone(),
                edition: edition.clone(),
                quality_label: quality_label.clone(),
            };

            let (scored, diags) =
                search_providers_parallel(&self.db, &self.providers, &q, Some(&profile)).await;
            for (pid, err) in diags {
                errors.push(format!("{pid}: {err}"));
            }

            let eligible = scored.into_iter().filter(|s| {
                if !s.meets_threshold {
                    return false;
                }
                if slot.is_upgrade {
                    let old_score = slot.existing_score.unwrap_or(0);
                    let hash_upgrade = !slot.existing_hash_matched && s.candidate.moviehash_match;
                    let delta_upgrade = s.breakdown.score_pct >= old_score + profile.upgrade_min_delta;
                    hash_upgrade || delta_upgrade
                } else {
                    true
                }
            });

            for chosen in eligible.take(3) {
                let Some(prov) = self
                    .providers
                    .iter()
                    .find(|p| p.id() == chosen.candidate.provider)
                else {
                    continue;
                };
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
                        if write_sidecar_atomic(&video_path, &dest, &dl.content).is_ok() {
                            let track_id = format!("{media_file_id}:{fname}");
                            let _ = upsert_subtitle_track(
                                &self.db,
                                &SubtitleTrackRow {
                                    id: track_id.clone(),
                                    media_file_id: media_file_id.clone(),
                                    catalog_item_id: catalog_item_id.clone(),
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
                                    sha256: None,
                                    created_at: Utc::now(),
                                    updated_at: Utc::now(),
                                },
                            )
                            .await;
                            let _ = record_subtitle_history(
                                &self.db,
                                &SubtitleHistoryRow {
                                    id: format!("sh-{}-{}", track_id, Utc::now().timestamp_millis()),
                                    catalog_item_id: Some(catalog_item_id.clone()),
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
                                },
                            )
                            .await;

                            if profile.auto_sync_enabled {
                                let _ = self
                                    .run_sync_for_track(&video_path, &dest, &track_id, &embedded_tracks)
                                    .await;
                            }
                            acquired.push(fname);
                            break;
                        }
                    }
                    Err(e) => {
                        errors.push(format!("{}: {}", chosen.candidate.provider, e));
                    }
                }
            }
        }

        if acquired.is_empty() && !errors.is_empty() {
            return JobOutcome::Retry {
                reason: errors.join("; "),
                retry_after: None,
            };
        }

        JobOutcome::Succeeded {
            result_json: json!({
                "acquired": acquired,
                "errors": errors,
            }),
        }
    }

    async fn run_sync_for_track(
        &self,
        video_path: &Path,
        sidecar_path: &Path,
        track_id: &str,
        embedded_tracks: &[monarr_core::MediaSubtitleTrack],
    ) -> SyncOutcome {
        let ref_srt = if let Some(text_track) = embedded_tracks
            .iter()
            .find(|t| is_text_subtitle_codec(&t.codec))
        {
            self.extractor
                .extract_track_to_srt(
                    video_path,
                    text_track.stream_index,
                    text_track.language.as_deref().unwrap_or("en"),
                )
                .await
                .ok()
                .map(|d| d.content)
        } else {
            None
        };

        let outcome = self
            .sync_engine
            .sync_sidecar(video_path, sidecar_path, ref_srt.as_deref())
            .await;
        let _ = update_subtitle_track_sync_state(
            &self.db,
            track_id,
            outcome.synced,
            &outcome.sync_engine,
            outcome.sync_offset_ms,
            outcome.error.as_deref(),
        )
        .await;
        outcome
    }

    async fn execute_sync(&self, job: &PostProcessJobRecord) -> JobOutcome {
        let Some(track_id) = job.detail_json.get("track_id").and_then(Value::as_str) else {
            return JobOutcome::PermanentFail {
                reason: "subtitle_sync job missing detail_json.track_id".into(),
            };
        };
        let track = match crate::providers::get_subtitle_track(&self.db, track_id).await {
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
        let Some(video_path) = job
            .detail_json
            .get("video_path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
        else {
            return JobOutcome::PermanentFail {
                reason: "subtitle_sync job missing detail_json.video_path".into(),
            };
        };

        let embedded = probe_embedded_tracks_cached(&self.db, &track.media_file_id, &video_path)
            .await
            .map(|r| r.tracks)
            .unwrap_or_default();
        let sidecar_path = PathBuf::from(&track.path);
        let outcome = self
            .run_sync_for_track(&video_path, &sidecar_path, track_id, &embedded)
            .await;

        let _ = record_subtitle_history(
            &self.db,
            &SubtitleHistoryRow {
                id: format!("sh-sync-{}-{}", track.id, Utc::now().timestamp_millis()),
                catalog_item_id: Some(track.catalog_item_id),
                media_file_id: Some(track.media_file_id),
                action: if outcome.synced {
                    "synced".into()
                } else {
                    "sync_failed".into()
                },
                language: track.language,
                forced: track.forced,
                hearing_impaired: track.hearing_impaired,
                provider: track.provider,
                provider_sub_id: track.provider_sub_id,
                score: track.score,
                sync_engine: Some(outcome.sync_engine.clone()),
                detail_json: json!({
                    "offset_ms": outcome.sync_offset_ms,
                    "error": outcome.error,
                }),
                created_at: Utc::now(),
            },
        )
        .await;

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
        &[
            "subtitle_fetch",
            "subtitle_sync",
            "subtitle_upgrade_sweep",
        ]
    }

    fn max_concurrency(&self) -> usize {
        2
    }

    fn defer_during_plex_streams(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
        let _ = list_subtitle_blacklist_for_file;
        match job.parsed_kind() {
            PostProcessJobKind::SubtitleFetch | PostProcessJobKind::SubtitleUpgradeSweep => {
                self.execute_fetch(ctx, job).await
            }
            PostProcessJobKind::SubtitleSync => self.execute_sync(job).await,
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
        let _supported = HashSet::<&str>::from_iter(self.job_kinds.iter().copied());
        self.executor.run_job(ctx, job).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitles::parse_srt_timestamp_ms;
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
        let shifted = "1\n00:02:30,000 --> 00:02:32,000\nHello\n\n2\n00:02:35,000 --> 00:02:37,000\nWorld\n";
        let orig = read_subtitle_bounded(&sidecar).unwrap();
        assert!(SubtitleSyncEngine::verify_synced_srt(&orig, shifted, 60_000).is_err());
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
}
