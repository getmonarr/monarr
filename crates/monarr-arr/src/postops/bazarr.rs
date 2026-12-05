use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use encoding_rs::{
    Encoding, EUC_KR, GBK, SHIFT_JIS, UTF_16BE, UTF_16LE, WINDOWS_1250, WINDOWS_1251, WINDOWS_1252,
    WINDOWS_1253, WINDOWS_1254, WINDOWS_1255, WINDOWS_1256,
};
use monarr_core::config::SubtitlesModuleConfig;
use monarr_core::{
    mediainfo_fingerprint, ArrModuleMeta, CatalogItem, EventBus, MediaInfoSummary, MediaKind,
    MediaSubtitleTrack, ModuleId, MonarrError, MonarrEvent, PostImportProcessor, Result,
    SafetyVerdict, SubtitleTrackState,
};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::Database;
use monarr_kernel::{
    validate_http_url, HostRateLimiter, HttpClientPool, LruCache, SharedAdmissionController,
};
use monarr_scoring::{parse_release, AudioFormat, MediaSource, Resolution, VideoCodec};
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader as XmlReader;
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

const OPENSUBTITLES_API_BASE: &str = "https://api.opensubtitles.com/api/v1";
const PODNAPISI_BASE: &str = "https://www.podnapisi.net";
const GESTDOWN_BASE: &str = "https://api.gestdown.info";
const MKV_PROBE_MAX_BYTES: usize = 1024 * 1024;
const MP4_MOOV_MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_SUBTITLE_BYTES: usize = 4 * 1024 * 1024;
const MAX_API_JSON_BYTES: usize = 512 * 1024;
const MOVIEHASH_CHUNK_BYTES: usize = 65_536;
const SCAN_CACHE_TTL: Duration = Duration::from_secs(60);
const SCAN_EMBEDDED_BUDGET_MS: u64 = 2_500;
const EMBEDDED_PROBE_CACHE_MAX_ENTRIES: usize = 10_000;
const GESTDOWN_SHOW_LRU_CAP: usize = 512;

static SIDECAR_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn fmt_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleScanReport {
    pub scanned_files: usize,
    pub missing_count: usize,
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
    pub present: Vec<SubtitleTrackState>,
    pub missing_languages: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SidecarRename {
    pub old_path: PathBuf,
    pub new_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum HearingImpairedRule {
    #[default]
    Exclude,
    Include,
    Only,
    Prefer,
}

impl HearingImpairedRule {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "include" => Self::Include,
            "only" => Self::Only,
            "prefer" => Self::Prefer,
            _ => Self::Exclude,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LanguageProfileSlot {
    pub lang: String,
    pub forced: bool,
    pub hi: HearingImpairedRule,
    pub audio_exclude: bool,
}

impl Default for LanguageProfileSlot {
    fn default() -> Self {
        Self {
            lang: "en".to_string(),
            forced: false,
            hi: HearingImpairedRule::Exclude,
            audio_exclude: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BazarrCandidate {
    pub provider: String,
    pub provider_sub_id: String,
    pub language: String,
    pub format: String,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub release_name: String,
    pub uploader: Option<String>,
    pub download_count: u64,
    pub moviehash_match: bool,
    pub imdb_match: bool,
    pub tmdb_match: bool,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub year: Option<u16>,
    pub download_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BazarrScoredCandidate {
    pub candidate: BazarrCandidate,
    pub score_pct: i32,
    pub total_points: i32,
    pub max_points: i32,
    pub disqualified_reason: Option<String>,
    pub blacklisted: bool,
    pub release_group_matched: bool,
    pub source_matched: bool,
}

/// Arguments for [`BazarrEngine::blacklist_subtitle`].
#[derive(Debug, Clone, Copy)]
pub struct SubtitleBlacklistEntry<'a> {
    pub media_file_id: &'a str,
    pub catalog_item_id: &'a str,
    pub provider: &'a str,
    pub provider_sub_id: &'a str,
    pub language: &'a str,
    pub release_name: Option<&'a str>,
    pub reason: &'a str,
}

/// Search terms for [`BazarrEngine::search_podnapisi_xml`].
#[derive(Debug, Clone, Copy)]
pub struct PodnapisiQuery<'a> {
    pub title: &'a str,
    pub year: Option<u16>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub language: &'a str,
    pub moviehash: Option<&'a str>,
}

/// `(catalog_item_id, release_group, scene_name, edition, year)` for one media file.
type MediaFileMetaRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<u16>,
);

/// Embedded-subtitle probe results keyed by media_file_id: `(size_bytes, tracks)`.
type EmbeddedProbeCache = Arc<Mutex<HashMap<String, (u64, Vec<SubtitleTrackState>)>>>;

#[derive(Debug, Clone)]
struct CachedJwt {
    token: String,
    base_url: Option<String>,
    expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default)]
struct ProviderSecrets {
    opensubtitles_api_key: Option<String>,
    opensubtitles_username: Option<String>,
    opensubtitles_password: Option<String>,
    subdl_api_key: Option<String>,
    podnapisi_username: Option<String>,
    podnapisi_password: Option<String>,
    addic7ed_username: Option<String>,
    addic7ed_password: Option<String>,
}

/// Subtitle Manager (Bazarr) consuming `0020` MediaInfo caches, `0021` language profiles &
/// `postprocess_jobs`, multi-provider search + `monarr-scoring` release matching,
/// OpenSubtitles 64-bit `moviehash`, `encoding_rs` UTF-8 normalization, and atomic sidecar writes.
#[derive(Clone)]
pub struct BazarrEngine {
    db: Database,
    languages: Arc<RwLock<Vec<String>>>,
    api_key: Arc<RwLock<Option<String>>>,
    secrets: Arc<RwLock<ProviderSecrets>>,
    subtitles_cfg: Arc<RwLock<SubtitlesModuleConfig>>,
    http: reqwest::Client,
    http_pool: HttpClientPool,
    rate_limiter: HostRateLimiter,
    events: Option<EventBus>,
    api_base_url: Option<String>,
    allow_private_endpoints: bool,
    scan_cache: Arc<Mutex<Option<(Instant, SubtitleScanReport)>>>,
    embedded_probe_cache: EmbeddedProbeCache,
    jwt_cache: Arc<RwLock<Option<CachedJwt>>>,
    gestdown_show_cache: Arc<Mutex<LruCache<u64, String>>>,
    admission: Option<SharedAdmissionController>,
    wakeup_notify: Arc<RwLock<Option<Arc<tokio::sync::Notify>>>>,
}

impl BazarrEngine {
    pub fn new(db: Database, languages: Vec<String>) -> Self {
        let langs = if languages.is_empty() {
            vec!["en".to_string()]
        } else {
            languages
        };
        let http_pool = HttpClientPool::default();
        let http = http_pool.no_proxy().clone();
        Self {
            db,
            languages: Arc::new(RwLock::new(langs)),
            api_key: Arc::new(RwLock::new(None)),
            secrets: Arc::new(RwLock::new(ProviderSecrets::default())),
            subtitles_cfg: Arc::new(RwLock::new(SubtitlesModuleConfig::default())),
            http,
            http_pool,
            rate_limiter: HostRateLimiter::new(120, 10),
            events: None,
            api_base_url: None,
            allow_private_endpoints: false,
            scan_cache: Arc::new(Mutex::new(None)),
            embedded_probe_cache: Arc::new(Mutex::new(HashMap::new())),
            jwt_cache: Arc::new(RwLock::new(None)),
            gestdown_show_cache: Arc::new(Mutex::new(LruCache::new(GESTDOWN_SHOW_LRU_CAP))),
            admission: None,
            wakeup_notify: Arc::new(RwLock::new(None)),
        }
    }

    pub fn with_wakeup_notify(self, notify: Arc<tokio::sync::Notify>) -> Self {
        self.set_wakeup_notify(notify);
        self
    }

    pub fn set_wakeup_notify(&self, notify: Arc<tokio::sync::Notify>) {
        if let Ok(mut g) = self.wakeup_notify.write() {
            *g = Some(notify);
        }
    }

    fn notify_wakeup(&self) {
        if let Ok(g) = self.wakeup_notify.read() {
            if let Some(ref n) = *g {
                n.notify_one();
            }
        }
    }

    pub fn with_events(mut self, events: EventBus) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_api_key(self, key: Option<String>) -> Self {
        let clean = key.filter(|s| !s.trim().is_empty());
        if let Ok(mut guard) = self.api_key.write() {
            *guard = clean.clone();
        }
        if let Ok(mut guard) = self.secrets.write() {
            guard.opensubtitles_api_key = clean;
        }
        self
    }

    pub fn with_opensubtitles_login(
        self,
        username: Option<String>,
        password: Option<String>,
    ) -> Self {
        if let Ok(mut guard) = self.secrets.write() {
            guard.opensubtitles_username = username.filter(|s| !s.trim().is_empty());
            guard.opensubtitles_password = password.filter(|s| !s.trim().is_empty());
        }
        self
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_provider_secrets(
        self,
        opensubtitles_api_key: Option<String>,
        opensubtitles_username: Option<String>,
        opensubtitles_password: Option<String>,
        subdl_api_key: Option<String>,
        podnapisi_username: Option<String>,
        podnapisi_password: Option<String>,
        addic7ed_username: Option<String>,
        addic7ed_password: Option<String>,
    ) -> Self {
        let clean = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
        let os_key = clean(opensubtitles_api_key);
        if let Ok(mut guard) = self.api_key.write() {
            *guard = os_key.clone();
        }
        if let Ok(mut guard) = self.secrets.write() {
            guard.opensubtitles_api_key = os_key;
            guard.opensubtitles_username = clean(opensubtitles_username);
            guard.opensubtitles_password = clean(opensubtitles_password);
            guard.subdl_api_key = clean(subdl_api_key);
            guard.podnapisi_username = clean(podnapisi_username);
            guard.podnapisi_password = clean(podnapisi_password);
            guard.addic7ed_username = clean(addic7ed_username);
            guard.addic7ed_password = clean(addic7ed_password);
        }
        self
    }

    pub fn with_subtitles_config(self, cfg: SubtitlesModuleConfig) -> Self {
        if let Ok(mut guard) = self.subtitles_cfg.write() {
            *guard = cfg;
        }
        self
    }

    pub fn with_admission_controller(mut self, admission: SharedAdmissionController) -> Self {
        self.admission = Some(admission);
        self
    }

    pub fn with_api_base_url(mut self, base: String) -> Self {
        let allow_priv = base.starts_with("http://127.0.0.1")
            || base.starts_with("http://localhost")
            || base.starts_with("http://[::1]");
        self.api_base_url = Some(base);
        self.allow_private_endpoints = allow_priv;
        self
    }

    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http = client;
        self
    }

    pub fn http_pool(&self) -> &HttpClientPool {
        &self.http_pool
    }

    pub fn update_config(&self, languages: Vec<String>, api_key: Option<String>) {
        if let Ok(mut guard) = self.languages.write() {
            *guard = if languages.is_empty() {
                vec!["en".to_string()]
            } else {
                languages
            };
        }
        let clean = api_key.filter(|s| !s.trim().is_empty());
        if let Ok(mut guard) = self.api_key.write() {
            *guard = clean.clone();
        }
        if let Ok(mut guard) = self.secrets.write() {
            guard.opensubtitles_api_key = clean;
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

    fn current_api_key(&self) -> Option<String> {
        self.api_key
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    fn current_secrets(&self) -> ProviderSecrets {
        self.secrets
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

    pub(crate) fn parse_sidecars_from_names(
        media_file_id: &str,
        stem: &str,
        file_names: &[String],
    ) -> Vec<SubtitleTrackState> {
        let mut tracks = Vec::new();
        for fname in file_names {
            let ext = Path::new(fname)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if !matches!(ext.as_str(), "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx") {
                continue;
            }
            let without_ext_len = fname.len().saturating_sub(ext.len() + 1);
            let Some(without_ext) = fname.get(..without_ext_len) else {
                continue;
            };
            if !without_ext.starts_with(stem) {
                continue;
            }
            let suffix = &without_ext[stem.len()..];
            if !suffix.is_empty() && !suffix.starts_with('.') {
                continue;
            }
            let parts: Vec<&str> = suffix.split('.').filter(|s| !s.is_empty()).collect();
            let lower_parts: Vec<String> = parts.iter().map(|s| s.to_ascii_lowercase()).collect();
            let forced = lower_parts.iter().any(|p| p == "forced");
            let sdh = lower_parts
                .iter()
                .any(|p| matches!(p.as_str(), "sdh" | "hi" | "cc"));
            let valid_tokens = lower_parts.iter().all(|p| {
                matches!(
                    p.as_str(),
                    "forced" | "sdh" | "hi" | "cc" | "default" | "signs" | "songs" | "full"
                ) || ((2..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphabetic()))
                    || (p.contains('-')
                        && p.split('-')
                            .next()
                            .is_some_and(|x| (2..=3).contains(&x.len())))
            });
            if !valid_tokens {
                continue;
            }
            let lang = parts
                .iter()
                .filter(|p| {
                    let lc = p.to_ascii_lowercase();
                    !matches!(
                        lc.as_str(),
                        "forced" | "sdh" | "hi" | "cc" | "default" | "signs" | "songs" | "full"
                    )
                })
                .find(|p| {
                    let base = p.split('-').next().unwrap_or(p);
                    (2..=3).contains(&base.len()) && base.bytes().all(|b| b.is_ascii_alphabetic())
                })
                .map(|s| normalize_lang_code(s))
                .unwrap_or_else(|| "und".to_string());
            tracks.push(SubtitleTrackState {
                media_file_id: media_file_id.to_string(),
                language: lang,
                forced,
                hearing_impaired: sdh,
                // Honest default: disk sidecars are NOT assumed synced unless sync succeeded.
                synced: false,
                provider: Some("sidecar".to_string()),
                id: None,
                path: None,
                format: Some(ext),
                score: None,
                hash_matched: false,
                sync_engine: Some("none".to_string()),
                sync_offset_ms: None,
                sync_error: None,
            });
        }
        tracks
    }

    pub fn probe_embedded_subtitle_languages(
        media_file_id: &str,
        video_path: &Path,
    ) -> Vec<SubtitleTrackState> {
        let Ok(mut file) = std::fs::File::open(video_path) else {
            return Vec::new();
        };
        let mut head = [0u8; 16];
        let Ok(n) = file.read(&mut head) else {
            return Vec::new();
        };
        if n < 12 {
            return Vec::new();
        }
        if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
            if file.seek(SeekFrom::Start(0)).is_err() {
                return Vec::new();
            }
            let mut buf = Vec::new();
            let mut limited = file.take(MKV_PROBE_MAX_BYTES as u64);
            if limited.read_to_end(&mut buf).is_err() {
                return Vec::new();
            }
            probe_mkv_subtitles(media_file_id, &buf)
        } else if &head[4..8] == b"ftyp" {
            probe_mp4_subtitles_seek(media_file_id, &mut file)
        } else {
            Vec::new()
        }
    }

    pub fn detect_sidecars(
        &self,
        media_file_id: &str,
        video_path: &Path,
    ) -> Vec<SubtitleTrackState> {
        let mut tracks = Vec::new();
        if let (Some(parent), Some(stem)) = (
            video_path.parent(),
            video_path.file_stem().and_then(|s| s.to_str()),
        ) {
            if let Ok(rd) = std::fs::read_dir(parent) {
                let file_names: Vec<String> = rd
                    .flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect();
                tracks.extend(Self::parse_sidecars_from_names(
                    media_file_id,
                    stem,
                    &file_names,
                ));
            }
        }
        tracks.extend(Self::probe_embedded_subtitle_languages(
            media_file_id,
            video_path,
        ));
        tracks
    }

    /// Resolve embedded subtitle tracks from `0020` `media_file_details` cache first,
    /// avoiding redundant disk probing when the `(dev, ino, size, mtime)` fingerprint matches.
    async fn resolve_embedded_tracks_for_scan(
        &self,
        media_file_id: &str,
        video_path: &Path,
        size_bytes: u64,
        cached_mediainfo: Option<(&str, Option<&str>)>,
    ) -> (Vec<SubtitleTrackState>, Vec<String>, bool) {
        let current_fp = compute_file_fingerprint(video_path);
        if let Some((json_str, stored_fp)) = cached_mediainfo {
            let fp_ok = match (&current_fp, stored_fp) {
                (Some(cur), Some(st)) => cur == st,
                (None, _) => true,
                _ => false,
            };
            if fp_ok {
                if let Ok(summary) = serde_json::from_str::<MediaInfoSummary>(json_str) {
                    let tracks = summary
                        .subtitle_tracks
                        .into_iter()
                        .map(|t| SubtitleTrackState {
                            media_file_id: media_file_id.to_string(),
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
                            format: Some(t.codec),
                            score: None,
                            hash_matched: false,
                            sync_engine: Some("embedded".to_string()),
                            sync_offset_ms: None,
                            sync_error: None,
                        })
                        .collect();
                    let audio_langs = summary
                        .audio_languages
                        .into_iter()
                        .map(|l| normalize_lang_code(&l))
                        .collect();
                    return (tracks, audio_langs, true);
                }
            }
        }

        let cached_tracks = self.embedded_probe_cache.lock().ok().and_then(|guard| {
            guard.get(media_file_id).and_then(|(sz, tracks)| {
                if *sz == size_bytes {
                    Some(tracks.clone())
                } else {
                    None
                }
            })
        });
        if let Some(tracks) = cached_tracks {
            return (tracks, Vec::new(), true);
        }

        let mf_id = media_file_id.to_string();
        let path = video_path.to_path_buf();
        let tracks = tokio::task::spawn_blocking(move || {
            Self::probe_embedded_subtitle_languages(&mf_id, &path)
        })
        .await
        .unwrap_or_default();

        if let Ok(mut guard) = self.embedded_probe_cache.lock() {
            if guard.len() >= EMBEDDED_PROBE_CACHE_MAX_ENTRIES {
                guard.clear();
            }
            guard.insert(media_file_id.to_string(), (size_bytes, tracks.clone()));
        }

        // Persist probed tracks into 0020 media_file_details cache so subsequent scans hit 100%.
        let summary = MediaInfoSummary {
            probe_source: "container_header".to_string(),
            subtitle_languages: tracks.iter().map(|t| t.language.clone()).collect(),
            subtitle_tracks: tracks
                .iter()
                .enumerate()
                .map(|(idx, t)| MediaSubtitleTrack {
                    stream_index: idx as u32,
                    codec: t.format.clone().unwrap_or_else(|| "subrip".to_string()),
                    language: Some(t.language.clone()),
                    title: None,
                    default: false,
                    forced: t.forced,
                    hearing_impaired: t.hearing_impaired,
                })
                .collect(),
            ..Default::default()
        };
        if let Ok(summary_json) = serde_json::to_string(&summary) {
            let mf_save = media_file_id.to_string();
            let now_s = fmt_utc(Utc::now());
            let _ = self
                .db
                .with_conn(move |conn| {
                    conn.execute(
                        "UPDATE media_file_details
                         SET mediainfo_json = ?2,
                             mediainfo_probed_at = ?3,
                             mediainfo_fingerprint = ?4,
                             updated_at = ?3
                         WHERE media_file_id = ?1",
                        params![mf_save, summary_json, now_s, current_fp],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                })
                .await;
        }

        (tracks, Vec::new(), false)
    }

    async fn load_effective_profile_slots(
        &self,
        catalog_item_id: &str,
    ) -> Option<(
        Vec<LanguageProfileSlot>,
        Option<String>,
        Vec<String>,
        Vec<String>,
    )> {
        let cid = catalog_item_id.to_string();
        let row: Option<(String, String, Option<String>, String, String, bool)> = self
            .db
            .with_conn(move |conn| {
                let binding: Option<(Option<String>, i64)> = conn
                    .query_row(
                        "SELECT profile_id, disabled FROM item_subtitle_profiles WHERE catalog_item_id = ?1",
                        params![cid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if let Some((_, disabled)) = binding {
                    if disabled != 0 {
                        return Ok(Some((
                            String::new(),
                            String::new(),
                            None,
                            String::new(),
                            String::new(),
                            true,
                        )));
                    }
                }
                let pid = binding.and_then(|(p, _)| p);
                let prof = if let Some(ref p_id) = pid {
                    conn.query_row(
                        "SELECT id, items_json, cutoff_lang, must_contain_json, must_not_contain_json
                         FROM subtitle_language_profiles WHERE id = ?1",
                        params![p_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, false)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                } else {
                    // Only apply a DB default profile automatically if the user customized it
                    // (not the untouched 'default-en' seed when engine.languages was configured).
                    conn.query_row(
                        "SELECT id, items_json, cutoff_lang, must_contain_json, must_not_contain_json
                         FROM subtitle_language_profiles
                         WHERE id != 'default-en' OR updated_at != created_at
                         ORDER BY is_default DESC, created_at ASC LIMIT 1",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, false)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                };
                Ok(prof)
            })
            .await
            .ok()
            .flatten();

        if let Some((_id, items_s, cutoff, must_c_s, must_nc_s, disabled)) = row {
            if disabled {
                return None;
            }
            let slots: Vec<LanguageProfileSlot> =
                serde_json::from_str(&items_s).unwrap_or_default();
            if !slots.is_empty() {
                let must_c: Vec<String> = serde_json::from_str(&must_c_s).unwrap_or_default();
                let must_nc: Vec<String> = serde_json::from_str(&must_nc_s).unwrap_or_default();
                return Some((slots, cutoff, must_c, must_nc));
            }
        }
        let langs = self.current_languages();
        let slots = langs
            .into_iter()
            .map(|l| LanguageProfileSlot {
                lang: normalize_lang_code(&l),
                forced: false,
                hi: HearingImpairedRule::Exclude,
                audio_exclude: false,
            })
            .collect();
        Some((slots, None, Vec::new(), Vec::new()))
    }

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

        let video_ids: HashSet<String> = catalog
            .into_iter()
            .filter(|c| {
                matches!(c.kind, MediaKind::Tv | MediaKind::Movie | MediaKind::Adult)
                    || (c.kind == MediaKind::ChannelFeed && explicit_profile_items.contains(&c.id))
            })
            .map(|c| c.id)
            .collect();

        let video_files: Vec<_> = files
            .into_iter()
            .filter(|f| video_ids.contains(&f.catalog_item_id))
            .collect();

        // Batch-load 0020 MediaInfo cache for all files in a single SQLite read.
        let mediainfo_map: HashMap<String, (Option<String>, Option<String>)> = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT media_file_id, mediainfo_json, mediainfo_fingerprint
                         FROM media_file_details
                         WHERE mediainfo_json IS NOT NULL",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut map = HashMap::new();
                for r in rows {
                    let (id, j, fp) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                    map.insert(id, (j, fp));
                }
                Ok(map)
            })
            .await
            .unwrap_or_default();

        let langs = self.current_languages();
        let norm_langs: Vec<String> = langs.iter().map(|l| normalize_lang_code(l)).collect();
        let probe_started = Instant::now();
        let mut dir_cache: HashMap<PathBuf, Vec<String>> = HashMap::new();
        let mut scanned = Vec::with_capacity(video_files.len());
        let mut truncated_embedded_probes = false;

        for f in video_files {
            let mut present = match (f.path.parent(), f.path.file_stem().and_then(|s| s.to_str())) {
                (Some(parent), Some(stem)) => {
                    let names = dir_cache.entry(parent.to_path_buf()).or_insert_with(|| {
                        std::fs::read_dir(parent)
                            .ok()
                            .into_iter()
                            .flat_map(|rd| {
                                rd.flatten()
                                    .filter_map(|e| e.file_name().into_string().ok())
                            })
                            .collect()
                    });
                    Self::parse_sidecars_from_names(&f.id, stem, names)
                }
                _ => Vec::new(),
            };

            let slots_opt = self.load_effective_profile_slots(&f.catalog_item_id).await;
            let wanted_slots = match slots_opt {
                Some((slots, cutoff, _, _)) => (slots, cutoff),
                None => {
                    scanned.push((f, present, Vec::new()));
                    continue;
                }
            };

            let sidecars_cover_all = !norm_langs.is_empty()
                && wanted_slots.0.iter().all(|slot| {
                    let nl = normalize_lang_code(&slot.lang);
                    present
                        .iter()
                        .any(|t| normalize_lang_code(&t.language) == nl && t.forced == slot.forced)
                });

            let mut audio_langs = Vec::new();
            if !sidecars_cover_all {
                let cached_entry = mediainfo_map
                    .get(&f.id)
                    .and_then(|(j, fp)| j.as_deref().map(|js| (js, fp.as_deref())));
                if cached_entry.is_none()
                    && probe_started.elapsed().as_millis() as u64 >= SCAN_EMBEDDED_BUDGET_MS
                {
                    truncated_embedded_probes = true;
                } else {
                    let (emb_tracks, aud, _) = self
                        .resolve_embedded_tracks_for_scan(
                            &f.id,
                            &f.path,
                            f.size_bytes,
                            cached_entry,
                        )
                        .await;
                    present.extend(emb_tracks);
                    audio_langs = aud;
                }
            }

            let cutoff_norm = wanted_slots.1.as_deref().map(normalize_lang_code);
            let mut missing_languages = Vec::new();
            for slot in &wanted_slots.0 {
                let norm = normalize_lang_code(&slot.lang);
                if slot.audio_exclude && !slot.forced && audio_langs.contains(&norm) {
                    continue;
                }
                let satisfied = present.iter().any(|t| {
                    normalize_lang_code(&t.language) == norm
                        && t.forced == slot.forced
                        && match slot.hi {
                            HearingImpairedRule::Exclude => !t.hearing_impaired,
                            HearingImpairedRule::Only => t.hearing_impaired,
                            HearingImpairedRule::Include | HearingImpairedRule::Prefer => true,
                        }
                });
                if satisfied {
                    if cutoff_norm.as_deref() == Some(norm.as_str()) {
                        break;
                    }
                } else {
                    missing_languages.push(norm);
                }
            }
            scanned.push((f, present, missing_languages));
        }

        let now = Utc::now();
        let now_s = fmt_utc(now);
        let mut items = Vec::with_capacity(scanned.len());
        let mut missing_count = 0usize;
        let mut jobs_to_enqueue: Vec<(String, String, String, Value)> = Vec::new();

        let ep_coords_by_mf: HashMap<String, (Option<i32>, Option<i32>)> =
            if scanned.iter().any(|(_, _, missing)| !missing.is_empty()) {
                self.db
                    .with_conn(|conn| {
                        let mut stmt = conn
                        .prepare(
                            "SELECT json_extract(domain_meta, '$.episode_file_id'), season, episode
                             FROM catalog_nodes
                             WHERE node_kind = 'episode'
                               AND json_extract(domain_meta, '$.episode_file_id') IS NOT NULL",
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

        for (f, present, missing_languages) in scanned {
            if !missing_languages.is_empty() {
                missing_count += 1;
                let (season, episode) = ep_coords_by_mf.get(&f.id).copied().unwrap_or((None, None));
                jobs_to_enqueue.push((
                    format!("bazarr:fetch:{}", f.id),
                    f.catalog_item_id.clone(),
                    f.id.clone(),
                    json!({
                        "missing_languages": missing_languages,
                        "season": season,
                        "episode": episode,
                    }),
                ));
            }
            items.push(SubtitleFileStatus {
                media_file_id: f.id,
                catalog_item_id: f.catalog_item_id,
                path: f.path.to_string_lossy().to_string(),
                present,
                missing_languages,
            });
        }

        if !jobs_to_enqueue.is_empty() {
            let status_s = if dry_run { "planned" } else { "queued" };
            let enqueued_ok = self
                .db
                .with_conn(move |conn| {
                    let tx = conn
                        .unchecked_transaction()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for (id, cid, mfid, detail) in jobs_to_enqueue {
                        let detail_s = serde_json::to_string(&detail)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        tx.execute(
                            "INSERT INTO postprocess_jobs (
                                id, module_id, catalog_item_id, media_file_id, job_kind, status,
                                priority, attempts, max_attempts, next_run_at,
                                inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                             ) VALUES (?1, 'subtitles', ?2, ?3, 'subtitle_fetch', ?4, 70, 0, 5, ?5, 1, ?6, ?7, '{}', ?5, ?5)
                             ON CONFLICT(id) DO UPDATE SET
                                status = CASE
                                    WHEN postprocess_jobs.status IN ('queued', 'running') THEN postprocess_jobs.status
                                    ELSE excluded.status
                                END,
                                dry_run = CASE
                                    WHEN postprocess_jobs.status IN ('queued', 'running') THEN postprocess_jobs.dry_run
                                    ELSE excluded.dry_run
                                END,
                                detail_json = excluded.detail_json,
                                updated_at = excluded.updated_at",
                            params![id, cid, mfid, status_s, now_s, i64::from(dry_run), detail_s],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                })
                .await
                .is_ok();
            if enqueued_ok && !dry_run {
                self.notify_wakeup();
            }
        }

        let report = SubtitleScanReport {
            scanned_files: items.len(),
            missing_count,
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

    async fn ensure_opensubtitles_jwt(
        &self,
        base: &str,
        api_key: &str,
    ) -> Option<(String, Option<String>)> {
        let secrets = self.current_secrets();
        let (Some(username), Some(password)) = (
            secrets.opensubtitles_username,
            secrets.opensubtitles_password,
        ) else {
            return None;
        };
        if let Ok(guard) = self.jwt_cache.read() {
            if let Some(ref c) = *guard {
                if c.expires_at > Utc::now() + ChronoDuration::minutes(5) {
                    return Some((c.token.clone(), c.base_url.clone()));
                }
            }
        }
        let login_url = format!("{base}/login");
        let parsed = validate_http_url(&login_url, self.allow_private_endpoints).ok()?;
        self.rate_limiter.acquire_for_url(&parsed).await;
        let resp = self
            .http
            .post(parsed)
            .header("Api-Key", api_key)
            .header(USER_AGENT, concat!("Monarr v", env!("CARGO_PKG_VERSION")))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .json(&json!({ "username": username, "password": password }))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let val: Value = resp.json().await.ok()?;
        let token = val.get("token").and_then(Value::as_str)?.to_string();
        let resolved_base = val.get("base_url").and_then(Value::as_str).map(|b| {
            if b.starts_with("http") {
                b.trim_end_matches('/').to_string()
            } else {
                format!("https://{}/api/v1", b.trim_end_matches('/'))
            }
        });
        if let Ok(mut guard) = self.jwt_cache.write() {
            *guard = Some(CachedJwt {
                token: token.clone(),
                base_url: resolved_base.clone(),
                expires_at: Utc::now() + ChronoDuration::hours(23),
            });
        }
        Some((token, resolved_base))
    }

    async fn record_provider_quota_state(
        &self,
        provider: &str,
        remaining: Option<i32>,
        reset_at: Option<&str>,
        backoff_secs: Option<i64>,
        err: Option<&str>,
    ) {
        let prov = provider.to_string();
        let reset_s = reset_at.map(str::to_string);
        let err_s = err.map(str::to_string);
        let now = Utc::now();
        let now_s = fmt_utc(now);
        let backoff_s = backoff_secs.map(|s| fmt_utc(now + ChronoDuration::seconds(s.max(1))));
        let _ = self
            .db
            .with_conn(move |conn| {
                let fail_delta = i64::from(err_s.is_some());
                conn.execute(
                    "INSERT INTO subtitle_provider_state (
                        provider, enabled, daily_remaining, daily_reset_at, backoff_until,
                        consecutive_fails, last_error, last_success_at, updated_at
                     ) VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(provider) DO UPDATE SET
                        daily_remaining = COALESCE(excluded.daily_remaining, subtitle_provider_state.daily_remaining),
                        daily_reset_at = COALESCE(excluded.daily_reset_at, subtitle_provider_state.daily_reset_at),
                        backoff_until = excluded.backoff_until,
                        consecutive_fails = CASE WHEN ?5 = 0 THEN 0 ELSE subtitle_provider_state.consecutive_fails + 1 END,
                        last_error = excluded.last_error,
                        last_success_at = COALESCE(excluded.last_success_at, subtitle_provider_state.last_success_at),
                        updated_at = excluded.updated_at",
                    params![
                        prov,
                        remaining,
                        reset_s,
                        backoff_s,
                        fail_delta,
                        err_s,
                        if err_s.is_none() { Some(now_s.clone()) } else { None },
                        now_s,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await;
    }

    async fn load_blacklisted_ids(&self, media_file_id: &str) -> HashSet<(String, String)> {
        let mf = media_file_id.to_string();
        self.db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT provider, provider_sub_id FROM subtitle_blacklist WHERE media_file_id = ?1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![mf], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = HashSet::new();
                for r in rows {
                    out.insert(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
            .unwrap_or_default()
    }

    /// Add a subtitle candidate/track to `subtitle_blacklist` and optionally delete its sidecar file.
    pub async fn blacklist_subtitle(&self, entry: SubtitleBlacklistEntry<'_>) -> Result<()> {
        let SubtitleBlacklistEntry {
            media_file_id,
            catalog_item_id,
            provider,
            provider_sub_id,
            language,
            release_name,
            reason,
        } = entry;
        let mf = media_file_id.to_string();
        let cid = catalog_item_id.to_string();
        let prov = provider.to_string();
        let sub_id = provider_sub_id.to_string();
        let lang = normalize_lang_code(language);
        let rel = release_name.map(str::to_string);
        let rsn = reason.to_string();
        let now_s = fmt_utc(Utc::now());
        let id = Uuid::new_v4().to_string();
        let hist_id = Uuid::new_v4().to_string();

        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO subtitle_blacklist (
                        id, media_file_id, catalog_item_id, provider, provider_sub_id,
                        language, release_name, reason, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(media_file_id, provider, provider_sub_id) DO UPDATE SET
                        reason = excluded.reason",
                    params![id, mf, cid, prov, sub_id, lang, rel, rsn, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                conn.execute(
                    "INSERT INTO subtitle_history (
                        id, catalog_item_id, media_file_id, action, language, forced,
                        hearing_impaired, provider, provider_sub_id, detail_json, created_at
                     ) VALUES (?1, ?2, ?3, 'blacklisted', ?4, 0, 0, ?5, ?6, ?7, ?8)",
                    params![
                        hist_id,
                        cid,
                        mf,
                        lang,
                        prov,
                        sub_id,
                        json!({ "reason": rsn }).to_string(),
                        now_s,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn fetch_missing_for_file(
        &self,
        media_file_id: &str,
        video_path: &Path,
        title: &str,
        dry_run: bool,
    ) -> Result<Vec<String>> {
        let Some(api_key) = self.current_api_key() else {
            return Ok(Vec::new());
        };
        let path_owned = video_path.to_path_buf();
        let id_owned = media_file_id.to_string();
        let eng_clone = self.clone();
        let present =
            tokio::task::spawn_blocking(move || eng_clone.detect_sidecars(&id_owned, &path_owned))
                .await
                .map_err(|e| MonarrError::Internal(format!("subtitle inspect failed: {e}")))?;

        let missing: Vec<String> = self
            .current_languages()
            .into_iter()
            .filter(|lang| {
                let norm = normalize_lang_code(lang);
                !present
                    .iter()
                    .any(|t| normalize_lang_code(&t.language) == norm)
            })
            .collect();
        if missing.is_empty() {
            return Ok(Vec::new());
        }

        let base = self
            .api_base_url
            .as_deref()
            .unwrap_or(OPENSUBTITLES_API_BASE)
            .trim_end_matches('/');
        let query = if title.trim().is_empty() {
            video_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("video")
                .to_string()
        } else {
            title.trim().to_string()
        };

        // Load optional media_file_details + external_ids for moviehash & scoring enrichment.
        let path_for_hash = video_path.to_path_buf();
        let hash_pair =
            tokio::task::spawn_blocking(move || compute_opensubtitles_moviehash(&path_for_hash))
                .await
                .ok()
                .and_then(Result::ok);

        let mf_lookup = media_file_id.to_string();
        let meta_row: Option<MediaFileMetaRow> =
            self.db
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT mf.catalog_item_id, mfd.release_group, mfd.scene_name, mfd.edition, ci.year
                         FROM media_files mf
                         INNER JOIN catalog_items ci ON ci.id = mf.catalog_item_id
                         LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                         WHERE mf.id = ?1",
                        params![mf_lookup],
                        |r| {
                            let y: Option<i64> = r.get(4)?;
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                y.and_then(|v| u16::try_from(v).ok()),
                            ))
                        },
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await
                .ok()
                .flatten();

        let blacklist = self.load_blacklisted_ids(media_file_id).await;
        let video_ref_name = meta_row
            .as_ref()
            .and_then(|m| m.2.clone())
            .or_else(|| {
                video_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| query.clone());
        let video_parsed = parse_release(&video_ref_name);
        let release_group = meta_row
            .as_ref()
            .and_then(|m| m.1.clone())
            .or_else(|| video_parsed.release_group.clone());

        let mut acquired = Vec::new();
        for lang in missing {
            let norm_lang = normalize_lang_code(&lang);
            let encoded_query =
                percent_encoding::utf8_percent_encode(&query, percent_encoding::NON_ALPHANUMERIC)
                    .to_string();
            let mut search_url =
                format!("{base}/subtitles?query={encoded_query}&languages={norm_lang}");
            if let Some((ref mh, msz)) = hash_pair {
                search_url.push_str(&format!("&moviehash={mh}&moviebytesize={msz}"));
            }

            let Ok(validated_search) = validate_http_url(&search_url, self.allow_private_endpoints)
            else {
                continue;
            };
            self.rate_limiter.acquire_for_url(&validated_search).await;

            let search_resp = match self
                .http
                .get(validated_search)
                .header("Api-Key", &api_key)
                .header(USER_AGENT, concat!("Monarr v", env!("CARGO_PKG_VERSION")))
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => r,
                Ok(r) if r.status().as_u16() == 406 || r.status().as_u16() == 429 => {
                    self.record_provider_quota_state(
                        "opensubtitles",
                        Some(0),
                        None,
                        Some(900),
                        Some(&format!("HTTP {}", r.status())),
                    )
                    .await;
                    continue;
                }
                Ok(r) => {
                    warn!(lang = %norm_lang, status = %r.status(), "OpenSubtitles search non-2xx");
                    continue;
                }
                Err(e) => {
                    debug!(lang = %norm_lang, error = %e, "OpenSubtitles search failed");
                    continue;
                }
            };

            let val: Value = match search_resp.json().await {
                Ok(v) => v,
                Err(_) => continue,
            };

            let candidates = parse_opensubtitles_candidates(&val, &norm_lang, &query);
            let mut scored = score_candidates_with_monarr_scoring(
                &query,
                meta_row.as_ref().and_then(|m| m.4),
                video_parsed.season.and_then(|s| i32::try_from(s).ok()),
                video_parsed.episode.and_then(|e| i32::try_from(e).ok()),
                &video_ref_name,
                release_group.as_deref(),
                meta_row.as_ref().and_then(|m| m.3.as_deref()),
                false,
                HearingImpairedRule::Exclude,
                candidates,
                &blacklist,
            );
            scored.retain(|s| !s.blacklisted && s.disqualified_reason.is_none());
            let Some(best) = scored.first() else {
                continue;
            };
            let Ok(file_id) = best.candidate.download_ref.parse::<u64>() else {
                continue;
            };

            if dry_run {
                acquired.push(norm_lang);
                continue;
            }

            let jwt = self.ensure_opensubtitles_jwt(base, &api_key).await;
            let dl_base = jwt.as_ref().and_then(|(_, b)| b.as_deref()).unwrap_or(base);
            let Ok(validated_dl) =
                validate_http_url(&format!("{dl_base}/download"), self.allow_private_endpoints)
            else {
                continue;
            };
            let mut dl_req = self
                .http
                .post(validated_dl)
                .header("Api-Key", &api_key)
                .header(USER_AGENT, concat!("Monarr v", env!("CARGO_PKG_VERSION")))
                .json(&json!({ "file_id": file_id }));
            if let Some((ref tok, _)) = jwt {
                if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {tok}")) {
                    dl_req = dl_req.header(AUTHORIZATION, hv);
                }
            }

            let dl_resp = match dl_req.send().await {
                Ok(r) if r.status().is_success() => r,
                Ok(r) if r.status().as_u16() == 406 || r.status().as_u16() == 429 => {
                    self.record_provider_quota_state(
                        "opensubtitles",
                        Some(0),
                        None,
                        Some(3600),
                        Some(&format!("HTTP {}", r.status())),
                    )
                    .await;
                    continue;
                }
                _ => continue,
            };
            let dl_val: Value = match dl_resp.json().await {
                Ok(v) => v,
                Err(_) => continue,
            };
            let remaining = dl_val
                .get("remaining")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok());
            let reset_utc = dl_val.get("reset_time_utc").and_then(Value::as_str);
            self.record_provider_quota_state("opensubtitles", remaining, reset_utc, None, None)
                .await;

            let Some(link) = dl_val.get("link").and_then(Value::as_str) else {
                continue;
            };
            let resolved_link = if link.starts_with('/') {
                format!("{base}{link}")
            } else {
                link.to_string()
            };
            let Ok(validated_link) =
                validate_http_url(&resolved_link, self.allow_private_endpoints)
            else {
                continue;
            };
            let bytes = match self.http.get(validated_link).send().await {
                Ok(r) if r.status().is_success() => match r.bytes().await {
                    Ok(b) if b.len() <= MAX_SUBTITLE_BYTES => b,
                    _ => continue,
                },
                _ => continue,
            };

            let Ok(utf8_content) = decode_subtitle_to_utf8(&bytes, Some(&norm_lang)) else {
                continue;
            };
            if !is_valid_subtitle_text(&utf8_content, "srt") {
                continue;
            }

            if let (Some(parent), Some(stem)) = (
                video_path.parent(),
                video_path.file_stem().and_then(|s| s.to_str()),
            ) {
                let sidecar_name = canonical_sidecar_filename(
                    stem,
                    &norm_lang,
                    best.candidate.forced,
                    best.candidate.hearing_impaired,
                    "srt",
                );
                let sidecar = parent.join(&sidecar_name);
                if write_sidecar_atomic(video_path, &sidecar, &utf8_content).is_ok() {
                    if let Some((ref cid, _, _, _, _)) = meta_row {
                        let now_s = fmt_utc(Utc::now());
                        let tr_id = format!("{media_file_id}:{sidecar_name}");
                        let hist_id = Uuid::new_v4().to_string();
                        let sc_path_s = sidecar.to_string_lossy().to_string();
                        let cid_c = cid.clone();
                        let mf_c = media_file_id.to_string();
                        let lang_c = norm_lang.clone();
                        let sub_id_c = best.candidate.provider_sub_id.clone();
                        let rel_c = best.candidate.release_name.clone();
                        let score_c = best.score_pct;
                        let hash_m = best.candidate.moviehash_match;
                        let forced_c = best.candidate.forced;
                        let hi_c = best.candidate.hearing_impaired;
                        let sz_c = utf8_content.len() as i64;
                        let _ = self
                            .db
                            .with_conn(move |conn| {
                                conn.execute(
                                    "INSERT INTO subtitle_tracks (
                                        id, media_file_id, catalog_item_id, path, language, format,
                                        forced, hearing_impaired, provider, provider_sub_id, release_name,
                                        score, hash_matched, synced, sync_engine, size_bytes, created_at, updated_at
                                     ) VALUES (?1, ?2, ?3, ?4, ?5, 'srt', ?6, ?7, 'opensubtitles', ?8, ?9, ?10, ?11, 0, 'none', ?12, ?13, ?13)
                                     ON CONFLICT(path) DO UPDATE SET
                                        provider_sub_id = excluded.provider_sub_id,
                                        release_name = excluded.release_name,
                                        score = excluded.score,
                                        hash_matched = excluded.hash_matched,
                                        synced = 0,
                                        sync_engine = 'none',
                                        size_bytes = excluded.size_bytes,
                                        updated_at = excluded.updated_at",
                                    params![
                                        tr_id, mf_c, cid_c, sc_path_s, lang_c,
                                        i64::from(forced_c), i64::from(hi_c),
                                        sub_id_c, rel_c, score_c, i64::from(hash_m), sz_c, now_s,
                                    ],
                                )
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                                conn.execute(
                                    "INSERT INTO subtitle_history (
                                        id, catalog_item_id, media_file_id, action, language, forced,
                                        hearing_impaired, provider, provider_sub_id, score, sync_engine,
                                        detail_json, created_at
                                     ) VALUES (?1, ?2, ?3, 'downloaded', ?4, ?5, ?6, 'opensubtitles', ?7, ?8, 'none', ?9, ?10)",
                                    params![
                                        hist_id, cid_c, mf_c, lang_c,
                                        i64::from(forced_c), i64::from(hi_c),
                                        sub_id_c, score_c,
                                        json!({ "path": sc_path_s }).to_string(),
                                        now_s,
                                    ],
                                )
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                                Ok(())
                            })
                            .await;
                    }
                    if let Some(ref bus) = self.events {
                        bus.publish(MonarrEvent::PostProcessCompleted {
                            module: ModuleId::MediaSubtitles,
                            catalog_item_id: meta_row
                                .as_ref()
                                .map(|m| m.0.clone())
                                .unwrap_or_default(),
                            media_file_id: media_file_id.to_string(),
                            dry_run: false,
                            summary: format!("acquired {norm_lang} subtitle"),
                            at: Utc::now(),
                        });
                    }
                    acquired.push(norm_lang);
                }
            }
        }
        Ok(acquired)
    }

    /// Resolve a Gestdown (Addic7ed mirror) show UUID by TVDB ID using a bounded 512-entry LRU cache.
    pub async fn resolve_gestdown_show_uuid(
        &self,
        tvdb_id: u64,
        base_override: Option<&str>,
    ) -> Result<Option<String>> {
        if let Ok(mut guard) = self.gestdown_show_cache.lock() {
            if let Some(cached) = guard.get(&tvdb_id) {
                return Ok(Some(cached.clone()));
            }
        }
        let base = base_override.unwrap_or(GESTDOWN_BASE).trim_end_matches('/');
        let url = format!("{base}/shows/external/tvdb/{tvdb_id}");
        let validated = validate_http_url(
            &url,
            self.allow_private_endpoints || base_override.is_some(),
        )?;
        self.rate_limiter.acquire_for_url(&validated).await;

        let resp = self
            .http
            .get(validated)
            .header(ACCEPT, "application/json")
            .send()
            .await
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        if bytes.len() > MAX_API_JSON_BYTES {
            return Err(MonarrError::Policy(
                "gestdown response exceeded 512 KiB".into(),
            ));
        }
        let val: Value =
            serde_json::from_slice(&bytes).map_err(|e| MonarrError::Parse(e.to_string()))?;
        let show_id = val
            .pointer("/shows/0/id")
            .or_else(|| val.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(ref sid) = show_id {
            if let Ok(mut guard) = self.gestdown_show_cache.lock() {
                guard.insert(tvdb_id, sid.clone());
            }
        }
        Ok(show_id)
    }

    /// Search Podnapisi XML API via `quick_xml`.
    pub async fn search_podnapisi_xml(
        &self,
        query: PodnapisiQuery<'_>,
        base_override: Option<&str>,
    ) -> Result<Vec<BazarrCandidate>> {
        let PodnapisiQuery {
            title,
            year,
            season,
            episode,
            language,
            moviehash,
        } = query;
        let base = base_override
            .unwrap_or(PODNAPISI_BASE)
            .trim_end_matches('/');
        let mut url = reqwest::Url::parse(&format!("{base}/subtitles/search/old"))
            .map_err(|e| MonarrError::Parse(e.to_string()))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("sXML", "1");
            qp.append_pair("sK", title.trim());
            qp.append_pair("sL", &normalize_lang_code(language));
            if let Some(y) = year {
                qp.append_pair("sY", &y.to_string());
            }
            if let Some(s) = season {
                qp.append_pair("sTS", &s.to_string());
            }
            if let Some(e) = episode {
                qp.append_pair("sTE", &e.to_string());
            }
            if let Some(h) = moviehash {
                qp.append_pair("sM", h);
            }
        }
        let validated = validate_http_url(
            url.as_str(),
            self.allow_private_endpoints || base_override.is_some(),
        )?;
        self.rate_limiter.acquire_for_url(&validated).await;
        let resp = self
            .http
            .get(validated)
            .send()
            .await
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        if !resp.status().is_success() {
            return Ok(Vec::new());
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        if bytes.len() > MAX_API_JSON_BYTES {
            return Err(MonarrError::Policy("podnapisi XML exceeded 512 KiB".into()));
        }
        let xml = String::from_utf8_lossy(&bytes);
        Ok(parse_podnapisi_quick_xml(&xml, language))
    }

    async fn should_process_kind(&self, catalog_item_id: &str, kind: MediaKind) -> bool {
        if kind != MediaKind::ChannelFeed {
            return matches!(kind, MediaKind::Tv | MediaKind::Movie | MediaKind::Adult);
        }
        let cid = catalog_item_id.to_string();
        self.db
            .with_conn(move |conn| {
                let row: Option<(Option<String>, i64)> = conn
                    .query_row(
                        "SELECT profile_id, disabled FROM item_subtitle_profiles WHERE catalog_item_id = ?1",
                        params![cid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(row.is_some_and(|(pid, dis)| dis == 0 && pid.is_some()))
            })
            .await
            .unwrap_or(false)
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
        let job_id = format!("bazarr:fetch:{media_file_id}");
        let status = if dry_run { "planned" } else { "queued" };
        let now_s = fmt_utc(Utc::now());
        let cid = catalog_item_id.to_string();
        let mfid = media_file_id.to_string();

        let ok = self
            .db
            .with_conn(move |conn| {
                let (mut eff_s, mut eff_e) = (season, episode);
                if eff_s.is_none() || eff_e.is_none() {
                    if let Ok(Some((s_opt, e_opt))) = conn
                        .query_row(
                            "SELECT season, episode
                             FROM catalog_nodes
                             WHERE catalog_item_id = ?1
                               AND node_kind = 'episode'
                               AND (json_extract(domain_meta, '$.episode_file_id') = ?2
                                    OR json_extract(domain_meta, '$.media_file_id') = ?2)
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
                    {
                        if eff_s.is_none() {
                            eff_s = s_opt;
                        }
                        if eff_e.is_none() {
                            eff_e = e_opt;
                        }
                    }
                }
                let detail_s = json!({ "season": eff_s, "episode": eff_e }).to_string();
                conn.execute(
                    "INSERT INTO postprocess_jobs (
                        id, module_id, catalog_item_id, media_file_id, job_kind, status,
                        priority, attempts, max_attempts, next_run_at,
                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                     ) VALUES (?1, 'subtitles', ?2, ?3, 'subtitle_fetch', ?4, 70, 0, 5, ?5, 1, ?6, ?7, '{}', ?5, ?5)
                     ON CONFLICT(id) DO UPDATE SET
                        status = CASE
                            WHEN postprocess_jobs.status IN ('queued', 'running') THEN postprocess_jobs.status
                            ELSE excluded.status
                        END,
                        dry_run = CASE
                            WHEN postprocess_jobs.status IN ('queued', 'running') THEN postprocess_jobs.dry_run
                            ELSE excluded.dry_run
                        END,
                        detail_json = excluded.detail_json,
                        updated_at = excluded.updated_at",
                    params![job_id, cid, mfid, status, now_s, i64::from(dry_run), detail_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .is_ok();
        if ok && !dry_run {
            self.notify_wakeup();
        }
    }
}

#[async_trait]
impl monarr_core::Module for BazarrEngine {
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
        let Some(ref bus) = self.events else {
            cancel.cancelled().await;
            return Ok(());
        };
        let mut rx = bus.subscribe();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                recv = rx.recv() => {
                    match recv {
                        Ok(MonarrEvent::MediaProbed { catalog_item_id, media_file_id, kind, .. }) => {
                            if self.should_process_kind(&catalog_item_id, kind).await {
                                self.enqueue_fetch_job_for_media_file(&catalog_item_id, &media_file_id, None, None).await;
                            }
                        }
                        Ok(MonarrEvent::FileImported { catalog_item_id, kind, dest_path, media_file_id, season, episode, .. }) => {
                            if !self.should_process_kind(&catalog_item_id, kind).await {
                                continue;
                            }
                            let resolved_mf_id = if let Some(mf) = media_file_id {
                                Some(mf)
                            } else {
                                let p_str = dest_path.to_string_lossy().to_string();
                                self.db.with_conn(move |conn| {
                                    conn.query_row(
                                        "SELECT id FROM media_files WHERE path = ?1 LIMIT 1",
                                        params![p_str],
                                        |r| r.get::<_, String>(0),
                                    )
                                    .optional()
                                    .map_err(|e| MonarrError::Database(e.to_string()))
                                }).await.ok().flatten()
                            };
                            if let Some(mf_id) = resolved_mf_id {
                                self.enqueue_fetch_job_for_media_file(&catalog_item_id, &mf_id, season, episode).await;
                            }
                        }
                        Ok(MonarrEvent::FileRenamed { catalog_item_id, media_file_id, old_path, new_path, .. }) => {
                            let old_p = PathBuf::from(&old_path);
                            let new_p = PathBuf::from(&new_path);
                            let old_stem = old_p.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
                            let new_stem = new_p.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
                            let new_parent = new_p.parent().map(|p| p.to_path_buf()).unwrap_or_default();
                            if !old_stem.is_empty() && !new_stem.is_empty() {
                                let now_s = fmt_utc(Utc::now());
                                let _ = self.db.with_conn(move |conn| {
                                    let mut stmt = conn.prepare(
                                        "SELECT id, path, language, forced, hearing_impaired FROM subtitle_tracks WHERE media_file_id = ?1"
                                    ).map_err(|e| MonarrError::Database(e.to_string()))?;
                                    let rows: Vec<(String, String, String, i64, i64)> = stmt
                                        .query_map(params![media_file_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
                                        .map_err(|e| MonarrError::Database(e.to_string()))?
                                        .filter_map(std::result::Result::ok)
                                        .collect();
                                    for (tid, tpath, lang, forced, hi) in rows {
                                        let fname = Path::new(&tpath).file_name().and_then(|n| n.to_str()).unwrap_or("");
                                        if let Some(suffix) = fname.strip_prefix(&old_stem) {
                                            let updated_path = new_parent.join(format!("{new_stem}{suffix}")).to_string_lossy().to_string();
                                            let _ = conn.execute(
                                                "UPDATE subtitle_tracks SET path = ?2, updated_at = ?3 WHERE id = ?1",
                                                params![tid, updated_path, now_s],
                                            );
                                            let _ = conn.execute(
                                                "INSERT INTO subtitle_history (id, catalog_item_id, media_file_id, action, language, forced, hearing_impaired, detail_json, created_at)
                                                 VALUES (?1, ?2, ?3, 'renamed', ?4, ?5, ?6, ?7, ?8)",
                                                params![Uuid::new_v4().to_string(), catalog_item_id, media_file_id, lang, forced, hi, json!({ "old_path": tpath, "new_path": updated_path }).to_string(), now_s],
                                            );
                                        }
                                    }
                                    Ok(())
                                }).await;
                            }
                        }
                        Ok(MonarrEvent::MediaFileDeleted { catalog_item_id, media_file_id, old_path, replaced_by_upgrade, .. }) => {
                            let now_s = fmt_utc(Utc::now());
                            let _ = self.db.with_conn(move |conn| {
                                let deleted = conn.execute(
                                    "DELETE FROM subtitle_tracks WHERE media_file_id = ?1",
                                    params![media_file_id],
                                ).map_err(|e| MonarrError::Database(e.to_string()))?;
                                if deleted > 0 {
                                    let _ = conn.execute(
                                        "INSERT INTO subtitle_history (id, catalog_item_id, media_file_id, action, language, forced, hearing_impaired, detail_json, created_at)
                                         VALUES (?1, ?2, NULL, 'deleted', 'und', 0, 0, ?3, ?4)",
                                        params![Uuid::new_v4().to_string(), catalog_item_id, json!({ "old_path": old_path, "replaced_by_upgrade": replaced_by_upgrade, "tracks_removed": deleted }).to_string(), now_s],
                                    );
                                }
                                Ok(())
                            }).await;
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        debug!("bazarr subtitles module stopped");
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// OpenSubtitles 64-bit moviehash, scoring, XML parsing, encoding & sidecar helpers
// ---------------------------------------------------------------------------

/// Compute exact OpenSubtitles 64-bit `moviehash` and byte size using a single 64 KiB buffer.
pub fn compute_opensubtitles_moviehash(path: &Path) -> Result<(String, u64)> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    if size < MOVIEHASH_CHUNK_BYTES as u64 {
        return Err(MonarrError::Parse(format!(
            "file '{}' too small (<64 KiB) for OpenSubtitles moviehash",
            path.display()
        )));
    }
    let mut hash: u64 = size;
    let mut buf = [0u8; MOVIEHASH_CHUNK_BYTES];
    file.read_exact(&mut buf)?;
    for chunk in buf.chunks_exact(8) {
        hash = hash.wrapping_add(u64::from_le_bytes(chunk.try_into().unwrap_or([0; 8])));
    }
    file.seek(SeekFrom::End(-(MOVIEHASH_CHUNK_BYTES as i64)))?;
    file.read_exact(&mut buf)?;
    for chunk in buf.chunks_exact(8) {
        hash = hash.wrapping_add(u64::from_le_bytes(chunk.try_into().unwrap_or([0; 8])));
    }
    Ok((format!("{hash:016x}"), size))
}

fn parse_opensubtitles_candidates(
    val: &Value,
    default_lang: &str,
    default_title: &str,
) -> Vec<BazarrCandidate> {
    let mut out = Vec::new();
    let Some(arr) = val.get("data").and_then(Value::as_array) else {
        return out;
    };
    for item in arr.iter().take(50) {
        let attrs = item.get("attributes").unwrap_or(&Value::Null);
        let Some(file_obj) = attrs
            .get("files")
            .and_then(Value::as_array)
            .and_then(|f| f.first())
        else {
            continue;
        };
        let Some(file_id) = file_obj.get("file_id").and_then(Value::as_u64) else {
            continue;
        };
        let feature = attrs.get("feature_details").unwrap_or(&Value::Null);
        out.push(BazarrCandidate {
            provider: "opensubtitles".to_string(),
            provider_sub_id: file_id.to_string(),
            language: attrs
                .get("language")
                .and_then(Value::as_str)
                .map(normalize_lang_code)
                .unwrap_or_else(|| normalize_lang_code(default_lang)),
            format: "srt".to_string(),
            forced: attrs
                .get("foreign_parts_only")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            hearing_impaired: attrs
                .get("hearing_impaired")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            release_name: attrs
                .get("release")
                .and_then(Value::as_str)
                .or_else(|| file_obj.get("file_name").and_then(Value::as_str))
                .unwrap_or(default_title)
                .to_string(),
            uploader: attrs
                .pointer("/uploader/name")
                .and_then(Value::as_str)
                .map(str::to_string),
            download_count: attrs
                .get("download_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            moviehash_match: attrs
                .get("moviehash_match")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            imdb_match: feature.get("imdb_id").is_some(),
            tmdb_match: feature.get("tmdb_id").is_some(),
            season: feature
                .get("season_number")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok()),
            episode: feature
                .get("episode_number")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok()),
            year: feature
                .get("year")
                .and_then(Value::as_u64)
                .and_then(|v| u16::try_from(v).ok()),
            download_ref: file_id.to_string(),
        });
    }
    out
}

fn parse_podnapisi_quick_xml(xml: &str, default_lang: &str) -> Vec<BazarrCandidate> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut in_subtitle = false;
    let mut current_tag = String::new();
    let mut fields: HashMap<String, String> = HashMap::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name == "subtitle" {
                    in_subtitle = true;
                    fields.clear();
                } else if in_subtitle {
                    current_tag = name;
                }
            }
            Ok(XmlEvent::Text(e)) => {
                if in_subtitle && !current_tag.is_empty() {
                    if let Ok(txt) = e.decode() {
                        fields.insert(current_tag.clone(), txt.into_owned());
                    }
                }
            }
            Ok(XmlEvent::End(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name == "subtitle" && in_subtitle {
                    in_subtitle = false;
                    if let Some(pid) = fields.get("pid").or_else(|| fields.get("id")).cloned() {
                        let flags = fields.get("flags").cloned().unwrap_or_default();
                        let release = fields
                            .get("release")
                            .filter(|s| !s.is_empty())
                            .or_else(|| fields.get("title"))
                            .cloned()
                            .unwrap_or_default();
                        out.push(BazarrCandidate {
                            provider: "podnapisi".to_string(),
                            provider_sub_id: pid.clone(),
                            language: fields
                                .get("language")
                                .map(|l| normalize_lang_code(l))
                                .unwrap_or_else(|| normalize_lang_code(default_lang)),
                            format: "srt".to_string(),
                            forced: flags.contains('n')
                                || release.to_ascii_lowercase().contains("forced"),
                            hearing_impaired: flags.contains('h'),
                            release_name: release,
                            uploader: fields
                                .get("uploaderName")
                                .filter(|s| !s.is_empty())
                                .cloned(),
                            download_count: fields
                                .get("downloads")
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(0),
                            moviehash_match: false,
                            imdb_match: false,
                            tmdb_match: false,
                            season: fields.get("tvSeason").and_then(|s| s.parse().ok()),
                            episode: fields.get("tvEpisode").and_then(|s| s.parse().ok()),
                            year: fields.get("year").and_then(|s| s.parse().ok()),
                            download_ref: pid,
                        });
                        if out.len() >= 50 {
                            break;
                        }
                    }
                }
                current_tag.clear();
            }
            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn audio_family_matches(a: AudioFormat, b: AudioFormat) -> bool {
    if a == b && a != AudioFormat::Unknown {
        return true;
    }
    matches!(
        (a, b),
        (
            AudioFormat::Ddp | AudioFormat::DdpAtmos,
            AudioFormat::Ddp | AudioFormat::DdpAtmos
        ) | (
            AudioFormat::TrueHd | AudioFormat::TrueHdAtmos,
            AudioFormat::TrueHd | AudioFormat::TrueHdAtmos
        ) | (
            AudioFormat::Dts | AudioFormat::DtsHdHra | AudioFormat::DtsHdMa,
            AudioFormat::Dts | AudioFormat::DtsHdHra | AudioFormat::DtsHdMa
        )
    )
}

#[allow(clippy::too_many_arguments)]
pub fn score_candidates_with_monarr_scoring(
    title: &str,
    year: Option<u16>,
    season: Option<i32>,
    episode: Option<i32>,
    video_release_name: &str,
    video_release_group: Option<&str>,
    video_edition: Option<&str>,
    forced_required: bool,
    hi_rule: HearingImpairedRule,
    candidates: Vec<BazarrCandidate>,
    blacklist: &HashSet<(String, String)>,
) -> Vec<BazarrScoredCandidate> {
    let is_episode = season.is_some() || episode.is_some();
    let max_points = if is_episode { 360 } else { 120 };
    let v_parsed = parse_release(video_release_name);
    let v_group = video_release_group
        .map(|g| g.trim().to_ascii_lowercase())
        .filter(|g| !g.is_empty())
        .or_else(|| {
            v_parsed
                .release_group
                .as_deref()
                .map(str::to_ascii_lowercase)
        });
    let v_lower = video_release_name.to_ascii_lowercase();

    let mut out: Vec<BazarrScoredCandidate> = candidates
        .into_iter()
        .map(|cand| {
            let blacklisted =
                blacklist.contains(&(cand.provider.clone(), cand.provider_sub_id.clone()));
            if cand.forced != forced_required {
                return BazarrScoredCandidate {
                    candidate: cand,
                    score_pct: 0,
                    total_points: 0,
                    max_points,
                    disqualified_reason: Some("forced mismatch".into()),
                    blacklisted,
                    release_group_matched: false,
                    source_matched: false,
                };
            }
            match hi_rule {
                HearingImpairedRule::Exclude if cand.hearing_impaired => {
                    return BazarrScoredCandidate {
                        candidate: cand,
                        score_pct: 0,
                        total_points: 0,
                        max_points,
                        disqualified_reason: Some("HI excluded".into()),
                        blacklisted,
                        release_group_matched: false,
                        source_matched: false,
                    };
                }
                HearingImpairedRule::Only if !cand.hearing_impaired => {
                    return BazarrScoredCandidate {
                        candidate: cand,
                        score_pct: 0,
                        total_points: 0,
                        max_points,
                        disqualified_reason: Some("HI required".into()),
                        blacklisted,
                        release_group_matched: false,
                        source_matched: false,
                    };
                }
                _ => {}
            }

            if is_episode {
                if let (Some(qs), Some(cs)) = (season, cand.season) {
                    if qs != cs {
                        return BazarrScoredCandidate {
                            candidate: cand,
                            score_pct: 0,
                            total_points: 0,
                            max_points,
                            disqualified_reason: Some("season mismatch".into()),
                            blacklisted,
                            release_group_matched: false,
                            source_matched: false,
                        };
                    }
                }
                if let (Some(qe), Some(ce)) = (episode, cand.episode) {
                    if qe != ce {
                        return BazarrScoredCandidate {
                            candidate: cand,
                            score_pct: 0,
                            total_points: 0,
                            max_points,
                            disqualified_reason: Some("episode mismatch".into()),
                            blacklisted,
                            release_group_matched: false,
                            source_matched: false,
                        };
                    }
                }
            }

            if cand.moviehash_match {
                let pts = if is_episode { 359 } else { 119 }
                    + i32::from(hi_rule == HearingImpairedRule::Prefer && cand.hearing_impaired);
                let total = pts.clamp(0, max_points);
                return BazarrScoredCandidate {
                    candidate: cand,
                    score_pct: (total * 100) / max_points,
                    total_points: total,
                    max_points,
                    disqualified_reason: None,
                    blacklisted,
                    release_group_matched: true,
                    source_matched: true,
                };
            }

            let c_parsed = parse_release(&cand.release_name);
            let mut pts = 0i32;

            if cand.imdb_match
                || cand.tmdb_match
                || cand
                    .release_name
                    .to_ascii_lowercase()
                    .contains(&title.to_ascii_lowercase())
            {
                pts += if is_episode { 180 } else { 60 };
            }
            if let Some(qy) = year {
                if cand.year == Some(qy) || c_parsed.year == Some(qy) {
                    pts += if is_episode { 90 } else { 30 };
                }
            }
            if is_episode {
                if season.is_some()
                    && (cand.season == season || c_parsed.season.map(|s| s as i32) == season)
                {
                    pts += 30;
                }
                if episode.is_some()
                    && (cand.episode == episode || c_parsed.episode.map(|e| e as i32) == episode)
                {
                    pts += 30;
                }
            }

            let c_group = c_parsed
                .release_group
                .as_deref()
                .map(str::to_ascii_lowercase);
            let group_matched = v_group.is_some() && v_group == c_group;
            if group_matched {
                pts += 15;
            }

            let mut source_matched = false;
            if v_parsed.source != MediaSource::Unknown && c_parsed.source != MediaSource::Unknown {
                if v_parsed.source == c_parsed.source {
                    pts += 7;
                    source_matched = true;
                } else if matches!(
                    (v_parsed.source, c_parsed.source),
                    (MediaSource::BluRay, MediaSource::Remux)
                        | (MediaSource::Remux, MediaSource::BluRay)
                ) {
                    pts += 5;
                    source_matched = true;
                }
            }

            if v_parsed.video_codec != VideoCodec::Unknown
                && v_parsed.video_codec == c_parsed.video_codec
            {
                pts += 2;
            }
            if v_parsed.resolution != Resolution::Unknown
                && v_parsed.resolution == c_parsed.resolution
            {
                pts += 2;
            }
            if audio_family_matches(v_parsed.audio, c_parsed.audio) {
                pts += 3;
            }

            let c_lower = cand.release_name.to_ascii_lowercase();
            for svc in ["amzn", "nf", "dsnp", "atvp", "hmax"] {
                if v_lower.contains(svc) && c_lower.contains(svc) {
                    pts += 1;
                    break;
                }
            }
            if cand.download_count >= 100 || cand.uploader.is_some() {
                pts += 1;
            }
            if !is_episode {
                let v_ed = video_edition
                    .map(|e| e.to_ascii_lowercase())
                    .or_else(|| v_parsed.edition.as_deref().map(str::to_ascii_lowercase));
                let c_ed = c_parsed.edition.as_deref().map(str::to_ascii_lowercase);
                match (v_ed, c_ed) {
                    (Some(ve), Some(ce)) if ve == ce => pts += 5,
                    (Some(_), None) | (None, Some(_)) => pts -= 25,
                    _ => {}
                }
            }
            if hi_rule == HearingImpairedRule::Prefer && cand.hearing_impaired {
                pts += 1;
            }

            let total = pts.clamp(0, max_points);
            BazarrScoredCandidate {
                candidate: cand,
                score_pct: (total * 100) / max_points,
                total_points: total,
                max_points,
                disqualified_reason: None,
                blacklisted,
                release_group_matched: group_matched,
                source_matched,
            }
        })
        .collect();

    out.sort_by(|a, b| {
        a.blacklisted
            .cmp(&b.blacklisted)
            .then_with(|| b.score_pct.cmp(&a.score_pct))
            .then_with(|| b.total_points.cmp(&a.total_points))
            .then_with(|| b.candidate.download_count.cmp(&a.candidate.download_count))
    });
    out
}

pub fn canonical_sidecar_filename(
    video_stem: &str,
    lang: &str,
    forced: bool,
    hearing_impaired: bool,
    ext: &str,
) -> String {
    let norm = normalize_lang_code(lang);
    let clean_ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let mut name = format!("{video_stem}.{norm}");
    if hearing_impaired {
        name.push_str(".sdh");
    }
    if forced {
        name.push_str(".forced");
    }
    name.push('.');
    name.push_str(if clean_ext.is_empty() {
        "srt"
    } else {
        &clean_ext
    });
    name
}

fn fallback_encoding_for_lang(lang_hint: Option<&str>) -> &'static Encoding {
    let norm = lang_hint.map(normalize_lang_code).unwrap_or_default();
    match norm.as_str() {
        "ja" => SHIFT_JIS,
        "ko" => EUC_KR,
        "zh" => GBK,
        "ru" | "uk" | "bg" | "sr" | "be" => WINDOWS_1251,
        "pl" | "cs" | "hu" | "ro" | "sk" | "hr" | "sl" => WINDOWS_1250,
        "el" => WINDOWS_1253,
        "tr" => WINDOWS_1254,
        "he" => WINDOWS_1255,
        "ar" | "fa" => WINDOWS_1256,
        _ => WINDOWS_1252,
    }
}

pub fn decode_subtitle_to_utf8(bytes: &[u8], lang_hint: Option<&str>) -> Result<String> {
    if bytes.is_empty() || bytes.len() > MAX_SUBTITLE_BYTES {
        return Err(MonarrError::Parse(
            "subtitle payload empty or oversized".into(),
        ));
    }
    let decoded = if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        encoding_rs::UTF_8.decode(rest).0.into_owned()
    } else if bytes.starts_with(&[0xFF, 0xFE]) {
        UTF_16LE.decode(&bytes[2..]).0.into_owned()
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        UTF_16BE.decode(&bytes[2..]).0.into_owned()
    } else if let Ok(s) = std::str::from_utf8(bytes) {
        s.to_string()
    } else {
        fallback_encoding_for_lang(lang_hint)
            .decode(bytes)
            .0
            .into_owned()
    };
    Ok(decoded
        .strip_prefix('\u{feff}')
        .unwrap_or(&decoded)
        .replace('\0', "")
        .replace("\r\n", "\n")
        .replace('\r', "\n"))
}

fn is_valid_subtitle_text(text: &str, ext: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let head: String = trimmed
        .chars()
        .take(256)
        .collect::<String>()
        .to_ascii_lowercase();
    if head.contains("<!doctype html") || head.contains("<html") {
        return false;
    }
    match ext {
        "ass" | "ssa" => trimmed.contains("[Events]") || trimmed.contains("Dialogue:"),
        _ => trimmed.contains("-->"),
    }
}

pub fn validate_sidecar_target_path(video_path: &Path, sidecar_path: &Path) -> Result<PathBuf> {
    if sidecar_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(MonarrError::Policy("sidecar path contains '..'".into()));
    }
    let vp = video_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| MonarrError::Parse("video missing parent".into()))?;
    let sp = sidecar_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| MonarrError::Parse("sidecar missing parent".into()))?;
    let cvp = std::fs::canonicalize(vp)?;
    let csp = std::fs::canonicalize(sp)?;
    if cvp != csp {
        return Err(MonarrError::Policy(
            "sidecar path escapes video parent".into(),
        ));
    }
    let vname = video_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let sname = sidecar_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| MonarrError::Parse("invalid sidecar filename".into()))?;
    if vname == sname {
        return Err(MonarrError::Policy(
            "sidecar cannot alias video file".into(),
        ));
    }
    let ext = sidecar_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx") {
        return Err(MonarrError::Policy("unsupported subtitle extension".into()));
    }
    Ok(csp.join(sname))
}

pub fn write_sidecar_atomic(
    video_path: &Path,
    sidecar_path: &Path,
    utf8_content: &str,
) -> Result<PathBuf> {
    let target = validate_sidecar_target_path(video_path, sidecar_path)?;
    let parent = target
        .parent()
        .ok_or_else(|| MonarrError::Internal("sidecar missing parent".into()))?;
    let stem = video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("sub");
    let seq = SIDECAR_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{stem}.{}.{seq}.tmp", std::process::id()));
    {
        let mut f = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
        f.write_all(utf8_content.as_bytes())?;
        f.flush()?;
        f.sync_all()?;
    }
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(MonarrError::Io(e));
    }
    Ok(target)
}

pub fn rename_sidecars_for_media_file(
    old_video: &Path,
    new_video: &Path,
) -> Result<Vec<SidecarRename>> {
    let old_stem = old_video
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| MonarrError::Parse("old video missing stem".into()))?;
    let new_stem = new_video
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| MonarrError::Parse("new video missing stem".into()))?;
    let old_parent = old_video
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| MonarrError::Parse("old video missing parent".into()))?;
    let new_parent = new_video
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| MonarrError::Parse("new video missing parent".into()))?;

    let Ok(rd) = std::fs::read_dir(old_parent) else {
        return Ok(Vec::new());
    };
    let names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    let matched = BazarrEngine::parse_sidecars_from_names("", old_stem, &names);
    let mut moved = Vec::new();
    for name in names {
        let is_sidecar = matched.iter().any(|_| {
            let ext = Path::new(&name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            matches!(ext.as_str(), "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx")
                && name.starts_with(&format!("{old_stem}."))
        });
        if !is_sidecar {
            continue;
        }
        let old_sc = old_parent.join(&name);
        if let Some(suffix) = name.strip_prefix(old_stem) {
            let new_sc = new_parent.join(format!("{new_stem}{suffix}"));
            if old_sc != old_video && new_sc != new_video {
                if std::fs::rename(&old_sc, &new_sc).is_err() {
                    std::fs::copy(&old_sc, &new_sc)?;
                    std::fs::remove_file(&old_sc)?;
                }
                moved.push(SidecarRename {
                    old_path: old_sc,
                    new_path: new_sc,
                });
            }
        }
    }
    Ok(moved)
}

pub fn cleanup_sidecars_for_media_file(video_path: &Path) -> Result<Vec<PathBuf>> {
    let Some(stem) = video_path.file_stem().and_then(|s| s.to_str()) else {
        return Ok(Vec::new());
    };
    let Some(parent) = video_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(Vec::new());
    };
    let Ok(rd) = std::fs::read_dir(parent) else {
        return Ok(Vec::new());
    };
    let mut removed = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !BazarrEngine::parse_sidecars_from_names("", stem, &[fname.to_string()]).is_empty() {
            let safe = validate_sidecar_target_path(video_path, &p)?;
            std::fs::remove_file(&safe)?;
            removed.push(safe);
        }
    }
    Ok(removed)
}

fn compute_file_fingerprint(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(mediainfo_fingerprint(
            meta.dev(),
            meta.ino(),
            meta.len(),
            mtime,
        ))
    }
    #[cfg(not(unix))]
    {
        Some(mediainfo_fingerprint(0, 0, meta.len(), mtime))
    }
}

fn normalize_lang_code(raw: &str) -> String {
    let lc = raw
        .split(['-', '_'])
        .next()
        .unwrap_or(raw)
        .trim()
        .to_ascii_lowercase();
    match lc.as_str() {
        "eng" => "en".to_string(),
        "spa" => "es".to_string(),
        "fra" | "fre" => "fr".to_string(),
        "deu" | "ger" => "de".to_string(),
        "ita" => "it".to_string(),
        "por" => "pt".to_string(),
        "jpn" => "ja".to_string(),
        "kor" => "ko".to_string(),
        "zho" | "chi" => "zh".to_string(),
        "rus" => "ru".to_string(),
        "nld" | "dut" => "nl".to_string(),
        "pol" => "pl".to_string(),
        "swe" => "sv".to_string(),
        "nor" | "nob" | "nno" => "no".to_string(),
        "dan" => "da".to_string(),
        "fin" => "fi".to_string(),
        "ara" => "ar".to_string(),
        _ if lc.is_empty() => "und".to_string(),
        _ => lc,
    }
}

fn read_ebml_vint_id(data: &[u8], pos: usize) -> Option<(u32, usize)> {
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || pos + len > data.len() {
        return None;
    }
    let mut id = 0u32;
    for &b in &data[pos..pos + len] {
        id = (id << 8) | u32::from(b);
    }
    Some((id, len))
}

fn read_ebml_vint_size(data: &[u8], pos: usize) -> Option<(Option<usize>, usize)> {
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || pos + len > data.len() {
        return None;
    }
    let mask = if len == 8 { 0 } else { 0xFFu8 >> len };
    let mut val = u64::from(first & mask);
    let mut all_ones = (first & mask) == mask;
    for &b in &data[pos + 1..pos + len] {
        if b != 0xFF {
            all_ones = false;
        }
        val = (val << 8) | u64::from(b);
    }
    if all_ones {
        Some((None, len))
    } else {
        Some((usize::try_from(val).ok(), len))
    }
}

fn read_ebml_uint(payload: &[u8]) -> u64 {
    let mut v = 0u64;
    for &b in payload.iter().take(8) {
        v = (v << 8) | u64::from(b);
    }
    v
}

fn detect_flags_from_name(name: &str) -> (bool, bool) {
    let lower = name.to_ascii_lowercase();
    let forced = lower.contains("forced") || lower.contains("signs");
    let hi = lower.contains("sdh")
        || lower.contains("hearing impaired")
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|t| t == "cc" || t == "hi");
    (forced, hi)
}

fn probe_mkv_subtitles(media_file_id: &str, data: &[u8]) -> Vec<SubtitleTrackState> {
    let mut tracks = Vec::new();
    let mut i = 0usize;
    while i + 4 < data.len() {
        if data[i] == 0xAE {
            if let Some((Some(sz), sz_len)) = read_ebml_vint_size(data, i + 1) {
                let start = i + 1 + sz_len;
                let end = start.saturating_add(sz).min(data.len());
                if end > start {
                    if let Some((lang, forced, hi, codec)) =
                        parse_mkv_track_entry(&data[start..end])
                    {
                        tracks.push(SubtitleTrackState {
                            media_file_id: media_file_id.to_string(),
                            language: lang,
                            forced,
                            hearing_impaired: hi,
                            synced: true,
                            provider: Some("embedded".to_string()),
                            id: None,
                            path: None,
                            format: codec,
                            score: None,
                            hash_matched: false,
                            sync_engine: Some("embedded".to_string()),
                            sync_offset_ms: None,
                            sync_error: None,
                        });
                        i = end;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    tracks
}

fn parse_mkv_track_entry(entry: &[u8]) -> Option<(String, bool, bool, Option<String>)> {
    let mut pos = 0usize;
    let mut is_sub = false;
    let mut lang: Option<String> = None;
    let mut bcp47: Option<String> = None;
    let mut forced = false;
    let mut hi = false;
    let mut codec: Option<String> = None;

    while pos < entry.len() {
        let (id, id_len) = read_ebml_vint_id(entry, pos)?;
        let (sz_opt, sz_len) = read_ebml_vint_size(entry, pos + id_len)?;
        let sz = sz_opt?;
        let val_start = pos + id_len + sz_len;
        let val_end = val_start.checked_add(sz)?;
        if val_end > entry.len() {
            break;
        }
        let payload = &entry[val_start..val_end];
        match id {
            0x83 if payload.len() == 1 && payload[0] == 0x11 => is_sub = true,
            0x86 => {
                let c = String::from_utf8_lossy(payload)
                    .trim_matches('\0')
                    .to_string();
                if !c.is_empty() {
                    codec = Some(c);
                }
            }
            0x55AA => forced = read_ebml_uint(payload) != 0,
            0x55AB => hi = read_ebml_uint(payload) != 0,
            0x536E => {
                let s = String::from_utf8_lossy(payload)
                    .trim_matches('\0')
                    .to_string();
                let (nf, nhi) = detect_flags_from_name(&s);
                forced |= nf;
                hi |= nhi;
            }
            0x22B59C => {
                let s = String::from_utf8_lossy(payload)
                    .trim_matches('\0')
                    .to_string();
                if !s.is_empty() {
                    lang = Some(normalize_lang_code(&s));
                }
            }
            0x22B59D => {
                let s = String::from_utf8_lossy(payload)
                    .trim_matches('\0')
                    .to_string();
                if !s.is_empty() {
                    bcp47 = Some(normalize_lang_code(&s));
                }
            }
            _ => {}
        }
        pos = val_end;
    }
    if is_sub {
        Some((
            bcp47.or(lang).unwrap_or_else(|| "und".to_string()),
            forced,
            hi,
            codec,
        ))
    } else {
        None
    }
}

fn probe_mp4_subtitles_seek(media_file_id: &str, file: &mut File) -> Vec<SubtitleTrackState> {
    let Ok(file_len) = file.seek(SeekFrom::End(0)) else {
        return Vec::new();
    };
    let mut offset = 0u64;
    let mut hops = 0usize;
    while offset + 8 <= file_len && hops < 128 {
        hops += 1;
        if file.seek(SeekFrom::Start(offset)).is_err() {
            break;
        }
        let mut hdr = [0u8; 16];
        let to_read = usize::try_from((file_len - offset).min(16)).unwrap_or(8);
        if file.read_exact(&mut hdr[..to_read.min(8)]).is_err() {
            break;
        }
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (hdr_len, total_len) = if size32 == 1 {
            if to_read < 16 || file.read_exact(&mut hdr[8..16]).is_err() {
                break;
            }
            (
                16u64,
                u64::from_be_bytes(hdr[8..16].try_into().unwrap_or([0; 8])),
            )
        } else if size32 == 0 {
            (8u64, file_len - offset)
        } else {
            (8u64, u64::from(size32))
        };
        if total_len < hdr_len || offset + total_len > file_len {
            break;
        }
        if &box_type == b"moov" {
            let payload_len = (total_len - hdr_len).min(MP4_MOOV_MAX_BYTES as u64) as usize;
            let mut moov = vec![0u8; payload_len];
            if file.read_exact(&mut moov).is_ok() {
                let mut tracks = Vec::new();
                collect_mp4_moov_subtitles(media_file_id, &moov, &mut tracks);
                return tracks;
            }
            break;
        }
        offset = offset.saturating_add(total_len);
    }
    Vec::new()
}

fn read_mp4_box(data: &[u8], pos: usize) -> Option<([u8; 4], &[u8], usize)> {
    if pos + 8 > data.len() {
        return None;
    }
    let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
    let box_type = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
    let (hdr, total) = if size32 == 1 {
        if pos + 16 > data.len() {
            return None;
        }
        let sz64 = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().ok()?);
        (16usize, usize::try_from(sz64).ok()?)
    } else if size32 == 0 {
        (8usize, data.len() - pos)
    } else {
        (8usize, size32 as usize)
    };
    if total < hdr || pos + total > data.len() {
        return None;
    }
    Some((box_type, &data[pos + hdr..pos + total], pos + total))
}

fn collect_mp4_moov_subtitles(media_file_id: &str, moov: &[u8], out: &mut Vec<SubtitleTrackState>) {
    let mut pos = 0usize;
    while pos + 8 <= moov.len() {
        let Some((t, payload, next)) = read_mp4_box(moov, pos) else {
            break;
        };
        if &t == b"trak" {
            collect_mp4_trak_subtitle(media_file_id, payload, out);
        }
        pos = next;
    }
}

fn collect_mp4_trak_subtitle(media_file_id: &str, trak: &[u8], out: &mut Vec<SubtitleTrackState>) {
    let mut pos = 0usize;
    let mut is_sub = false;
    let mut lang: Option<String> = None;
    let mut forced = false;
    let mut hi = false;

    while pos + 8 <= trak.len() {
        let Some((t, payload, next)) = read_mp4_box(trak, pos) else {
            break;
        };
        if &t == b"mdia" {
            let mut mpos = 0usize;
            while mpos + 8 <= payload.len() {
                let Some((mt, mp, mnext)) = read_mp4_box(payload, mpos) else {
                    break;
                };
                if &mt == b"hdlr" && mp.len() >= 12 {
                    let subtype = &mp[8..12];
                    if matches!(subtype, b"sbtl" | b"text" | b"tx3g") {
                        is_sub = true;
                        if mp.len() > 24 {
                            let s = String::from_utf8_lossy(&mp[24..])
                                .trim_matches('\0')
                                .to_string();
                            let (nf, nhi) = detect_flags_from_name(&s);
                            forced |= nf;
                            hi |= nhi;
                        }
                    }
                } else if &mt == b"mdhd" && !mp.is_empty() {
                    let lang_off = if mp[0] == 1 { 32 } else { 20 };
                    if mp.len() >= lang_off + 2 {
                        let code = u16::from_be_bytes([mp[lang_off], mp[lang_off + 1]]);
                        let c1 = (((code >> 10) & 0x1F) as u8).saturating_add(0x60);
                        let c2 = (((code >> 5) & 0x1F) as u8).saturating_add(0x60);
                        let c3 = ((code & 0x1F) as u8).saturating_add(0x60);
                        if c1.is_ascii_lowercase()
                            && c2.is_ascii_lowercase()
                            && c3.is_ascii_lowercase()
                        {
                            let s = String::from_utf8_lossy(&[c1, c2, c3]).to_string();
                            lang = Some(normalize_lang_code(&s));
                        }
                    }
                }
                mpos = mnext;
            }
        } else if &t == b"udta" {
            let mut upos = 0usize;
            while upos + 8 <= payload.len() {
                let Some((ut, up, unext)) = read_mp4_box(payload, upos) else {
                    break;
                };
                if &ut == b"name" {
                    let s = String::from_utf8_lossy(up).trim_matches('\0').to_string();
                    let (nf, nhi) = detect_flags_from_name(&s);
                    forced |= nf;
                    hi |= nhi;
                }
                upos = unext;
            }
        }
        pos = next;
    }

    if is_sub {
        out.push(SubtitleTrackState {
            media_file_id: media_file_id.to_string(),
            language: lang.unwrap_or_else(|| "und".to_string()),
            forced,
            hearing_impaired: hi,
            synced: true,
            provider: Some("embedded".to_string()),
            id: None,
            path: None,
            format: Some("tx3g".to_string()),
            score: None,
            hash_matched: false,
            sync_engine: Some("embedded".to_string()),
            sync_offset_ms: None,
            sync_error: None,
        });
    }
}

#[async_trait]
impl PostImportProcessor for BazarrEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::MediaSubtitles)
            .expect("bazarr metadata registered")
    }

    fn check_inode_safety(&self, _safety: &SafetyVerdict) -> Result<()> {
        // Sidecar subtitles never mutate the underlying video inode.
        Ok(())
    }

    async fn plan_action(
        &self,
        item: &CatalogItem,
        file_path: &Path,
        _safety: &SafetyVerdict,
        dry_run: bool,
    ) -> Result<serde_json::Value> {
        let id = Uuid::new_v4().to_string();
        let present = self.detect_sidecars(&id, file_path);
        let langs = self.current_languages();
        let missing: Vec<String> = langs
            .iter()
            .filter(|lang| {
                let norm = normalize_lang_code(lang);
                !present
                    .iter()
                    .any(|t| normalize_lang_code(&t.language) == norm)
            })
            .cloned()
            .collect();
        Ok(serde_json::json!({
            "module": "bazarr",
            "catalog_item_id": item.id,
            "path": file_path,
            "present_tracks": present,
            "missing_languages": missing,
            "dry_run": dry_run,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_db::MediaFileEntry;
    use tempfile::tempdir;

    #[tokio::test]
    async fn scan_library_caches_dry_run_and_skips_embedded_probe_when_sidecars_cover_langs() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("bazarr.db")).unwrap();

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

        let bazarr = BazarrEngine::new(db.clone(), vec!["en".into()]);
        let rep1 = bazarr.scan_library(true).await.unwrap();
        assert_eq!(rep1.scanned_files, 1);
        assert_eq!(rep1.missing_count, 0);
        assert!(!rep1.truncated_embedded_probes);
        assert!(bazarr.embedded_probe_cache.lock().unwrap().is_empty());

        // Remove sidecar, update languages to ["en", "es"]; scan_cache invalidated and embedded probe runs.
        let _ = std::fs::remove_file(dir.path().join("Show.S01E01.en.srt"));
        bazarr.update_config(vec!["en".into(), "es".into()], None);
        let rep2 = bazarr.scan_library(true).await.unwrap();
        assert_eq!(rep2.missing_count, 1);
        assert!(bazarr
            .embedded_probe_cache
            .lock()
            .unwrap()
            .contains_key("mf-1"));

        // Repeated dry_run scan hits 60s scan_cache even if DB changes.
        db.delete_catalog_item("tv-1").await.unwrap();
        let rep3 = bazarr.scan_library(true).await.unwrap();
        assert_eq!(rep3.scanned_files, 1);

        // Non-dry-run bypasses and clears scan_cache.
        let rep4 = bazarr.scan_library(false).await.unwrap();
        assert_eq!(rep4.scanned_files, 0);
    }

    #[tokio::test]
    async fn scan_library_consumes_0020_mediainfo_cache_and_skips_channel_feed() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("bazarr_0020.db")).unwrap();
        let now = Utc::now();

        let movie_path = dir.path().join("Movie.2025.mkv");
        std::fs::write(&movie_path, b"not-an-mkv-no-embedded-on-disk").unwrap();
        let fp = compute_file_fingerprint(&movie_path).unwrap();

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

        let bazarr = BazarrEngine::new(db.clone(), vec!["en".into()]);
        let rep = bazarr.scan_library(true).await.unwrap();
        assert_eq!(rep.scanned_files, 1); // ChannelFeed skipped!
        assert_eq!(rep.missing_count, 0); // Satisfied from 0020 cache without probing disk!
        assert!(bazarr.embedded_probe_cache.lock().unwrap().is_empty());
    }

    #[test]
    fn monarr_scoring_and_podnapisi_quick_xml_and_moviehash() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("hash.mkv");
        let mut buf = vec![0u8; 131_072];
        buf[..65_536].fill(0x03);
        buf[65_536..].fill(0x04);
        std::fs::write(&file, &buf).unwrap();
        let (h, sz) = compute_opensubtitles_moviehash(&file).unwrap();
        assert_eq!(sz, 131_072);
        assert_eq!(h.len(), 16);

        let xml = r#"
        <results>
          <subtitle>
            <pid>abc123</pid>
            <title>Severance</title>
            <release>Severance.S01E01.1080p.ATVP.WEB-DL.DDP5.1.H.264-NTb</release>
            <language>en</language>
            <flags>h</flags>
            <tvSeason>1</tvSeason>
            <tvEpisode>1</tvEpisode>
            <downloads>450</downloads>
          </subtitle>
        </results>"#;
        let cands = parse_podnapisi_quick_xml(xml, "en");
        assert_eq!(cands.len(), 1);
        assert!(cands[0].hearing_impaired);
        assert_eq!(cands[0].season, Some(1));

        let scored = score_candidates_with_monarr_scoring(
            "Severance",
            Some(2022),
            Some(1),
            Some(1),
            "Severance.S01E01.2022.1080p.ATVP.WEB-DL.DDP5.1.x264-NTb",
            Some("NTb"),
            None,
            false,
            HearingImpairedRule::Include,
            cands,
            &HashSet::new(),
        );
        assert_eq!(scored.len(), 1);
        assert!(scored[0].release_group_matched);
        assert!(scored[0].source_matched);
        assert!(scored[0].score_pct >= 70);
    }
}
