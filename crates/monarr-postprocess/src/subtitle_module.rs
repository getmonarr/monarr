use crate::providers::{
    evaluate_profile_for_file, get_item_subtitle_profile, get_subtitle_language_profile,
    list_subtitle_provider_states, list_subtitle_tracks_for_file, HearingImpairedPolicy,
    LanguageProfileItem, SubtitleLanguageProfile, SubtitleTrackRow, WantedLanguageSlot,
};
use crate::subtitles::{
    cached_embedded_tracks, discover_all_sidecars, normalize_lang_code,
    probe_embedded_tracks_for_search, ParsedSidecarMetadata,
};
use crate::worker::{
    enqueue_or_requeue_postprocess_job, get_postprocess_job, EnqueuePostprocessJob,
    PostProcessJobStatus,
};
use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use monarr_core::config::SubtitlesModuleConfig;
use monarr_core::{
    EventBus, MediaKind, Module, ModuleId, MonarrError, MonarrEvent, PostProcessJobKind, Result,
    SubtitleTrackState,
};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::{Database, MediaFileEntry};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

const MAX_UPGRADE_JOBS_PER_SCAN: usize = 32;
const MAX_DAILY_GAP_RETRY_JOBS_PER_SCAN: usize = 100;
const SCAN_CACHE_TTL: Duration = Duration::from_secs(60);
const SCAN_EMBEDDED_BUDGET_MS: u64 = 2_500;
const DEFAULT_SWEEP_STARTUP_DELAY: Duration = Duration::from_secs(90);

fn daily_gap_retry_eligible_at(
    prev: &crate::worker::PostProcessJobRecord,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let ended = prev.finished_at?;
    if now - ended < chrono::Duration::days(1) {
        return None;
    }
    let succeeded_gap = prev.status == PostProcessJobStatus::Succeeded
        && prev.result_json["evaluated_languages"].is_array();
    let exhausted_retry_dead_letter = prev.status == PostProcessJobStatus::DeadLetter
        && prev.attempts >= prev.max_attempts.max(1)
        && prev
            .last_error
            .as_deref()
            .is_some_and(|e| e.starts_with("exhausted "));
    (succeeded_gap || exhausted_retry_dead_letter).then_some(ended)
}

type MutationLockCheck = Arc<dyn Fn() -> bool + Send + Sync>;

pub(crate) fn same_scan_target(file: &MediaFileEntry, active: &MediaFileEntry) -> bool {
    file.id == active.id
        && file.catalog_item_id == active.catalog_item_id
        && file.path == active.path
        && file.dev == active.dev
        && file.ino == active.ino
        && file.size_bytes == active.size_bytes
}

/// Display data for one video. Absence of a probe means coverage is unknown.
pub struct FileTrackListing {
    pub file: MediaFileEntry,
    pub tracks: Vec<SubtitleTrackRow>,
    pub sidecars: Vec<ParsedSidecarMetadata>,
    pub probe: Option<crate::subtitles::EmbeddedProbeResult>,
}

#[derive(Default)]
struct StoredTracks {
    tracks: HashMap<String, Vec<SubtitleTrackRow>>,
    probes: HashMap<String, (String, String)>,
}

fn read_item_tracks(
    conn: &monarr_db::rusqlite::Connection,
    item: &str,
) -> monarr_db::rusqlite::Result<StoredTracks> {
    let mut stored = StoredTracks::default();
    let mut summaries = conn.prepare_cached(
        "SELECT f.id,d.mediainfo_json,d.mediainfo_fingerprint FROM media_files f
         JOIN catalog_items c ON c.id=f.catalog_item_id
         JOIN media_file_details d ON d.media_file_id=f.id
         WHERE f.catalog_item_id=?1 AND f.superseded=0 AND NOT monarr_restricted_kind(c.kind)
           AND d.mediainfo_json IS NOT NULL AND d.mediainfo_fingerprint IS NOT NULL",
    )?;
    let mut rows = summaries.query([item])?;
    while let Some(row) = rows.next()? {
        stored
            .probes
            .insert(row.get(0)?, (row.get(1)?, row.get(2)?));
    }
    let mut stmt = conn.prepare_cached(
        "SELECT t.id,t.media_file_id,t.catalog_item_id,t.path,t.language,t.format,
                t.forced,t.hearing_impaired,t.provider,t.provider_sub_id,t.release_name,
                t.score,t.hash_matched,t.synced,t.sync_engine,t.sync_offset_ms,t.sync_error,
                t.size_bytes,t.sha256,t.created_at,t.updated_at
         FROM subtitle_tracks t JOIN media_files f ON f.id=t.media_file_id
         JOIN catalog_items c ON c.id=f.catalog_item_id
         WHERE f.catalog_item_id=?1 AND t.catalog_item_id=?1 AND f.superseded=0
           AND NOT monarr_restricted_kind(c.kind)
         ORDER BY t.language,t.forced,t.hearing_impaired",
    )?;
    for track in stmt.query_map([item], crate::providers::map_subtitle_track_row)? {
        let track = track?;
        stored
            .tracks
            .entry(track.media_file_id.clone())
            .or_default()
            .push(track);
    }
    Ok(stored)
}

/// Passive listing must never hash or probe every video when a user opens a
/// show. Use persisted revision + fingerprint evidence, never a scan permit
/// for actions. Search and publication still perform their own verification.
pub async fn list_item_tracks(db: &Database, item: &str) -> Result<Vec<FileTrackListing>> {
    let files = db.list_media_files(Some(item.to_owned())).await?;
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let item = item.to_owned();
    let mut stored = db
        .with_conn(move |conn| {
            read_item_tracks(conn, &item).map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
    let ids: Vec<_> = stored.probes.keys().cloned().collect();
    let current = db.monarr_revision_badges(&ids).await?;
    tokio::task::spawn_blocking(move || {
        let mut directory = crate::subtitles::SidecarListing::default();
        files
            .into_iter()
            .map(|file| {
                let probe = current
                    .get(&file.id)
                    .filter(|active| same_scan_target(&file, active))
                    .and_then(|_| stored.probes.remove(&file.id))
                    .and_then(|(raw, fingerprint)| {
                        let observed = crate::subtitles::file_mediainfo_fingerprint(&file.path)?;
                        crate::subtitles::cached_probe(&raw, &fingerprint, &observed)
                    });
                FileTrackListing {
                    tracks: stored.tracks.remove(&file.id).unwrap_or_default(),
                    sidecars: directory.discover(&file.path),
                    file,
                    probe,
                }
            })
            .collect()
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("subtitle listing failed: {e}")))
}

fn fmt_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubtitleScanReport {
    pub scanned_files: usize,
    pub missing_count: usize,
    #[serde(default)]
    pub upgrade_count: usize,
    #[serde(default)]
    pub queued_count: usize,
    pub items: Vec<SubtitleFileStatus>,
    #[serde(default)]
    pub truncated_embedded_probes: bool,
    #[serde(default)]
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleFileStatus {
    pub media_file_id: String,
    pub catalog_item_id: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_code: Option<String>,
    pub present: Vec<SubtitleTrackState>,
    pub missing_languages: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_slots: Vec<WantedLanguageSlot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upgrade_slots: Vec<WantedLanguageSlot>,
}

pub(crate) fn subtitle_file_revision(path: &Path) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec()
        )
    };
    #[cfg(not(unix))]
    let identity = "0:0";
    Some(format!("{identity}:{}:{modified}", metadata.len()))
}

/// Deduplicate evaluated subtitle profile slots per normalized `(lang, forced, hi)` key.
/// When duplicates collide, prefer non-upgrade missing slots over upgrade-only slots.
pub fn dedupe_wanted_slots(slots: Vec<WantedLanguageSlot>) -> Vec<WantedLanguageSlot> {
    let mut out: Vec<WantedLanguageSlot> = Vec::with_capacity(slots.len());
    let mut seen: HashMap<(String, bool, &'static str), usize> = HashMap::new();
    for mut slot in slots {
        slot.lang = normalize_lang_code(&slot.lang);
        let key = (slot.lang.clone(), slot.forced, slot.hi.as_str());
        if let Some(&idx) = seen.get(&key) {
            if out[idx].is_upgrade && !slot.is_upgrade {
                out[idx] = slot;
            }
        } else {
            seen.insert(key, out.len());
            out.push(slot);
        }
    }
    out
}

/// Extract basename of a media path safely across path separator conventions.
pub fn basename_str(path: &Path) -> String {
    let raw = path.to_string_lossy();
    raw.rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(raw.as_ref())
        .to_string()
}

/// Parse `SxxEyy` episode coordinates from a media file path when DB node coordinates are absent.
pub fn parse_season_episode_from_path(path: &Path) -> (Option<i32>, Option<i32>) {
    let fname = basename_str(path);
    let bytes = fname.as_bytes();
    for i in 0..bytes.len() {
        if matches!(bytes[i], b'S' | b's') && i + 4 <= bytes.len() {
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
                    return (Some(s_num), Some(e_num));
                }
            }
        }
    }
    (None, None)
}

/// Format canonical `SxxEyy` episode code from DB coordinates or filename fallback.
pub fn format_episode_code(
    season: Option<i32>,
    episode: Option<i32>,
    fallback_path: &Path,
) -> Option<String> {
    let (fs, fe) = if season.is_none() || episode.is_none() {
        parse_season_episode_from_path(fallback_path)
    } else {
        (None, None)
    };
    match (season.or(fs), episode.or(fe)) {
        (Some(s), Some(e)) if s >= 0 && e >= 0 => Some(format!("S{s:02}E{e:02}")),
        _ => None,
    }
}

/// Consolidated Subtitle Manager (`ModuleId::MediaSubtitles`) delegating sidecar discovery,
/// embedded MKV/MP4 probing, profile evaluation, and job queueing to `monarr-postprocess`'s
/// canonical `subtitles`, `providers`, and `worker` modules.
///
/// Shares its OpenSubtitles API key handle (`Arc<RwLock<Option<String>>>`) with
/// [`crate::OpenSubtitlesV1Provider`] inside `SubtitlePostProcessHandler` so live secret and
/// config updates propagate immediately without restarting the worker.
#[derive(Clone)]
pub struct SubtitleModule {
    db: Database,
    languages: Arc<RwLock<Vec<String>>>,
    opensubtitles_api_key: Arc<RwLock<Option<String>>>,
    subtitles_cfg: Arc<RwLock<SubtitlesModuleConfig>>,
    events: Option<EventBus>,
    scan_cache: Arc<Mutex<Option<(Instant, SubtitleScanReport)>>>,
    wakeup_notify: Arc<RwLock<Option<Arc<Notify>>>>,
    mutation_lock_check: Option<MutationLockCheck>,
    sweep_startup_delay: Duration,
    sweep_interval_override: Option<Duration>,
}

/// Compatibility alias retained for call sites migrated from `monarr-arr::postops::bazarr`.
pub type BazarrEngine = SubtitleModule;

impl SubtitleModule {
    pub fn new(db: Database, languages: Vec<String>) -> Self {
        let langs = normalize_language_list(languages);
        Self {
            db,
            languages: Arc::new(RwLock::new(langs)),
            opensubtitles_api_key: Arc::new(RwLock::new(None)),
            subtitles_cfg: Arc::new(RwLock::new(SubtitlesModuleConfig::default())),
            events: None,
            scan_cache: Arc::new(Mutex::new(None)),
            wakeup_notify: Arc::new(RwLock::new(None)),
            mutation_lock_check: None,
            sweep_startup_delay: DEFAULT_SWEEP_STARTUP_DELAY,
            sweep_interval_override: None,
        }
    }

    pub fn with_events(mut self, events: EventBus) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_api_key(self, key: Option<String>) -> Self {
        let clean = clean_opt(key);
        if let Ok(mut guard) = self.opensubtitles_api_key.write() {
            *guard = clean;
        }
        self
    }

    pub fn with_subtitles_config(self, cfg: SubtitlesModuleConfig) -> Self {
        self.update_subtitles_config(cfg);
        self
    }

    pub fn update_subtitles_config(&self, cfg: SubtitlesModuleConfig) {
        let mut guard = self
            .subtitles_cfg
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = cfg;
    }

    pub fn with_wakeup_notify(self, notify: Arc<Notify>) -> Self {
        self.set_wakeup_notify(notify);
        self
    }

    pub fn with_mutation_lock_check(mut self, check: MutationLockCheck) -> Self {
        self.mutation_lock_check = Some(check);
        self
    }

    pub fn with_sweep_schedule(mut self, startup_delay: Duration, interval: Duration) -> Self {
        self.sweep_startup_delay = startup_delay;
        self.sweep_interval_override = Some(interval.max(Duration::from_millis(10)));
        self
    }

    pub fn set_wakeup_notify(&self, notify: Arc<Notify>) {
        if let Ok(mut guard) = self.wakeup_notify.write() {
            *guard = Some(notify);
        }
    }

    /// Return the shared live OpenSubtitles API key handle so worker providers observe
    /// `update_config` / secret rotations immediately.
    pub fn shared_opensubtitles_api_key(&self) -> Arc<RwLock<Option<String>>> {
        Arc::clone(&self.opensubtitles_api_key)
    }

    pub fn current_opensubtitles_api_key(&self) -> Option<String> {
        self.opensubtitles_api_key
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn update_config(&self, languages: Vec<String>, api_key: Option<String>) {
        if let Ok(mut guard) = self.languages.write() {
            *guard = normalize_language_list(languages);
        }
        if let Ok(mut guard) = self.opensubtitles_api_key.write() {
            *guard = clean_opt(api_key);
        }
        if let Ok(mut guard) = self.scan_cache.lock() {
            *guard = None;
        }
    }

    fn current_languages(&self) -> Vec<String> {
        self.languages
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    fn current_subtitles_cfg(&self) -> SubtitlesModuleConfig {
        self.subtitles_cfg
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    fn notify_wakeup(&self) {
        if let Ok(guard) = self.wakeup_notify.read() {
            if let Some(ref notify) = *guard {
                notify.notify_one();
            }
        }
    }

    fn is_mutations_locked(&self) -> bool {
        self.mutation_lock_check.as_ref().is_some_and(|chk| chk())
    }

    fn current_sweep_schedule(&self) -> (Duration, Duration) {
        let interval = self.sweep_interval_override.unwrap_or_else(|| {
            let mins = self.current_subtitles_cfg().scan_interval_minutes.max(1);
            Duration::from_secs(mins.saturating_mul(60))
        });
        (self.sweep_startup_delay, interval)
    }

    async fn has_vault_secret(&self, key: &str) -> bool {
        let k = key.to_string();
        self.db
            .with_conn(move |conn| {
                let exists: bool = conn
                    .query_row(
                        "SELECT 1 FROM secrets_vault WHERE key = ?1 LIMIT 1",
                        params![k],
                        |_| Ok(true),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .unwrap_or(false);
                Ok(exists)
            })
            .await
            .unwrap_or(false)
    }

    async fn has_enabled_provider(&self) -> bool {
        let cfg = self.current_subtitles_cfg();
        if !cfg.enabled {
            return false;
        }
        let Ok(states) = list_subtitle_provider_states(&self.db).await else {
            return false;
        };
        let has_os_key = self.current_opensubtitles_api_key().is_some()
            || self.has_vault_secret("media.opensubtitles_api_key").await;
        let has_subdl_key = self.has_vault_secret("media.subdl_api_key").await;

        for (pid, configured) in [
            ("opensubtitles", has_os_key),
            ("subdl", has_subdl_key),
            ("podnapisi", true),
            ("gestdown", true),
        ] {
            let state_row = states.iter().find(|s| s.provider.eq_ignore_ascii_case(pid));
            let cfg_row = cfg
                .providers
                .iter()
                .find(|p| p.id.eq_ignore_ascii_case(pid));
            let enabled = match (state_row, cfg_row) {
                (Some(st), _) => st.enabled,
                (None, Some(cp)) => cp.enabled,
                (None, None) => configured,
            };
            if enabled && configured {
                return true;
            }
        }
        states.iter().any(|s| {
            s.enabled
                && !matches!(
                    s.provider.to_ascii_lowercase().as_str(),
                    "opensubtitles" | "opensubtitles_v1" | "subdl" | "podnapisi" | "gestdown"
                )
        })
    }

    async fn run_periodic_sweep(&self) {
        if self.is_mutations_locked() {
            debug!("skipping periodic subtitle sweep: runtime mutations locked");
            return;
        }
        if !self.current_subtitles_cfg().live_enabled || !self.has_enabled_provider().await {
            debug!("skipping periodic subtitle sweep: live polling or providers disabled");
            return;
        }
        match self.scan_library_with_live_guard(false, true).await {
            Ok(rep) => {
                debug!(
                    scanned = rep.scanned_files,
                    missing = rep.missing_count,
                    upgrades = rep.upgrade_count,
                    queued = rep.queued_count,
                    "periodic subtitle library sweep complete"
                );
            }
            Err(err) => {
                warn!(error = %err, "periodic subtitle library sweep failed/skipped");
            }
        }
    }

    async fn should_process_kind(&self, catalog_item_id: &str, kind: MediaKind) -> bool {
        if matches!(kind, MediaKind::Tv | MediaKind::Movie) {
            return true;
        }
        if kind != MediaKind::ChannelFeed {
            return false;
        }
        get_item_subtitle_profile(&self.db, catalog_item_id)
            .await
            .ok()
            .flatten()
            .is_some_and(|b| !b.disabled && b.profile_id.is_some())
    }

    async fn resolve_scan_profile(
        &self,
        catalog_item_id: &str,
    ) -> Result<Option<SubtitleLanguageProfile>> {
        if let Some(binding) = get_item_subtitle_profile(&self.db, catalog_item_id).await? {
            if binding.disabled {
                return Ok(None);
            }
            if let Some(pid) = binding.profile_id {
                if let Some(prof) = get_subtitle_language_profile(&self.db, &pid).await? {
                    if !prof.items.is_empty() {
                        return Ok(Some(prof));
                    }
                }
            }
        }

        // A saved alternative only applies when assigned. The legacy runtime
        // languages take precedence solely over the untouched seed profile.
        let Some(default) =
            crate::providers::get_default_subtitle_language_profile(&self.db).await?
        else {
            return Ok(None);
        };
        if default.id != "default-en" || default.updated_at != default.created_at {
            return Ok(Some(default));
        }

        let now = Utc::now();
        let items = self
            .current_languages()
            .into_iter()
            .map(|lang| LanguageProfileItem {
                lang: normalize_lang_code(&lang),
                forced: false,
                hi: HearingImpairedPolicy::Exclude,
                audio_exclude: false,
            })
            .collect();
        Ok(Some(SubtitleLanguageProfile {
            id: "runtime-config".to_string(),
            name: "Runtime Config Languages".to_string(),
            items,
            cutoff_lang: None,
            only_forced: false,
            min_score_movie: 0,
            min_score_episode: 0,
            upgrade_enabled: false,
            upgrade_days_limit: 0,
            upgrade_min_delta: 0,
            auto_sync_enabled: false,
            must_contain: Vec::new(),
            must_not_contain: Vec::new(),
            is_default: false,
            created_at: now,
            updated_at: now,
        }))
    }

    /// Scan all video library files for missing subtitle languages and enqueue `bazarr:fetch:{mf}`
    /// post-processing jobs (planned when `dry_run = true`, queued when `dry_run = false`).
    pub async fn scan_library(&self, dry_run: bool) -> Result<SubtitleScanReport> {
        self.scan_library_with_live_guard(dry_run, false).await
    }

    /// A scan can outlive a replacement. Bind each search to the same owner,
    /// registered digest and file stamp. Publication verifies the bytes.
    async fn verify_scan_job(
        &self,
        file: &MediaFileEntry,
        spec: &EnqueuePostprocessJob,
        require_live_enabled: bool,
    ) -> Result<bool> {
        let Some(stamp) = spec.detail_json["file_revision"].as_str() else {
            return Ok(false);
        };
        let Some((active, digest)) = self.db.subtitle_search_candidate(&file.id).await? else {
            return Ok(false);
        };
        Ok(same_scan_target(file, &active)
            && spec.detail_json["media_fingerprint"]["sha256"] == digest
            && subtitle_file_revision(&active.path).as_deref() == Some(stamp)
            && !self.is_mutations_locked()
            && (!require_live_enabled || self.current_subtitles_cfg().live_enabled))
    }

    async fn scan_library_with_live_guard(
        &self,
        dry_run: bool,
        require_live_enabled: bool,
    ) -> Result<SubtitleScanReport> {
        let started = Instant::now();
        if dry_run {
            if let Ok(guard) = self.scan_cache.lock() {
                if let Some((cached_at, report)) = guard.as_ref() {
                    if cached_at.elapsed() < SCAN_CACHE_TTL {
                        return Ok(report.clone());
                    }
                }
            }
        }

        // An upgrade may have thousands of legacy files without any trusted
        // revisions. Skip that work before reading the catalog or probe cache.
        // Recheck the registered digest and current stamp before enqueueing.
        let media_revision_sha_map: HashMap<String, String> = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT media_file_id, lower(hex(sha256))
                         FROM media_file_revisions
                         WHERE sha256 IS NOT NULL",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut map = HashMap::new();
                for r in rows {
                    let (id, sha) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                    map.insert(id, sha);
                }
                Ok(map)
            })
            .await?;

        if media_revision_sha_map.is_empty() {
            if let Ok(mut cache) = self.scan_cache.lock() {
                *cache = None;
            }
            return Ok(SubtitleScanReport {
                duration_ms: started.elapsed().as_millis() as u64,
                ..Default::default()
            });
        }

        let files = self.db.list_media_files(None).await?;
        let catalog = self.db.list_catalog_items(None).await?;
        let explicit_profile_items: HashSet<String> = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT catalog_item_id FROM item_subtitle_profiles
                         WHERE disabled = 0 AND profile_id IS NOT NULL",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut set = HashSet::new();
                for r in rows {
                    set.insert(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(set)
            })
            .await
            .unwrap_or_default();

        let item_kinds: HashMap<String, MediaKind> = catalog
            .into_iter()
            .filter(|c| {
                matches!(c.kind, MediaKind::Tv | MediaKind::Movie)
                    || (c.kind == MediaKind::ChannelFeed && explicit_profile_items.contains(&c.id))
            })
            .map(|c| (c.id, c.kind))
            .collect();

        let video_files: Vec<_> = files
            .into_iter()
            .filter(|f| {
                item_kinds.contains_key(&f.catalog_item_id)
                    && media_revision_sha_map.contains_key(&f.id)
            })
            .collect();

        // Drift defers a search to a later sweep. Do not let a subtitle scan
        // refresh an inventory stamp by hashing the entire video.
        let ids: Vec<_> = video_files.iter().map(|mf| mf.id.clone()).collect();
        let indexed = self.db.monarr_revision_badges(&ids).await?;

        let held_media_files: HashSet<String> = if dry_run {
            HashSet::new()
        } else {
            self.db
                .with_conn(|conn| {
                    let mut stmt = conn
                        .prepare(
                            "SELECT json_extract(value_json, '$.media_file_id')
                             FROM kv_settings
                             WHERE key GLOB 'publication.subtitle.v1.*'
                               AND json_extract(value_json, '$.state') = 'held'
                               AND json_extract(value_json, '$.media_file_id') IS NOT NULL",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], |r| r.get::<_, String>(0))
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(rows.filter_map(std::result::Result::ok).collect())
                })
                .await
                .unwrap_or_default()
        };

        let now = Utc::now();
        let probe_started = Instant::now();
        let mut truncated_embedded_probes = false;
        let active_video_files: Vec<_> = video_files
            .into_iter()
            .filter(|mf| {
                indexed
                    .get(&mf.id)
                    .is_some_and(|active| same_scan_target(mf, active))
            })
            .collect();
        let sidecar_paths: Vec<PathBuf> = active_video_files
            .iter()
            .map(|mf| mf.path.clone())
            .collect();
        let sidecar_batches = tokio::task::spawn_blocking(move || {
            sidecar_paths
                .into_iter()
                .map(|p| discover_all_sidecars(&p))
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("sidecar discovery failed: {e}")))?;
        let mut profile_cache: HashMap<String, Option<SubtitleLanguageProfile>> = HashMap::new();
        let mut scanned = Vec::with_capacity(active_video_files.len());

        for (mf, sidecars) in active_video_files
            .into_iter()
            .zip(sidecar_batches.into_iter())
        {
            let mut present: Vec<SubtitleTrackState> = sidecars
                .iter()
                .map(|sc| sidecar_to_track_state(&mf.id, sc))
                .collect();

            let profile = if let Some(cached) = profile_cache.get(&mf.catalog_item_id) {
                cached.clone()
            } else {
                let resolved = self.resolve_scan_profile(&mf.catalog_item_id).await?;
                profile_cache.insert(mf.catalog_item_id.clone(), resolved.clone());
                resolved
            };
            let Some(profile) = profile else {
                scanned.push((mf, present, Vec::new(), Vec::new(), HashMap::new()));
                continue;
            };

            let db_tracks = list_subtitle_tracks_for_file(&self.db, &mf.id).await?;
            let merged_sidecars =
                merge_sidecar_rows(&mf.id, &mf.catalog_item_id, &sidecars, &db_tracks, now);
            let is_movie = item_kinds.get(&mf.catalog_item_id) == Some(&MediaKind::Movie);

            // Fast path: if existing sidecars already satisfy every slot in the profile, skip disk
            // embedded header probing completely.
            let pre_missing =
                evaluate_profile_for_file(&profile, &[], &[], &merged_sidecars, is_movie, now);
            let sidecars_cover_all = pre_missing.iter().all(|s| !s.needs_download);

            let mut deferred_probe = false;
            let (embedded_tracks, audio_langs) = if sidecars_cover_all {
                (Vec::new(), Vec::new())
            } else if let Ok((_, Some(cached))) =
                cached_embedded_tracks(&self.db, &mf.id, &mf.path).await
            {
                (cached.tracks, cached.audio_languages)
            } else {
                let over_budget =
                    probe_started.elapsed().as_millis() as u64 >= SCAN_EMBEDDED_BUDGET_MS;
                let skip_probe = over_budget
                    || held_media_files.contains(&mf.id)
                    || (!dry_run
                        && get_postprocess_job(&self.db, &format!("bazarr:fetch:{}", mf.id))
                            .await?
                            .is_some_and(|job| {
                                job.status.is_active()
                                    || (job.status == PostProcessJobStatus::RetryWait
                                        && job.detail_json["file_revision"].as_str()
                                            == subtitle_file_revision(&mf.path).as_deref())
                            }));
                if skip_probe {
                    truncated_embedded_probes |= over_budget;
                    deferred_probe = true;
                    (Vec::new(), Vec::new())
                } else {
                    probe_embedded_tracks_for_search(&self.db, &mf.id, &mf.path)
                        .await
                        .map(|p| (p.tracks, p.audio_languages))
                        .unwrap_or_default()
                }
            };

            for t in &embedded_tracks {
                present.push(SubtitleTrackState {
                    media_file_id: mf.id.clone(),
                    language: t
                        .language
                        .as_deref()
                        .map(normalize_lang_code)
                        .unwrap_or_else(|| "und".to_string()),
                    forced: t.forced,
                    hearing_impaired: t.hearing_impaired,
                    synced: true,
                    provider: Some("embedded".to_string()),
                    id: Some(format!("emb:{}", t.stream_index)),
                    path: None,
                    format: Some(t.codec.clone()),
                    score: None,
                    hash_matched: false,
                    sync_engine: Some("embedded".to_string()),
                    sync_offset_ms: None,
                    sync_error: None,
                });
            }

            let raw_slots: Vec<WantedLanguageSlot> = evaluate_profile_for_file(
                &profile,
                &audio_langs,
                &embedded_tracks,
                &merged_sidecars,
                is_movie,
                now,
            )
            .into_iter()
            .filter(|s| s.needs_download && (!s.is_upgrade || !deferred_probe))
            .collect();
            let missing_slots = dedupe_wanted_slots(raw_slots);
            let mut missing_languages = Vec::new();
            for slot in &missing_slots {
                if !slot.is_upgrade && !missing_languages.contains(&slot.lang) {
                    missing_languages.push(slot.lang.clone());
                }
            }
            let mut track_revisions = HashMap::new();
            for slot in missing_slots.iter().filter(|slot| slot.is_upgrade) {
                if let Some(track) = db_tracks
                    .iter()
                    .find(|track| slot.existing_track_id.as_ref() == Some(&track.id))
                {
                    if let Some(revision) = subtitle_file_revision(Path::new(&track.path)) {
                        track_revisions.insert(track.id.clone(), revision);
                    }
                }
            }
            scanned.push((
                mf,
                present,
                missing_languages,
                missing_slots,
                track_revisions,
            ));
        }

        let ep_coords_by_mf: HashMap<String, (Option<i32>, Option<i32>)> = if scanned
            .iter()
            .any(|(_, _, _, slots, _)| !slots.is_empty())
        {
            self.db
                .with_conn(|conn| {
                    let mut stmt = conn
                        .prepare(
                            "SELECT COALESCE(
                                        json_extract(domain_meta_json, '$.episode_file_id'),
                                        json_extract(domain_meta_json, '$.media_file_id')
                                    ),
                                    index_number,
                                    secondary_index
                             FROM catalog_nodes
                             WHERE node_kind = 'episode'
                               AND (json_extract(domain_meta_json, '$.episode_file_id') IS NOT NULL
                                    OR json_extract(domain_meta_json, '$.media_file_id') IS NOT NULL)",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<i64>>(1)?
                                    .and_then(|v| i32::try_from(v).ok()),
                                r.get::<_, Option<i64>>(2)?
                                    .and_then(|v| i32::try_from(v).ok()),
                            ))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut map = HashMap::new();
                    for row in rows.flatten() {
                        map.insert(row.0, (row.1, row.2));
                    }
                    Ok(map)
                })
                .await
                .unwrap_or_default()
        } else {
            HashMap::new()
        };

        let mut items = Vec::with_capacity(scanned.len());
        let mut missing_count = 0usize;
        let mut queued_count = 0usize;
        let mut enqueued_any = false;
        let mut upgrade_count = 0usize;
        let mut retry_gap_jobs: Vec<(DateTime<Utc>, EnqueuePostprocessJob, MediaFileEntry)> =
            Vec::new();
        let mut upgrade_jobs = Vec::new();
        let interval_hours = self.current_subtitles_cfg().upgrade_interval_hours.max(1);

        for (mf, present, missing_languages, slots, track_revisions) in scanned {
            let (upgrade_slots, missing_slots): (Vec<_>, Vec<_>) =
                slots.into_iter().partition(|s| s.is_upgrade);
            upgrade_count += usize::from(!upgrade_slots.is_empty());
            let (db_season, db_episode) =
                ep_coords_by_mf.get(&mf.id).copied().unwrap_or((None, None));
            let (fn_season, fn_episode) = if db_season.is_none() || db_episode.is_none() {
                parse_season_episode_from_path(&mf.path)
            } else {
                (None, None)
            };
            let season = db_season.or(fn_season);
            let episode = db_episode.or(fn_episode);
            let episode_code = format_episode_code(season, episode, &mf.path);
            let file_name = Some(basename_str(&mf.path));

            let file_revision = subtitle_file_revision(&mf.path);
            let media_sha256 = media_revision_sha_map.get(&mf.id).cloned();
            let media_fingerprint = json!({
                "dev": mf.dev,
                "ino": mf.ino,
                "size_bytes": mf.size_bytes,
                "sha256": media_sha256,
            });
            let fetch_job_id = format!("bazarr:fetch:{}", mf.id);

            let is_held = held_media_files.contains(&mf.id);
            if !missing_languages.is_empty() && (dry_run || !is_held) {
                missing_count += 1;
                if !require_live_enabled || self.current_subtitles_cfg().live_enabled {
                    let previous = get_postprocess_job(&self.db, &fetch_job_id).await?;
                    let (should_enqueue, force_requeue, retry_gap_ended) = if dry_run {
                        (previous.is_none(), false, None)
                    } else if file_revision.is_none() {
                        (false, false, None)
                    } else {
                        match previous.as_ref() {
                            None => (true, false, None),
                            Some(prev) if prev.status == PostProcessJobStatus::Planned => {
                                (true, false, None)
                            }
                            Some(prev) if prev.status.is_active() => (false, false, None),
                            Some(prev) if prev.status == PostProcessJobStatus::RetryWait => {
                                let same_rev = prev
                                    .detail_json
                                    .get("file_revision")
                                    .and_then(Value::as_str)
                                    == file_revision.as_deref();
                                if same_rev {
                                    (false, false, None)
                                } else {
                                    (true, true, None)
                                }
                            }
                            Some(prev) => {
                                let same_rev = prev
                                    .detail_json
                                    .get("file_revision")
                                    .and_then(Value::as_str)
                                    == file_revision.as_deref();
                                let same_slots = prev
                                    .detail_json
                                    .get("missing_slots")
                                    .is_some_and(|v| *v == json!(missing_slots));
                                let event_only_same_rev =
                                    prev.detail_json.get("missing_slots").is_none() && same_rev;
                                if same_rev && (same_slots || event_only_same_rev) {
                                    // Retry an unchanged gap or aged exhausted-retry failure at
                                    // most daily on an automated sweep, ordered oldest finished_at
                                    // first. Leave held, cancelled, permanent-fail and active jobs alone.
                                    let eligible_at = require_live_enabled
                                        .then(|| daily_gap_retry_eligible_at(prev, now))
                                        .flatten();
                                    (false, false, eligible_at)
                                } else {
                                    (true, true, None)
                                }
                            }
                        }
                    };
                    if should_enqueue || retry_gap_ended.is_some() {
                        let mut spec = EnqueuePostprocessJob::new(
                            fetch_job_id.clone(),
                            "subtitles",
                            PostProcessJobKind::SubtitleFetch,
                            dry_run,
                        );
                        spec.catalog_item_id = Some(mf.catalog_item_id.clone());
                        spec.media_file_id = Some(mf.id.clone());
                        spec.priority = 70;
                        spec.max_attempts = 5;
                        spec.inode_lock_checked = true;
                        spec.force_requeue = if retry_gap_ended.is_some() {
                            true
                        } else {
                            force_requeue
                        };
                        spec.detail_json = json!({
                            "file_revision": file_revision,
                            "media_fingerprint": media_fingerprint,
                            "missing_languages": missing_languages,
                            "missing_slots": missing_slots,
                            "upgrade_slots": upgrade_slots,
                            "season": season,
                            "episode": episode,
                            "episode_code": episode_code,
                            "file_name": file_name,
                        });
                        if let Some(ended) = retry_gap_ended {
                            retry_gap_jobs.push((ended, spec, mf.clone()));
                        } else if self
                            .verify_scan_job(&mf, &spec, require_live_enabled)
                            .await?
                        {
                            if let Ok(rec) =
                                enqueue_or_requeue_postprocess_job(&self.db, &spec).await
                            {
                                enqueued_any = true;
                                if !dry_run && rec.status == PostProcessJobStatus::Queued {
                                    queued_count += 1;
                                }
                            }
                        }
                    }
                }
            }
            // A missing-slot fetch already reevaluates the whole profile. Only
            // schedule separate lower-priority work for upgrade-only files.
            if !dry_run
                && !is_held
                && missing_slots.is_empty()
                && !track_revisions.is_empty()
                && (!require_live_enabled || self.current_subtitles_cfg().live_enabled)
            {
                let id = format!("bazarr:upgrade:{}", mf.id);
                let previous = get_postprocess_job(&self.db, &id).await?;
                if let Some(revision) = file_revision.clone() {
                    let recent_or_pending = previous.as_ref().is_some_and(|job| {
                        let same_rev = job.detail_json.get("file_revision").and_then(Value::as_str)
                            == Some(revision.as_str());
                        job.status != PostProcessJobStatus::Succeeded
                            || (same_rev
                                && ((now - job.updated_at).num_hours().max(0) as u64)
                                    < interval_hours)
                    });
                    if !recent_or_pending
                        && !get_postprocess_job(&self.db, &fetch_job_id)
                            .await?
                            .is_some_and(|job| {
                                job.status.is_active()
                                    || job.status == PostProcessJobStatus::RetryWait
                            })
                    {
                        let mut spec = EnqueuePostprocessJob::new(
                            id,
                            "subtitles",
                            PostProcessJobKind::SubtitleUpgradeSweep,
                            false,
                        );
                        spec.catalog_item_id = Some(mf.catalog_item_id.clone());
                        spec.media_file_id = Some(mf.id.clone());
                        spec.priority = 30;
                        spec.force_requeue = previous.is_some();
                        spec.detail_json = json!({
                            "upgrade_slots": upgrade_slots,
                            "file_revision": revision,
                            "media_fingerprint": media_fingerprint,
                            "track_revisions": track_revisions,
                            "season": season,
                            "episode": episode,
                            "episode_code": episode_code,
                            "file_name": file_name,
                        });
                        upgrade_jobs.push((previous.map(|p| p.updated_at), spec, mf.clone()));
                    }
                }
            }
            items.push(SubtitleFileStatus {
                media_file_id: mf.id,
                catalog_item_id: mf.catalog_item_id,
                path: mf.path.to_string_lossy().to_string(),
                file_name,
                episode_code,
                present,
                missing_languages,
                missing_slots,
                upgrade_slots,
            });
        }
        // Retry the stalest unchanged gaps / exhausted-retry failures first so large
        // libraries never starve older items behind recently imported files.
        retry_gap_jobs.sort_by_key(|(ended, _, _)| *ended);
        for (_, spec, file) in retry_gap_jobs {
            if queued_count >= MAX_DAILY_GAP_RETRY_JOBS_PER_SCAN
                || self.is_mutations_locked()
                || (require_live_enabled && !self.current_subtitles_cfg().live_enabled)
            {
                break;
            }
            if !self
                .verify_scan_job(&file, &spec, require_live_enabled)
                .await?
            {
                continue;
            }
            if let Ok(rec) = enqueue_or_requeue_postprocess_job(&self.db, &spec).await {
                enqueued_any = true;
                if !dry_run && rec.status == PostProcessJobStatus::Queued {
                    queued_count += 1;
                }
            }
        }
        // Serve never-attempted files first, then the oldest completed attempts.
        upgrade_jobs.sort_by_key(|(last, _, _)| *last);
        for (_, spec, file) in upgrade_jobs.into_iter().take(MAX_UPGRADE_JOBS_PER_SCAN) {
            if self.is_mutations_locked()
                || (require_live_enabled && !self.current_subtitles_cfg().live_enabled)
            {
                break;
            }
            if !self
                .verify_scan_job(&file, &spec, require_live_enabled)
                .await?
            {
                continue;
            }
            let rec = enqueue_or_requeue_postprocess_job(&self.db, &spec).await?;
            if rec.status == PostProcessJobStatus::Queued {
                enqueued_any = true;
                queued_count += 1;
            }
        }

        if enqueued_any
            && !dry_run
            && (!require_live_enabled || self.current_subtitles_cfg().live_enabled)
        {
            self.notify_wakeup();
        }

        let report = SubtitleScanReport {
            scanned_files: items.len(),
            missing_count,
            upgrade_count,
            queued_count,
            items,
            truncated_embedded_probes,
            duration_ms: started.elapsed().as_millis() as u64,
        };
        if let Ok(mut guard) = self.scan_cache.lock() {
            if dry_run {
                *guard = Some((Instant::now(), report.clone()));
            } else {
                *guard = None;
            }
        }
        Ok(report)
    }

    async fn enqueue_fetch_job_for_media_file(
        &self,
        catalog_item_id: &str,
        media_file_id: &str,
        season: Option<i32>,
        episode: Option<i32>,
    ) {
        let job_id = format!("bazarr:fetch:{media_file_id}");
        // Probed and imported events can refer to the same file. An active
        // job already owns the work, regardless of the event's source.
        let target = media_file_id.to_owned();
        let pending = self
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM postprocess_jobs
                               WHERE id = 'bazarr:fetch:' || ?1 AND status IN ('queued','running'))
                     OR EXISTS(SELECT 1 FROM kv_settings
                               WHERE key GLOB 'publication.subtitle.v1.*'
                                 AND json_extract(value_json,'$.state') = 'held'
                                 AND json_extract(value_json,'$.media_file_id') = ?1)",
                    params![target],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await;
        if self.is_mutations_locked() || !matches!(pending, Ok(false)) {
            return;
        }
        let cid = catalog_item_id.to_string();
        let mfid = media_file_id.to_string();

        let (eff_s, eff_e) = if season.is_some() && episode.is_some() {
            (season, episode)
        } else {
            self.db
                .with_conn(move |conn| {
                    let row = conn
                        .query_row(
                            "SELECT index_number, secondary_index
                             FROM catalog_nodes
                             WHERE catalog_item_id = ?1
                               AND node_kind = 'episode'
                               AND (json_extract(domain_meta_json, '$.episode_file_id') = ?2
                                    OR json_extract(domain_meta_json, '$.media_file_id') = ?2)
                             LIMIT 1",
                            params![cid, mfid],
                            |r| {
                                Ok((
                                    r.get::<_, Option<i64>>(0)?
                                        .and_then(|v| i32::try_from(v).ok()),
                                    r.get::<_, Option<i64>>(1)?
                                        .and_then(|v| i32::try_from(v).ok()),
                                ))
                            },
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(row.unwrap_or((None, None)))
                })
                .await
                .map(|(s_opt, e_opt)| (season.or(s_opt), episode.or(e_opt)))
                .unwrap_or((season, episode))
        };

        // An event can outlive its owner, including legacy path-only imports.
        // Wait for the next sweep if the registered revision no longer matches.
        let Ok(Some((mf, digest))) = self.db.subtitle_search_candidate(media_file_id).await else {
            return;
        };
        // Re-read after the identity check so a concurrent claim or cooldown wins.
        let Ok(previous) = get_postprocess_job(&self.db, &job_id).await else {
            return;
        };
        if mf.catalog_item_id != catalog_item_id
            || self.is_mutations_locked()
            || previous.as_ref().is_some_and(|job| job.status.is_active())
        {
            return;
        }
        let Some(file_revision) = subtitle_file_revision(&mf.path) else {
            return;
        };
        let media_fingerprint = json!({
            "dev": mf.dev,
            "ino": mf.ino,
            "size_bytes": mf.size_bytes,
            "sha256": digest,
        });
        let dry_run = !self.current_subtitles_cfg().live_enabled;
        let mut force_requeue = false;
        if let Some(ref prev) = previous {
            let same_rev = prev
                .detail_json
                .get("file_revision")
                .and_then(Value::as_str)
                == Some(file_revision.as_str());
            if prev.status == PostProcessJobStatus::Planned && !dry_run {
                // Promote planned job to queued while updating revision metadata.
            } else if same_rev
                && matches!(
                    prev.status,
                    PostProcessJobStatus::RetryWait
                        | PostProcessJobStatus::Succeeded
                        | PostProcessJobStatus::Blocked
                )
            {
                return;
            } else if !same_rev && !dry_run {
                force_requeue = true;
            }
        }

        let mut spec = EnqueuePostprocessJob::new(
            job_id,
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            dry_run,
        );
        spec.catalog_item_id = Some(catalog_item_id.to_string());
        spec.media_file_id = Some(media_file_id.to_string());
        spec.priority = 70;
        spec.max_attempts = 5;
        spec.inode_lock_checked = true;
        spec.force_requeue = force_requeue;
        spec.detail_json = json!({
            "season": eff_s,
            "episode": eff_e,
            "file_revision": file_revision,
            "media_fingerprint": media_fingerprint,
        });

        match enqueue_or_requeue_postprocess_job(&self.db, &spec).await {
            Ok(rec) => {
                if !dry_run && rec.status == PostProcessJobStatus::Queued {
                    self.notify_wakeup();
                }
            }
            Err(err) => {
                warn!(
                    media_file_id = %media_file_id,
                    error = %err,
                    "failed to enqueue subtitle fetch postprocess job"
                );
            }
        }
    }
}

async fn recv_bus_event(
    rx: &mut Option<tokio::sync::broadcast::Receiver<MonarrEvent>>,
) -> Option<std::result::Result<MonarrEvent, tokio::sync::broadcast::error::RecvError>> {
    match rx {
        Some(r) => Some(r.recv().await),
        None => std::future::pending().await,
    }
}

#[async_trait]
impl Module for SubtitleModule {
    fn id(&self) -> ModuleId {
        ModuleId::MediaSubtitles
    }

    fn display_name(&self) -> &'static str {
        "Subtitle Manager (Bazarr)"
    }

    fn description(&self) -> &'static str {
        "Sidecar + MKV/MP4 embedded subtitle inspector, multi-provider search, scoring, and sync"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let mut rx = self.events.as_ref().map(|bus| bus.subscribe());
        let (startup_delay, _) = self.current_sweep_schedule();
        let next_sweep = tokio::time::sleep(startup_delay);
        tokio::pin!(next_sweep);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = &mut next_sweep => {
                    self.run_periodic_sweep().await;
                    let (_, interval) = self.current_sweep_schedule();
                    next_sweep.as_mut().reset(tokio::time::Instant::now() + interval);
                }
                recv = recv_bus_event(&mut rx) => {
                    let Some(recv) = recv else { continue; };
                    match recv {
                        Ok(MonarrEvent::MediaProbed { catalog_item_id, media_file_id, kind, .. }) => {
                            if self.should_process_kind(&catalog_item_id, kind).await {
                                self.enqueue_fetch_job_for_media_file(
                                    &catalog_item_id,
                                    &media_file_id,
                                    None,
                                    None,
                                )
                                .await;
                            }
                        }
                        Ok(MonarrEvent::FileImported {
                            catalog_item_id,
                            kind,
                            dest_path,
                            media_file_id,
                            season,
                            episode,
                            ..
                        }) => {
                            if !self.should_process_kind(&catalog_item_id, kind).await {
                                continue;
                            }
                            let resolved_mf_id = if let Some(mf) = media_file_id {
                                Some(mf)
                            } else {
                                let p_str = dest_path.to_string_lossy().to_string();
                                self.db
                                    .with_conn(move |conn| {
                                        conn.query_row(
                                            "SELECT mf.id
                                             FROM media_files mf
                                             JOIN catalog_items c ON c.id = mf.catalog_item_id
                                             WHERE mf.path = ?1
                                               AND mf.superseded = 0
                                               AND NOT monarr_restricted_kind(c.kind)
                                             LIMIT 1",
                                            params![p_str],
                                            |r| r.get::<_, String>(0),
                                        )
                                        .optional()
                                        .map_err(|e| MonarrError::Database(e.to_string()))
                                    })
                                    .await
                                    .ok()
                                    .flatten()
                            };
                            if let Some(mf_id) = resolved_mf_id {
                                self.enqueue_fetch_job_for_media_file(
                                    &catalog_item_id,
                                    &mf_id,
                                    season,
                                    episode,
                                )
                                .await;
                            }
                        }
                        Ok(MonarrEvent::FileRenamed {
                            catalog_item_id,
                            media_file_id,
                            old_path,
                            new_path,
                            ..
                        }) => {
                            let old_p = PathBuf::from(&old_path);
                            let new_p = PathBuf::from(&new_path);
                            let old_stem = old_p
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("")
                                .to_string();
                            let new_stem = new_p
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("")
                                .to_string();
                            let new_parent = new_p
                                .parent()
                                .map(Path::to_path_buf)
                                .unwrap_or_default();
                            if !old_stem.is_empty() && !new_stem.is_empty() {
                                let now_s = fmt_utc(Utc::now());
                                if let Err(err) = self
                                    .db
                                    .with_conn(move |conn| {
                                        let tx = conn
                                            .transaction_with_behavior(
                                                monarr_db::rusqlite::TransactionBehavior::Immediate,
                                            )
                                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                                        let rows: Vec<(String, String, String, i64, i64)> = {
                                            let mut stmt = tx
                                                .prepare(
                                                    "SELECT id, path, language, forced, hearing_impaired
                                                     FROM subtitle_tracks WHERE media_file_id = ?1",
                                                )
                                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                                            let mapped = stmt
                                                .query_map(params![media_file_id], |r| {
                                                    Ok((
                                                        r.get(0)?,
                                                        r.get(1)?,
                                                        r.get(2)?,
                                                        r.get(3)?,
                                                        r.get(4)?,
                                                    ))
                                                })
                                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                                            mapped
                                                .collect::<std::result::Result<Vec<_>, _>>()
                                                .map_err(|e| MonarrError::Database(e.to_string()))?
                                        };
                                        for (tid, tpath, lang, forced, hi) in rows {
                                            let fname = Path::new(&tpath)
                                                .file_name()
                                                .and_then(|n| n.to_str())
                                                .unwrap_or("");
                                            if let Some(suffix) = fname.strip_prefix(&old_stem) {
                                                let updated_path = new_parent
                                                    .join(format!("{new_stem}{suffix}"))
                                                    .to_string_lossy()
                                                    .to_string();
                                                tx.execute(
                                                    "UPDATE subtitle_tracks SET path = ?2, updated_at = ?3 WHERE id = ?1",
                                                    params![tid, updated_path, now_s],
                                                )
                                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                                                tx.execute(
                                                    "INSERT INTO subtitle_history (
                                                        id, catalog_item_id, media_file_id, action, language,
                                                        forced, hearing_impaired, detail_json, created_at
                                                     ) VALUES (?1, ?2, ?3, 'renamed', ?4, ?5, ?6, ?7, ?8)",
                                                    params![
                                                        Uuid::new_v4().to_string(),
                                                        catalog_item_id,
                                                        media_file_id,
                                                        lang,
                                                        forced,
                                                        hi,
                                                        json!({ "old_path": tpath, "new_path": updated_path }).to_string(),
                                                        now_s
                                                    ],
                                                )
                                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                                            }
                                        }
                                        tx.commit()
                                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                                        Ok(())
                                    })
                                    .await
                                {
                                    warn!(error = %err, "failed to record subtitle rename in database");
                                }
                            }
                        }
                        Ok(MonarrEvent::MediaFileDeleted {
                            catalog_item_id,
                            media_file_id,
                            old_path,
                            replaced_by_upgrade,
                            ..
                        }) => {
                            let now_s = fmt_utc(Utc::now());
                            let _ = self
                                .db
                                .with_conn(move |conn| {
                                    let deleted = conn
                                        .execute(
                                            "DELETE FROM subtitle_tracks WHERE media_file_id = ?1",
                                            params![media_file_id],
                                        )
                                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                                    if deleted > 0 {
                                        let _ = conn.execute(
                                            "INSERT INTO subtitle_history (
                                                id, catalog_item_id, media_file_id, action, language,
                                                forced, hearing_impaired, detail_json, created_at
                                             ) VALUES (?1, ?2, NULL, 'deleted', 'und', 0, 0, ?3, ?4)",
                                            params![
                                                Uuid::new_v4().to_string(),
                                                catalog_item_id,
                                                json!({
                                                    "old_path": old_path,
                                                    "replaced_by_upgrade": replaced_by_upgrade,
                                                    "tracks_removed": deleted
                                                })
                                                .to_string(),
                                                now_s
                                            ],
                                        );
                                    }
                                    Ok(())
                                })
                                .await;
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        debug!("subtitle module stopped");
        Ok(())
    }
}

fn normalize_language_list(languages: Vec<String>) -> Vec<String> {
    if languages.is_empty() {
        vec!["en".to_string()]
    } else {
        languages
    }
}

fn clean_opt(v: Option<String>) -> Option<String> {
    v.filter(|s| !s.trim().is_empty())
}

fn sidecar_to_track_state(media_file_id: &str, sc: &ParsedSidecarMetadata) -> SubtitleTrackState {
    SubtitleTrackState {
        media_file_id: media_file_id.to_string(),
        language: sc
            .language
            .as_deref()
            .map(normalize_lang_code)
            .unwrap_or_else(|| "und".to_string()),
        forced: sc.forced,
        hearing_impaired: sc.hearing_impaired,
        synced: false,
        provider: Some("sidecar".to_string()),
        id: None,
        path: Some(sc.path.clone()),
        format: Some(sc.format.as_str().to_string()),
        score: None,
        hash_matched: false,
        sync_engine: Some("none".to_string()),
        sync_offset_ms: None,
        sync_error: None,
    }
}

pub fn merge_sidecar_rows(
    media_file_id: &str,
    catalog_item_id: &str,
    disk_sidecars: &[ParsedSidecarMetadata],
    db_tracks: &[SubtitleTrackRow],
    now: DateTime<Utc>,
) -> Vec<SubtitleTrackRow> {
    let mut merged = db_tracks.to_vec();
    let known_paths: HashSet<String> = merged.iter().map(|t| t.path.clone()).collect();
    for (idx, sc) in disk_sidecars.iter().enumerate() {
        let p_str = sc.path.to_string_lossy().to_string();
        if known_paths.contains(&p_str) {
            continue;
        }
        merged.push(SubtitleTrackRow {
            id: format!("disk:{media_file_id}:{idx}"),
            media_file_id: media_file_id.to_string(),
            catalog_item_id: catalog_item_id.to_string(),
            path: p_str,
            language: sc
                .language
                .as_deref()
                .map(normalize_lang_code)
                .unwrap_or_else(|| "und".to_string()),
            format: sc.format.as_str().to_string(),
            forced: sc.forced,
            hearing_impaired: sc.hearing_impaired,
            provider: Some("disk".to_string()),
            provider_sub_id: None,
            release_name: None,
            score: None,
            hash_matched: false,
            synced: false,
            sync_engine: "none".to_string(),
            sync_offset_ms: None,
            sync_error: None,
            size_bytes: 0,
            sha256: None,
            created_at: now,
            updated_at: now,
        });
    }
    merged
}

#[cfg(test)]
pub(crate) fn deny_individual_checks(db: &Database) {
    // The static capture helper shares a registry across test runtimes. Deny
    // individual verifications only on this Tokio test's current thread.
    struct DenyIndividualChecks(std::thread::ThreadId);
    #[async_trait]
    impl monarr_core::ByteVerificationAdmission for DenyIndividualChecks {
        async fn acquire_byte_verify(
            &self,
            interactive: bool,
        ) -> Result<monarr_core::ByteVerifyPermit> {
            if interactive && std::thread::current().id() == self.0 {
                return Err(MonarrError::RateLimited {
                    retry_after_ms: 100,
                });
            }
            Ok(Box::new(()))
        }
    }

    db.set_byte_verification_admission(Arc::new(DenyIndividualChecks(std::thread::current().id())));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::OpenSubtitlesV1Provider;
    use crate::subtitles::probe_container_embedded_subtitles;
    use monarr_core::{mediainfo_fingerprint, CatalogItem, MediaInfoSummary, MediaSubtitleTrack};
    use monarr_db::MediaFileEntry;
    use monarr_kernel::HttpClientPool;
    use tempfile::tempdir;

    async fn cached_movie(db: &Database, root: &Path) -> Result<MediaFileEntry> {
        let path = root.join("Cached.mkv");
        // EBML header plus a subtitle TrackEntry with language "eng".
        std::fs::write(
            &path,
            b"\x1a\x45\xdf\xa3\x80\xae\x8a\x83\x81\x11\x22\xb5\x9c\x83eng",
        )?;
        let now = Utc::now();
        let item = CatalogItem {
            id: "cached".into(),
            kind: MediaKind::Movie,
            title: "Cached".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root.to_owned(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let file = MediaFileEntry::discovered("cached", path.clone(), &std::fs::metadata(&path)?);
        db.register_discovered_media(&[item], vec![file.clone()])
            .await?;
        db.save_verified_mediainfo(
            &file.id,
            &MediaInfoSummary {
                subtitle_tracks: vec![MediaSubtitleTrack {
                    stream_index: 2,
                    codec: "subrip".into(),
                    language: Some("en".into()),
                    title: None,
                    default: true,
                    forced: false,
                    hearing_impaired: false,
                }],
                ..Default::default()
            },
            &crate::subtitles::file_mediainfo_fingerprint(&path).unwrap(),
        )
        .await?;
        Ok(file)
    }

    #[tokio::test]
    async fn item_track_listing_uses_passive_evidence_and_ignores_drift() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let file = cached_movie(&db, dir.path()).await?;
        let path = dir.path().join("Cached.es.srt");
        std::fs::write(&path, b"subtitles")?;
        let id = file.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO subtitle_tracks (id, media_file_id, catalog_item_id, path, language,
                     format, hearing_impaired, created_at, updated_at)
                 VALUES ('valid',?1,'cached',?2,'es','srt',0,'now','now')",
                params![id, path.to_string_lossy()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;
        deny_individual_checks(&db);
        let listing = list_item_tracks(&db, &file.catalog_item_id).await?;
        assert_eq!(listing.len(), 1);
        let probe = listing[0].probe.as_ref().unwrap();
        assert_eq!(probe.tracks[0].language.as_deref(), Some("en"));
        assert_eq!(listing[0].sidecars[0].language.as_deref(), Some("es"));
        assert_eq!(listing[0].tracks[0].id, "valid");
        assert!(db.verified_media_file(&file.id).await.is_err());

        std::fs::write(&file.path, b"changed movie now")?;
        let listing = list_item_tracks(&db, &file.catalog_item_id).await?;
        assert!(listing[0].probe.is_none());
        assert_eq!(listing[0].sidecars.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn import_event_checks_owner_and_holds_without_rehashing() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let file = cached_movie(&db, dir.path()).await?;
        let module = SubtitleModule::new(db.clone(), vec!["es".into()]).with_subtitles_config(
            SubtitlesModuleConfig {
                live_enabled: true,
                ..Default::default()
            },
        );
        let job_id = format!("bazarr:fetch:{}", file.id);
        module
            .enqueue_fetch_job_for_media_file("old-owner", &file.id, None, None)
            .await;
        assert!(get_postprocess_job(&db, &job_id).await?.is_none());

        let hold = "publication.subtitle.v1.test";
        db.set_kv(hold, &json!({"media_file_id":file.id, "state":"held"}))
            .await?;
        module
            .enqueue_fetch_job_for_media_file(&file.catalog_item_id, &file.id, None, None)
            .await;
        assert!(get_postprocess_job(&db, &job_id).await?.is_none());

        db.set_kv(hold, &json!({"media_file_id":file.id, "state":"done"}))
            .await?;
        let expected = db.capture_file_revision(&file).await?.sha256();
        deny_individual_checks(&db);
        assert!(db.verified_media_file(&file.id).await.is_err());
        module
            .enqueue_fetch_job_for_media_file(&file.catalog_item_id, &file.id, None, None)
            .await;
        let job = get_postprocess_job(&db, &job_id).await?.unwrap();
        assert_eq!(job.status, PostProcessJobStatus::Queued);
        assert_eq!(job.detail_json["media_fingerprint"]["sha256"], expected);
        Ok(())
    }

    #[tokio::test]
    async fn scan_library_plans_and_queues_from_current_metadata_without_rehashing() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let file = cached_movie(&db, dir.path()).await?;
        deny_individual_checks(&db);

        let module = SubtitleModule::new(db.clone(), vec!["en".into()]);
        let covered = module.scan_library(false).await?;
        assert_eq!(covered.scanned_files, 1);
        assert_eq!(covered.missing_count, 0);
        assert_eq!(
            covered.items[0].present[0].provider.as_deref(),
            Some("embedded")
        );
        module.update_config(vec!["es".into()], None);
        let id = format!("bazarr:fetch:{}", file.id);
        for (dry_run, expected) in [
            (true, PostProcessJobStatus::Planned),
            (false, PostProcessJobStatus::Queued),
        ] {
            let scan = module.scan_library(dry_run).await?;
            assert_eq!(scan.missing_count, 1);
            assert_eq!(
                get_postprocess_job(&db, &id).await?.unwrap().status,
                expected
            );
        }
        std::fs::write(&file.path, b"changed movie now")?;
        assert_eq!(module.scan_library(false).await?.scanned_files, 0);
        assert!(db
            .list_media_files(None)
            .await?
            .iter()
            .any(|f| f.id == file.id));
        Ok(())
    }

    #[tokio::test]
    async fn subtitle_search_probe_reads_headers_without_writing_mediainfo() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let file = cached_movie(&db, dir.path()).await?;
        deny_individual_checks(&db);
        let cached = probe_embedded_tracks_for_search(&db, &file.id, &file.path).await?;
        assert!(cached.cache_hit);
        assert_eq!(cached.tracks[0].language.as_deref(), Some("en"));

        db.with_conn(|conn| {
            conn.execute("DELETE FROM media_file_details", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;
        let probe = probe_embedded_tracks_for_search(&db, &file.id, &file.path).await?;
        assert!(!probe.cache_hit);
        assert_eq!(probe.tracks[0].language.as_deref(), Some("en"));
        assert!(db.get_media_file_details(&file.id).await?.is_none());
        assert!(
            crate::subtitles::probe_embedded_tracks_cached(&db, &file.id, &file.path)
                .await
                .is_err()
        );

        std::fs::write(&file.path, b"changed movie now")?;
        assert!(probe_embedded_tracks_for_search(&db, &file.id, &file.path)
            .await
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn scan_library_caches_dry_run_and_skips_embedded_probe_when_sidecars_cover_langs() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("subtitles_scan.db")).unwrap();

        let mkv_path = dir.path().join("Show.S01E01.mkv");
        std::fs::write(&mkv_path, [0x1A, 0x45, 0xDF, 0xA3, 0x00, 0x00, 0x00, 0x00]).unwrap();
        std::fs::write(
            dir.path().join("Show.S01E01.en.srt"),
            b"1\n00:00:01,000 --> 00:00:02,000\nHi\n",
        )
        .unwrap();

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "tv-1".into(),
            kind: MediaKind::Tv,
            title: "Show".into(),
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
        db.insert_media_file(&MediaFileEntry {
            id: "mf-1".into(),
            quality_label: "WEB-1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "tv-1",
                mkv_path.clone(),
                &std::fs::metadata(&mkv_path).unwrap(),
            )
        })
        .await
        .unwrap();

        // A saved non-default profile must not replace either the default
        // English seed or this installation's configured languages.
        let alternative = SubtitleLanguageProfile {
            id: "alt".into(),
            name: "Japanese".into(),
            is_default: false,
            items: vec![LanguageProfileItem {
                lang: "ja".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        crate::providers::upsert_subtitle_language_profile(&db, &alternative)
            .await
            .unwrap();
        let module = SubtitleModule::new(db.clone(), vec!["en".into()]);
        let rep1 = module.scan_library(true).await.unwrap();
        assert_eq!(rep1.scanned_files, 1);
        assert_eq!(rep1.missing_count, 0);
        assert!(!rep1.truncated_embedded_probes);

        // Remove sidecar, update languages to ["en", "es"]; scan_cache invalidated and missing reported.
        let _ = std::fs::remove_file(dir.path().join("Show.S01E01.en.srt"));
        module.update_config(vec!["en".into(), "es".into()], None);
        let rep2 = module.scan_library(true).await.unwrap();
        assert_eq!(rep2.missing_count, 1);
        assert_eq!(
            rep2.items[0].missing_languages,
            vec!["en".to_string(), "es".to_string()]
        );

        crate::providers::set_item_subtitle_profile(&db, "tv-1", Some("alt"), false)
            .await
            .unwrap();
        assert_eq!(
            module
                .resolve_scan_profile("tv-1")
                .await
                .unwrap()
                .unwrap()
                .items[0]
                .lang,
            "ja"
        );
        // A legacy mapping without independent evidence must not enqueue a
        // download even if a cached preview reported missing subtitles.
        db.with_conn(|conn| {
            conn.execute("DELETE FROM media_file_revisions", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let rep3 = module.scan_library(true).await.unwrap();
        assert_eq!(rep3.scanned_files, 1);

        // Non-dry-run bypasses and clears scan_cache.
        let rep4 = module.scan_library(false).await.unwrap();
        assert_eq!(rep4.scanned_files, 0);
        assert_eq!(rep4.queued_count, 0);
        assert_eq!(module.scan_library(true).await.unwrap().scanned_files, 0);
    }

    #[tokio::test]
    async fn scan_library_consumes_0020_mediainfo_cache_and_skips_channel_feed() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("subtitles_0020.db")).unwrap();
        let now = Utc::now();

        let movie_path = dir.path().join("Movie.2025.mkv");
        std::fs::write(&movie_path, b"not-an-mkv-no-embedded-on-disk").unwrap();
        let meta = std::fs::metadata(&movie_path).unwrap();
        let fp = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                mediainfo_fingerprint(meta.dev(), meta.ino(), meta.len(), mtime)
            }
            #[cfg(not(unix))]
            {
                mediainfo_fingerprint(0, 0, meta.len(), 0)
            }
        };

        db.upsert_catalog_item(&CatalogItem {
            id: "mov-1".into(),
            kind: MediaKind::Movie,
            title: "Movie".into(),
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
            id: "mf-mov".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "mov-1",
                movie_path.clone(),
                &std::fs::metadata(&movie_path).unwrap(),
            )
        })
        .await
        .unwrap();

        // ChannelFeed must be skipped unless explicitly bound in item_subtitle_profiles.
        let feed_path = dir.path().join("YT.mp4");
        std::fs::write(&feed_path, b"yt-bytes").unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "feed-1".into(),
            kind: MediaKind::ChannelFeed,
            title: "YT Video".into(),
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
            id: "mf-feed".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "feed-1",
                feed_path.clone(),
                &std::fs::metadata(&feed_path).unwrap(),
            )
        })
        .await
        .unwrap();

        // Populate 0020 media_file_details with an embedded English track.
        let summary = MediaInfoSummary {
            probe_source: "ffprobe".into(),
            subtitle_languages: vec!["en".into()],
            subtitle_tracks: vec![MediaSubtitleTrack {
                stream_index: 2,
                codec: "subrip".into(),
                language: Some("en".into()),
                title: None,
                default: true,
                forced: false,
                hearing_impaired: false,
            }],
            ..Default::default()
        };
        let summary_json = serde_json::to_string(&summary).unwrap();
        let now_s = fmt_utc(now);
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO media_file_details (
                    media_file_id, node_ids_json, quality_json, custom_formats_json,
                    languages_json, mediainfo_json, mediainfo_probed_at, mediainfo_fingerprint, updated_at
                 ) VALUES ('mf-mov', '[]', '{}', '[]', '[]', ?1, ?2, ?3, ?2)",
                params![summary_json, now_s, fp],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        let module = SubtitleModule::new(db.clone(), vec!["en".into()]);
        let rep = module.scan_library(true).await.unwrap();
        assert_eq!(rep.scanned_files, 1); // ChannelFeed skipped
        assert_eq!(rep.missing_count, 0); // Satisfied from 0020 cache without probing disk
    }

    #[tokio::test]
    async fn shared_opensubtitles_api_key_propagates_live_to_provider() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("shared_key.db")).unwrap();
        let module = SubtitleModule::new(db.clone(), vec!["en".into()])
            .with_api_key(Some("initial-key-1".into()));

        let provider = OpenSubtitlesV1Provider::new(db, HttpClientPool::default())
            .with_shared_api_key(module.shared_opensubtitles_api_key());

        assert_eq!(provider.current_api_key().as_deref(), Some("initial-key-1"));

        module.update_config(vec!["en".into(), "fr".into()], Some("rotated-key-2".into()));
        assert_eq!(provider.current_api_key().as_deref(), Some("rotated-key-2"));

        module.update_config(vec!["en".into()], None);
        assert_eq!(provider.current_api_key(), None);
    }

    #[tokio::test]
    async fn module_event_loop_enqueues_fetch_job_and_wakes_worker() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("events.db")).unwrap();
        let now = Utc::now();
        let movie_path = dir.path().join("Movie.9.mkv");
        std::fs::write(&movie_path, b"movie-bytes").unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "mov-9".into(),
            kind: MediaKind::Movie,
            title: "Movie 9".into(),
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
            id: "mf-9".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "mov-9",
                movie_path.clone(),
                &std::fs::metadata(&movie_path).unwrap(),
            )
        })
        .await
        .unwrap();
        let events = EventBus::default();
        let notify = Arc::new(Notify::new());
        let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let notify_wait = Arc::clone(&notify);
        let woken_flag = Arc::clone(&woken);
        let waiter = tokio::spawn(async move {
            notify_wait.notified().await;
            woken_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        let cfg = SubtitlesModuleConfig {
            live_enabled: true,
            ..Default::default()
        };
        let module = SubtitleModule::new(db.clone(), vec!["en".into()])
            .with_events(events.clone())
            .with_subtitles_config(cfg)
            .with_wakeup_notify(notify);

        let cancel = CancellationToken::new();
        let run_cancel = cancel.child_token();
        let mod_run = module.clone();
        let handle = tokio::spawn(async move { mod_run.run(run_cancel).await });
        tokio::time::sleep(Duration::from_millis(20)).await;

        events.publish(MonarrEvent::MediaProbed {
            catalog_item_id: "mov-9".into(),
            media_file_id: "mf-9".into(),
            kind: MediaKind::Movie,
            at: Utc::now(),
        });

        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("worker wakeup notified")
            .unwrap();
        assert!(woken.load(std::sync::atomic::Ordering::SeqCst));

        let job = get_postprocess_job(&db, "bazarr:fetch:mf-9")
            .await
            .unwrap()
            .expect("postprocess job enqueued");
        assert_eq!(job.module_id, "subtitles");
        assert_eq!(job.status.as_str(), "queued");

        cancel.cancel();
        handle.await.unwrap().unwrap();
    }

    #[test]
    fn sidecar_discovery_and_embedded_mkv_mp4_probe_smoke() {
        let dir = tempdir().unwrap();
        let mv_path = dir.path().join("Movie.mkv");
        std::fs::write(&mv_path, b"not-mkv").unwrap();
        std::fs::write(
            dir.path().join("Movie.srt"),
            b"1\n00:00:01,000 --> 00:00:02,000\nhi",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Movie.forced.en.srt"),
            b"1\n00:00:01,000 --> 00:00:02,000\nhi",
        )
        .unwrap();

        let sidecars = discover_all_sidecars(&mv_path);
        assert!(sidecars.iter().any(|s| s.language.is_none()));
        assert!(sidecars
            .iter()
            .any(|s| s.language.as_deref() == Some("en") && s.forced));
        assert!(!sidecars
            .iter()
            .any(|s| s.language.as_deref() == Some("srt")));

        // MKV embedded subtitle probe: EBML header + TrackEntry (TrackType=0x11, Language="eng").
        let mkv_path = dir.path().join("sample.mkv");
        let mut track_payload = Vec::new();
        track_payload.extend_from_slice(&[0x83, 0x81, 0x11]);
        track_payload.extend_from_slice(&[0x22, 0xB5, 0x9C, 0x83]);
        track_payload.extend_from_slice(b"eng");
        let mut mkv_bytes = vec![0x1A, 0x45, 0xDF, 0xA3, 0x80];
        mkv_bytes.push(0xAE);
        mkv_bytes.push(0x80 | (track_payload.len() as u8));
        mkv_bytes.extend_from_slice(&track_payload);
        std::fs::write(&mkv_path, &mkv_bytes).unwrap();
        let mkv_tracks = probe_container_embedded_subtitles(&mkv_path);
        assert_eq!(mkv_tracks.len(), 1);
        assert_eq!(mkv_tracks[0].language.as_deref(), Some("en"));
    }

    #[test]
    fn dedupe_wanted_slots_preserves_forced_hi_variants_and_collapses_dupes() {
        let slot = |lang: &str, forced: bool, hi: HearingImpairedPolicy, is_upgrade: bool| {
            WantedLanguageSlot {
                lang: lang.to_string(),
                forced,
                hi,
                needs_download: true,
                is_upgrade,
                existing_track_id: None,
                existing_score: None,
                existing_hash_matched: false,
            }
        };
        let deduped = dedupe_wanted_slots(vec![
            slot("eng", false, HearingImpairedPolicy::Exclude, true),
            slot("en", false, HearingImpairedPolicy::Exclude, false),
            slot("en", false, HearingImpairedPolicy::Only, false),
            slot("es", true, HearingImpairedPolicy::Exclude, false),
            slot("spa", true, HearingImpairedPolicy::Exclude, false),
        ]);
        assert_eq!(deduped.len(), 3);
        assert_eq!(deduped[0].lang, "en");
        assert!(!deduped[0].is_upgrade);
        assert_eq!(deduped[1].hi, HearingImpairedPolicy::Only);
        assert_eq!(deduped[2].lang, "es");
        assert!(deduped[2].forced);
    }

    #[tokio::test]
    async fn scan_library_resolves_episode_code_from_catalog_nodes_and_dedupes_slots() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("subtitles_epcode.db")).unwrap();
        let now = Utc::now();
        let mkv_path = dir.path().join("1883.S01E03.River.mkv");
        std::fs::write(&mkv_path, b"not-mkv").unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "tv-1883".into(),
            kind: MediaKind::Tv,
            title: "1883".into(),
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
            id: "mf-ep3".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "tv-1883",
                mkv_path.clone(),
                &std::fs::metadata(&mkv_path).unwrap(),
            )
        })
        .await
        .unwrap();
        let now_s = fmt_utc(now);
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_nodes (
                    id, catalog_item_id, node_kind, index_number, secondary_index,
                    title, monitored, status, domain_meta_json, created_at, updated_at
                 ) VALUES ('ep-3', 'tv-1883', 'episode', 1, 3, 'River', 1, 'available', ?1, ?2, ?2)",
                params![json!({ "episode_file_id": "mf-ep3" }).to_string(), now_s],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO subtitle_language_profiles (
                    id, name, is_default, items_json, created_at, updated_at
                 ) VALUES (
                    'prof-dup', 'Dupes', 1,
                    '[{\"lang\":\"en\",\"forced\":false,\"hi\":\"exclude\"},{\"lang\":\"eng\",\"forced\":false,\"hi\":\"exclude\"},{\"lang\":\"en\",\"forced\":false,\"hi\":\"only\"},{\"lang\":\"es\",\"forced\":true,\"hi\":\"exclude\"}]',
                    ?1, ?1
                 )",
                params![now_s],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO item_subtitle_profiles (catalog_item_id, profile_id, disabled, updated_at)
                 VALUES ('tv-1883', 'prof-dup', 0, ?1)",
                params![now_s],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        let module = SubtitleModule::new(db.clone(), vec!["en".into()]);
        let dry = module.scan_library(true).await.unwrap();
        assert_eq!(dry.missing_count, 1);
        assert_eq!(dry.queued_count, 0);
        assert_eq!(dry.items[0].episode_code.as_deref(), Some("S01E03"));
        assert_eq!(
            dry.items[0].file_name.as_deref(),
            Some("1883.S01E03.River.mkv")
        );
        assert_eq!(dry.items[0].missing_slots.len(), 3);

        let live = module.scan_library(false).await.unwrap();
        assert_eq!(live.missing_count, 1);
        assert_eq!(live.queued_count, 1);
        let job = get_postprocess_job(&db, "bazarr:fetch:mf-ep3")
            .await
            .unwrap()
            .expect("live scan queued fetch job");
        assert_eq!(job.detail_json["season"], json!(1));
        assert_eq!(job.detail_json["episode"], json!(3));
        assert_eq!(job.detail_json["episode_code"], json!("S01E03"));
    }

    #[tokio::test]
    async fn scan_library_schedules_upgrade_only_once_and_preserves_manual_evidence() {
        use crate::providers::upsert_subtitle_track;
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let video = dir.path().join("Movie.mkv");
        let subtitle = dir.path().join("Movie.en.srt");
        std::fs::write(&video, b"sample").unwrap();
        std::fs::write(&subtitle, b"1\n00:00:00,500 --> 00:00:01,000\nHi\n").unwrap();
        let file =
            MediaFileEntry::discovered("movie", video.clone(), &std::fs::metadata(&video).unwrap());
        let revision = Database::capture_media_revision(&file).await.unwrap();
        let path = subtitle.clone();
        db.with_conn(move |conn| {
            let stamp = fmt_utc(Utc::now());
            conn.execute(
                "INSERT INTO catalog_items(id,kind,title,root_path,status,created_at,updated_at)
                 VALUES ('movie','movie','Movie',?1,'available',?2,?2)",
                params![video.parent().unwrap().to_string_lossy(), stamp],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO media_files(id,catalog_item_id,path,size_bytes,imported_at,dev,ino)
                 VALUES ('video','movie',?1,6,?2,?3,?4)",
                params![
                    video.to_string_lossy(),
                    stamp,
                    file.dev as i64,
                    file.ino as i64
                ],
            )
            .unwrap();
            revision.record(conn, "video")?;
            conn.execute(
                "INSERT INTO item_subtitle_profiles(catalog_item_id,profile_id,updated_at)
                 VALUES ('movie','default-en',?1)",
                params![stamp],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO subtitle_tracks(id,media_file_id,catalog_item_id,path,language,
                 format,provider,score,created_at,updated_at)
                 VALUES ('en','video','movie',?1,'en','srt','podnapisi',81,?2,?2)",
                params![path.to_string_lossy(), stamp],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        let module = SubtitleModule::new(db.clone(), vec!["en".into()]);
        let job_id = "bazarr:upgrade:video";
        let preview = module.scan_library(true).await.unwrap();
        assert_eq!(
            (
                preview.missing_count,
                preview.upgrade_count,
                preview.queued_count
            ),
            (0, 1, 0)
        );
        module.run_periodic_sweep().await;
        assert!(get_postprocess_job(&db, job_id).await.unwrap().is_none());
        let module = module.with_subtitles_config(SubtitlesModuleConfig {
            live_enabled: true,
            ..Default::default()
        });
        module.run_periodic_sweep().await;
        let job = get_postprocess_job(&db, job_id).await.unwrap().unwrap();
        assert_eq!(job.status, PostProcessJobStatus::Queued);
        assert_eq!(job.job_kind, "subtitle_upgrade_sweep");
        assert_eq!(job.detail_json["upgrade_slots"][0]["existing_score"], 81);
        assert_eq!(
            job.detail_json["track_revisions"]["en"],
            json!(subtitle_file_revision(&subtitle))
        );
        assert_eq!(module.scan_library(false).await.unwrap().queued_count, 0);
        let mut track = list_subtitle_tracks_for_file(&db, "video")
            .await
            .unwrap()
            .pop()
            .unwrap();
        track.provider = Some("manual_upload".into());
        upsert_subtitle_track(&db, &track).await.unwrap();
        track.provider = Some("disk".into());
        track.score = None;
        upsert_subtitle_track(&db, &track).await.unwrap();
        let tracked = list_subtitle_tracks_for_file(&db, "video")
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(tracked.provider.as_deref(), Some("manual_upload"));
        assert_eq!(tracked.score, Some(81));
        assert_eq!(module.scan_library(false).await.unwrap().upgrade_count, 0);
        assert_eq!(
            std::fs::read(&subtitle).unwrap(),
            b"1\n00:00:00,500 --> 00:00:01,000\nHi\n"
        );
    }

    #[tokio::test]
    async fn periodic_sweep_runs_when_provider_enabled_and_skips_when_locked_or_disabled() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("sweep.db")).unwrap();
        let now = Utc::now();
        let mv = dir.path().join("Movie.2025.mkv");
        std::fs::write(&mv, b"mv").unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "mov-s".into(),
            kind: MediaKind::Movie,
            title: "Movie".into(),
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
            id: "mf-s".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered("mov-s", mv.clone(), &std::fs::metadata(&mv).unwrap())
        })
        .await
        .unwrap();

        // 1. Mutation lock active -> sweep must skip cleanly.
        let locked_mod = SubtitleModule::new(db.clone(), vec!["en".into()])
            .with_subtitles_config(SubtitlesModuleConfig {
                live_enabled: true,
                ..Default::default()
            })
            .with_mutation_lock_check(Arc::new(|| true))
            .with_sweep_schedule(Duration::from_millis(15), Duration::from_secs(60));
        let c1 = CancellationToken::new();
        let h1 = tokio::spawn({
            let m = locked_mod.clone();
            let c = c1.child_token();
            async move { m.run(c).await }
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        c1.cancel();
        h1.await.unwrap().unwrap();
        assert!(get_postprocess_job(&db, "bazarr:fetch:mf-s")
            .await
            .unwrap()
            .is_none());

        // 2. All providers disabled -> sweep must skip cleanly.
        let now_s = fmt_utc(now);
        db.with_conn(move |conn| {
            for pid in ["opensubtitles", "subdl", "podnapisi", "gestdown"] {
                conn.execute(
                    "INSERT INTO subtitle_provider_state (provider, enabled, updated_at)
                     VALUES (?1, 0, ?2)",
                    params![pid, now_s],
                )
                .unwrap();
            }
            Ok(())
        })
        .await
        .unwrap();
        let no_prov_mod = SubtitleModule::new(db.clone(), vec!["en".into()])
            .with_subtitles_config(SubtitlesModuleConfig {
                live_enabled: true,
                ..Default::default()
            })
            .with_sweep_schedule(Duration::from_millis(15), Duration::from_secs(60));
        let c2 = CancellationToken::new();
        let h2 = tokio::spawn({
            let m = no_prov_mod.clone();
            let c = c2.child_token();
            async move { m.run(c).await }
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        c2.cancel();
        h2.await.unwrap().unwrap();
        assert!(get_postprocess_job(&db, "bazarr:fetch:mf-s")
            .await
            .unwrap()
            .is_none());

        // 3. Re-enable podnapisi -> sweep runs and queues job + wakes worker.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE subtitle_provider_state SET enabled = 1 WHERE provider = 'podnapisi'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        let notify = Arc::new(Notify::new());
        let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let w_flag = Arc::clone(&woken);
        let n_wait = Arc::clone(&notify);
        let waiter = tokio::spawn(async move {
            n_wait.notified().await;
            w_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let live_mod = SubtitleModule::new(db.clone(), vec!["en".into()])
            .with_subtitles_config(SubtitlesModuleConfig {
                live_enabled: true,
                ..Default::default()
            })
            .with_wakeup_notify(notify)
            .with_sweep_schedule(Duration::from_millis(15), Duration::from_secs(60));
        let c3 = CancellationToken::new();
        let h3 = tokio::spawn({
            let m = live_mod.clone();
            let c = c3.child_token();
            async move { m.run(c).await }
        });
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("sweep notified worker")
            .unwrap();
        assert!(woken.load(std::sync::atomic::Ordering::SeqCst));
        let job = get_postprocess_job(&db, "bazarr:fetch:mf-s")
            .await
            .unwrap()
            .expect("periodic sweep queued subtitle fetch job");
        assert_eq!(job.status, PostProcessJobStatus::Queued);
        c3.cancel();
        h3.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn scan_library_holds_new_claims_when_subtitle_publication_is_held() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("held_scan.db")).unwrap();
        let now = Utc::now();
        let mv = dir.path().join("Held.2025.mkv");
        std::fs::write(&mv, b"held-video").unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "mov-held".into(),
            kind: MediaKind::Movie,
            title: "Held".into(),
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
            id: "mf-held".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered("mov-held", mv.clone(), &std::fs::metadata(&mv).unwrap())
        })
        .await
        .unwrap();
        db.set_kv(
            "publication.subtitle.v1.held_test",
            &json!({
                "media_file_id": "mf-held",
                "state": "held",
                "hold_reason": "missing subtitle publication receipt identity"
            }),
        )
        .await
        .unwrap();

        let module = SubtitleModule::new(db.clone(), vec!["en".into()]);
        let rep1 = module.scan_library(false).await.unwrap();
        let rep2 = module.scan_library(false).await.unwrap();
        assert_eq!(rep1.queued_count, 0);
        assert_eq!(rep2.queued_count, 0);
        assert!(get_postprocess_job(&db, "bazarr:fetch:mf-held")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn update_subtitles_config_reloads_live_policy_on_running_module_and_preserves_settings()
    {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("live_policy_reload.db")).unwrap();
        let now = Utc::now();
        let now_s = fmt_utc(now);

        let insert_movie = |id: &str, mf_id: &str, path: &PathBuf| {
            let id = id.to_string();
            let mf_id = mf_id.to_string();
            let path = path.clone();
            let db = db.clone();
            async move {
                db.upsert_catalog_item(&CatalogItem {
                    id: id.clone(),
                    kind: MediaKind::Movie,
                    title: id.clone(),
                    year: Some(2025),
                    external_id: None,
                    monitored: true,
                    quality_profile: "default".into(),
                    root_path: path.parent().unwrap().to_path_buf(),
                    status: "available".into(),
                    metadata_json: json!({}),
                    created_at: now,
                    updated_at: now,
                })
                .await
                .unwrap();
                db.insert_media_file(&MediaFileEntry {
                    id: mf_id,
                    quality_label: "1080p".into(),
                    score: 100,
                    ..MediaFileEntry::discovered(
                        &id,
                        path.clone(),
                        &std::fs::metadata(&path).unwrap(),
                    )
                })
                .await
                .unwrap();
            }
        };

        // Phase 1 files: mf-live-1 (missing sub) and mf-upg-1 (upgrade candidate).
        let mv1 = dir.path().join("Movie1.mkv");
        let upg1 = dir.path().join("Upgrade1.mkv");
        let upg1_srt = dir.path().join("Upgrade1.en.srt");
        std::fs::write(&mv1, b"mv1").unwrap();
        std::fs::write(&upg1, b"upg1").unwrap();
        std::fs::write(&upg1_srt, b"1\n00:00:00,500 --> 00:00:01,000\nHi\n").unwrap();
        insert_movie("mov-live-1", "mf-live-1", &mv1).await;
        insert_movie("mov-upg-1", "mf-upg-1", &upg1).await;
        let upg1_srt_s = upg1_srt.to_string_lossy().to_string();
        let stamp = now_s.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO item_subtitle_profiles(catalog_item_id,profile_id,updated_at)
                 VALUES ('mov-upg-1','default-en',?1)",
                params![stamp],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO subtitle_tracks(id,media_file_id,catalog_item_id,path,language,
                 format,provider,score,created_at,updated_at)
                 VALUES ('trk-upg-1','mf-upg-1','mov-upg-1',?1,'en','srt','podnapisi',81,?2,?2)",
                params![upg1_srt_s, stamp],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        let events = EventBus::default();
        let notify = Arc::new(Notify::new());
        let module = SubtitleModule::new(db.clone(), vec!["en".into(), "es".into()])
            .with_api_key(Some("os-key-keep".into()))
            .with_events(events.clone())
            .with_wakeup_notify(Arc::clone(&notify))
            .with_subtitles_config(SubtitlesModuleConfig {
                live_enabled: true,
                ..Default::default()
            })
            .with_sweep_schedule(Duration::from_millis(15), Duration::from_millis(30));

        let cancel = CancellationToken::new();
        let handle = tokio::spawn({
            let m = module.clone();
            let c = cancel.child_token();
            async move { m.run(c).await }
        });

        // 1. Enabled pass: periodic sweep queues fetch + upgrade and wakes worker.
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("initial live sweep notified worker");
        assert_eq!(
            get_postprocess_job(&db, "bazarr:fetch:mf-live-1")
                .await
                .unwrap()
                .expect("fetch job queued")
                .status,
            PostProcessJobStatus::Queued
        );
        assert_eq!(
            get_postprocess_job(&db, "bazarr:upgrade:mf-upg-1")
                .await
                .unwrap()
                .expect("upgrade job queued")
                .status,
            PostProcessJobStatus::Queued
        );

        // 2. Reload to live_enabled = false on the same instance while run() is active.
        module.update_subtitles_config(SubtitlesModuleConfig {
            live_enabled: false,
            ..Default::default()
        });
        assert_eq!(
            module.current_opensubtitles_api_key().as_deref(),
            Some("os-key-keep")
        );
        assert_eq!(
            module.current_languages(),
            vec!["en".to_string(), "es".to_string()]
        );

        let mv2 = dir.path().join("Movie2.mkv");
        let upg2 = dir.path().join("Upgrade2.mkv");
        let upg2_srt = dir.path().join("Upgrade2.en.srt");
        std::fs::write(&mv2, b"mv2").unwrap();
        std::fs::write(&upg2, b"upg2").unwrap();
        std::fs::write(&upg2_srt, b"1\n00:00:00,500 --> 00:00:01,000\nHi\n").unwrap();
        insert_movie("mov-live-2", "mf-live-2", &mv2).await;
        insert_movie("mov-upg-2", "mf-upg-2", &upg2).await;
        let upg2_srt_s = upg2_srt.to_string_lossy().to_string();
        let stamp2 = now_s.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO item_subtitle_profiles(catalog_item_id,profile_id,updated_at)
                 VALUES ('mov-upg-2','default-en',?1)",
                params![stamp2],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO subtitle_tracks(id,media_file_id,catalog_item_id,path,language,
                 format,provider,score,created_at,updated_at)
                 VALUES ('trk-upg-2','mf-upg-2','mov-upg-2',?1,'en','srt','podnapisi',81,?2,?2)",
                params![upg2_srt_s, stamp2],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        events.publish(MonarrEvent::MediaProbed {
            catalog_item_id: "mov-live-2".into(),
            media_file_id: "mf-live-2".into(),
            kind: MediaKind::Movie,
            at: Utc::now(),
        });

        // No wakeup should occur across multiple sweep intervals while disabled.
        assert!(
            tokio::time::timeout(Duration::from_millis(90), notify.notified())
                .await
                .is_err(),
            "disabled pass must not wake worker"
        );
        let fetch2 = get_postprocess_job(&db, "bazarr:fetch:mf-live-2")
            .await
            .unwrap()
            .expect("event enqueue creates Planned job when live_enabled=false");
        assert_eq!(fetch2.status, PostProcessJobStatus::Planned);
        assert!(fetch2.dry_run);
        assert!(get_postprocess_job(&db, "bazarr:upgrade:mf-upg-2")
            .await
            .unwrap()
            .is_none());

        // Explicit planning remains Planned.
        let planned_scan = module.scan_library(true).await.unwrap();
        assert_eq!(planned_scan.queued_count, 0);
        assert_eq!(
            get_postprocess_job(&db, "bazarr:fetch:mf-live-2")
                .await
                .unwrap()
                .unwrap()
                .status,
            PostProcessJobStatus::Planned
        );

        // 3. Reload back to live_enabled = true on the same instance.
        module.update_subtitles_config(SubtitlesModuleConfig {
            live_enabled: true,
            ..Default::default()
        });
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("re-enabled live sweep notified worker");
        let fetch2_live = get_postprocess_job(&db, "bazarr:fetch:mf-live-2")
            .await
            .unwrap()
            .expect("fetch job queued after re-enable");
        assert_eq!(fetch2_live.status, PostProcessJobStatus::Queued);
        assert!(!fetch2_live.dry_run);
        let upg2_live = get_postprocess_job(&db, "bazarr:upgrade:mf-upg-2")
            .await
            .unwrap()
            .expect("upgrade job queued after re-enable");
        assert_eq!(upg2_live.status, PostProcessJobStatus::Queued);

        cancel.cancel();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn scan_library_second_sweep_unchanged_revision_or_cooldown_schedules_zero_duplicates() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("subtitles_dedup.db")).unwrap();
        let now = Utc::now();
        let movie_path = dir.path().join("Dedup.2026.mkv");
        std::fs::write(&movie_path, b"video-revision-v1").unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "mov-dedup".into(),
            kind: MediaKind::Movie,
            title: "Dedup".into(),
            year: Some(2026),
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
        let mf = MediaFileEntry {
            id: "mf-dedup".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "mov-dedup",
                movie_path.clone(),
                &std::fs::metadata(&movie_path).unwrap(),
            )
        };
        db.insert_media_file(&mf).await.unwrap();
        let rev_db = Database::capture_media_revision(&mf).await.unwrap();
        let expected_sha = rev_db.sha256();
        db.with_conn(move |conn| rev_db.record(conn, "mf-dedup"))
            .await
            .unwrap();

        let module = SubtitleModule::new(db.clone(), vec!["en".into()]);
        let expected_rev = subtitle_file_revision(&movie_path).unwrap();

        // 1. First live sweep enqueues 1 job bound to file_revision and media_fingerprint.
        let rep1 = module.scan_library(false).await.unwrap();
        assert_eq!(rep1.missing_count, 1);
        assert_eq!(rep1.queued_count, 1);
        let job = get_postprocess_job(&db, "bazarr:fetch:mf-dedup")
            .await
            .unwrap()
            .expect("fetch job enqueued");
        assert_eq!(job.detail_json["file_revision"], json!(expected_rev));
        assert_eq!(
            job.detail_json["media_fingerprint"]["sha256"],
            json!(expected_sha)
        );

        // 2. Second sweep while queued schedules zero duplicate jobs.
        let rep2 = module.scan_library(false).await.unwrap();
        assert_eq!(rep2.queued_count, 0);

        // 3. Second sweep while in RetryWait (cooldown) preserves cooldown and schedules zero jobs.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs
                 SET status = 'retry_wait', attempts = 2, next_run_at = '2099-01-01T00:00:00Z'
                 WHERE id = 'bazarr:fetch:mf-dedup'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        let rep3 = module.scan_library(false).await.unwrap();
        assert_eq!(rep3.queued_count, 0);
        let cooldown_job = get_postprocess_job(&db, "bazarr:fetch:mf-dedup")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cooldown_job.status, PostProcessJobStatus::RetryWait);
        assert_eq!(cooldown_job.attempts, 2);

        // 4. Second sweep after Succeeded with unchanged file_revision schedules zero duplicates.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET status = 'succeeded' WHERE id = 'bazarr:fetch:mf-dedup'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        let rep4 = module.scan_library(false).await.unwrap();
        assert_eq!(rep4.queued_count, 0);

        // 5. Also verify event helper enqueue_fetch_job_for_media_file does not duplicate on unchanged revision.
        module
            .enqueue_fetch_job_for_media_file("mov-dedup", "mf-dedup", None, None)
            .await;
        let still_done = get_postprocess_job(&db, "bazarr:fetch:mf-dedup")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(still_done.status, PostProcessJobStatus::Succeeded);

        // A normal sweep may revisit yesterday's still missing slot once,
        // while a repeated same-day sweep leaves the job alone.
        module.update_subtitles_config(SubtitlesModuleConfig {
            live_enabled: true,
            ..Default::default()
        });
        db.with_conn(|conn| {
            conn.execute(r#"UPDATE postprocess_jobs SET result_json='{"evaluated_languages":["en"]}', finished_at='2020-01-01T00:00:00Z' WHERE id='bazarr:fetch:mf-dedup'"#, []).unwrap();
            Ok(())
        }).await.unwrap();
        assert_eq!(
            module
                .scan_library_with_live_guard(false, true)
                .await
                .unwrap()
                .queued_count,
            1
        );
        assert_eq!(
            module
                .scan_library_with_live_guard(false, true)
                .await
                .unwrap()
                .queued_count,
            0
        );
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET status='succeeded' WHERE id='bazarr:fetch:mf-dedup'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        // 6. Changing the verified file revision (disk + registered media revision) allows a new sweep to schedule cleanly.
        std::fs::write(&movie_path, b"video-revision-v2-different-bytes").unwrap();
        let mf_v2 = MediaFileEntry {
            id: "mf-dedup".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                "mov-dedup",
                movie_path.clone(),
                &std::fs::metadata(&movie_path).unwrap(),
            )
        };
        let rev_v2 = Database::capture_media_revision(&mf_v2).await.unwrap();
        let (v2_size, v2_dev, v2_ino) =
            (mf_v2.size_bytes as i64, mf_v2.dev as i64, mf_v2.ino as i64);
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_files SET size_bytes = ?1, dev = ?2, ino = ?3 WHERE id = 'mf-dedup'",
                monarr_db::rusqlite::params![v2_size, v2_dev, v2_ino],
            )
            .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
            conn.execute(
                "DELETE FROM media_file_revisions WHERE media_file_id = 'mf-dedup'",
                [],
            )
            .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
            rev_v2.record(conn, "mf-dedup")
        })
        .await
        .unwrap();
        let rep5 = module.scan_library(false).await.unwrap();
        assert_eq!(rep5.queued_count, 1);
        let updated_job = get_postprocess_job(&db, "bazarr:fetch:mf-dedup")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated_job.status, PostProcessJobStatus::Queued);
        assert_ne!(
            updated_job.detail_json["file_revision"],
            json!(expected_rev)
        );
    }

    #[tokio::test]
    async fn scan_library_daily_gap_retries_oldest_first_without_starvation() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("subtitles_fair.db")).unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "mov-fair".into(),
            kind: MediaKind::Movie,
            title: "Fairness".into(),
            year: Some(2026),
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

        // Seed 102 files. Files 0..2 were imported earliest (so list_media_files returns
        // them last under imported_at DESC) but have the oldest finished_at timestamps.
        let mut expected_requeued = Vec::new();
        let mut expected_deferred = Vec::new();
        for idx in 0..102usize {
            let mf_id = format!("mf-fair-{idx:03}");
            let path = dir.path().join(format!("Fair.{idx:03}.mkv"));
            std::fs::write(&path, format!("video-bytes-{idx:03}")).unwrap();
            let imported_at = now - chrono::Duration::hours((200 - idx) as i64);
            let mut mf = MediaFileEntry {
                id: mf_id.clone(),
                quality_label: "1080p".into(),
                score: 100,
                ..MediaFileEntry::discovered(
                    "mov-fair",
                    path.clone(),
                    &std::fs::metadata(&path).unwrap(),
                )
            };
            mf.imported_at = imported_at;
            db.insert_media_file(&mf).await.unwrap();
            let rev_db = Database::capture_media_revision(&mf).await.unwrap();
            let mf_id_rev = mf_id.clone();
            db.with_conn(move |conn| rev_db.record(conn, &mf_id_rev))
                .await
                .unwrap();

            let rev_s = subtitle_file_revision(&path).unwrap();
            let finished_at = if idx < 2 {
                expected_requeued.push(mf_id.clone());
                now - chrono::Duration::days(10 + idx as i64)
            } else if idx >= 100 {
                expected_deferred.push(mf_id.clone());
                now - chrono::Duration::hours(25)
            } else {
                now - chrono::Duration::days(3)
            };
            let fin_s = finished_at.to_rfc3339_opts(SecondsFormat::Secs, true);
            let detail_s = json!({
                "file_revision": rev_s,
                "missing_languages": ["en"],
                "missing_slots": [{
                    "lang": "en",
                    "forced": false,
                    "hi": "exclude",
                    "is_upgrade": false,
                    "existing_track_id": null,
                    "existing_score": null,
                    "existing_hash_matched": false,
                    "needs_download": true
                }],
            })
            .to_string();
            let job_id = format!("bazarr:fetch:{mf_id}");
            db.with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO postprocess_jobs (
                        id, module_id, catalog_item_id, media_file_id, job_kind, status,
                        priority, attempts, max_attempts, next_run_at, finished_at,
                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                     ) VALUES (?1, 'subtitles', 'mov-fair', ?2, 'subtitle_fetch', 'succeeded',
                               70, 1, 5, ?3, ?3, 1, 0, ?4, '{\"evaluated_languages\":[\"en\"]}', ?3, ?3)",
                    params![job_id, mf_id, fin_s, detail_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
        }

        let module = SubtitleModule::new(db.clone(), vec!["en".into()]).with_subtitles_config(
            SubtitlesModuleConfig {
                live_enabled: true,
                ..Default::default()
            },
        );
        let rep = module
            .scan_library_with_live_guard(false, true)
            .await
            .unwrap();
        assert_eq!(rep.queued_count, MAX_DAILY_GAP_RETRY_JOBS_PER_SCAN);

        for mf_id in expected_requeued {
            let job = get_postprocess_job(&db, &format!("bazarr:fetch:{mf_id}"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                job.status,
                PostProcessJobStatus::Queued,
                "oldest-finished {mf_id} must not starve behind newer imports"
            );
        }
        for mf_id in expected_deferred {
            let job = get_postprocess_job(&db, &format!("bazarr:fetch:{mf_id}"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                job.status,
                PostProcessJobStatus::Succeeded,
                "newest-finished {mf_id} must defer past 100-job cap"
            );
        }
    }

    #[tokio::test]
    async fn scan_library_retries_aged_exhausted_dead_letter_but_skips_permanent_blocked_and_cancelled(
    ) {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("subtitles_dl.db")).unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "mov-dl".into(),
            kind: MediaKind::Movie,
            title: "DeadLetter".into(),
            year: Some(2026),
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

        let cases = [
            (
                "mf-dl-aged",
                "dead_letter",
                5i32,
                5i32,
                Some("exhausted 5 attempts: gestdown HTTP 423"),
                now - chrono::Duration::days(2),
                PostProcessJobStatus::Queued,
            ),
            (
                "mf-dl-fresh",
                "dead_letter",
                5,
                5,
                Some("exhausted 5 attempts: gestdown HTTP 423"),
                now - chrono::Duration::hours(2),
                PostProcessJobStatus::DeadLetter,
            ),
            (
                "mf-dl-perm",
                "dead_letter",
                1,
                5,
                Some("media revision unavailable"),
                now - chrono::Duration::days(5),
                PostProcessJobStatus::DeadLetter,
            ),
            (
                "mf-blocked",
                "blocked",
                1,
                5,
                Some("audio exclusion requires current, unambiguous audio track languages"),
                now - chrono::Duration::days(5),
                PostProcessJobStatus::Blocked,
            ),
            (
                "mf-cancelled",
                "cancelled",
                1,
                5,
                None,
                now - chrono::Duration::days(5),
                PostProcessJobStatus::Cancelled,
            ),
        ];

        for (mf_id, status, attempts, max_attempts, last_error, finished_at, _) in cases {
            let path = dir.path().join(format!("{mf_id}.mkv"));
            std::fs::write(&path, format!("bytes-{mf_id}")).unwrap();
            let mf = MediaFileEntry {
                id: mf_id.into(),
                quality_label: "1080p".into(),
                score: 100,
                ..MediaFileEntry::discovered(
                    "mov-dl",
                    path.clone(),
                    &std::fs::metadata(&path).unwrap(),
                )
            };
            db.insert_media_file(&mf).await.unwrap();
            let rev_db = Database::capture_media_revision(&mf).await.unwrap();
            let mf_id_rev = mf_id.to_string();
            db.with_conn(move |conn| rev_db.record(conn, &mf_id_rev))
                .await
                .unwrap();

            let rev_s = subtitle_file_revision(&path).unwrap();
            let fin_s = finished_at.to_rfc3339_opts(SecondsFormat::Secs, true);
            let detail_s = json!({
                "file_revision": rev_s,
                "missing_languages": ["en"],
                "missing_slots": [{
                    "lang": "en",
                    "forced": false,
                    "hi": "exclude",
                    "is_upgrade": false,
                    "existing_track_id": null,
                    "existing_score": null,
                    "existing_hash_matched": false,
                    "needs_download": true
                }],
            })
            .to_string();
            let job_id = format!("bazarr:fetch:{mf_id}");
            let st_s = status.to_string();
            let err_s = last_error.map(str::to_string);
            let mf_s = mf_id.to_string();
            db.with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO postprocess_jobs (
                        id, module_id, catalog_item_id, media_file_id, job_kind, status,
                        priority, attempts, max_attempts, next_run_at, finished_at, last_error,
                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                     ) VALUES (?1, 'subtitles', 'mov-dl', ?2, 'subtitle_fetch', ?3,
                               70, ?4, ?5, ?6, ?6, ?7, 1, 0, ?8, '{}', ?6, ?6)",
                    params![job_id, mf_s, st_s, attempts, max_attempts, fin_s, err_s, detail_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
        }

        let module = SubtitleModule::new(db.clone(), vec!["en".into()]).with_subtitles_config(
            SubtitlesModuleConfig {
                live_enabled: true,
                ..Default::default()
            },
        );
        let rep = module
            .scan_library_with_live_guard(false, true)
            .await
            .unwrap();
        assert_eq!(rep.queued_count, 1);

        for (mf_id, _, _, _, _, _, expected_status) in cases {
            let job = get_postprocess_job(&db, &format!("bazarr:fetch:{mf_id}"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(job.status, expected_status, "unexpected status for {mf_id}");
            if mf_id == "mf-dl-aged" {
                assert_eq!(job.attempts, 0);
            }
        }
    }
}
