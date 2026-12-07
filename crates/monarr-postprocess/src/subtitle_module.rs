use crate::providers::{
    evaluate_profile_for_file, get_item_subtitle_profile, get_subtitle_language_profile,
    list_subtitle_provider_states, list_subtitle_tracks_for_file, HearingImpairedPolicy,
    LanguageProfileItem, SubtitleLanguageProfile, SubtitleTrackRow, WantedLanguageSlot,
};
use crate::subtitles::{
    discover_all_sidecars, normalize_lang_code, probe_embedded_tracks_cached, ParsedSidecarMetadata,
};
use crate::worker::{
    enqueue_or_requeue_postprocess_job, EnqueuePostprocessJob, PostProcessJobStatus,
};
use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use monarr_core::config::SubtitlesModuleConfig;
use monarr_core::{
    EventBus, MediaInfoSummary, MediaKind, Module, ModuleId, MonarrError, MonarrEvent,
    PostProcessJobKind, Result, SubtitleTrackState,
};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

const SCAN_CACHE_TTL: Duration = Duration::from_secs(60);
const SCAN_EMBEDDED_BUDGET_MS: u64 = 2_500;
const DEFAULT_SWEEP_STARTUP_DELAY: Duration = Duration::from_secs(90);

type MutationLockCheck = Arc<dyn Fn() -> bool + Send + Sync>;

fn fmt_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleScanReport {
    pub scanned_files: usize,
    pub missing_count: usize,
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
        if let Ok(mut guard) = self.subtitles_cfg.write() {
            *guard = cfg;
        }
        self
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
        if !self.has_enabled_provider().await {
            debug!("skipping periodic subtitle sweep: no enabled subtitle providers");
            return;
        }
        match self.scan_library(false).await {
            Ok(rep) => {
                debug!(
                    scanned = rep.scanned_files,
                    missing = rep.missing_count,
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
        if matches!(kind, MediaKind::Tv | MediaKind::Movie | MediaKind::Adult) {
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

        // Only auto-apply a DB default profile when the user customized it (not the untouched
        // seeded `default-en` row when configured `languages` overrides it).
        let custom_default_id: Option<String> = self
            .db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT id FROM subtitle_language_profiles
                     WHERE id != 'default-en' OR updated_at != created_at
                     ORDER BY is_default DESC, created_at ASC LIMIT 1",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;

        if let Some(pid) = custom_default_id {
            if let Some(prof) = get_subtitle_language_profile(&self.db, &pid).await? {
                if !prof.items.is_empty() {
                    return Ok(Some(prof));
                }
            }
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
                matches!(c.kind, MediaKind::Tv | MediaKind::Movie | MediaKind::Adult)
                    || (c.kind == MediaKind::ChannelFeed && explicit_profile_items.contains(&c.id))
            })
            .map(|c| (c.id, c.kind))
            .collect();

        let video_files: Vec<_> = files
            .into_iter()
            .filter(|f| item_kinds.contains_key(&f.catalog_item_id))
            .collect();

        // Batch-load audio languages & presence of 0020 MediaInfo cache for budget decisions.
        let mediainfo_audio_map: HashMap<String, (Vec<String>, bool)> = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT media_file_id, mediainfo_json
                         FROM media_file_details
                         WHERE mediainfo_json IS NOT NULL",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut map = HashMap::new();
                for r in rows {
                    let (id, raw) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(js) = raw {
                        let audio = serde_json::from_str::<MediaInfoSummary>(&js)
                            .map(|s| {
                                s.audio_languages
                                    .into_iter()
                                    .map(|l| normalize_lang_code(&l))
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        map.insert(id, (audio, true));
                    }
                }
                Ok(map)
            })
            .await
            .unwrap_or_default();

        let now = Utc::now();
        let probe_started = Instant::now();
        let mut truncated_embedded_probes = false;
        let mut scanned = Vec::with_capacity(video_files.len());

        for mf in video_files {
            let sidecars = discover_all_sidecars(&mf.path);
            let mut present: Vec<SubtitleTrackState> = sidecars
                .iter()
                .map(|sc| sidecar_to_track_state(&mf.id, sc))
                .collect();

            let Some(profile) = self.resolve_scan_profile(&mf.catalog_item_id).await? else {
                scanned.push((mf, present, Vec::new(), Vec::new()));
                continue;
            };

            let db_tracks = list_subtitle_tracks_for_file(&self.db, &mf.id)
                .await
                .unwrap_or_default();
            let merged_sidecars =
                merge_sidecar_rows(&mf.id, &mf.catalog_item_id, &sidecars, &db_tracks, now);
            let is_movie = item_kinds.get(&mf.catalog_item_id) == Some(&MediaKind::Movie);

            // Fast path: if existing sidecars already satisfy every slot in the profile, skip disk
            // embedded header probing completely.
            let pre_missing =
                evaluate_profile_for_file(&profile, &[], &[], &merged_sidecars, is_movie, now);
            let sidecars_cover_all = pre_missing
                .iter()
                .all(|s| !s.needs_download || s.is_upgrade);

            let (embedded_tracks, audio_langs) = if sidecars_cover_all {
                (Vec::new(), Vec::new())
            } else {
                let cached_meta = mediainfo_audio_map.get(&mf.id);
                let has_cached_mediainfo = cached_meta.is_some_and(|(_, has)| *has);
                if !has_cached_mediainfo
                    && probe_started.elapsed().as_millis() as u64 >= SCAN_EMBEDDED_BUDGET_MS
                {
                    truncated_embedded_probes = true;
                    (Vec::new(), Vec::new())
                } else {
                    let probe = probe_embedded_tracks_cached(&self.db, &mf.id, &mf.path)
                        .await
                        .ok();
                    let tracks = probe.map(|p| p.tracks).unwrap_or_default();
                    let audio = cached_meta.map(|(a, _)| a.clone()).unwrap_or_default();
                    (tracks, audio)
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
            .filter(|s| s.needs_download && !s.is_upgrade)
            .collect();
            let missing_slots = dedupe_wanted_slots(raw_slots);
            let mut missing_languages = Vec::new();
            for slot in &missing_slots {
                if !missing_languages.contains(&slot.lang) {
                    missing_languages.push(slot.lang.clone());
                }
            }
            scanned.push((mf, present, missing_languages, missing_slots));
        }

        let ep_coords_by_mf: HashMap<String, (Option<i32>, Option<i32>)> = if scanned
            .iter()
            .any(|(_, _, missing, _)| !missing.is_empty())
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

        for (mf, present, missing_languages, missing_slots) in scanned {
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

            if !missing_languages.is_empty() {
                missing_count += 1;
                let mut spec = EnqueuePostprocessJob::new(
                    format!("bazarr:fetch:{}", mf.id),
                    "subtitles",
                    PostProcessJobKind::SubtitleFetch,
                    dry_run,
                );
                spec.catalog_item_id = Some(mf.catalog_item_id.clone());
                spec.media_file_id = Some(mf.id.clone());
                spec.priority = 70;
                spec.max_attempts = 5;
                spec.inode_lock_checked = true;
                spec.force_requeue = !dry_run;
                spec.detail_json = json!({
                    "missing_languages": missing_languages,
                    "missing_slots": missing_slots,
                    "season": season,
                    "episode": episode,
                    "episode_code": episode_code,
                    "file_name": file_name,
                });
                if let Ok(rec) = enqueue_or_requeue_postprocess_job(&self.db, &spec).await {
                    enqueued_any = true;
                    if !dry_run && rec.status == PostProcessJobStatus::Queued {
                        queued_count += 1;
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
            });
        }

        if enqueued_any && !dry_run {
            self.notify_wakeup();
        }

        let report = SubtitleScanReport {
            scanned_files: items.len(),
            missing_count,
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
        let cfg = self.current_subtitles_cfg();
        let dry_run = !cfg.live_enabled;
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

        let mut spec = EnqueuePostprocessJob::new(
            format!("bazarr:fetch:{media_file_id}"),
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            dry_run,
        );
        spec.catalog_item_id = Some(catalog_item_id.to_string());
        spec.media_file_id = Some(media_file_id.to_string());
        spec.priority = 70;
        spec.max_attempts = 5;
        spec.inode_lock_checked = true;
        spec.detail_json = json!({ "season": eff_s, "episode": eff_e });

        match enqueue_or_requeue_postprocess_job(&self.db, &spec).await {
            Ok(_) => {
                if !dry_run {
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
                                            "SELECT id FROM media_files WHERE path = ?1 LIMIT 1",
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
                                let _ = self
                                    .db
                                    .with_conn(move |conn| {
                                        let mut stmt = conn
                                            .prepare(
                                                "SELECT id, path, language, forced, hearing_impaired
                                                 FROM subtitle_tracks WHERE media_file_id = ?1",
                                            )
                                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                                        let rows: Vec<(String, String, String, i64, i64)> = stmt
                                            .query_map(params![media_file_id], |r| {
                                                Ok((
                                                    r.get(0)?,
                                                    r.get(1)?,
                                                    r.get(2)?,
                                                    r.get(3)?,
                                                    r.get(4)?,
                                                ))
                                            })
                                            .map_err(|e| MonarrError::Database(e.to_string()))?
                                            .filter_map(std::result::Result::ok)
                                            .collect();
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
                                                let _ = conn.execute(
                                                    "UPDATE subtitle_tracks SET path = ?2, updated_at = ?3 WHERE id = ?1",
                                                    params![tid, updated_path, now_s],
                                                );
                                                let _ = conn.execute(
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
                                                );
                                            }
                                        }
                                        Ok(())
                                    })
                                    .await;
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

fn merge_sidecar_rows(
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
mod tests {
    use super::*;
    use crate::providers::OpenSubtitlesV1Provider;
    use crate::subtitles::probe_container_embedded_subtitles;
    use crate::worker::get_postprocess_job;
    use monarr_core::{mediainfo_fingerprint, CatalogItem, MediaSubtitleTrack};
    use monarr_db::MediaFileEntry;
    use monarr_kernel::HttpClientPool;
    use tempfile::tempdir;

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
            catalog_item_id: "tv-1".into(),
            path: mkv_path.clone(),
            size_bytes: 8,
            dev: 1,
            ino: 1,
            quality_label: "WEB-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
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

        // Repeated dry_run scan hits 60s scan_cache even if DB changes.
        db.delete_catalog_item("tv-1").await.unwrap();
        let rep3 = module.scan_library(true).await.unwrap();
        assert_eq!(rep3.scanned_files, 1);

        // Non-dry-run bypasses and clears scan_cache.
        let rep4 = module.scan_library(false).await.unwrap();
        assert_eq!(rep4.scanned_files, 0);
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
            catalog_item_id: "mov-1".into(),
            path: movie_path.clone(),
            size_bytes: 29,
            dev: 1,
            ino: 1,
            quality_label: "1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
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
            catalog_item_id: "feed-1".into(),
            path: feed_path,
            size_bytes: 8,
            dev: 1,
            ino: 2,
            quality_label: "1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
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
            catalog_item_id: "mov-9".into(),
            path: movie_path,
            size_bytes: 11,
            dev: 1,
            ino: 9,
            quality_label: "1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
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
            catalog_item_id: "tv-1883".into(),
            path: mkv_path,
            size_bytes: 7,
            dev: 1,
            ino: 3,
            quality_label: "1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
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
            catalog_item_id: "mov-s".into(),
            path: mv,
            size_bytes: 2,
            dev: 1,
            ino: 1,
            quality_label: "1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        // 1. Mutation lock active -> sweep must skip cleanly.
        let locked_mod = SubtitleModule::new(db.clone(), vec!["en".into()])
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
}
