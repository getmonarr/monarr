use crate::subtitles::{
    decode_subtitle_bytes_to_utf8, normalize_lang_code, probe_embedded_tracks_for_search,
    validate_subtitle_content, SidecarSubtitleFormat, MAX_SUBTITLE_BYTES,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use futures::future::join_all;
use monarr_core::{
    MediaInfoSummary, MediaKind, MediaSubtitleTrack, MonarrError, Result, SecretString,
};
use monarr_db::rusqlite::{params, OptionalExtension, Row};
use monarr_db::Database;
use monarr_kernel::{
    redact_error, validate_http_url, HostRateLimiter, HttpClientPool, SharedAdmissionController,
};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use zip::ZipArchive;

const DEFAULT_OPENSUBTITLES_BASE: &str = "https://api.opensubtitles.com/api/v1";
const DEFAULT_SUBDL_API_BASE: &str = "https://api.subdl.com/api/v1";
const DEFAULT_SUBDL_DL_BASE: &str = "https://dl.subdl.com";
const DEFAULT_PODNAPISI_BASE: &str = "https://www.podnapisi.net";
const DEFAULT_GESTDOWN_BASE: &str = "https://api.gestdown.info";
const GESTDOWN_SHOW_CACHE_CAP: usize = 512;
const MAX_API_JSON_BYTES: usize = 512 * 1024;
const PROVIDER_SEARCH_TIMEOUT: Duration = Duration::from_secs(8);
const PROVIDER_BACKOFF_BASE_SECS: i64 = 60;
const PROVIDER_BACKOFF_MAX_SECS: i64 = 3600;
const MOVIEHASH_CHUNK_BYTES: usize = 65_536;

fn fmt_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn parse_utc(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

/// Hearing-impaired / SDH matching policy for a language profile slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum HearingImpairedPolicy {
    #[default]
    Exclude,
    Include,
    Only,
    Prefer,
}

impl HearingImpairedPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exclude => "exclude",
            Self::Include => "include",
            Self::Only => "only",
            Self::Prefer => "prefer",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "include" => Self::Include,
            "only" => Self::Only,
            "prefer" => Self::Prefer,
            _ => Self::Exclude,
        }
    }
}

/// Single ordered language entry in a [`SubtitleLanguageProfile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LanguageProfileItem {
    pub lang: String,
    pub forced: bool,
    pub hi: HearingImpairedPolicy,
    pub audio_exclude: bool,
}

impl Default for LanguageProfileItem {
    fn default() -> Self {
        Self {
            lang: "en".to_string(),
            forced: false,
            hi: HearingImpairedPolicy::Exclude,
            audio_exclude: false,
        }
    }
}

/// Bazarr-compatible subtitle language profile stored in `subtitle_language_profiles`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitleLanguageProfile {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub items: Vec<LanguageProfileItem>,
    pub cutoff_lang: Option<String>,
    pub only_forced: bool,
    pub min_score_episode: i32,
    pub min_score_movie: i32,
    pub upgrade_enabled: bool,
    pub upgrade_min_delta: i32,
    pub upgrade_days_limit: i32,
    pub auto_sync_enabled: bool,
    pub must_contain: Vec<String>,
    pub must_not_contain: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Default for SubtitleLanguageProfile {
    fn default() -> Self {
        let now = Utc::now();
        Self {
            id: "default-en".to_string(),
            name: "English Standard".to_string(),
            is_default: true,
            items: vec![LanguageProfileItem::default()],
            cutoff_lang: None,
            only_forced: false,
            min_score_episode: 70,
            min_score_movie: 75,
            upgrade_enabled: true,
            upgrade_min_delta: 5,
            upgrade_days_limit: 30,
            auto_sync_enabled: false,
            must_contain: Vec::new(),
            must_not_contain: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }
}

/// Per-item profile override stored in `item_subtitle_profiles`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemSubtitleProfile {
    pub catalog_item_id: String,
    pub profile_id: Option<String>,
    pub disabled: bool,
    pub updated_at: DateTime<Utc>,
}

/// Sidecar subtitle track ledger row stored in `subtitle_tracks`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleTrackRow {
    pub id: String,
    pub media_file_id: String,
    pub catalog_item_id: String,
    pub path: String,
    pub language: String,
    pub format: String,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub provider: Option<String>,
    pub provider_sub_id: Option<String>,
    pub release_name: Option<String>,
    pub score: Option<i32>,
    pub hash_matched: bool,
    pub synced: bool,
    pub sync_engine: String,
    pub sync_offset_ms: Option<i64>,
    pub sync_error: Option<String>,
    pub size_bytes: i64,
    pub sha256: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Subtitle blacklist row stored in `subtitle_blacklist`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleBlacklistRow {
    pub id: String,
    pub media_file_id: String,
    pub catalog_item_id: String,
    pub provider: String,
    pub provider_sub_id: String,
    pub language: String,
    pub release_name: Option<String>,
    pub reason: String,
    pub created_at: DateTime<Utc>,
}

/// Subtitle audit history row stored in `subtitle_history`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleHistoryRow {
    pub id: String,
    pub catalog_item_id: Option<String>,
    pub media_file_id: Option<String>,
    pub action: String,
    pub language: String,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub provider: Option<String>,
    pub provider_sub_id: Option<String>,
    pub score: Option<i32>,
    pub sync_engine: Option<String>,
    pub detail_json: Value,
    pub created_at: DateTime<Utc>,
}

/// Persisted provider quota and circuit-breaker state stored in `subtitle_provider_state`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleProviderStateRow {
    pub provider: String,
    pub enabled: bool,
    pub daily_remaining: Option<i32>,
    pub daily_reset_at: Option<DateTime<Utc>>,
    pub backoff_until: Option<DateTime<Utc>>,
    pub consecutive_fails: i32,
    pub last_error: Option<String>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

/// Computed slot status after auditing embedded + sidecar subtitles against a language profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WantedLanguageSlot {
    pub lang: String,
    pub forced: bool,
    pub hi: HearingImpairedPolicy,
    pub needs_download: bool,
    pub is_upgrade: bool,
    pub existing_track_id: Option<String>,
    pub existing_score: Option<i32>,
    pub existing_hash_matched: bool,
}

fn slot_matches_embedded(item: &LanguageProfileItem, track: &MediaSubtitleTrack) -> bool {
    let track_lang = track
        .language
        .as_deref()
        .map(normalize_lang_code)
        .unwrap_or_else(|| "und".to_string());
    if track_lang != normalize_lang_code(&item.lang) {
        return false;
    }
    if item.forced != track.forced {
        return false;
    }
    match item.hi {
        HearingImpairedPolicy::Exclude => !track.hearing_impaired,
        HearingImpairedPolicy::Only => track.hearing_impaired,
        HearingImpairedPolicy::Include | HearingImpairedPolicy::Prefer => true,
    }
}

fn slot_matches_sidecar(item: &LanguageProfileItem, track: &SubtitleTrackRow) -> bool {
    if normalize_lang_code(&track.language) != normalize_lang_code(&item.lang) {
        return false;
    }
    if item.forced != track.forced {
        return false;
    }
    match item.hi {
        HearingImpairedPolicy::Exclude => !track.hearing_impaired,
        HearingImpairedPolicy::Only => track.hearing_impaired,
        HearingImpairedPolicy::Include | HearingImpairedPolicy::Prefer => true,
    }
}

/// Evaluate a [`SubtitleLanguageProfile`] against a file's audio tracks, embedded subtitles,
/// and sidecar subtitles, respecting `only_forced`, `audio_exclude`, `cutoff_lang`, and upgrades.
pub fn evaluate_profile_for_file(
    profile: &SubtitleLanguageProfile,
    audio_languages: &[String],
    embedded_tracks: &[MediaSubtitleTrack],
    sidecar_tracks: &[SubtitleTrackRow],
    is_movie: bool,
    now: DateTime<Utc>,
) -> Vec<WantedLanguageSlot> {
    let norm_audio: HashSet<String> = audio_languages
        .iter()
        .map(|l| normalize_lang_code(l))
        .collect();
    let min_score = if is_movie {
        profile.min_score_movie
    } else {
        profile.min_score_episode
    };
    let cutoff = profile.cutoff_lang.as_deref().map(normalize_lang_code);
    let mut out = Vec::new();

    for raw_item in &profile.items {
        let mut item = raw_item.clone();
        item.lang = normalize_lang_code(&item.lang);
        if profile.only_forced {
            item.forced = true;
        }

        // `audio_exclude` skips searching for non-forced subtitles when audio matches this language.
        if item.audio_exclude && !item.forced && norm_audio.contains(&item.lang) {
            continue;
        }

        let embedded_hit = embedded_tracks
            .iter()
            .any(|t| slot_matches_embedded(&item, t));
        if embedded_hit {
            if cutoff.as_deref() == Some(item.lang.as_str()) {
                break;
            }
            continue;
        }

        let matching_sidecar = sidecar_tracks
            .iter()
            .filter(|t| slot_matches_sidecar(&item, t))
            .max_by_key(|t| t.score.unwrap_or(0));

        if let Some(sc) = matching_sidecar {
            let sc_score = sc.score.unwrap_or(0);
            let within_age_limit = profile.upgrade_days_limit <= 0
                || (now - sc.created_at)
                    <= ChronoDuration::days(i64::from(profile.upgrade_days_limit));
            let upgrade_candidate = profile.upgrade_enabled
                && within_age_limit
                && !sc.hash_matched
                // An unscored disk or manually selected sidecar has no
                // comparable provider baseline. Never auto-replace it.
                && !matches!(sc.provider.as_deref(), Some("manual_upload" | "manual" | "disk"))
                && sc.score.is_some() && sc_score < 100;

            if upgrade_candidate {
                out.push(WantedLanguageSlot {
                    lang: item.lang.clone(),
                    forced: item.forced,
                    hi: item.hi,
                    needs_download: true,
                    is_upgrade: true,
                    existing_track_id: Some(sc.id.clone()),
                    existing_score: sc.score,
                    existing_hash_matched: sc.hash_matched,
                });
            }

            let cutoff_satisfied = sc.hash_matched || sc.score.is_none_or(|s| s >= min_score);
            if cutoff_satisfied && cutoff.as_deref() == Some(item.lang.as_str()) {
                break;
            }
        } else {
            out.push(WantedLanguageSlot {
                lang: item.lang.clone(),
                forced: item.forced,
                hi: item.hi,
                needs_download: true,
                is_upgrade: false,
                existing_track_id: None,
                existing_score: None,
                existing_hash_matched: false,
            });
        }
    }

    out
}

// ---------------------------------------------------------------------------
// 0021 SQLite CRUD (via Database::with_conn)
// ---------------------------------------------------------------------------

fn map_profile_row(row: &Row<'_>) -> monarr_db::rusqlite::Result<SubtitleLanguageProfile> {
    let items_s: String = row.get(3)?;
    let must_c_s: String = row.get(11)?;
    let must_nc_s: String = row.get(12)?;
    let created_s: String = row.get(13)?;
    let updated_s: String = row.get(14)?;
    let items: Vec<LanguageProfileItem> = serde_json::from_str(&items_s).unwrap_or_default();
    let only_forced = !items.is_empty() && items.iter().all(|i| i.forced);
    Ok(SubtitleLanguageProfile {
        id: row.get(0)?,
        name: row.get(1)?,
        is_default: row.get::<_, i64>(2)? != 0,
        items,
        cutoff_lang: row.get(4)?,
        only_forced,
        min_score_episode: row.get(5)?,
        min_score_movie: row.get(6)?,
        upgrade_enabled: row.get::<_, i64>(7)? != 0,
        upgrade_min_delta: row.get(8)?,
        upgrade_days_limit: row.get(9)?,
        auto_sync_enabled: row.get::<_, i64>(10)? != 0,
        must_contain: serde_json::from_str(&must_c_s).unwrap_or_default(),
        must_not_contain: serde_json::from_str(&must_nc_s).unwrap_or_default(),
        created_at: parse_utc(&created_s),
        updated_at: parse_utc(&updated_s),
    })
}

pub async fn list_subtitle_language_profiles(
    db: &Database,
) -> Result<Vec<SubtitleLanguageProfile>> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, name, is_default, items_json, cutoff_lang, min_score_episode,
                        min_score_movie, upgrade_enabled, upgrade_min_delta, upgrade_days_limit,
                        auto_sync_enabled, must_contain_json, must_not_contain_json,
                        created_at, updated_at
                 FROM subtitle_language_profiles
                 ORDER BY is_default DESC, name ASC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], map_profile_row)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
}

pub async fn get_subtitle_language_profile(
    db: &Database,
    profile_id: &str,
) -> Result<Option<SubtitleLanguageProfile>> {
    let id = profile_id.to_string();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT id, name, is_default, items_json, cutoff_lang, min_score_episode,
                    min_score_movie, upgrade_enabled, upgrade_min_delta, upgrade_days_limit,
                    auto_sync_enabled, must_contain_json, must_not_contain_json,
                    created_at, updated_at
             FROM subtitle_language_profiles WHERE id = ?1",
            params![id],
            map_profile_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

pub async fn get_default_subtitle_language_profile(
    db: &Database,
) -> Result<Option<SubtitleLanguageProfile>> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT id, name, is_default, items_json, cutoff_lang, min_score_episode,
                    min_score_movie, upgrade_enabled, upgrade_min_delta, upgrade_days_limit,
                    auto_sync_enabled, must_contain_json, must_not_contain_json,
                    created_at, updated_at
             FROM subtitle_language_profiles WHERE is_default = 1
             ORDER BY created_at ASC
             LIMIT 1",
            [],
            map_profile_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

pub async fn upsert_subtitle_language_profile(
    db: &Database,
    profile: &SubtitleLanguageProfile,
) -> Result<SubtitleLanguageProfile> {
    let mut p = profile.clone();
    if p.only_forced {
        for it in &mut p.items {
            it.forced = true;
        }
    }
    p.updated_at = Utc::now();
    let p_clone = p.clone();

    db.with_conn(move |conn| {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if p_clone.is_default {
            tx.execute(
                "UPDATE subtitle_language_profiles SET is_default = 0 WHERE id != ?1",
                params![p_clone.id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
        let items_s = serde_json::to_string(&p_clone.items)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let must_c_s = serde_json::to_string(&p_clone.must_contain)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let must_nc_s = serde_json::to_string(&p_clone.must_not_contain)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let created_s = fmt_utc(p_clone.created_at);
        // A same-second edit must still differ from the untouched seed.
        let updated_s = p_clone
            .updated_at
            .to_rfc3339_opts(SecondsFormat::Nanos, true);

        tx.execute(
            "INSERT INTO subtitle_language_profiles (
                id, name, is_default, items_json, cutoff_lang, min_score_episode,
                min_score_movie, upgrade_enabled, upgrade_min_delta, upgrade_days_limit,
                auto_sync_enabled, must_contain_json, must_not_contain_json,
                created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                is_default = excluded.is_default,
                items_json = excluded.items_json,
                cutoff_lang = excluded.cutoff_lang,
                min_score_episode = excluded.min_score_episode,
                min_score_movie = excluded.min_score_movie,
                upgrade_enabled = excluded.upgrade_enabled,
                upgrade_min_delta = excluded.upgrade_min_delta,
                upgrade_days_limit = excluded.upgrade_days_limit,
                auto_sync_enabled = excluded.auto_sync_enabled,
                must_contain_json = excluded.must_contain_json,
                must_not_contain_json = excluded.must_not_contain_json,
                updated_at = excluded.updated_at",
            params![
                p_clone.id,
                p_clone.name,
                i64::from(p_clone.is_default),
                items_s,
                p_clone.cutoff_lang,
                p_clone.min_score_episode,
                p_clone.min_score_movie,
                i64::from(p_clone.upgrade_enabled),
                p_clone.upgrade_min_delta,
                p_clone.upgrade_days_limit,
                i64::from(p_clone.auto_sync_enabled),
                must_c_s,
                must_nc_s,
                created_s,
                updated_s,
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(p_clone)
    })
    .await
}

pub async fn delete_subtitle_language_profile(db: &Database, profile_id: &str) -> Result<bool> {
    let id = profile_id.to_string();
    db.with_conn(move |conn| {
        let row: Option<(i64,)> = conn
            .query_row(
                "SELECT is_default FROM subtitle_language_profiles WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?,)),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let Some((is_def,)) = row else {
            return Ok(false);
        };
        if is_def != 0 {
            let total: i64 = conn
                .query_row("SELECT COUNT(*) FROM subtitle_language_profiles", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if total <= 1 {
                return Err(MonarrError::Policy(
                    "cannot delete the sole default subtitle language profile".into(),
                ));
            }
        }
        let deleted = conn
            .execute(
                "DELETE FROM subtitle_language_profiles WHERE id = ?1",
                params![id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(deleted > 0)
    })
    .await
}

pub async fn get_item_subtitle_profile(
    db: &Database,
    catalog_item_id: &str,
) -> Result<Option<ItemSubtitleProfile>> {
    let cid = catalog_item_id.to_string();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT catalog_item_id, profile_id, disabled, updated_at
             FROM item_subtitle_profiles WHERE catalog_item_id = ?1",
            params![cid],
            |r| {
                let up_s: String = r.get(3)?;
                Ok(ItemSubtitleProfile {
                    catalog_item_id: r.get(0)?,
                    profile_id: r.get(1)?,
                    disabled: r.get::<_, i64>(2)? != 0,
                    updated_at: parse_utc(&up_s),
                })
            },
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

pub async fn set_item_subtitle_profile(
    db: &Database,
    catalog_item_id: &str,
    profile_id: Option<&str>,
    disabled: bool,
) -> Result<ItemSubtitleProfile> {
    let cid = catalog_item_id.to_string();
    let pid = profile_id.map(str::to_string);
    let now = Utc::now();
    let now_s = fmt_utc(now);

    db.with_conn(move |conn| {
        conn.execute(
            "INSERT INTO item_subtitle_profiles (catalog_item_id, profile_id, disabled, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(catalog_item_id) DO UPDATE SET
                profile_id = excluded.profile_id,
                disabled = excluded.disabled,
                updated_at = excluded.updated_at",
            params![cid, pid, i64::from(disabled), now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(ItemSubtitleProfile {
            catalog_item_id: cid,
            profile_id: pid,
            disabled,
            updated_at: now,
        })
    })
    .await
}

/// Resolve the effective language profile for `catalog_item_id` (returns `None` when disabled).
pub async fn resolve_effective_profile_for_item(
    db: &Database,
    catalog_item_id: &str,
) -> Result<Option<SubtitleLanguageProfile>> {
    if let Some(binding) = get_item_subtitle_profile(db, catalog_item_id).await? {
        if binding.disabled {
            return Ok(None);
        }
        if let Some(pid) = binding.profile_id {
            if let Some(prof) = get_subtitle_language_profile(db, &pid).await? {
                return Ok(Some(prof));
            }
        }
    }
    get_default_subtitle_language_profile(db).await
}

pub(crate) fn map_subtitle_track_row(
    row: &Row<'_>,
) -> monarr_db::rusqlite::Result<SubtitleTrackRow> {
    let created_s: String = row.get(19)?;
    let updated_s: String = row.get(20)?;
    Ok(SubtitleTrackRow {
        id: row.get(0)?,
        media_file_id: row.get(1)?,
        catalog_item_id: row.get(2)?,
        path: row.get(3)?,
        language: row.get(4)?,
        format: row.get(5)?,
        forced: row.get::<_, i64>(6)? != 0,
        hearing_impaired: row.get::<_, i64>(7)? != 0,
        provider: row.get(8)?,
        provider_sub_id: row.get(9)?,
        release_name: row.get(10)?,
        score: row.get(11)?,
        hash_matched: row.get::<_, i64>(12)? != 0,
        synced: row.get::<_, i64>(13)? != 0,
        sync_engine: row.get(14)?,
        sync_offset_ms: row.get(15)?,
        sync_error: row.get(16)?,
        size_bytes: row.get(17)?,
        sha256: row.get(18)?,
        created_at: parse_utc(&created_s),
        updated_at: parse_utc(&updated_s),
    })
}

pub(crate) fn upsert_subtitle_track_tx(
    conn: &monarr_db::rusqlite::Connection,
    track: &SubtitleTrackRow,
) -> Result<()> {
    conn.execute(
        "INSERT INTO subtitle_tracks (
            id, media_file_id, catalog_item_id, path, language, format,
            forced, hearing_impaired, provider, provider_sub_id, release_name,
            score, hash_matched, synced, sync_engine, sync_offset_ms, sync_error,
            size_bytes, sha256, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)
         ON CONFLICT(path) DO UPDATE SET
            id = excluded.id,
            language = excluded.language,
            format = excluded.format,
            forced = excluded.forced,
            hearing_impaired = excluded.hearing_impaired,
            provider = excluded.provider,
            provider_sub_id = excluded.provider_sub_id,
            release_name = excluded.release_name,
            score = excluded.score,
            hash_matched = excluded.hash_matched,
            synced = excluded.synced,
            sync_engine = excluded.sync_engine,
            sync_offset_ms = excluded.sync_offset_ms,
            sync_error = excluded.sync_error,
            size_bytes = excluded.size_bytes,
            sha256 = excluded.sha256,
            updated_at = excluded.updated_at
         WHERE excluded.provider IS NOT 'disk'",
        params![
            track.id,
            track.media_file_id,
            track.catalog_item_id,
            track.path,
            track.language,
            track.format,
            i64::from(track.forced),
            i64::from(track.hearing_impaired),
            track.provider,
            track.provider_sub_id,
            track.release_name,
            track.score,
            i64::from(track.hash_matched),
            i64::from(track.synced),
            track.sync_engine,
            track.sync_offset_ms,
            track.sync_error,
            track.size_bytes,
            track.sha256,
            fmt_utc(track.created_at),
            fmt_utc(track.updated_at),
        ],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

pub async fn upsert_subtitle_track(db: &Database, track: &SubtitleTrackRow) -> Result<()> {
    let t = track.clone();
    db.with_conn(move |conn| upsert_subtitle_track_tx(conn, &t))
        .await
}

pub async fn list_subtitle_tracks_for_file(
    db: &Database,
    media_file_id: &str,
) -> Result<Vec<SubtitleTrackRow>> {
    let id = media_file_id.to_string();
    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, media_file_id, catalog_item_id, path, language, format,
                        forced, hearing_impaired, provider, provider_sub_id, release_name,
                        score, hash_matched, synced, sync_engine, sync_offset_ms, sync_error,
                        size_bytes, sha256, created_at, updated_at
                 FROM subtitle_tracks WHERE media_file_id = ?1
                 ORDER BY language ASC, forced ASC, hearing_impaired ASC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(params![id], map_subtitle_track_row)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
}

pub async fn get_subtitle_track(db: &Database, track_id: &str) -> Result<Option<SubtitleTrackRow>> {
    let id = track_id.to_string();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT id, media_file_id, catalog_item_id, path, language, format,
                    forced, hearing_impaired, provider, provider_sub_id, release_name,
                    score, hash_matched, synced, sync_engine, sync_offset_ms, sync_error,
                    size_bytes, sha256, created_at, updated_at
             FROM subtitle_tracks WHERE id = ?1",
            params![id],
            map_subtitle_track_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

pub(crate) fn delete_subtitle_track_tx(
    conn: &monarr_db::rusqlite::Connection,
    track_id: &str,
) -> Result<bool> {
    let n = conn
        .execute(
            "DELETE FROM subtitle_tracks WHERE id = ?1",
            params![track_id],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(n > 0)
}

pub async fn delete_subtitle_track(db: &Database, track_id: &str) -> Result<bool> {
    let id = track_id.to_string();
    db.with_conn(move |conn| delete_subtitle_track_tx(conn, &id))
        .await
}

pub async fn update_subtitle_track_sync_state(
    db: &Database,
    track_id: &str,
    synced: bool,
    sync_engine: &str,
    sync_offset_ms: Option<i64>,
    sync_error: Option<&str>,
) -> Result<()> {
    let id = track_id.to_string();
    let engine = sync_engine.to_string();
    let err = sync_error.map(str::to_string);
    let now_s = fmt_utc(Utc::now());
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE subtitle_tracks
             SET synced = ?2,
                 sync_engine = ?3,
                 sync_offset_ms = ?4,
                 sync_error = ?5,
                 updated_at = ?6
             WHERE id = ?1",
            params![id, i64::from(synced), engine, sync_offset_ms, err, now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

pub async fn add_to_subtitle_blacklist(db: &Database, entry: &SubtitleBlacklistRow) -> Result<()> {
    add_reviewed_subtitle_block(db, entry, None).await
}

/// Bind an interactive block to the reviewed provider result in the write
/// itself. Refreshing a block also retires any older unblock confirmations.
pub async fn add_reviewed_subtitle_block(
    db: &Database,
    entry: &SubtitleBlacklistRow,
    expected_track_id: Option<&str>,
) -> Result<()> {
    let reviewed = expected_track_id.map(str::to_owned);
    let e = entry.clone();
    db.with_conn(move |conn| {
        let changed = conn
            .execute(
                "INSERT INTO subtitle_blacklist (
                id, media_file_id, catalog_item_id, provider, provider_sub_id,
                language, release_name, reason, created_at
             )
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9
             WHERE ?10 IS NULL OR EXISTS (
                 SELECT 1 FROM subtitle_tracks t JOIN media_files f
                   ON f.id = t.media_file_id AND f.catalog_item_id = t.catalog_item_id
                 WHERE t.id = ?10 AND t.media_file_id = ?2 AND t.catalog_item_id = ?3
                   AND t.provider = ?4 AND t.provider_sub_id = ?5
             )
             ON CONFLICT(media_file_id, provider, provider_sub_id) DO UPDATE SET
                id = excluded.id,
                created_at = excluded.created_at,
                catalog_item_id = excluded.catalog_item_id,
                language = excluded.language,
                reason = excluded.reason,
                release_name = COALESCE(excluded.release_name, subtitle_blacklist.release_name)",
                params![
                    e.id,
                    e.media_file_id,
                    e.catalog_item_id,
                    e.provider,
                    e.provider_sub_id,
                    e.language,
                    e.release_name,
                    e.reason,
                    fmt_utc(e.created_at),
                    reviewed,
                ],
            )
            .map_err(|err| MonarrError::Database(err.to_string()))?;
        if changed != 1 {
            return Err(MonarrError::Policy(
                "conflict: This subtitle changed. Refresh the list before blocking a download."
                    .into(),
            ));
        }
        Ok(())
    })
    .await
}

pub async fn list_subtitle_blacklist_for_file(
    db: &Database,
    media_file_id: &str,
) -> Result<Vec<SubtitleBlacklistRow>> {
    let mf = media_file_id.to_string();
    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, media_file_id, catalog_item_id, provider, provider_sub_id,
                        language, release_name, reason, created_at
                 FROM subtitle_blacklist WHERE media_file_id = ?1
                 ORDER BY created_at DESC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(params![mf], |r| {
                let cr: String = r.get(8)?;
                Ok(SubtitleBlacklistRow {
                    id: r.get(0)?,
                    media_file_id: r.get(1)?,
                    catalog_item_id: r.get(2)?,
                    provider: r.get(3)?,
                    provider_sub_id: r.get(4)?,
                    language: r.get(5)?,
                    release_name: r.get(6)?,
                    reason: r.get(7)?,
                    created_at: parse_utc(&cr),
                })
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
}

pub async fn is_subtitle_blacklisted(
    db: &Database,
    media_file_id: &str,
    provider: &str,
    provider_sub_id: &str,
) -> Result<bool> {
    let mf = media_file_id.to_string();
    let prov = provider.to_string();
    let sid = provider_sub_id.to_string();
    db.with_conn(move |conn| {
        let cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM subtitle_blacklist
                 WHERE media_file_id = ?1 AND provider = ?2 AND provider_sub_id = ?3",
                params![mf, prov, sid],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(cnt > 0)
    })
    .await
}

pub(crate) fn insert_subtitle_history_row(
    conn: &monarr_db::rusqlite::Connection,
    row: &SubtitleHistoryRow,
) -> Result<()> {
    let detail_s = serde_json::to_string(&row.detail_json)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    conn.execute(
        "INSERT INTO subtitle_history (
            id, catalog_item_id, media_file_id, action, language, forced,
            hearing_impaired, provider, provider_sub_id, score, sync_engine,
            detail_json, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            row.id,
            row.catalog_item_id,
            row.media_file_id,
            row.action,
            row.language,
            i64::from(row.forced),
            i64::from(row.hearing_impaired),
            row.provider,
            row.provider_sub_id,
            row.score,
            row.sync_engine,
            detail_s,
            fmt_utc(row.created_at),
        ],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

pub async fn record_subtitle_history(db: &Database, row: &SubtitleHistoryRow) -> Result<()> {
    let h = row.clone();
    db.with_conn(move |conn| insert_subtitle_history_row(conn, &h))
        .await
}

fn is_valid_lowercase_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn record_track_sync_result_tx(
    tx: &monarr_db::rusqlite::Transaction<'_>,
    track: &SubtitleTrackRow,
    outcome: &crate::SyncOutcome,
    row: &SubtitleHistoryRow,
    installed: Option<(&str, i64)>,
) -> Result<()> {
    if row.catalog_item_id.as_deref() != Some(track.catalog_item_id.as_str())
        || row.media_file_id.as_deref() != Some(track.media_file_id.as_str())
    {
        return Err(MonarrError::Policy(
            "subtitle history row does not match track ownership".into(),
        ));
    }

    let installed_update = if outcome.synced {
        match installed {
            Some((sha256, size_bytes)) => {
                if !is_valid_lowercase_sha256(sha256) || size_bytes < 0 {
                    return Err(MonarrError::Policy(
                        "invalid installed subtitle track digest or size".into(),
                    ));
                }
                Some((sha256, size_bytes))
            }
            None => None,
        }
    } else {
        None
    };

    let expected_updated_at = fmt_utc(track.updated_at);
    let now_s = fmt_utc(Utc::now());

    let valid: Option<i64> = tx
        .query_row(
            "SELECT 1
             FROM subtitle_tracks st
             INNER JOIN media_files mf ON mf.id = st.media_file_id
             INNER JOIN catalog_items ci ON ci.id = mf.catalog_item_id
             WHERE st.id = ?1
               AND st.media_file_id = ?2
               AND st.catalog_item_id = ?3
               AND st.path = ?4
               AND st.updated_at = ?5
               AND mf.catalog_item_id = st.catalog_item_id
               AND mf.superseded = 0
               AND NOT monarr_restricted_kind(ci.kind)",
            params![
                track.id,
                track.media_file_id,
                track.catalog_item_id,
                track.path,
                expected_updated_at,
            ],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;

    if valid.is_none() {
        return Err(MonarrError::Policy(
            "subtitle track no longer matches active visible media file".into(),
        ));
    }

    let updated = if let Some((sha256, size_bytes)) = installed_update {
        tx.execute(
            "UPDATE subtitle_tracks
             SET synced = ?6,
                 sync_engine = ?7,
                 sync_offset_ms = ?8,
                 sync_error = ?9,
                 sha256 = ?10,
                 size_bytes = ?11,
                 updated_at = ?12
             WHERE id = ?1
               AND media_file_id = ?2
               AND catalog_item_id = ?3
               AND path = ?4
               AND updated_at = ?5",
            params![
                track.id,
                track.media_file_id,
                track.catalog_item_id,
                track.path,
                expected_updated_at,
                i64::from(outcome.synced),
                outcome.sync_engine,
                outcome.sync_offset_ms,
                outcome.error,
                sha256,
                size_bytes,
                now_s,
            ],
        )
    } else {
        tx.execute(
            "UPDATE subtitle_tracks
             SET synced = ?6,
                 sync_engine = ?7,
                 sync_offset_ms = ?8,
                 sync_error = ?9,
                 updated_at = ?10
             WHERE id = ?1
               AND media_file_id = ?2
               AND catalog_item_id = ?3
               AND path = ?4
               AND updated_at = ?5",
            params![
                track.id,
                track.media_file_id,
                track.catalog_item_id,
                track.path,
                expected_updated_at,
                i64::from(outcome.synced),
                outcome.sync_engine,
                outcome.sync_offset_ms,
                outcome.error,
                now_s,
            ],
        )
    }
    .map_err(|e| MonarrError::Database(e.to_string()))?;

    if updated != 1 {
        return Err(MonarrError::Policy(
            "subtitle track changed before sync state update".into(),
        ));
    }

    if outcome.synced {
        tx.execute(
            "UPDATE kv_settings
             SET value_json = json_set(value_json, '$.updated_at', ?1),
                 updated_at = ?1
             WHERE key GLOB 'publication.subtitle.v1.*'
               AND json_valid(value_json) = 1
               AND json_extract(value_json, '$.track_id') = ?2
               AND json_extract(value_json, '$.media_file_id') = ?3
               AND json_extract(value_json, '$.catalog_item_id') = ?4
               AND json_extract(value_json, '$.state') = 'committed'",
            params![now_s, track.id, track.media_file_id, track.catalog_item_id],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    }

    insert_subtitle_history_row(tx, row)?;
    Ok(())
}

pub async fn record_track_sync_result(
    db: &Database,
    track: &SubtitleTrackRow,
    outcome: &crate::SyncOutcome,
    row: &SubtitleHistoryRow,
) -> Result<()> {
    let t = track.clone();
    let o = outcome.clone();
    let h = row.clone();

    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        record_track_sync_result_tx(&tx, &t, &o, &h, None)?;
        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

pub async fn list_subtitle_history(
    db: &Database,
    catalog_item_id: Option<&str>,
    limit: usize,
    offset: usize,
) -> Result<Vec<SubtitleHistoryRow>> {
    let item = catalog_item_id.map(str::to_string);
    let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(100);
    let off = i64::try_from(offset).unwrap_or(0);
    db.with_conn(move |conn| {
        let map_hist = |r: &Row<'_>| -> monarr_db::rusqlite::Result<SubtitleHistoryRow> {
            let det: String = r.get(11)?;
            let cr: String = r.get(12)?;
            Ok(SubtitleHistoryRow {
                id: r.get(0)?,
                catalog_item_id: r.get(1)?,
                media_file_id: r.get(2)?,
                action: r.get(3)?,
                language: r.get(4)?,
                forced: r.get::<_, i64>(5)? != 0,
                hearing_impaired: r.get::<_, i64>(6)? != 0,
                provider: r.get(7)?,
                provider_sub_id: r.get(8)?,
                score: r.get(9)?,
                sync_engine: r.get(10)?,
                detail_json: serde_json::from_str(&det).unwrap_or_else(|_| json!({})),
                created_at: parse_utc(&cr),
            })
        };

        const SELECT_FROM: &str =
            "SELECT sh.id, sh.catalog_item_id, sh.media_file_id, sh.action, sh.language, sh.forced,
                    sh.hearing_impaired, sh.provider, sh.provider_sub_id, sh.score, sh.sync_engine,
                    sh.detail_json, sh.created_at
             FROM subtitle_history sh
             LEFT JOIN catalog_items ci_direct ON ci_direct.id = sh.catalog_item_id
             LEFT JOIN media_files mf ON mf.id = sh.media_file_id
             LEFT JOIN catalog_items ci_file ON ci_file.id = mf.catalog_item_id";
        const VISIBILITY_FILTER: &str =
            "(ci_direct.kind IS NULL OR NOT monarr_restricted_kind(ci_direct.kind))
             AND (ci_file.kind IS NULL OR NOT monarr_restricted_kind(ci_file.kind))
             AND (sh.catalog_item_id IS NULL OR mf.catalog_item_id IS NULL OR sh.catalog_item_id = mf.catalog_item_id)";

        let mut out = Vec::new();
        if let Some(cid) = item {
            let sql = format!(
                "{SELECT_FROM}
                 WHERE sh.catalog_item_id = ?1
                   AND {VISIBILITY_FILTER}
                 ORDER BY sh.created_at DESC
                 LIMIT ?2 OFFSET ?3"
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![cid, lim, off], map_hist)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
        } else {
            let sql = format!(
                "{SELECT_FROM}
                 WHERE {VISIBILITY_FILTER}
                 ORDER BY sh.created_at DESC
                 LIMIT ?1 OFFSET ?2"
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![lim, off], map_hist)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
        }
        Ok(out)
    })
    .await
}

fn map_subtitle_provider_state_row(
    r: &Row<'_>,
) -> monarr_db::rusqlite::Result<SubtitleProviderStateRow> {
    let reset_s: Option<String> = r.get(3)?;
    let backoff_s: Option<String> = r.get(4)?;
    let succ_s: Option<String> = r.get(7)?;
    let upd_s: String = r.get(8)?;
    Ok(SubtitleProviderStateRow {
        provider: r.get(0)?,
        enabled: r.get::<_, i64>(1)? != 0,
        daily_remaining: r.get(2)?,
        daily_reset_at: reset_s.as_deref().map(parse_utc),
        backoff_until: backoff_s.as_deref().map(parse_utc),
        consecutive_fails: r.get(5)?,
        last_error: r.get(6)?,
        last_success_at: succ_s.as_deref().map(parse_utc),
        updated_at: parse_utc(&upd_s),
    })
}

pub async fn get_subtitle_provider_state(
    db: &Database,
    provider: &str,
) -> Result<Option<SubtitleProviderStateRow>> {
    let prov = provider.to_string();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT provider, enabled, daily_remaining, daily_reset_at, backoff_until,
                    consecutive_fails, last_error, last_success_at, updated_at
             FROM subtitle_provider_state WHERE provider = ?1",
            params![prov],
            map_subtitle_provider_state_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

pub async fn upsert_subtitle_provider_state(
    db: &Database,
    state: &SubtitleProviderStateRow,
) -> Result<()> {
    let s = state.clone();
    db.with_conn(move |conn| {
        conn.execute(
            "INSERT INTO subtitle_provider_state (
                provider, enabled, daily_remaining, daily_reset_at, backoff_until,
                consecutive_fails, last_error, last_success_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(provider) DO UPDATE SET
                enabled = excluded.enabled,
                daily_remaining = excluded.daily_remaining,
                daily_reset_at = excluded.daily_reset_at,
                backoff_until = excluded.backoff_until,
                consecutive_fails = excluded.consecutive_fails,
                last_error = excluded.last_error,
                last_success_at = excluded.last_success_at,
                updated_at = excluded.updated_at",
            params![
                s.provider,
                i64::from(s.enabled),
                s.daily_remaining,
                s.daily_reset_at.map(fmt_utc),
                s.backoff_until.map(fmt_utc),
                s.consecutive_fails,
                s.last_error,
                s.last_success_at.map(fmt_utc),
                fmt_utc(s.updated_at),
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

pub async fn list_subtitle_provider_states(db: &Database) -> Result<Vec<SubtitleProviderStateRow>> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT provider, enabled, daily_remaining, daily_reset_at, backoff_until,
                        consecutive_fails, last_error, last_success_at, updated_at
                 FROM subtitle_provider_state ORDER BY provider ASC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], map_subtitle_provider_state_row)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
}

/// Exponential cooldown in seconds for transient external provider failures (`60s` -> `3600s`).
pub fn compute_provider_backoff_secs(consecutive_fails: i32) -> i64 {
    let exp = u32::try_from(consecutive_fails.saturating_sub(1))
        .unwrap_or(0)
        .min(6);
    PROVIDER_BACKOFF_BASE_SECS
        .saturating_mul(1i64 << exp)
        .min(PROVIDER_BACKOFF_MAX_SECS)
}

/// Atomically record a transient/rate-limit failure in `subtitle_provider_state` with exponential
/// backoff and return the effective `backoff_until` timestamp.
pub async fn record_subtitle_provider_failure(
    db: &Database,
    provider: &str,
    err_msg: &str,
    explicit_backoff_until: Option<DateTime<Utc>>,
) -> Result<DateTime<Utc>> {
    let prov = provider.to_string();
    let msg = err_msg.to_string();
    db.with_conn(move |conn| {
        let now = Utc::now();
        let prev: Option<SubtitleProviderStateRow> = conn
            .query_row(
                "SELECT provider, enabled, daily_remaining, daily_reset_at, backoff_until,
                        consecutive_fails, last_error, last_success_at, updated_at
                 FROM subtitle_provider_state WHERE provider = ?1",
                params![prov],
                map_subtitle_provider_state_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let (enabled, daily_remaining, daily_reset_at, prev_backoff, prev_fails, last_success_at) =
            match prev {
                Some(p) => (
                    p.enabled,
                    p.daily_remaining,
                    p.daily_reset_at,
                    p.backoff_until,
                    p.consecutive_fails,
                    p.last_success_at,
                ),
                None => (true, None, None, None, 0, None),
            };
        let new_fails = prev_fails.saturating_add(1).max(1);
        let computed = explicit_backoff_until.unwrap_or_else(|| {
            now + ChronoDuration::seconds(compute_provider_backoff_secs(new_fails))
        });
        let eff_backoff = match prev_backoff {
            Some(prev_u) if prev_u > computed => prev_u,
            _ => computed,
        };

        conn.execute(
            "INSERT INTO subtitle_provider_state (
                provider, enabled, daily_remaining, daily_reset_at, backoff_until,
                consecutive_fails, last_error, last_success_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(provider) DO UPDATE SET
                enabled = excluded.enabled,
                daily_remaining = excluded.daily_remaining,
                daily_reset_at = excluded.daily_reset_at,
                backoff_until = excluded.backoff_until,
                consecutive_fails = excluded.consecutive_fails,
                last_error = excluded.last_error,
                last_success_at = excluded.last_success_at,
                updated_at = excluded.updated_at",
            params![
                prov,
                i64::from(enabled),
                daily_remaining,
                daily_reset_at.map(fmt_utc),
                Some(fmt_utc(eff_backoff)),
                new_fails,
                Some(msg),
                last_success_at.map(fmt_utc),
                fmt_utc(now),
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(eff_backoff)
    })
    .await
}

/// Clear transient failure/backoff state on provider recovery without writing on already-clean runs.
pub async fn record_subtitle_provider_success(db: &Database, provider: &str) -> Result<()> {
    let prov = provider.to_string();
    db.with_conn(move |conn| {
        let existing: Option<(i32, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT consecutive_fails, backoff_until, last_error
                 FROM subtitle_provider_state WHERE provider = ?1",
                params![prov],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let Some((fails, backoff, err)) = existing else {
            return Ok(());
        };
        // A late search result must not cancel a newer OpenSubtitles limit.
        if prov == "opensubtitles"
            && backoff
                .as_deref()
                .is_some_and(|s| parse_utc(s) > Utc::now())
        {
            return Ok(());
        }
        if fails == 0 && backoff.is_none() && err.is_none() {
            return Ok(());
        }
        let now_s = fmt_utc(Utc::now());
        conn.execute(
            "UPDATE subtitle_provider_state
             SET backoff_until = NULL,
                 consecutive_fails = 0,
                 last_error = NULL,
                 last_success_at = ?2,
                 updated_at = ?2
             WHERE provider = ?1",
            params![prov, now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}
// ---------------------------------------------------------------------------

/// Compute the canonical OpenSubtitles 64-bit `moviehash` and byte size using a single
/// 64 KiB stack buffer (head 64 KiB + tail 64 KiB via `SeekFrom::End(-65536)`).
pub fn compute_opensubtitles_moviehash(path: &Path) -> Result<(String, u64)> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    if size < MOVIEHASH_CHUNK_BYTES as u64 {
        return Err(MonarrError::Parse(format!(
            "file '{}' ({} bytes) is smaller than 64 KiB required for OpenSubtitles moviehash",
            path.display(),
            size
        )));
    }

    let mut hash: u64 = size;
    let mut buf = [0u8; MOVIEHASH_CHUNK_BYTES];

    file.read_exact(&mut buf)?;
    for chunk in buf.as_chunks::<8>().0 {
        let word = u64::from_le_bytes(*chunk);
        hash = hash.wrapping_add(word);
    }

    file.seek(SeekFrom::End(-(MOVIEHASH_CHUNK_BYTES as i64)))?;
    file.read_exact(&mut buf)?;
    for chunk in buf.as_chunks::<8>().0 {
        let word = u64::from_le_bytes(*chunk);
        hash = hash.wrapping_add(word);
    }

    Ok((format!("{hash:016x}"), size))
}

// ---------------------------------------------------------------------------
// Provider Types, Scoring Engine & Implementations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleSearchQuery {
    pub media_file_id: String,
    pub catalog_item_id: String,
    pub media_kind: MediaKind,
    pub title: String,
    pub year: Option<u16>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub language: String,
    pub forced: bool,
    pub hi_policy: HearingImpairedPolicy,
    pub moviehash: Option<String>,
    pub moviebytesize: Option<u64>,
    pub video_path: Option<PathBuf>,
    pub release_name: Option<String>,
    pub release_group: Option<String>,
    pub edition: Option<String>,
    pub quality_label: Option<String>,
}

impl SubtitleSearchQuery {
    /// A fixed read-only lookup keeps library data out of credential and connection tests.
    pub fn provider_probe() -> Self {
        Self {
            media_file_id: "probe".into(),
            catalog_item_id: "probe".into(),
            media_kind: MediaKind::Movie,
            title: "The Matrix".into(),
            year: Some(1999),
            season: None,
            episode: None,
            imdb_id: Some("tt0133093".into()),
            tmdb_id: Some(603),
            tvdb_id: None,
            language: "en".into(),
            forced: false,
            hi_policy: HearingImpairedPolicy::Include,
            moviehash: None,
            moviebytesize: None,
            video_path: None,
            release_name: None,
            release_group: None,
            edition: None,
            quality_label: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleCandidate {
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
    #[serde(default)]
    pub metadata_json: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderSearchOutput {
    pub provider: String,
    pub candidates: Vec<SubtitleCandidate>,
    pub rate_limited_until: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct DownloadedSubtitle {
    pub content: String,
    pub format: SidecarSubtitleFormat,
    pub detected_encoding: String,
    pub provider: String,
    pub provider_sub_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderHealth {
    pub provider: String,
    pub ok: bool,
    pub detail: String,
    pub authenticated: bool,
}

#[derive(Debug, Clone)]
pub enum ProviderError {
    RateLimited {
        provider: String,
        retry_after: Option<Duration>,
        daily_reset_at: Option<DateTime<Utc>>,
        message: String,
    },
    AuthFailed(String),
    Network(String),
    InvalidPayload(String),
    NotConfigured(String),
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited {
                provider, message, ..
            } => write!(f, "{provider} rate limited: {message}"),
            Self::AuthFailed(m) => write!(f, "provider auth failed: {m}"),
            Self::Network(m) => write!(f, "provider network error: {m}"),
            Self::InvalidPayload(m) => write!(f, "invalid provider payload: {m}"),
            Self::NotConfigured(m) => write!(f, "provider not configured: {m}"),
        }
    }
}

impl std::error::Error for ProviderError {}

#[async_trait]
pub trait SubtitleProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn supports_movies(&self) -> bool {
        true
    }
    fn supports_episodes(&self) -> bool {
        true
    }
    fn requires_auth(&self) -> bool {
        false
    }
    fn is_configured(&self) -> bool {
        true
    }
    async fn search(
        &self,
        q: &SubtitleSearchQuery,
    ) -> std::result::Result<ProviderSearchOutput, ProviderError>;
    async fn download(
        &self,
        candidate: &SubtitleCandidate,
        target_season: Option<i32>,
        target_episode: Option<i32>,
    ) -> std::result::Result<DownloadedSubtitle, ProviderError>;
    async fn test_connection(&self) -> std::result::Result<ProviderHealth, ProviderError>;
}

// ---------------------------------------------------------------------------
// Bazarr Smart Scoring Engine
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreBreakdown {
    pub total_points: i32,
    pub max_points: i32,
    pub score_pct: i32,
    pub disqualified_reason: Option<String>,
    pub hash_points: i32,
    pub title_id_points: i32,
    pub year_points: i32,
    pub season_episode_points: i32,
    pub release_group_points: i32,
    pub source_points: i32,
    pub video_codec_points: i32,
    pub resolution_points: i32,
    pub audio_codec_points: i32,
    pub streaming_service_points: i32,
    pub uploader_points: i32,
    pub edition_points: i32,
    pub flag_points: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoredSubtitleCandidate {
    pub candidate: SubtitleCandidate,
    pub breakdown: ScoreBreakdown,
    pub blacklisted: bool,
    pub meets_threshold: bool,
}

#[derive(Debug, Default)]
struct ReleaseTokens {
    release_group: Option<String>,
    source: Option<&'static str>,
    video_codec: Option<&'static str>,
    resolution: Option<&'static str>,
    audio_codec: Option<&'static str>,
    streaming: Option<&'static str>,
    edition: Option<&'static str>,
}

fn extract_release_tokens(raw: &str) -> ReleaseTokens {
    let lower = raw.to_ascii_lowercase();
    let padded = format!(" {lower} ");
    let normalized = padded.replace(['.', '_', '[', ']', '(', ')'], " ");

    let source = if normalized.contains(" remux ") {
        Some("remux")
    } else if normalized.contains(" bluray ")
        || normalized.contains(" blu-ray ")
        || normalized.contains(" bdrip ")
    {
        Some("bluray")
    } else if normalized.contains(" web-dl ") || normalized.contains(" webdl ") {
        Some("webdl")
    } else if normalized.contains(" webrip ") || normalized.contains(" web ") {
        Some("webrip")
    } else if normalized.contains(" hdtv ") {
        Some("hdtv")
    } else {
        None
    };

    let video_codec = if normalized.contains(" x265 ")
        || normalized.contains(" h265 ")
        || normalized.contains(" hevc ")
        || normalized.contains(" h 265 ")
    {
        Some("x265")
    } else if normalized.contains(" x264 ")
        || normalized.contains(" h264 ")
        || normalized.contains(" avc ")
        || normalized.contains(" h 264 ")
    {
        Some("x264")
    } else if normalized.contains(" av1 ") {
        Some("av1")
    } else if normalized.contains(" vc-1 ") || normalized.contains(" vc1 ") {
        Some("vc1")
    } else {
        None
    };

    let resolution = if normalized.contains(" 2160p ")
        || normalized.contains(" 4k ")
        || normalized.contains(" uhd ")
    {
        Some("2160p")
    } else if normalized.contains(" 1080p ") {
        Some("1080p")
    } else if normalized.contains(" 720p ") {
        Some("720p")
    } else if normalized.contains(" 480p ") {
        Some("480p")
    } else {
        None
    };

    let audio_codec = if normalized.contains(" atmos ") {
        Some("atmos")
    } else if normalized.contains(" truehd ") {
        Some("truehd")
    } else if normalized.contains(" dts-hd ") || normalized.contains(" dts ") {
        Some("dts")
    } else if normalized.contains(" ddp ")
        || normalized.contains(" ddp5")
        || normalized.contains(" ddp2")
        || normalized.contains(" ddp7")
        || normalized.contains(" eac3 ")
        || normalized.contains(" dd+ ")
    {
        Some("ddp")
    } else if normalized.contains(" aac ") {
        Some("aac")
    } else {
        None
    };

    let streaming = ["amzn", "nf", "dsnp", "atvp", "hmax", "hulu", "pcok", "pmtp"]
        .into_iter()
        .find(|tag| normalized.contains(&format!(" {tag} ")));

    let edition =
        if normalized.contains(" directors cut ") || normalized.contains(" director s cut ") {
            Some("directors_cut")
        } else if normalized.contains(" extended ") {
            Some("extended")
        } else if normalized.contains(" imax ") {
            Some("imax")
        } else if normalized.contains(" unrated ") {
            Some("unrated")
        } else {
            None
        };

    let trimmed = raw.trim();
    let lower_trimmed = trimmed.to_ascii_lowercase();
    let stem_no_ext = if lower_trimmed.ends_with(".srt")
        || lower_trimmed.ends_with(".ass")
        || lower_trimmed.ends_with(".ssa")
        || lower_trimmed.ends_with(".vtt")
        || lower_trimmed.ends_with(".sub")
        || lower_trimmed.ends_with(".idx")
    {
        &trimmed[..trimmed.len() - 4]
    } else {
        trimmed
    };
    let release_group = stem_no_ext
        .rsplit_once('-')
        .map(|(_, g)| {
            g.split([' ', '.', '[', '('])
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|g| {
            !g.is_empty()
                && g.len() <= 24
                && g.chars().any(|c| c.is_ascii_alphabetic())
                && !matches!(
                    g.as_str(),
                    "dl" | "ray"
                        | "hd"
                        | "ma"
                        | "rip"
                        | "web"
                        | "blu"
                        | "dvd"
                        | "tv"
                        | "cam"
                        | "scr"
                        | "ts"
                        | "hdr"
                        | "sdr"
                        | "avc"
                        | "hevc"
                        | "x264"
                        | "x265"
                        | "h264"
                        | "h265"
                        | "dts"
                        | "aac"
                        | "ac3"
                        | "eac3"
                        | "dd"
                        | "ddp"
                        | "atmos"
                        | "flac"
                        | "truehd"
                        | "remux"
                        | "repack"
                        | "proper"
                        | "internal"
                        | "extended"
                        | "unrated"
                        | "imax"
                )
        });

    ReleaseTokens {
        release_group,
        source,
        video_codec,
        resolution,
        audio_codec,
        streaming,
        edition,
    }
}

fn title_matches(expected: &str, candidate: &str) -> bool {
    let norm = |s: &str| -> String {
        s.to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let e = norm(expected);
    let c = norm(candidate);
    if e.is_empty() || c.is_empty() {
        return false;
    }
    c.contains(&e)
}

/// Score a subtitle candidate against video metadata using Bazarr's weighted point model.
pub fn score_candidate(
    query: &SubtitleSearchQuery,
    candidate: &SubtitleCandidate,
    profile: Option<&SubtitleLanguageProfile>,
) -> ScoreBreakdown {
    let is_episode = matches!(query.media_kind, MediaKind::Tv);
    let max_points = if is_episode { 360 } else { 120 };

    let mut hash_points = 0i32;
    let mut title_id_points = 0i32;
    let mut year_points = 0i32;
    let mut season_episode_points = 0i32;
    let mut release_group_points = 0i32;
    let mut source_points = 0i32;
    let mut video_codec_points = 0i32;
    let mut resolution_points = 0i32;
    let mut audio_codec_points = 0i32;
    let mut streaming_service_points = 0i32;
    let mut uploader_points = 0i32;
    let mut edition_points = 0i32;
    let mut flag_points = 0i32;

    // 1. Hard policy filters (forced / HI / must_contain / must_not_contain / season+episode mismatch).
    if query.forced != candidate.forced {
        return ScoreBreakdown {
            total_points: 0,
            max_points,
            score_pct: 0,
            disqualified_reason: Some("forced flag mismatch".into()),
            hash_points,
            title_id_points,
            year_points,
            season_episode_points,
            release_group_points,
            source_points,
            video_codec_points,
            resolution_points,
            audio_codec_points,
            streaming_service_points,
            uploader_points,
            edition_points,
            flag_points,
        };
    }

    match query.hi_policy {
        HearingImpairedPolicy::Exclude if candidate.hearing_impaired => {
            return ScoreBreakdown {
                total_points: 0,
                max_points,
                score_pct: 0,
                disqualified_reason: Some("hearing_impaired excluded by profile".into()),
                hash_points,
                title_id_points,
                year_points,
                season_episode_points,
                release_group_points,
                source_points,
                video_codec_points,
                resolution_points,
                audio_codec_points,
                streaming_service_points,
                uploader_points,
                edition_points,
                flag_points,
            };
        }
        HearingImpairedPolicy::Only if !candidate.hearing_impaired => {
            return ScoreBreakdown {
                total_points: 0,
                max_points,
                score_pct: 0,
                disqualified_reason: Some("profile requires hearing_impaired".into()),
                hash_points,
                title_id_points,
                year_points,
                season_episode_points,
                release_group_points,
                source_points,
                video_codec_points,
                resolution_points,
                audio_codec_points,
                streaming_service_points,
                uploader_points,
                edition_points,
                flag_points,
            };
        }
        HearingImpairedPolicy::Prefer if candidate.hearing_impaired => {
            flag_points = 1;
        }
        _ => {}
    }

    if let Some(prof) = profile {
        let haystack = format!(
            "{} {}",
            candidate.release_name.to_ascii_lowercase(),
            candidate
                .uploader
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase()
        );
        for req in &prof.must_contain {
            let needle = req.trim().to_ascii_lowercase();
            if !needle.is_empty() && !haystack.contains(&needle) {
                return ScoreBreakdown {
                    total_points: 0,
                    max_points,
                    score_pct: 0,
                    disqualified_reason: Some(format!("missing required term '{req}'")),
                    hash_points,
                    title_id_points,
                    year_points,
                    season_episode_points,
                    release_group_points,
                    source_points,
                    video_codec_points,
                    resolution_points,
                    audio_codec_points,
                    streaming_service_points,
                    uploader_points,
                    edition_points,
                    flag_points,
                };
            }
        }
        for forbid in &prof.must_not_contain {
            let needle = forbid.trim().to_ascii_lowercase();
            if !needle.is_empty() && haystack.contains(&needle) {
                return ScoreBreakdown {
                    total_points: 0,
                    max_points,
                    score_pct: 0,
                    disqualified_reason: Some(format!("matched forbidden term '{forbid}'")),
                    hash_points,
                    title_id_points,
                    year_points,
                    season_episode_points,
                    release_group_points,
                    source_points,
                    video_codec_points,
                    resolution_points,
                    audio_codec_points,
                    streaming_service_points,
                    uploader_points,
                    edition_points,
                    flag_points,
                };
            }
        }
    }

    if is_episode {
        if let (Some(qs), Some(cs)) = (query.season, candidate.season) {
            if qs != cs {
                return ScoreBreakdown {
                    total_points: 0,
                    max_points,
                    score_pct: 0,
                    disqualified_reason: Some(format!("season mismatch {cs} != {qs}")),
                    hash_points,
                    title_id_points,
                    year_points,
                    season_episode_points,
                    release_group_points,
                    source_points,
                    video_codec_points,
                    resolution_points,
                    audio_codec_points,
                    streaming_service_points,
                    uploader_points,
                    edition_points,
                    flag_points,
                };
            }
            season_episode_points += 30;
        }
        if let (Some(qe), Some(ce)) = (query.episode, candidate.episode) {
            if qe != ce {
                return ScoreBreakdown {
                    total_points: 0,
                    max_points,
                    score_pct: 0,
                    disqualified_reason: Some(format!("episode mismatch {ce} != {qe}")),
                    hash_points,
                    title_id_points,
                    year_points,
                    season_episode_points,
                    release_group_points,
                    source_points,
                    video_codec_points,
                    resolution_points,
                    audio_codec_points,
                    streaming_service_points,
                    uploader_points,
                    edition_points,
                    flag_points,
                };
            }
            season_episode_points += 30;
        }
    }

    if candidate.moviehash_match {
        hash_points = if is_episode { 359 } else { 119 };
        let total = (hash_points + flag_points).clamp(0, max_points);
        let pct = (total * 100) / max_points;
        return ScoreBreakdown {
            total_points: total,
            max_points,
            score_pct: pct,
            disqualified_reason: None,
            hash_points,
            title_id_points,
            year_points,
            season_episode_points,
            release_group_points,
            source_points,
            video_codec_points,
            resolution_points,
            audio_codec_points,
            streaming_service_points,
            uploader_points,
            edition_points,
            flag_points,
        };
    }

    if candidate.imdb_match
        || candidate.tmdb_match
        || title_matches(&query.title, &candidate.release_name)
    {
        title_id_points = if is_episode { 180 } else { 60 };
    }

    if let (Some(qy), Some(cy)) = (query.year, candidate.year) {
        if qy == cy {
            year_points = if is_episode { 90 } else { 30 };
        }
    } else if let Some(qy) = query.year {
        if candidate.release_name.contains(&qy.to_string()) {
            year_points = if is_episode { 90 } else { 30 };
        }
    }

    let q_ref = query
        .release_name
        .clone()
        .or_else(|| {
            query
                .video_path
                .as_ref()
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| query.quality_label.clone().unwrap_or_default());

    let q_tok = extract_release_tokens(&q_ref);
    let c_tok = extract_release_tokens(&candidate.release_name);

    let q_group = query
        .release_group
        .as_deref()
        .map(|g| g.trim().to_ascii_lowercase())
        .filter(|g| !g.is_empty())
        .or(q_tok.release_group);
    if let (Some(qg), Some(cg)) = (q_group.as_deref(), c_tok.release_group.as_deref()) {
        if qg == cg {
            release_group_points = 15;
        }
    }

    match (q_tok.source, c_tok.source) {
        (Some(qs), Some(cs)) if qs == cs => source_points = 7,
        (Some("bluray"), Some("remux")) | (Some("remux"), Some("bluray")) => source_points = 5,
        _ => {}
    }

    if let (Some(qv), Some(cv)) = (q_tok.video_codec, c_tok.video_codec) {
        if qv == cv {
            video_codec_points = 2;
        }
    }

    if let (Some(qr), Some(cr)) = (q_tok.resolution, c_tok.resolution) {
        if qr == cr {
            resolution_points = 2;
        }
    }

    if let (Some(qa), Some(ca)) = (q_tok.audio_codec, c_tok.audio_codec) {
        if qa == ca {
            audio_codec_points = 3;
        }
    }

    if let (Some(qs), Some(cs)) = (q_tok.streaming, c_tok.streaming) {
        if qs == cs {
            streaming_service_points = 1;
        }
    }

    if candidate.download_count >= 100
        || candidate.uploader.as_deref().is_some_and(|u| !u.is_empty())
    {
        uploader_points = if candidate.download_count >= 500 {
            2
        } else {
            1
        };
    }

    if !is_episode {
        let q_ed = query
            .edition
            .as_deref()
            .and_then(|e| extract_release_tokens(e).edition)
            .or(q_tok.edition);
        match (q_ed, c_tok.edition) {
            (Some(qe), Some(ce)) if qe == ce => edition_points = 5,
            (Some(_), None) | (None, Some(_)) => edition_points = -25,
            _ => {}
        }
    }

    let raw_total = hash_points
        + title_id_points
        + year_points
        + season_episode_points
        + release_group_points
        + source_points
        + video_codec_points
        + resolution_points
        + audio_codec_points
        + streaming_service_points
        + uploader_points
        + edition_points
        + flag_points;
    let clamped = raw_total.clamp(0, max_points);
    let score_pct = (clamped * 100) / max_points;

    ScoreBreakdown {
        total_points: clamped,
        max_points,
        score_pct,
        disqualified_reason: None,
        hash_points,
        title_id_points,
        year_points,
        season_episode_points,
        release_group_points,
        source_points,
        video_codec_points,
        resolution_points,
        audio_codec_points,
        streaming_service_points,
        uploader_points,
        edition_points,
        flag_points,
    }
}

/// Score, blacklist-annotate, and sort subtitle candidates descending by `score_pct`.
pub fn rank_candidates(
    query: &SubtitleSearchQuery,
    candidates: Vec<SubtitleCandidate>,
    profile: Option<&SubtitleLanguageProfile>,
    blacklist: &[SubtitleBlacklistRow],
) -> Vec<ScoredSubtitleCandidate> {
    let min_score = profile
        .map(|p| {
            if matches!(query.media_kind, MediaKind::Movie) {
                p.min_score_movie
            } else {
                p.min_score_episode
            }
        })
        .unwrap_or(70);

    // The worker names sidecars after the requested slot, even on a hash match.
    let language = normalize_lang_code(&query.language);
    let mut out: Vec<ScoredSubtitleCandidate> = candidates
        .into_iter()
        .filter(|cand| language != "und" && normalize_lang_code(&cand.language) == language)
        .map(|cand| {
            let blacklisted = blacklist
                .iter()
                .any(|b| b.provider == cand.provider && b.provider_sub_id == cand.provider_sub_id);
            let breakdown = score_candidate(query, &cand, profile);
            let meets_threshold = !blacklisted
                && breakdown.disqualified_reason.is_none()
                && breakdown.score_pct >= min_score;
            ScoredSubtitleCandidate {
                candidate: cand,
                breakdown,
                blacklisted,
                meets_threshold,
            }
        })
        .collect();

    out.sort_by(|a, b| {
        a.blacklisted
            .cmp(&b.blacklisted)
            .then_with(|| b.breakdown.score_pct.cmp(&a.breakdown.score_pct))
            .then_with(|| b.breakdown.total_points.cmp(&a.breakdown.total_points))
            .then_with(|| b.candidate.download_count.cmp(&a.candidate.download_count))
    });
    out
}

// ---------------------------------------------------------------------------
// Bounded HTTP & Zip-Slip-Safe Archive Helpers
// ---------------------------------------------------------------------------

fn provider_http_client(pool: &HttpClientPool, allow_private: bool) -> &reqwest::Client {
    if allow_private {
        pool.no_redirect_lan_safe()
    } else {
        pool.no_redirect_ssrf()
    }
}

fn validate_url_segment_token(
    raw: &str,
    label: &str,
    max_len: usize,
) -> std::result::Result<String, ProviderError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > max_len
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(ProviderError::InvalidPayload(format!(
            "invalid {label}: must match [A-Za-z0-9_-]+"
        )));
    }
    Ok(trimmed.to_string())
}

fn resolve_pinned_provider_url(
    base_url: &str,
    raw_ref: &str,
    allowed_https_hosts: &[&str],
    allow_private: bool,
    provider_label: &str,
) -> std::result::Result<reqwest::Url, ProviderError> {
    if raw_ref.is_empty()
        || raw_ref.trim() != raw_ref
        || raw_ref.chars().any(|c| c.is_control())
        || raw_ref.contains(['?', '#', '\\'])
    {
        return Err(ProviderError::InvalidPayload(format!(
            "{provider_label} download_ref rejected: invalid characters"
        )));
    }
    let base = reqwest::Url::parse(base_url).map_err(|e| {
        ProviderError::InvalidPayload(format!("{provider_label} invalid base URL: {e}"))
    })?;
    let resolved = if raw_ref.starts_with('/') {
        if raw_ref.starts_with("//") || raw_ref.split('/').any(|seg| seg == "..") {
            return Err(ProviderError::InvalidPayload(format!(
                "{provider_label} download_ref rejected: unsafe relative path"
            )));
        }
        let joined = base.join(raw_ref).map_err(|e| {
            ProviderError::InvalidPayload(format!("{provider_label} invalid download_ref: {e}"))
        })?;
        if joined.origin() != base.origin() {
            return Err(ProviderError::InvalidPayload(format!(
                "{provider_label} download_ref escaped configured origin"
            )));
        }
        joined
    } else if raw_ref.starts_with("https://") || (allow_private && raw_ref.starts_with("http://")) {
        reqwest::Url::parse(raw_ref).map_err(|e| {
            ProviderError::InvalidPayload(format!("{provider_label} invalid download URL: {e}"))
        })?
    } else {
        return Err(ProviderError::InvalidPayload(format!(
            "{provider_label} download_ref rejected: must be a rooted relative path or pinned HTTPS URL"
        )));
    };
    if !resolved.username().is_empty()
        || resolved.password().is_some()
        || resolved.query().is_some()
        || resolved.fragment().is_some()
    {
        return Err(ProviderError::InvalidPayload(format!(
            "{provider_label} download URL rejected: userinfo, query, and fragment are forbidden"
        )));
    }
    let host = resolved
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .ok_or_else(|| {
            ProviderError::InvalidPayload(format!("{provider_label} download URL missing host"))
        })?;
    let host_allowed = resolved.scheme() == "https"
        && allowed_https_hosts
            .iter()
            .any(|allowed| host == *allowed || host.ends_with(&format!(".{allowed}")));
    let origin_allowed = allow_private && resolved.origin() == base.origin();
    if !host_allowed && !origin_allowed {
        return Err(ProviderError::InvalidPayload(format!(
            "{provider_label} download host '{host}' is not allowed"
        )));
    }
    validate_http_url(resolved.as_str(), allow_private)
        .map_err(|e| ProviderError::InvalidPayload(e.to_string()))
}

fn validate_opensubtitles_login_base_url(
    raw: &str,
    configured_base: &str,
    allow_private: bool,
) -> std::result::Result<String, ProviderError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(ProviderError::InvalidPayload(
            "OpenSubtitles /login returned empty base_url".into(),
        ));
    }
    if trimmed.contains(['?', '#', '\\']) || trimmed.chars().any(char::is_control) {
        return Err(ProviderError::InvalidPayload(
            "OpenSubtitles /login base_url must not contain query, fragment, or control characters"
                .into(),
        ));
    }
    let candidate = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else if trimmed.contains("://") {
        return Err(ProviderError::InvalidPayload(
            "OpenSubtitles /login base_url rejected: unsupported scheme".into(),
        ));
    } else {
        format!("https://{trimmed}/api/v1")
    };
    let parsed = reqwest::Url::parse(&candidate).map_err(|e| {
        ProviderError::InvalidPayload(format!("OpenSubtitles /login invalid base_url: {e}"))
    })?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(ProviderError::InvalidPayload(
            "OpenSubtitles /login base_url must not contain userinfo, query, or fragment".into(),
        ));
    }
    let host = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .ok_or_else(|| {
            ProviderError::InvalidPayload("OpenSubtitles /login base_url missing host".into())
        })?;
    let is_official_opensubtitles = parsed.scheme() == "https"
        && (host == "opensubtitles.com" || host.ends_with(".opensubtitles.com"));
    if is_official_opensubtitles {
        return Ok(candidate);
    }
    if allow_private {
        if let Ok(cfg_url) = reqwest::Url::parse(configured_base) {
            if parsed.origin() == cfg_url.origin() {
                return Ok(candidate);
            }
        }
    }
    Err(ProviderError::InvalidPayload(format!(
        "OpenSubtitles /login base_url host '{host}' is not an allowed https://*.opensubtitles.com endpoint"
    )))
}

async fn read_response_capped(
    mut resp: reqwest::Response,
    cap: usize,
) -> std::result::Result<Vec<u8>, ProviderError> {
    if let Some(len) = resp.content_length() {
        if len > cap as u64 {
            return Err(ProviderError::InvalidPayload(format!(
                "response content-length {len} exceeds {cap} byte cap"
            )));
        }
    }
    let initial = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map(|l| l.min(cap).min(64 * 1024))
        .unwrap_or(0);
    let mut out = Vec::with_capacity(initial);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ProviderError::Network(redact_error(&e)))?
    {
        if out.len().saturating_add(chunk.len()) > cap {
            return Err(ProviderError::InvalidPayload(format!(
                "response body exceeds {cap} byte cap"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

const MAX_SUBTITLE_ZIP_ENTRIES: u16 = 64;

fn validate_zip_eocd_entry_count(
    raw_bytes: &[u8],
    max_entries: u16,
) -> std::result::Result<(), ProviderError> {
    if raw_bytes.len() < 22 {
        return Err(ProviderError::InvalidPayload(
            "truncated zip archive (missing EOCD)".into(),
        ));
    }
    let max_comment = 65_535usize;
    let min_pos = raw_bytes.len().saturating_sub(22 + max_comment);
    let mut eocd_offset = None;
    let mut pos = raw_bytes.len() - 22;
    loop {
        if &raw_bytes[pos..pos + 4] == b"PK\x05\x06" {
            let comment_len =
                u16::from_le_bytes([raw_bytes[pos + 20], raw_bytes[pos + 21]]) as usize;
            if pos + 22 + comment_len == raw_bytes.len() {
                eocd_offset = Some(pos);
                break;
            }
        }
        if pos <= min_pos {
            break;
        }
        pos -= 1;
    }
    let Some(off) = eocd_offset else {
        return Err(ProviderError::InvalidPayload(
            "invalid zip archive (missing valid EOCD record)".into(),
        ));
    };
    let disk_entries = u16::from_le_bytes([raw_bytes[off + 8], raw_bytes[off + 9]]);
    let total_entries = u16::from_le_bytes([raw_bytes[off + 10], raw_bytes[off + 11]]);
    if disk_entries == u16::MAX
        || total_entries == u16::MAX
        || disk_entries > max_entries
        || total_entries > max_entries
    {
        return Err(ProviderError::InvalidPayload(format!(
            "zip archive central directory entry count ({total_entries}) exceeds {max_entries}-entry cap"
        )));
    }
    Ok(())
}

fn normalize_and_validate_zip_entry_name(raw_name: &str) -> Option<String> {
    if raw_name.is_empty() || raw_name.contains('\0') || raw_name.contains(':') {
        return None;
    }
    let normalized = if raw_name.contains('\\') {
        raw_name.replace('\\', "/")
    } else {
        raw_name.to_string()
    };
    if normalized.starts_with('/') {
        return None;
    }
    let path = Path::new(&normalized);
    for comp in path.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return None;
        }
    }
    Some(normalized)
}

/// Extract a subtitle from raw bytes or a ZIP archive enforcing Zip-Slip protection and 4 MiB decompression cap.
fn zip_entry_matches_episode(name: &str, season: i32, episode: i32) -> bool {
    if season < 0 || episode < 0 {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let patterns = [
        format!("s{season:02}e{episode:02}"),
        format!("s{season}e{episode:02}"),
        format!("s{season:02}e{episode}"),
        format!("{season:02}x{episode:02}"),
        format!("{season}x{episode:02}"),
    ];
    for pat in &patterns {
        let p = pat.as_bytes();
        let mut start = 0usize;
        while let Some(rel) = lower[start..].find(pat) {
            let idx = start + rel;
            let end = idx + p.len();
            let before_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
            let after_ok = end == bytes.len() || !bytes[end].is_ascii_digit();
            if before_ok && after_ok {
                return true;
            }
            start = idx + 1;
        }
    }
    false
}

pub fn extract_subtitle_payload(
    raw_bytes: &[u8],
    lang_hint: Option<&str>,
    target_season: Option<i32>,
    target_episode: Option<i32>,
) -> std::result::Result<(String, SidecarSubtitleFormat, String), ProviderError> {
    if raw_bytes.len() > MAX_SUBTITLE_BYTES {
        return Err(ProviderError::InvalidPayload(format!(
            "subtitle download exceeds {MAX_SUBTITLE_BYTES} byte cap"
        )));
    }
    if raw_bytes.starts_with(&[0x00, 0x00, 0x01, 0xBA]) {
        return Err(ProviderError::InvalidPayload(
            "binary VobSub stream rejected in text subtitle extraction".into(),
        ));
    }

    // ZIP local file header magic: PK\x03\x04
    if raw_bytes.starts_with(b"PK\x03\x04") {
        validate_zip_eocd_entry_count(raw_bytes, MAX_SUBTITLE_ZIP_ENTRIES)?;
        let mut archive = ZipArchive::new(Cursor::new(raw_bytes))
            .map_err(|e| ProviderError::InvalidPayload(format!("invalid zip archive: {e}")))?;
        let wants_episode = matches!((target_season, target_episode), (Some(_), Some(_)));

        let mut best_entry: Option<(usize, SidecarSubtitleFormat, i32)> = None;
        let mut matched_episode = false;
        for idx in 0..archive.len().min(usize::from(MAX_SUBTITLE_ZIP_ENTRIES)) {
            let entry = archive.by_index(idx).map_err(|e| {
                ProviderError::InvalidPayload(format!("corrupt zip entry #{idx}: {e}"))
            })?;
            // Subtitle sites pack names in odd encodings. Such a name is only used
            // for matching, so read what it can instead of refusing the archive.
            let raw_name = entry.name().map_or_else(
                |_| String::from_utf8_lossy(entry.name_raw()).into_owned(),
                |name| name.into_owned(),
            );
            let Some(name) = normalize_and_validate_zip_entry_name(&raw_name) else {
                return Err(ProviderError::InvalidPayload(format!(
                    "unsafe zip entry path rejected (Zip-Slip guard): '{raw_name}'"
                )));
            };
            if entry.is_symlink() {
                return Err(ProviderError::InvalidPayload(format!(
                    "unsafe zip symlink entry rejected (Zip-Slip guard): '{raw_name}'"
                )));
            }
            if entry.is_dir() {
                continue;
            }
            if entry.size() > MAX_SUBTITLE_BYTES as u64 {
                return Err(ProviderError::InvalidPayload(format!(
                    "zip entry '{name}' uncompressed size {} exceeds {MAX_SUBTITLE_BYTES} byte cap",
                    entry.size()
                )));
            }
            let Some(ext) = Path::new(&name).extension().and_then(|e| e.to_str()) else {
                continue;
            };
            let Some(fmt) = SidecarSubtitleFormat::parse_extension(ext) else {
                continue;
            };
            if fmt == SidecarSubtitleFormat::Idx {
                continue;
            }
            let mut rank = match fmt {
                SidecarSubtitleFormat::Srt => 30,
                SidecarSubtitleFormat::Ass => 20,
                SidecarSubtitleFormat::Vtt => 15,
                SidecarSubtitleFormat::Ssa => 10,
                SidecarSubtitleFormat::Sub => 5,
                SidecarSubtitleFormat::Idx => continue,
            };
            if let (Some(s), Some(e)) = (target_season, target_episode) {
                if zip_entry_matches_episode(&name, s, e) {
                    matched_episode = true;
                    rank += 100;
                } else {
                    continue;
                }
            }
            if best_entry.is_none_or(|(_, _, best_rank)| rank > best_rank) {
                best_entry = Some((idx, fmt, rank));
            }
        }

        if wants_episode && !matched_episode {
            return Err(ProviderError::InvalidPayload(
                "zip archive contains no subtitle matching target episode".into(),
            ));
        }
        let Some((idx, fmt, _)) = best_entry else {
            return Err(ProviderError::InvalidPayload(
                "zip archive contains no supported subtitle file".into(),
            ));
        };

        let entry = archive
            .by_index(idx)
            .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
        let mut out = Vec::new();
        entry
            .take((MAX_SUBTITLE_BYTES + 1) as u64)
            .read_to_end(&mut out)
            .map_err(|e| ProviderError::InvalidPayload(format!("zip decompression failed: {e}")))?;
        if out.len() > MAX_SUBTITLE_BYTES {
            return Err(ProviderError::InvalidPayload(format!(
                "decompressed zip entry exceeds {MAX_SUBTITLE_BYTES} byte zip-bomb cap"
            )));
        }
        if out.starts_with(&[0x00, 0x00, 0x01, 0xBA]) {
            return Err(ProviderError::InvalidPayload(
                "binary VobSub entry rejected in text subtitle extraction".into(),
            ));
        }
        let decoded = decode_subtitle_bytes_to_utf8(&out, lang_hint)
            .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
        validate_subtitle_content(&decoded.content, fmt)
            .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
        return Ok((decoded.content, fmt, decoded.detected_encoding));
    }

    let decoded = decode_subtitle_bytes_to_utf8(raw_bytes, lang_hint)
        .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
    let fmt = if decoded.content.trim_start().starts_with("WEBVTT") {
        SidecarSubtitleFormat::Vtt
    } else if decoded.content.contains("[Script Info]") || decoded.content.contains("[Events]") {
        SidecarSubtitleFormat::Ass
    } else {
        SidecarSubtitleFormat::Srt
    };
    validate_subtitle_content(&decoded.content, fmt)
        .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
    Ok((decoded.content, fmt, decoded.detected_encoding))
}

// ---------------------------------------------------------------------------
// OpenSubtitles REST API v1 Provider
mod opensubtitles;
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CachedJwt {
    api_key: SecretString,
    token: SecretString,
    base_url: Option<String>,
    expires_at: DateTime<Utc>,
}

impl std::fmt::Debug for CachedJwt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedJwt")
            .field("api_key", &"[REDACTED]")
            .field("token", &"[REDACTED]")
            .field("base_url", &self.base_url)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// The only account fields a successful login check can disclose.
pub struct OpenSubtitlesAccount {
    pub vip: Option<bool>,
    pub allowed_downloads: Option<u32>,
}

#[derive(Clone)]
pub struct OpenSubtitlesV1Provider {
    db: Database,
    pool: HttpClientPool,
    base_url: String,
    api_key: Arc<RwLock<Option<String>>>,
    username: Arc<RwLock<Option<String>>>,
    password: Arc<RwLock<Option<String>>>,
    jwt_cache: Arc<RwLock<Option<CachedJwt>>>,
    allow_private_endpoints: bool,
    record_quota: bool,
}

fn loopback_test_override_url(env_key: &str) -> Option<String> {
    let raw = std::env::var(env_key).ok()?;
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if parsed.scheme() == "http"
        && matches!(
            parsed.host_str(),
            Some("127.0.0.1" | "::1" | "[::1]" | "localhost")
        )
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
    {
        Some(trimmed.to_string())
    } else {
        None
    }
}

impl OpenSubtitlesV1Provider {
    pub fn new(db: Database, pool: HttpClientPool) -> Self {
        let override_base = loopback_test_override_url("MONARR_TEST_OPENSUBTITLES_BASE");
        let allow_private_endpoints = override_base.is_some();
        Self {
            db,
            pool,
            base_url: override_base.unwrap_or_else(|| DEFAULT_OPENSUBTITLES_BASE.to_string()),
            api_key: Arc::new(RwLock::new(None)),
            username: Arc::new(RwLock::new(None)),
            password: Arc::new(RwLock::new(None)),
            jwt_cache: Arc::new(RwLock::new(None)),
            allow_private_endpoints,
            record_quota: true,
        }
    }

    pub fn with_credentials(
        self,
        api_key: Option<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> Self {
        if let Ok(mut g) = self.api_key.write() {
            *g = api_key.filter(|s| !s.trim().is_empty());
        }
        if let Ok(mut g) = self.username.write() {
            *g = username.filter(|s| !s.trim().is_empty());
        }
        if let Ok(mut g) = self.password.write() {
            *g = password.filter(|s| !s.trim().is_empty());
        }
        self
    }

    pub fn with_shared_api_key(mut self, api_key: Arc<RwLock<Option<String>>>) -> Self {
        self.api_key = api_key;
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>, allow_private: bool) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self.allow_private_endpoints = allow_private;
        self
    }

    pub fn current_api_key(&self) -> Option<String> {
        self.api_key
            .read()
            .ok()
            .and_then(|g| g.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn login_credentials(&self) -> Option<(String, String)> {
        let username = self.username.read().ok()?.clone()?;
        let password = self.password.read().ok()?.clone()?;
        Some((username, password))
    }

    // Credential checks must not change a worker's cooldown or quota.
    fn credential_probe(&self) -> Self {
        let mut probe = self.clone();
        probe.record_quota = false;
        probe
    }

    /// A fresh login checks this pair and never uses or updates the worker's JWT.
    pub async fn test_account(&self) -> std::result::Result<OpenSubtitlesAccount, ProviderError> {
        let api_key = self.current_api_key().ok_or_else(|| {
            ProviderError::NotConfigured("missing media.opensubtitles_api_key".into())
        })?;
        let (username, password) = self.login_credentials().ok_or_else(|| {
            ProviderError::NotConfigured("missing OpenSubtitles account credentials".into())
        })?;
        let (_, account) = self
            .credential_probe()
            .login(&api_key, username, password)
            .await?;
        Ok(account)
    }

    /// Only the consumer header on this successful key-only search is evidence.
    pub async fn test_api_key(&self) -> std::result::Result<Option<bool>, ProviderError> {
        let (_, consumer_vip) = self
            .credential_probe()
            .search_with_consumer(&SubtitleSearchQuery::provider_probe())
            .await?;
        Ok(consumer_vip)
    }

    async fn ensure_jwt_token(
        &self,
        api_key: &str,
    ) -> std::result::Result<Option<(String, Option<String>)>, ProviderError> {
        let Some((username, password)) = self.login_credentials() else {
            return Ok(None);
        };

        if let Ok(guard) = self.jwt_cache.read() {
            if let Some(ref cached) = *guard {
                if cached.api_key == SecretString::new(api_key.to_string())
                    && cached.expires_at > Utc::now() + ChronoDuration::minutes(5)
                {
                    return Ok(Some((
                        cached.token.expose_secret().to_string(),
                        cached.base_url.clone(),
                    )));
                }
            }
        }

        let (jwt, _) = self.login(api_key, username, password).await?;
        let credentials = (jwt.token.expose_secret().to_owned(), jwt.base_url.clone());
        if let Ok(mut guard) = self.jwt_cache.write() {
            *guard = Some(jwt);
        }
        Ok(Some(credentials))
    }

    async fn login(
        &self,
        api_key: &str,
        username: String,
        password: String,
    ) -> std::result::Result<(CachedJwt, OpenSubtitlesAccount), ProviderError> {
        let login_url = format!("{}/login", self.base_url);
        let parsed = validate_http_url(&login_url, self.allow_private_endpoints)
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        opensubtitles::REQUESTS.acquire().await;

        let resp = provider_http_client(&self.pool, self.allow_private_endpoints)
            .post(parsed)
            .header("Api-Key", api_key)
            .header(USER_AGENT, concat!("Monarr v", env!("CARGO_PKG_VERSION")))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .json(&json!({ "username": username, "password": password }))
            .send()
            .await
            .map_err(|e| ProviderError::Network(redact_error(&e)))?;

        if resp.status().is_redirection() {
            return Err(ProviderError::Network(format!(
                "OpenSubtitles /login refused HTTP redirect {}",
                resp.status().as_u16()
            )));
        }
        if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 {
            return Err(ProviderError::AuthFailed(
                "OpenSubtitles /login rejected credentials".into(),
            ));
        }
        if resp.status().as_u16() == 429 {
            return Err(self.throttled(resp.headers(), "HTTP 429 at login").await);
        }
        if !resp.status().is_success() {
            return Err(ProviderError::Network(format!(
                "OpenSubtitles /login HTTP {}",
                resp.status()
            )));
        }

        let body = read_response_capped(resp, MAX_API_JSON_BYTES).await?;
        let val: Value = serde_json::from_slice(&body)
            .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
        let token = val
            .get("token")
            .and_then(Value::as_str)
            .filter(|token| !token.trim().is_empty())
            .ok_or_else(|| ProviderError::AuthFailed("OpenSubtitles /login missing token".into()))?
            .to_string();
        let base_url = match val.get("base_url").and_then(Value::as_str) {
            Some(b) => Some(validate_opensubtitles_login_base_url(
                b,
                &self.base_url,
                self.allow_private_endpoints,
            )?),
            None => None,
        };

        let account = OpenSubtitlesAccount {
            vip: val.pointer("/user/vip").and_then(Value::as_bool),
            allowed_downloads: val
                .pointer("/user/allowed_downloads")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok()),
        };
        let jwt = CachedJwt {
            api_key: SecretString::new(api_key),
            token: SecretString::new(token),
            base_url,
            expires_at: Utc::now() + ChronoDuration::hours(23),
        };
        Ok((jwt, account))
    }

    async fn persist_quota_state(
        &self,
        daily_remaining: Option<i32>,
        daily_reset_at: Option<DateTime<Utc>>,
        backoff_until: Option<DateTime<Utc>>,
        last_error: Option<String>,
        success: bool,
    ) {
        if !self.record_quota {
            return;
        }
        let now = Utc::now();
        let _ = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let prev = tx
                    .query_row(
                        "SELECT provider, enabled, daily_remaining, daily_reset_at, backoff_until,
                                consecutive_fails, last_error, last_success_at, updated_at
                         FROM subtitle_provider_state WHERE provider = 'opensubtitles'",
                        [],
                        map_subtitle_provider_state_row,
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let state = SubtitleProviderStateRow {
                    provider: "opensubtitles".to_string(),
                    enabled: prev.as_ref().is_none_or(|p| p.enabled),
                    daily_remaining: daily_remaining
                        .or_else(|| prev.as_ref().and_then(|p| p.daily_remaining)),
                    daily_reset_at: daily_reset_at
                        .or_else(|| prev.as_ref().and_then(|p| p.daily_reset_at)),
                    backoff_until: backoff_until.max(
                        prev.as_ref()
                            .and_then(|p| p.backoff_until)
                            .filter(|t| *t > now),
                    ),
                    consecutive_fails: if success {
                        0
                    } else {
                        prev.as_ref().map_or(1, |p| p.consecutive_fails + 1)
                    },
                    last_error,
                    last_success_at: if success {
                        Some(now)
                    } else {
                        prev.as_ref().and_then(|p| p.last_success_at)
                    },
                    updated_at: now,
                };
                tx.execute(
                    "INSERT INTO subtitle_provider_state (
                        provider, enabled, daily_remaining, daily_reset_at, backoff_until,
                        consecutive_fails, last_error, last_success_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(provider) DO UPDATE SET
                        enabled = excluded.enabled,
                        daily_remaining = excluded.daily_remaining,
                        daily_reset_at = excluded.daily_reset_at,
                        backoff_until = excluded.backoff_until,
                        consecutive_fails = excluded.consecutive_fails,
                        last_error = excluded.last_error,
                        last_success_at = excluded.last_success_at,
                        updated_at = excluded.updated_at",
                    params![
                        state.provider,
                        i64::from(state.enabled),
                        state.daily_remaining,
                        state.daily_reset_at.map(fmt_utc),
                        state.backoff_until.map(fmt_utc),
                        state.consecutive_fails,
                        state.last_error,
                        state.last_success_at.map(fmt_utc),
                        fmt_utc(state.updated_at),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await;
    }

    async fn throttled(&self, headers: &HeaderMap, message: &str) -> ProviderError {
        let until = opensubtitles::retry_at(headers)
            .unwrap_or_else(|| Utc::now() + ChronoDuration::minutes(15));
        self.persist_quota_state(None, None, Some(until), Some(message.into()), false)
            .await;
        opensubtitles::rate_error(until, message)
    }

    async fn search_with_consumer(
        &self,
        q: &SubtitleSearchQuery,
    ) -> std::result::Result<(ProviderSearchOutput, Option<bool>), ProviderError> {
        let Some(api_key) = self.current_api_key() else {
            return Err(ProviderError::NotConfigured(
                "missing media.opensubtitles_api_key".into(),
            ));
        };

        let url = opensubtitles::search_url(&self.base_url, q)?;
        let validated = validate_http_url(url.as_str(), self.allow_private_endpoints)
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        opensubtitles::REQUESTS.acquire().await;

        let resp = provider_http_client(&self.pool, self.allow_private_endpoints)
            .get(validated)
            .header("Api-Key", &api_key)
            .header(USER_AGENT, concat!("Monarr v", env!("CARGO_PKG_VERSION")))
            .header(ACCEPT, "application/json")
            .timeout(PROVIDER_SEARCH_TIMEOUT)
            .send()
            .await
            .map_err(|e| ProviderError::Network(redact_error(&e)))?;

        let status = resp.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(ProviderError::AuthFailed(format!(
                "OpenSubtitles search rejected credentials (HTTP {status})"
            )));
        }
        if status.as_u16() == 429 || status.as_u16() == 406 {
            return Err(self
                .throttled(resp.headers(), &format!("HTTP {status} at search"))
                .await);
        }
        if !status.is_success() {
            return Err(ProviderError::Network(format!(
                "OpenSubtitles search HTTP {status}"
            )));
        }

        let consumer_vip = {
            let values = resp.headers().get_all("x-vip-consumer");
            let mut values = values.iter();
            match (values.next(), values.next()) {
                (Some(value), None) => value.to_str().ok().and_then(|v| v.parse::<bool>().ok()),
                _ => None,
            }
        };
        let body = read_response_capped(resp, MAX_API_JSON_BYTES).await?;
        let val: Value = serde_json::from_slice(&body)
            .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;

        let requested_language = normalize_lang_code(&q.language);
        let mut candidates = Vec::new();
        if let Some(arr) = val.get("data").and_then(Value::as_array) {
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
                let Some(lang) = attrs
                    .get("language")
                    .and_then(Value::as_str)
                    .map(normalize_lang_code)
                    .filter(|lang| lang != "und" && lang == &requested_language)
                else {
                    continue;
                };
                let release_name = attrs
                    .get("release")
                    .and_then(Value::as_str)
                    .or_else(|| file_obj.get("file_name").and_then(Value::as_str))
                    .unwrap_or(&q.title)
                    .to_string();
                let uploader = attrs
                    .pointer("/uploader/name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let feature = attrs.get("feature_details").unwrap_or(&Value::Null);
                let season = feature
                    .get("season_number")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok());
                let episode = feature
                    .get("episode_number")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok());
                let year = feature
                    .get("year")
                    .and_then(Value::as_u64)
                    .and_then(|v| u16::try_from(v).ok());
                let moviehash_match = attrs
                    .get("moviehash_match")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                // For an episode `imdb_id` and `tmdb_id` are its own; the show's are `parent_*`.
                let has_id = |keys: [&str; 2], wanted: Option<u64>| {
                    let keys = if q.media_kind == MediaKind::Tv {
                        &keys[..]
                    } else {
                        &keys[..1]
                    };
                    wanted.is_some()
                        && keys
                            .iter()
                            .any(|k| feature.get(*k).and_then(Value::as_u64) == wanted)
                };
                let imdb_match = has_id(
                    ["imdb_id", "parent_imdb_id"],
                    q.imdb_id.as_deref().and_then(opensubtitles::imdb_number),
                );
                let tmdb_match = has_id(["tmdb_id", "parent_tmdb_id"], q.tmdb_id);

                candidates.push(SubtitleCandidate {
                    provider: "opensubtitles".to_string(),
                    provider_sub_id: file_id.to_string(),
                    language: lang,
                    format: "srt".to_string(),
                    forced: attrs
                        .get("foreign_parts_only")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    hearing_impaired: attrs
                        .get("hearing_impaired")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    release_name,
                    uploader,
                    download_count: attrs
                        .get("download_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    moviehash_match,
                    imdb_match,
                    tmdb_match,
                    season,
                    episode,
                    year,
                    download_ref: file_id.to_string(),
                    metadata_json: json!({
                        "from_trusted": attrs.get("from_trusted").and_then(Value::as_bool).unwrap_or(false)
                    }),
                });
            }
        } else {
            return Err(ProviderError::InvalidPayload(
                "OpenSubtitles search returned no data array".into(),
            ));
        }

        Ok((
            ProviderSearchOutput {
                provider: "opensubtitles".to_string(),
                candidates,
                rate_limited_until: None,
            },
            consumer_vip,
        ))
    }
}

#[async_trait]
impl SubtitleProvider for OpenSubtitlesV1Provider {
    fn id(&self) -> &'static str {
        "opensubtitles"
    }

    fn display_name(&self) -> &'static str {
        "OpenSubtitles.com"
    }

    fn requires_auth(&self) -> bool {
        true
    }

    fn is_configured(&self) -> bool {
        self.current_api_key().is_some()
    }

    async fn search(
        &self,
        q: &SubtitleSearchQuery,
    ) -> std::result::Result<ProviderSearchOutput, ProviderError> {
        self.search_with_consumer(q)
            .await
            .map(|(results, _)| results)
    }

    async fn download(
        &self,
        candidate: &SubtitleCandidate,
        target_season: Option<i32>,
        target_episode: Option<i32>,
    ) -> std::result::Result<DownloadedSubtitle, ProviderError> {
        let Some(api_key) = self.current_api_key() else {
            return Err(ProviderError::NotConfigured(
                "missing media.opensubtitles_api_key".into(),
            ));
        };
        let file_id: u64 = candidate
            .download_ref
            .parse()
            .map_err(|_| ProviderError::InvalidPayload("invalid opensubtitles file_id".into()))?;

        // Serialize through the metadata response so queued candidates see the
        // previous call's remaining count before another request can be sent.
        let permit = opensubtitles::DOWNLOAD.lock().await;
        opensubtitles::check_download(&self.db).await?;
        let jwt = match self.ensure_jwt_token(&api_key).await {
            Ok(v) => v,
            Err(e @ (ProviderError::InvalidPayload(_) | ProviderError::RateLimited { .. })) => {
                return Err(e)
            }
            Err(_) => None,
        };
        let dl_base = jwt
            .as_ref()
            .and_then(|(_, b)| b.as_deref())
            .unwrap_or(&self.base_url);
        let dl_url = format!("{dl_base}/download");
        let validated_dl = validate_http_url(&dl_url, self.allow_private_endpoints)
            .map_err(|e| ProviderError::Network(e.to_string()))?;

        let mut req = provider_http_client(&self.pool, self.allow_private_endpoints)
            .post(validated_dl)
            .header("Api-Key", &api_key)
            .header(USER_AGENT, concat!("Monarr v", env!("CARGO_PKG_VERSION")))
            .header(ACCEPT, "application/json")
            .json(&json!({ "file_id": file_id }));
        if let Some((ref tok, _)) = jwt {
            if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {tok}")) {
                req = req.header(AUTHORIZATION, hv);
            }
        }

        opensubtitles::REQUESTS.acquire().await;
        opensubtitles::reserve_download(&self.db).await?;
        let dl_resp = req
            .send()
            .await
            .map_err(|e| ProviderError::Network(redact_error(&e)))?;
        let status = dl_resp.status();
        if status.as_u16() == 406 || status.as_u16() == 429 {
            let retry_at = opensubtitles::retry_at(dl_resp.headers());
            let body = read_response_capped(dl_resp, MAX_API_JSON_BYTES)
                .await
                .unwrap_or_default();
            let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let exhausted =
                status.as_u16() == 406 || val.get("remaining").and_then(Value::as_i64) == Some(0);
            let until = if exhausted {
                opensubtitles::reset_at(&val)
                    .max(retry_at)
                    .unwrap_or_else(|| Utc::now() + ChronoDuration::hours(6))
            } else {
                retry_at.unwrap_or_else(|| Utc::now() + ChronoDuration::minutes(15))
            };
            let msg = format!("HTTP {status} at download");
            self.persist_quota_state(
                exhausted.then_some(0),
                exhausted.then_some(until),
                Some(until),
                Some(msg.clone()),
                false,
            )
            .await;
            return Err(opensubtitles::rate_error(until, &msg));
        }
        if !status.is_success() {
            return Err(ProviderError::Network(format!(
                "OpenSubtitles /download HTTP {status}"
            )));
        }

        let body = read_response_capped(dl_resp, MAX_API_JSON_BYTES).await?;
        let dl_val: Value = serde_json::from_slice(&body)
            .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
        let remaining = dl_val
            .get("remaining")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok());
        let reset_at = opensubtitles::reset_at(&dl_val);
        let backoff = remaining
            .filter(|n| *n <= 0)
            .map(|_| reset_at.unwrap_or_else(|| Utc::now() + ChronoDuration::hours(6)));
        self.persist_quota_state(remaining, reset_at.or(backoff), backoff, None, true)
            .await;
        drop(permit);

        let link = dl_val.get("link").and_then(Value::as_str).ok_or_else(|| {
            ProviderError::InvalidPayload("OpenSubtitles /download missing link".into())
        })?;
        let link_url = resolve_pinned_provider_url(
            &self.base_url,
            link,
            &["opensubtitles.com"],
            self.allow_private_endpoints,
            "OpenSubtitles",
        )?;
        opensubtitles::REQUESTS.acquire().await;
        let file_resp = provider_http_client(&self.pool, self.allow_private_endpoints)
            .get(link_url)
            .header(USER_AGENT, concat!("Monarr v", env!("CARGO_PKG_VERSION")))
            .send()
            .await
            .map_err(|e| ProviderError::Network(redact_error(&e)))?;
        if file_resp.status().as_u16() == 429 {
            return Err(self
                .throttled(file_resp.headers(), "HTTP 429 at file fetch")
                .await);
        }
        if !file_resp.status().is_success() {
            return Err(ProviderError::Network(format!(
                "OpenSubtitles file fetch HTTP {}",
                file_resp.status()
            )));
        }
        let raw_bytes = read_response_capped(file_resp, MAX_SUBTITLE_BYTES).await?;
        let (content, fmt, enc) = extract_subtitle_payload(
            &raw_bytes,
            Some(&candidate.language),
            target_season,
            target_episode,
        )?;
        Ok(DownloadedSubtitle {
            content,
            format: fmt,
            detected_encoding: enc,
            provider: "opensubtitles".to_string(),
            provider_sub_id: candidate.provider_sub_id.clone(),
        })
    }

    async fn test_connection(&self) -> std::result::Result<ProviderHealth, ProviderError> {
        let Some(api_key) = self.current_api_key() else {
            return Err(ProviderError::NotConfigured(
                "missing media.opensubtitles_api_key".into(),
            ));
        };
        let probe = self.credential_probe();
        let authed = probe.ensure_jwt_token(&api_key).await?.is_some();
        if !authed {
            probe.search(&SubtitleSearchQuery::provider_probe()).await?;
        }
        Ok(ProviderHealth {
            provider: "opensubtitles".to_string(),
            ok: true,
            detail: if authed {
                "API key + JWT login verified".into()
            } else {
                "API key verified by search".into()
            },
            authenticated: authed,
        })
    }
}

// ---------------------------------------------------------------------------
// Subdl API v1 Provider
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct SubdlProvider {
    pool: HttpClientPool,
    rate_limiter: HostRateLimiter,
    api_base: String,
    dl_base: String,
    api_key: Arc<RwLock<Option<String>>>,
    allow_private_endpoints: bool,
}

impl SubdlProvider {
    pub fn new(pool: HttpClientPool) -> Self {
        let api_override = loopback_test_override_url("MONARR_TEST_SUBDL_API_BASE");
        let dl_override = loopback_test_override_url("MONARR_TEST_SUBDL_DL_BASE");
        let (api_base, dl_base, allow_private_endpoints) = match (api_override, dl_override) {
            (Some(api), Some(dl)) => (api, dl, true),
            _ => (
                DEFAULT_SUBDL_API_BASE.to_string(),
                DEFAULT_SUBDL_DL_BASE.to_string(),
                false,
            ),
        };
        Self {
            pool,
            rate_limiter: HostRateLimiter::new(90, 10),
            api_base,
            dl_base,
            api_key: Arc::new(RwLock::new(None)),
            allow_private_endpoints,
        }
    }

    pub fn with_api_key(self, api_key: Option<String>) -> Self {
        if let Ok(mut g) = self.api_key.write() {
            *g = api_key.filter(|s| !s.trim().is_empty());
        }
        self
    }

    pub fn with_base_urls(
        mut self,
        api_base: impl Into<String>,
        dl_base: impl Into<String>,
        allow_private: bool,
    ) -> Self {
        self.api_base = api_base.into().trim_end_matches('/').to_string();
        self.dl_base = dl_base.into().trim_end_matches('/').to_string();
        self.allow_private_endpoints = allow_private;
        self
    }

    fn current_api_key(&self) -> Option<String> {
        self.api_key
            .read()
            .ok()
            .and_then(|g| g.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

#[async_trait]
impl SubtitleProvider for SubdlProvider {
    fn id(&self) -> &'static str {
        "subdl"
    }

    fn display_name(&self) -> &'static str {
        "Subdl"
    }

    fn requires_auth(&self) -> bool {
        true
    }

    fn is_configured(&self) -> bool {
        self.current_api_key().is_some()
    }

    async fn search(
        &self,
        q: &SubtitleSearchQuery,
    ) -> std::result::Result<ProviderSearchOutput, ProviderError> {
        let Some(api_key) = self.current_api_key() else {
            return Err(ProviderError::NotConfigured(
                "missing media.subdl_api_key".into(),
            ));
        };
        let mut url = reqwest::Url::parse(&format!("{}/subtitles", self.api_base))
            .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("api_key", &api_key);
            qp.append_pair(
                "languages",
                &normalize_lang_code(&q.language).to_ascii_uppercase(),
            );
            qp.append_pair(
                "type",
                if matches!(q.media_kind, MediaKind::Tv) {
                    "tv"
                } else {
                    "movie"
                },
            );
            qp.append_pair("subs_per_page", "30");
            if let Some(ref imdb) = q.imdb_id {
                qp.append_pair("imdb_id", imdb);
            } else if let Some(tmdb) = q.tmdb_id {
                qp.append_pair("tmdb_id", &tmdb.to_string());
            } else {
                qp.append_pair("film_name", q.title.trim());
            }
            if matches!(q.media_kind, MediaKind::Tv) {
                if let Some(s) = q.season {
                    qp.append_pair("season_number", &s.to_string());
                }
                if let Some(e) = q.episode {
                    qp.append_pair("episode_number", &e.to_string());
                }
            }
        }

        let validated = validate_http_url(url.as_str(), self.allow_private_endpoints)
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        self.rate_limiter.acquire_for_url(&validated).await;

        let resp = provider_http_client(&self.pool, self.allow_private_endpoints)
            .get(validated)
            .timeout(PROVIDER_SEARCH_TIMEOUT)
            .send()
            .await
            .map_err(|e| ProviderError::Network(redact_error(&e)))?;
        if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 {
            return Err(ProviderError::AuthFailed(format!(
                "Subdl search rejected API key (HTTP {})",
                resp.status()
            )));
        }
        if resp.status().as_u16() == 429 {
            return Err(ProviderError::RateLimited {
                provider: "subdl".into(),
                retry_after: Some(Duration::from_secs(300)),
                daily_reset_at: None,
                message: "HTTP 429".into(),
            });
        }
        if !resp.status().is_success() {
            return Err(ProviderError::Network(format!(
                "Subdl search HTTP {}",
                resp.status()
            )));
        }

        let body = read_response_capped(resp, MAX_API_JSON_BYTES).await?;
        let val: Value = serde_json::from_slice(&body)
            .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;

        // SubDL may report failure in a successful HTTP response. Do not turn
        // that into an empty successful search or a verified credential.
        if val.get("status").and_then(Value::as_bool) == Some(false) {
            return Err(ProviderError::InvalidPayload(
                "SubDL rejected the search request".into(),
            ));
        }
        let mut candidates = Vec::new();
        if let Some(arr) = val.get("subtitles").and_then(Value::as_array) {
            for item in arr.iter().take(50) {
                let Some(rel_url) = item.get("url").and_then(Value::as_str) else {
                    continue;
                };
                let release_name = item
                    .get("release_name")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("name").and_then(Value::as_str))
                    .unwrap_or(&q.title)
                    .to_string();
                let hi = item.get("hi").and_then(Value::as_bool).unwrap_or(false);
                let season = item
                    .get("season")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok());
                let episode = item
                    .get("episode")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok());
                let sub_id = item
                    .get("sd_id")
                    .and_then(Value::as_u64)
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| rel_url.to_string());
                candidates.push(SubtitleCandidate {
                    provider: "subdl".to_string(),
                    provider_sub_id: sub_id,
                    language: normalize_lang_code(
                        item.get("lang")
                            .and_then(Value::as_str)
                            .unwrap_or(&q.language),
                    ),
                    format: "srt".to_string(),
                    forced: release_name.to_ascii_lowercase().contains("forced"),
                    hearing_impaired: hi,
                    release_name,
                    uploader: item
                        .get("author")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    download_count: 0,
                    moviehash_match: false,
                    imdb_match: q.imdb_id.is_some(),
                    tmdb_match: q.tmdb_id.is_some(),
                    season,
                    episode,
                    year: q.year,
                    download_ref: rel_url.to_string(),
                    metadata_json: json!({}),
                });
            }
        } else {
            return Err(ProviderError::InvalidPayload(
                "SubDL search returned no subtitles array".into(),
            ));
        }

        Ok(ProviderSearchOutput {
            provider: "subdl".to_string(),
            candidates,
            rate_limited_until: None,
        })
    }

    async fn download(
        &self,
        candidate: &SubtitleCandidate,
        target_season: Option<i32>,
        target_episode: Option<i32>,
    ) -> std::result::Result<DownloadedSubtitle, ProviderError> {
        let validated = resolve_pinned_provider_url(
            &self.dl_base,
            &candidate.download_ref,
            &["dl.subdl.com", "subdl.com"],
            self.allow_private_endpoints,
            "Subdl",
        )?;
        self.rate_limiter.acquire_for_url(&validated).await;
        let resp = provider_http_client(&self.pool, self.allow_private_endpoints)
            .get(validated)
            .timeout(PROVIDER_SEARCH_TIMEOUT)
            .send()
            .await
            .map_err(|e| ProviderError::Network(redact_error(&e)))?;
        if !resp.status().is_success() {
            return Err(ProviderError::Network(format!(
                "Subdl download HTTP {}",
                resp.status()
            )));
        }
        let raw_bytes = read_response_capped(resp, MAX_SUBTITLE_BYTES).await?;
        let (content, fmt, enc) = extract_subtitle_payload(
            &raw_bytes,
            Some(&candidate.language),
            target_season,
            target_episode,
        )?;
        Ok(DownloadedSubtitle {
            content,
            format: fmt,
            detected_encoding: enc,
            provider: "subdl".to_string(),
            provider_sub_id: candidate.provider_sub_id.clone(),
        })
    }

    async fn test_connection(&self) -> std::result::Result<ProviderHealth, ProviderError> {
        self.search(&SubtitleSearchQuery::provider_probe()).await?;
        Ok(ProviderHealth {
            provider: "subdl".to_string(),
            ok: true,
            detail: "API key verified by search".into(),
            authenticated: true,
        })
    }
}

// ---------------------------------------------------------------------------
// Podnapisi XML API Provider
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct PodnapisiProvider {
    pool: HttpClientPool,
    rate_limiter: HostRateLimiter,
    base_url: String,
    allow_private_endpoints: bool,
}

impl PodnapisiProvider {
    pub fn new(pool: HttpClientPool) -> Self {
        let override_base = loopback_test_override_url("MONARR_TEST_PODNAPISI_BASE");
        let allow_private_endpoints = override_base.is_some();
        Self {
            pool,
            rate_limiter: HostRateLimiter::new(60, 5),
            base_url: override_base.unwrap_or_else(|| DEFAULT_PODNAPISI_BASE.to_string()),
            allow_private_endpoints,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>, allow_private: bool) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self.allow_private_endpoints = allow_private;
        self
    }
}

fn xml_unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..=semi];
            let decoded = match entity {
                "&amp;" => Some("&"),
                "&lt;" => Some("<"),
                "&gt;" => Some(">"),
                "&quot;" => Some("\""),
                "&#39;" | "&apos;" => Some("'"),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push_str(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

fn extract_xml_tag(block: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = block.find(&open)? + open.len();
    let end = block[start..].find(&close)? + start;
    Some(xml_unescape(block[start..end].trim()))
}

fn parse_podnapisi_xml(xml: &str, default_lang: &str) -> Vec<SubtitleCandidate> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(s_idx) = rest.find("<subtitle>") {
        let after = &rest[s_idx + "<subtitle>".len()..];
        let Some(e_idx) = after.find("</subtitle>") else {
            break;
        };
        let block = &after[..e_idx];
        rest = &after[e_idx + "</subtitle>".len()..];

        let Some(pid) = extract_xml_tag(block, "pid").or_else(|| extract_xml_tag(block, "id"))
        else {
            continue;
        };
        let title = extract_xml_tag(block, "title").unwrap_or_default();
        let release = extract_xml_tag(block, "release")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| title.clone());
        let flags = extract_xml_tag(block, "flags").unwrap_or_default();
        let hi = flags.contains('h');
        let forced = flags.contains('n') || release.to_ascii_lowercase().contains("forced");
        let lang = extract_xml_tag(block, "language")
            .map(|l| normalize_lang_code(&l))
            .unwrap_or_else(|| normalize_lang_code(default_lang));
        let downloads = extract_xml_tag(block, "downloads")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let year = extract_xml_tag(block, "year").and_then(|s| s.parse::<u16>().ok());
        let season = extract_xml_tag(block, "tvSeason").and_then(|s| s.parse::<i32>().ok());
        let episode = extract_xml_tag(block, "tvEpisode").and_then(|s| s.parse::<i32>().ok());
        let uploader = extract_xml_tag(block, "uploaderName").filter(|s| !s.is_empty());

        out.push(SubtitleCandidate {
            provider: "podnapisi".to_string(),
            provider_sub_id: pid.clone(),
            language: lang,
            format: "srt".to_string(),
            forced,
            hearing_impaired: hi,
            release_name: release,
            uploader,
            download_count: downloads,
            moviehash_match: false,
            imdb_match: false,
            tmdb_match: false,
            season,
            episode,
            year,
            download_ref: pid,
            metadata_json: json!({ "flags": flags }),
        });
        if out.len() >= 50 {
            break;
        }
    }
    out
}

#[async_trait]
impl SubtitleProvider for PodnapisiProvider {
    fn id(&self) -> &'static str {
        "podnapisi"
    }

    fn display_name(&self) -> &'static str {
        "Podnapisi.net"
    }

    async fn search(
        &self,
        q: &SubtitleSearchQuery,
    ) -> std::result::Result<ProviderSearchOutput, ProviderError> {
        let mut url = reqwest::Url::parse(&format!("{}/subtitles/search/old", self.base_url))
            .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("sXML", "1");
            qp.append_pair("sK", q.title.trim());
            qp.append_pair("sL", &normalize_lang_code(&q.language));
            if let Some(y) = q.year {
                qp.append_pair("sY", &y.to_string());
            }
            if let Some(s) = q.season {
                qp.append_pair("sTS", &s.to_string());
            }
            if let Some(e) = q.episode {
                qp.append_pair("sTE", &e.to_string());
            }
            if let Some(ref hash) = q.moviehash {
                qp.append_pair("sM", hash);
            }
        }

        let validated = validate_http_url(url.as_str(), self.allow_private_endpoints)
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        self.rate_limiter.acquire_for_url(&validated).await;

        let resp = provider_http_client(&self.pool, self.allow_private_endpoints)
            .get(validated)
            .timeout(PROVIDER_SEARCH_TIMEOUT)
            .send()
            .await
            .map_err(|e| ProviderError::Network(redact_error(&e)))?;
        if resp.status().as_u16() == 429 {
            return Err(ProviderError::RateLimited {
                provider: "podnapisi".into(),
                retry_after: Some(Duration::from_secs(300)),
                daily_reset_at: None,
                message: "HTTP 429".into(),
            });
        }
        if !resp.status().is_success() {
            return Err(ProviderError::Network(format!(
                "Podnapisi search HTTP {}",
                resp.status()
            )));
        }

        let body = read_response_capped(resp, MAX_API_JSON_BYTES).await?;
        let xml = String::from_utf8_lossy(&body);
        let candidates = parse_podnapisi_xml(&xml, &q.language);
        Ok(ProviderSearchOutput {
            provider: "podnapisi".to_string(),
            candidates,
            rate_limited_until: None,
        })
    }

    async fn download(
        &self,
        candidate: &SubtitleCandidate,
        target_season: Option<i32>,
        target_episode: Option<i32>,
    ) -> std::result::Result<DownloadedSubtitle, ProviderError> {
        let dl_ref =
            validate_url_segment_token(&candidate.download_ref, "Podnapisi download_ref", 128)?;
        let mut url = reqwest::Url::parse(&self.base_url).map_err(|e| {
            ProviderError::InvalidPayload(format!("Podnapisi invalid base URL: {e}"))
        })?;
        url.path_segments_mut()
            .map_err(|_| {
                ProviderError::InvalidPayload("Podnapisi base URL cannot be a base".into())
            })?
            .extend(["subtitles", dl_ref.as_str(), "download"]);
        let validated = validate_http_url(url.as_str(), self.allow_private_endpoints)
            .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
        self.rate_limiter.acquire_for_url(&validated).await;
        let resp = provider_http_client(&self.pool, self.allow_private_endpoints)
            .get(validated)
            .timeout(PROVIDER_SEARCH_TIMEOUT)
            .send()
            .await
            .map_err(|e| ProviderError::Network(redact_error(&e)))?;
        if !resp.status().is_success() {
            return Err(ProviderError::Network(format!(
                "Podnapisi download HTTP {}",
                resp.status()
            )));
        }
        let raw_bytes = read_response_capped(resp, MAX_SUBTITLE_BYTES).await?;
        let (content, fmt, enc) = extract_subtitle_payload(
            &raw_bytes,
            Some(&candidate.language),
            target_season,
            target_episode,
        )?;
        Ok(DownloadedSubtitle {
            content,
            format: fmt,
            detected_encoding: enc,
            provider: "podnapisi".to_string(),
            provider_sub_id: candidate.provider_sub_id.clone(),
        })
    }

    async fn test_connection(&self) -> std::result::Result<ProviderHealth, ProviderError> {
        self.search(&SubtitleSearchQuery::provider_probe()).await?;
        Ok(ProviderHealth {
            provider: "podnapisi".to_string(),
            ok: true,
            detail: "Podnapisi public XML API reachable".into(),
            authenticated: false,
        })
    }
}

// ---------------------------------------------------------------------------
// Provider 4: Gestdown (Addic7ed mirror)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct GestdownProvider {
    pool: HttpClientPool,
    rate_limiter: HostRateLimiter,
    base_url: String,
    allow_private_endpoints: bool,
    show_cache: Arc<std::sync::Mutex<monarr_kernel::memory::LruCache<u64, String>>>,
}

impl GestdownProvider {
    pub fn new(pool: HttpClientPool) -> Self {
        let override_base = loopback_test_override_url("MONARR_TEST_GESTDOWN_BASE");
        let allow_private_endpoints = override_base.is_some();
        Self {
            pool,
            rate_limiter: HostRateLimiter::new(60, 10),
            base_url: override_base.unwrap_or_else(|| DEFAULT_GESTDOWN_BASE.to_string()),
            allow_private_endpoints,
            show_cache: Arc::new(std::sync::Mutex::new(monarr_kernel::memory::LruCache::new(
                GESTDOWN_SHOW_CACHE_CAP,
            ))),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>, allow_private: bool) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self.allow_private_endpoints = allow_private;
        self
    }

    async fn resolve_show_uuid(
        &self,
        tvdb_id: u64,
    ) -> std::result::Result<Option<String>, ProviderError> {
        if let Ok(mut guard) = self.show_cache.lock() {
            if let Some(cached) = guard.get(&tvdb_id) {
                return Ok(Some(cached.clone()));
            }
        }
        let url = format!("{}/shows/external/tvdb/{tvdb_id}", self.base_url);
        let validated = validate_http_url(&url, self.allow_private_endpoints)
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        self.rate_limiter.acquire_for_url(&validated).await;

        let resp = provider_http_client(&self.pool, self.allow_private_endpoints)
            .get(validated)
            .header(ACCEPT, "application/json")
            .timeout(PROVIDER_SEARCH_TIMEOUT)
            .send()
            .await
            .map_err(|e| ProviderError::Network(redact_error(&e)))?;

        if resp.status().as_u16() == 429 {
            return Err(ProviderError::RateLimited {
                provider: "gestdown".into(),
                retry_after: Some(Duration::from_secs(60)),
                daily_reset_at: None,
                message: "HTTP 429".into(),
            });
        }
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(ProviderError::Network(format!(
                "Gestdown show lookup HTTP {}",
                resp.status()
            )));
        }
        let body = read_response_capped(resp, MAX_API_JSON_BYTES).await?;
        let val: Value = serde_json::from_slice(&body)
            .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
        let show_uuid = val
            .pointer("/shows/0/id")
            .or_else(|| val.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Some(ref uuid) = show_uuid {
            if let Ok(mut guard) = self.show_cache.lock() {
                guard.insert(tvdb_id, uuid.clone());
            }
        }
        Ok(show_uuid)
    }
}

fn gestdown_iso3_lang(lang: &str) -> &str {
    match normalize_lang_code(lang).as_str() {
        "en" => "eng",
        "es" => "spa",
        "fr" => "fre",
        "de" => "ger",
        "it" => "ita",
        "pt" => "por",
        "nl" => "dut",
        "pl" => "pol",
        "ru" => "rus",
        "ja" => "jpn",
        "ko" => "kor",
        "zh" => "chi",
        "sv" => "swe",
        "no" => "nor",
        "da" => "dan",
        "fi" => "fin",
        "cs" => "cze",
        "hu" => "hun",
        "ro" => "rum",
        "tr" => "tur",
        "ar" => "ara",
        "he" => "heb",
        "el" => "gre",
        _ => lang.trim(),
    }
}

#[async_trait]
impl SubtitleProvider for GestdownProvider {
    fn id(&self) -> &'static str {
        "gestdown"
    }

    fn display_name(&self) -> &'static str {
        "Gestdown (Addic7ed)"
    }

    fn supports_movies(&self) -> bool {
        false
    }

    fn supports_episodes(&self) -> bool {
        true
    }

    async fn search(
        &self,
        q: &SubtitleSearchQuery,
    ) -> std::result::Result<ProviderSearchOutput, ProviderError> {
        let (Some(tvdb_id), Some(season), Some(episode)) = (q.tvdb_id, q.season, q.episode) else {
            return Ok(ProviderSearchOutput {
                provider: "gestdown".to_string(),
                candidates: Vec::new(),
                rate_limited_until: None,
            });
        };
        let Some(show_uuid) = self.resolve_show_uuid(tvdb_id).await? else {
            return Ok(ProviderSearchOutput {
                provider: "gestdown".to_string(),
                candidates: Vec::new(),
                rate_limited_until: None,
            });
        };
        let show_uuid = validate_url_segment_token(&show_uuid, "Gestdown show_uuid", 128)?;
        let lang_code =
            validate_url_segment_token(gestdown_iso3_lang(&q.language), "Gestdown lang_code", 16)?;
        let mut url = reqwest::Url::parse(&self.base_url).map_err(|e| {
            ProviderError::InvalidPayload(format!("Gestdown invalid base URL: {e}"))
        })?;
        let season_s = season.to_string();
        let episode_s = episode.to_string();
        url.path_segments_mut()
            .map_err(|_| {
                ProviderError::InvalidPayload("Gestdown base URL cannot be a base".into())
            })?
            .extend([
                "subtitles",
                "get",
                show_uuid.as_str(),
                season_s.as_str(),
                episode_s.as_str(),
                lang_code.as_str(),
            ]);
        let validated = validate_http_url(url.as_str(), self.allow_private_endpoints)
            .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
        self.rate_limiter.acquire_for_url(&validated).await;

        let resp = provider_http_client(&self.pool, self.allow_private_endpoints)
            .get(validated)
            .header(ACCEPT, "application/json")
            .timeout(PROVIDER_SEARCH_TIMEOUT)
            .send()
            .await
            .map_err(|e| ProviderError::Network(redact_error(&e)))?;

        if resp.status().as_u16() == 429 {
            return Err(ProviderError::RateLimited {
                provider: "gestdown".into(),
                retry_after: Some(Duration::from_secs(60)),
                daily_reset_at: None,
                message: "HTTP 429".into(),
            });
        }
        if resp.status().as_u16() == 404 {
            return Ok(ProviderSearchOutput {
                provider: "gestdown".to_string(),
                candidates: Vec::new(),
                rate_limited_until: None,
            });
        }
        if !resp.status().is_success() {
            return Err(ProviderError::Network(format!(
                "Gestdown subtitle search HTTP {}",
                resp.status()
            )));
        }

        let body = read_response_capped(resp, MAX_API_JSON_BYTES).await?;
        let val: Value = serde_json::from_slice(&body)
            .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
        let rows = val
            .get("matchingSubtitles")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut candidates = Vec::new();
        for row in rows {
            let sub_id = row
                .get("subtitleId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| {
                    row.get("subtitleId")
                        .and_then(Value::as_u64)
                        .map(|n| n.to_string())
                })
                .unwrap_or_default();
            if sub_id.is_empty() {
                continue;
            }
            let dl_uri = row
                .get("downloadUri")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("/subtitles/download/{sub_id}"));
            let version = row
                .get("version")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&q.title)
                .to_string();
            let hi = row
                .get("hearingImpaired")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let lang = row
                .get("language")
                .and_then(Value::as_str)
                .map(normalize_lang_code)
                .unwrap_or_else(|| normalize_lang_code(&q.language));
            let dl_count = row
                .get("downloadCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);

            candidates.push(SubtitleCandidate {
                provider: "gestdown".to_string(),
                provider_sub_id: sub_id,
                language: lang,
                format: "srt".to_string(),
                forced: false,
                hearing_impaired: hi,
                release_name: version,
                uploader: Some("Addic7ed".to_string()),
                download_count: dl_count,
                moviehash_match: false,
                // The show itself was looked up by its TVDB ID. `version` holds no title to compare.
                imdb_match: true,
                tmdb_match: false,
                season: Some(season),
                episode: Some(episode),
                year: q.year,
                download_ref: dl_uri,
                metadata_json: row,
            });
        }

        Ok(ProviderSearchOutput {
            provider: "gestdown".to_string(),
            candidates,
            rate_limited_until: None,
        })
    }

    async fn download(
        &self,
        candidate: &SubtitleCandidate,
        target_season: Option<i32>,
        target_episode: Option<i32>,
    ) -> std::result::Result<DownloadedSubtitle, ProviderError> {
        let validated = resolve_pinned_provider_url(
            &self.base_url,
            &candidate.download_ref,
            &["api.gestdown.info"],
            self.allow_private_endpoints,
            "Gestdown",
        )?;
        self.rate_limiter.acquire_for_url(&validated).await;

        let resp = provider_http_client(&self.pool, self.allow_private_endpoints)
            .get(validated)
            .timeout(PROVIDER_SEARCH_TIMEOUT)
            .send()
            .await
            .map_err(|e| ProviderError::Network(redact_error(&e)))?;
        if resp.status().as_u16() == 429 {
            return Err(ProviderError::RateLimited {
                provider: "gestdown".into(),
                retry_after: Some(Duration::from_secs(60)),
                daily_reset_at: None,
                message: "HTTP 429".into(),
            });
        }
        if !resp.status().is_success() {
            return Err(ProviderError::Network(format!(
                "Gestdown download HTTP {}",
                resp.status()
            )));
        }
        let raw_bytes = read_response_capped(resp, MAX_SUBTITLE_BYTES).await?;
        let (content, fmt, enc) = extract_subtitle_payload(
            &raw_bytes,
            Some(&candidate.language),
            target_season,
            target_episode,
        )?;
        Ok(DownloadedSubtitle {
            content,
            format: fmt,
            detected_encoding: enc,
            provider: "gestdown".to_string(),
            provider_sub_id: candidate.provider_sub_id.clone(),
        })
    }

    async fn test_connection(&self) -> std::result::Result<ProviderHealth, ProviderError> {
        let url = format!("{}/shows/external/tvdb/81189", self.base_url);
        let validated = validate_http_url(&url, self.allow_private_endpoints)
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        let resp = provider_http_client(&self.pool, self.allow_private_endpoints)
            .get(validated)
            .header(ACCEPT, "application/json")
            .timeout(PROVIDER_SEARCH_TIMEOUT)
            .send()
            .await
            .map_err(|e| ProviderError::Network(redact_error(&e)))?;
        let ok = resp.status().is_success() || resp.status().as_u16() == 404;
        Ok(ProviderHealth {
            provider: "gestdown".to_string(),
            ok,
            detail: format!("Gestdown API HTTP {}", resp.status().as_u16()),
            authenticated: false,
        })
    }
}

// ---------------------------------------------------------------------------
// Embedded Track Extractor Provider (gated by SharedAdmissionController)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct EmbeddedTrackExtractor {
    db: Database,
    admission: SharedAdmissionController,
    ffmpeg_bin: String,
}

impl EmbeddedTrackExtractor {
    pub fn new(db: Database, admission: SharedAdmissionController, ffmpeg_bin: String) -> Self {
        Self {
            db,
            admission,
            ffmpeg_bin,
        }
    }

    /// List embedded subtitle candidates from `0020` `media_file_details` cache or pure-Rust probe.
    pub async fn search_embedded(
        &self,
        media_file_id: &str,
        video_path: &Path,
        language: &str,
    ) -> Result<Vec<SubtitleCandidate>> {
        let res = probe_embedded_tracks_for_search(&self.db, media_file_id, video_path).await?;
        let norm_lang = normalize_lang_code(language);
        let mut out = Vec::new();
        for t in res.tracks {
            let t_lang = t
                .language
                .as_deref()
                .map(normalize_lang_code)
                .unwrap_or_else(|| "und".to_string());
            if t_lang != norm_lang {
                continue;
            }
            if !is_text_subtitle_codec(&t.codec) {
                continue;
            }
            out.push(SubtitleCandidate {
                provider: "embedded".to_string(),
                provider_sub_id: format!("stream:{}", t.stream_index),
                language: t_lang,
                format: "srt".to_string(),
                forced: t.forced,
                hearing_impaired: t.hearing_impaired,
                release_name: t
                    .title
                    .unwrap_or_else(|| format!("Embedded Track #{}", t.stream_index)),
                uploader: Some("container".to_string()),
                download_count: 0,
                moviehash_match: true,
                imdb_match: true,
                tmdb_match: true,
                season: None,
                episode: None,
                year: None,
                download_ref: format!("{}#{}", video_path.display(), t.stream_index),
                metadata_json: json!({
                    "stream_index": t.stream_index,
                    "codec": t.codec,
                    "probe_source": res.probe_source,
                }),
            });
        }
        Ok(out)
    }

    /// Extract a text subtitle stream to SRT via bounded `ffmpeg` under `SharedAdmissionController`.
    pub async fn extract_track_to_srt(
        &self,
        video_path: &Path,
        stream_index: u32,
        language: &str,
    ) -> Result<DownloadedSubtitle> {
        let _permit = self.admission.acquire_subtitle_transcode().await?;
        self.extract_admitted(video_path, stream_index, language)
            .await
    }

    /// Sync already holds the subtitle permit while inspecting the inventory.
    pub(crate) async fn extract_admitted(
        &self,
        video_path: &Path,
        stream_index: u32,
        language: &str,
    ) -> Result<DownloadedSubtitle> {
        crate::subprocess::ensure_regular_file_nofollow(video_path)?;
        let map_arg = format!("0:{stream_index}");
        let mut cmd = crate::subprocess::sanitized_command(&self.ffmpeg_bin);
        let mut child = cmd
            .args([
                "-v",
                "error",
                "-xerror",
                "-nostdin",
                "-threads",
                "1",
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                crate::subprocess::SAFE_FFPROBE_FORMAT_WHITELIST,
                "-i",
            ])
            .arg(std::path::absolute(video_path)?)
            .args(["-map", &map_arg, "-f", "srt", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut pg_guard = crate::subprocess::ProcessGroupGuard::new(&child);

        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| MonarrError::Internal("ffmpeg stdout pipe missing".into()))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| MonarrError::Internal("ffmpeg stderr pipe missing".into()))?;

        const MAX_FFMPEG_STDERR_BYTES: usize = 16 * 1024;
        let stdout_fut = async move {
            let mut buf = Vec::with_capacity(8192);
            let mut chunk = [0u8; 8192];
            loop {
                let n = stdout.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                if buf.len().saturating_add(n) > MAX_SUBTITLE_BYTES {
                    return Err(MonarrError::Policy(format!(
                        "extracted embedded subtitle exceeds {MAX_SUBTITLE_BYTES} byte cap"
                    )));
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Ok::<Vec<u8>, MonarrError>(buf)
        };
        let stderr_fut = async move {
            let mut buf = Vec::with_capacity(512);
            let mut chunk = [0u8; 2048];
            loop {
                let n = stderr.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                let remaining = MAX_FFMPEG_STDERR_BYTES.saturating_sub(buf.len());
                if remaining > 0 {
                    buf.extend_from_slice(&chunk[..n.min(remaining)]);
                }
            }
            Ok::<Vec<u8>, std::io::Error>(buf)
        };

        let timed = tokio::time::timeout(Duration::from_secs(20), async {
            let (out_res, err_res) = tokio::join!(stdout_fut, stderr_fut);
            let stdout_bytes = out_res?;
            let status = child.wait().await?;
            let stderr_bytes = err_res.unwrap_or_default();
            if !status.success() {
                let err = String::from_utf8_lossy(&stderr_bytes);
                return Err(MonarrError::Internal(format!(
                    "ffmpeg embedded subtitle extract failed: {}",
                    err.trim()
                )));
            }
            Ok::<Vec<u8>, MonarrError>(stdout_bytes)
        })
        .await;

        let stdout_bytes = match timed {
            Ok(Ok(bytes)) => {
                pg_guard.disarm();
                bytes
            }
            Ok(Err(e)) => {
                crate::subprocess::kill_and_reap_process_group(&mut child, &mut pg_guard).await;
                return Err(e);
            }
            Err(_) => {
                crate::subprocess::kill_and_reap_process_group(&mut child, &mut pg_guard).await;
                return Err(MonarrError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "embedded subtitle extraction timed out",
                )));
            }
        };
        let decoded = decode_subtitle_bytes_to_utf8(&stdout_bytes, Some(language))?;
        validate_subtitle_content(&decoded.content, SidecarSubtitleFormat::Srt)?;
        Ok(DownloadedSubtitle {
            content: decoded.content,
            format: SidecarSubtitleFormat::Srt,
            detected_encoding: decoded.detected_encoding,
            provider: "embedded".to_string(),
            provider_sub_id: format!("stream:{stream_index}"),
        })
    }
}

pub fn is_text_subtitle_codec(codec: &str) -> bool {
    let lc = codec.trim().to_ascii_lowercase();
    matches!(
        lc.as_str(),
        "subrip"
            | "srt"
            | "ass"
            | "ssa"
            | "webvtt"
            | "mov_text"
            | "tx3g"
            | "s_text/utf8"
            | "s_text/ass"
            | "s_text/ssa"
    )
}

pub fn build_mediainfo_summary_from_tracks(
    tracks: Vec<MediaSubtitleTrack>,
    probe_source: &str,
) -> MediaInfoSummary {
    let subtitle_languages = tracks.iter().filter_map(|t| t.language.clone()).collect();
    MediaInfoSummary {
        subtitle_languages,
        subtitle_tracks: tracks,
        probe_source: probe_source.to_string(),
        ..Default::default()
    }
}

/// Outcome of [`search_providers_parallel_with_status`] including cooldown awareness.
#[derive(Debug, Clone)]
pub struct ProviderSearchSummary {
    pub candidates: Vec<ScoredSubtitleCandidate>,
    pub diagnostics: Vec<(String, String)>,
    pub searched_count: usize,
    pub deferred_backoff_until: Option<DateTime<Utc>>,
    pub opensubtitles_wait_until: Option<DateTime<Utc>>,
}

struct SearchWindow {
    active: Vec<Arc<dyn SubtitleProvider>>,
    deferred_backoff_until: Option<DateTime<Utc>>,
    opensubtitles_wait_until: Option<DateTime<Utc>>,
}

// The queue and actual search must agree on credentials, supported kinds,
// enabled providers, transient backoff and the OpenSubtitles daily reset.
async fn search_window(
    db: &Database,
    providers: &[Arc<dyn SubtitleProvider>],
    is_movie: bool,
) -> SearchWindow {
    let states = list_subtitle_provider_states(db).await.unwrap_or_default();
    let now = Utc::now();

    let mut active: Vec<Arc<dyn SubtitleProvider>> = Vec::new();
    let mut deferred_backoff_until: Option<DateTime<Utc>> = None;

    let mut opensubtitles_wait_until = None;
    for p in providers {
        if !p.is_configured() {
            continue;
        }
        if is_movie && !p.supports_movies() {
            continue;
        }
        if !is_movie && !p.supports_episodes() {
            continue;
        }
        if let Some(st) = states.iter().find(|s| s.provider == p.id()) {
            if !st.enabled {
                continue;
            }
            let mut hold = st.backoff_until;
            if p.id() == "opensubtitles" {
                if st.daily_remaining.is_some_and(|left| left <= 0) {
                    hold = hold.max(st.daily_reset_at);
                }
                opensubtitles_wait_until = hold.filter(|u| *u > now);
            }
            if let Some(until) = hold.filter(|u| *u > now) {
                deferred_backoff_until =
                    Some(deferred_backoff_until.map_or(until, |cur| cur.min(until)));
                continue;
            }
        }
        active.push(Arc::clone(p));
    }

    SearchWindow {
        active,
        deferred_backoff_until,
        opensubtitles_wait_until,
    }
}

pub(crate) async fn all_providers_deferred_until(
    db: &Database,
    providers: &[Arc<dyn SubtitleProvider>],
    is_movie: bool,
) -> Option<DateTime<Utc>> {
    let window = search_window(db, providers, is_movie).await;
    if window.active.is_empty() {
        window.deferred_backoff_until
    } else {
        None
    }
}

/// Parallel multi-provider search fan-out with configuration gating, persisted cooldown
/// backoff tracking, per-provider timeout, and blacklist filtering.
pub async fn search_providers_parallel_with_status(
    db: &Database,
    providers: &[Arc<dyn SubtitleProvider>],
    query: &SubtitleSearchQuery,
    profile: Option<&SubtitleLanguageProfile>,
) -> ProviderSearchSummary {
    let SearchWindow {
        active,
        mut deferred_backoff_until,
        mut opensubtitles_wait_until,
    } = search_window(db, providers, matches!(query.media_kind, MediaKind::Movie)).await;

    let futs = active.into_iter().map(|prov| {
        let q = query.clone();
        async move {
            let pid = prov.id().to_string();
            match tokio::time::timeout(PROVIDER_SEARCH_TIMEOUT, prov.search(&q)).await {
                Ok(Ok(out)) => (pid, Ok(out.candidates)),
                Ok(Err(e)) => (pid, Err(Some(e))),
                Err(_) => (pid, Err(None)),
            }
        }
    });

    let results = join_all(futs).await;
    let mut all_candidates = Vec::new();
    let mut diagnostics = Vec::new();
    let mut searched_count = 0usize;

    for (pid, res) in results {
        match res {
            Ok(cands) => {
                searched_count += 1;
                let _ = record_subtitle_provider_success(db, &pid).await;
                all_candidates.extend(cands);
            }
            Err(Some(ProviderError::NotConfigured(_))) => {
                // Skip unconfigured optional providers without recording errors or backoff.
            }
            Err(Some(ProviderError::RateLimited {
                retry_after,
                daily_reset_at,
                message,
                ..
            })) => {
                searched_count += 1;
                let msg = format!("rate limited: {message}");
                let explicit = daily_reset_at.or_else(|| {
                    retry_after
                        .and_then(|d| ChronoDuration::from_std(d).ok())
                        .map(|d| Utc::now() + d)
                });
                let until = if pid == "opensubtitles" {
                    // OpenSubtitlesV1Provider already persists quota state on 406/429.
                    let deadline =
                        explicit.unwrap_or_else(|| Utc::now() + ChronoDuration::minutes(15));
                    opensubtitles_wait_until = Some(deadline);
                    deadline
                } else {
                    record_subtitle_provider_failure(db, &pid, &msg, explicit)
                        .await
                        .unwrap_or_else(|_| {
                            explicit.unwrap_or_else(|| Utc::now() + ChronoDuration::minutes(5))
                        })
                };
                deferred_backoff_until =
                    Some(deferred_backoff_until.map_or(until, |cur| cur.min(until)));
                diagnostics.push((pid, msg));
            }
            Err(Some(err)) => {
                searched_count += 1;
                let msg = err.to_string();
                let until = record_subtitle_provider_failure(db, &pid, &msg, None)
                    .await
                    .unwrap_or_else(|_| {
                        Utc::now() + ChronoDuration::seconds(PROVIDER_BACKOFF_BASE_SECS)
                    });
                deferred_backoff_until =
                    Some(deferred_backoff_until.map_or(until, |cur| cur.min(until)));
                diagnostics.push((pid, msg));
            }
            Err(None) => {
                searched_count += 1;
                let msg = "provider search timed out".to_string();
                let until = record_subtitle_provider_failure(db, &pid, &msg, None)
                    .await
                    .unwrap_or_else(|_| {
                        Utc::now() + ChronoDuration::seconds(PROVIDER_BACKOFF_BASE_SECS)
                    });
                deferred_backoff_until =
                    Some(deferred_backoff_until.map_or(until, |cur| cur.min(until)));
                diagnostics.push((pid, msg));
            }
        }
    }

    let scored = match list_subtitle_blacklist_for_file(db, &query.media_file_id).await {
        Ok(blocks) => rank_candidates(query, all_candidates, profile, &blocks),
        Err(_) => {
            diagnostics.push((
                "subtitles".into(),
                "Could not check blocked downloads. Try the search again.".into(),
            ));
            Vec::new()
        }
    };
    ProviderSearchSummary {
        candidates: scored,
        diagnostics,
        searched_count,
        deferred_backoff_until,
        opensubtitles_wait_until,
    }
}

/// Parallel multi-provider search fan-out with per-provider timeout & blacklist filtering.
pub async fn search_providers_parallel(
    db: &Database,
    providers: &[Arc<dyn SubtitleProvider>],
    query: &SubtitleSearchQuery,
    profile: Option<&SubtitleLanguageProfile>,
) -> (Vec<ScoredSubtitleCandidate>, Vec<(String, String)>) {
    let summary = search_providers_parallel_with_status(db, providers, query, profile).await;
    (summary.candidates, summary.diagnostics)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;
    use zip::write::SimpleFileOptions;

    #[test]
    fn opensubtitles_moviehash_reference_vector_and_small_file_guard() {
        let dir = tempdir().unwrap();
        let small = dir.path().join("small.mkv");
        std::fs::write(&small, vec![1u8; 1024]).unwrap();
        assert!(compute_opensubtitles_moviehash(&small).is_err());

        // Construct deterministic 256 KiB file: head 64 KiB = all 0x01, tail 64 KiB = all 0x02.
        let path = dir.path().join("ref.mkv");
        let mut data = vec![0u8; 256 * 1024];
        data[..65_536].fill(0x01);
        let len = data.len();
        data[len - 65_536..].fill(0x02);
        std::fs::write(&path, &data).unwrap();

        let (hash, size) = compute_opensubtitles_moviehash(&path).unwrap();
        assert_eq!(size, 262_144);
        // 8192 words of 0x0101010101010101 + 8192 words of 0x0202020202020202 + 262144
        let word1 = u64::from_le_bytes([0x01; 8]);
        let word2 = u64::from_le_bytes([0x02; 8]);
        let expected = 262_144u64
            .wrapping_add(word1.wrapping_mul(8192))
            .wrapping_add(word2.wrapping_mul(8192));
        assert_eq!(hash, format!("{expected:016x}"));
    }

    #[test]
    fn language_profile_cutoff_audio_exclude_and_only_forced() {
        let profile = SubtitleLanguageProfile {
            id: "prof-1".into(),
            name: "Multi".into(),
            is_default: false,
            items: vec![
                LanguageProfileItem {
                    lang: "en".into(),
                    forced: false,
                    hi: HearingImpairedPolicy::Exclude,
                    audio_exclude: true,
                },
                LanguageProfileItem {
                    lang: "es".into(),
                    forced: false,
                    hi: HearingImpairedPolicy::Exclude,
                    audio_exclude: false,
                },
                LanguageProfileItem {
                    lang: "fr".into(),
                    forced: false,
                    hi: HearingImpairedPolicy::Exclude,
                    audio_exclude: false,
                },
            ],
            cutoff_lang: Some("es".into()),
            only_forced: false,
            ..Default::default()
        };

        // English audio -> `en` skipped by `audio_exclude`; `es` satisfied by embedded -> cutoff stops before `fr`!
        let wanted = evaluate_profile_for_file(
            &profile,
            &["eng".to_string()],
            &[MediaSubtitleTrack {
                stream_index: 2,
                codec: "subrip".into(),
                language: Some("spa".into()),
                title: None,
                default: false,
                forced: false,
                hearing_impaired: false,
            }],
            &[],
            false,
            Utc::now(),
        );
        assert!(wanted.is_empty());

        // Without embedded `es`, `es` is wanted and `fr` is still evaluated since `es` cutoff is unmet.
        let wanted2 =
            evaluate_profile_for_file(&profile, &["eng".to_string()], &[], &[], false, Utc::now());
        assert_eq!(wanted2.len(), 2);
        assert_eq!(wanted2[0].lang, "es");
        assert_eq!(wanted2[1].lang, "fr");

        // `only_forced` forces all items to require forced tracks.
        let mut forced_prof = profile.clone();
        forced_prof.only_forced = true;
        let wanted3 = evaluate_profile_for_file(
            &forced_prof,
            &["eng".to_string()],
            &[],
            &[],
            true,
            Utc::now(),
        );
        assert!(wanted3.iter().all(|w| w.forced));
        assert!(wanted3.iter().any(|w| w.lang == "en"));
    }

    #[test]
    fn scorer_ranks_hash_and_release_group_above_mismatches_and_respects_blacklist() {
        let q = SubtitleSearchQuery {
            media_file_id: "mf-1".into(),
            catalog_item_id: "item-1".into(),
            media_kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            season: Some(1),
            episode: Some(1),
            imdb_id: Some("tt11280740".into()),
            tmdb_id: None,
            tvdb_id: None,
            language: "en".into(),
            forced: false,
            hi_policy: HearingImpairedPolicy::Exclude,
            moviehash: Some("0123456789abcdef".into()),
            moviebytesize: Some(1_000_000),
            video_path: None,
            release_name: Some("Severance.S01E01.2022.1080p.ATVP.WEB-DL.DDP5.1.x264-NTb".into()),
            release_group: Some("NTb".into()),
            edition: None,
            quality_label: Some("WEBDL-1080p".into()),
        };

        let weak = SubtitleCandidate {
            provider: "podnapisi".into(),
            provider_sub_id: "1".into(),
            language: "en".into(),
            format: "srt".into(),
            forced: false,
            hearing_impaired: false,
            release_name: "Severance.S01E01.720p.HDTV.x264-LOL".into(),
            uploader: None,
            download_count: 10,
            moviehash_match: false,
            imdb_match: false,
            tmdb_match: false,
            season: Some(1),
            episode: Some(1),
            year: Some(2022),
            download_ref: "1".into(),
            metadata_json: json!({}),
        };
        let strong = SubtitleCandidate {
            provider: "opensubtitles".into(),
            provider_sub_id: "2".into(),
            language: "eng".into(),
            format: "srt".into(),
            forced: false,
            hearing_impaired: false,
            release_name: "Severance.S01E01.2022.1080p.ATVP.WEB-DL.DDP5.1.x264-NTb".into(),
            uploader: Some("trusted".into()),
            download_count: 900,
            moviehash_match: false,
            imdb_match: true,
            tmdb_match: false,
            season: Some(1),
            episode: Some(1),
            year: Some(2022),
            download_ref: "2".into(),
            metadata_json: json!({}),
        };
        let hash_hit = SubtitleCandidate {
            provider: "opensubtitles".into(),
            provider_sub_id: "3".into(),
            moviehash_match: true,
            ..strong.clone()
        };
        let wrong_ep = SubtitleCandidate {
            provider: "subdl".into(),
            provider_sub_id: "4".into(),
            episode: Some(2),
            ..strong.clone()
        };

        let blacklist = vec![SubtitleBlacklistRow {
            id: "bl-1".into(),
            media_file_id: "mf-1".into(),
            catalog_item_id: "item-1".into(),
            provider: "opensubtitles".into(),
            provider_sub_id: "3".into(),
            language: "en".into(),
            release_name: None,
            reason: "bad sync".into(),
            created_at: Utc::now(),
        }];

        let wrong_language = SubtitleCandidate {
            provider_sub_id: "5".into(),
            language: "fr-CA".into(),
            ..hash_hit.clone()
        };
        let ranked = rank_candidates(
            &q,
            vec![weak, wrong_ep, strong, hash_hit, wrong_language],
            None,
            &blacklist,
        );
        assert!(ranked.iter().all(|r| r.candidate.provider_sub_id != "5"));
        // Non-blacklisted strong candidate ranks #1; wrong_ep disqualified; hash_hit is blacklisted so pushed down & threshold false.
        assert_eq!(ranked[0].candidate.provider_sub_id, "2");
        assert!(ranked[0].breakdown.score_pct > ranked[1].breakdown.score_pct);
        assert_eq!(ranked[0].breakdown.release_group_points, 15);
        assert_eq!(ranked[0].breakdown.source_points, 7);
        assert_eq!(ranked[0].breakdown.audio_codec_points, 3);
        let bl_item = ranked
            .iter()
            .find(|r| r.candidate.provider_sub_id == "3")
            .unwrap();
        assert!(bl_item.blacklisted);
        assert!(!bl_item.meets_threshold);
        let disq = ranked
            .iter()
            .find(|r| r.candidate.provider_sub_id == "4")
            .unwrap();
        assert!(disq.breakdown.disqualified_reason.is_some());
    }

    #[test]
    fn zip_extractor_reads_a_pack_with_a_badly_encoded_name() {
        let mut buf = Cursor::new(Vec::new());
        let mut zw = zip::ZipWriter::new(&mut buf);
        for (name, text) in [
            ("L\u{e9}eme.S01E01.srt", "One"),
            ("\u{e9}/../../Show.S01E02.srt", "Two"),
        ] {
            zw.start_file(name, SimpleFileOptions::default()).unwrap();
            zw.write_all(format!("1\n00:00:01,000 --> 00:00:02,000\n{text}\n").as_bytes())
                .unwrap();
        }
        zw.finish().unwrap();
        // Still marked as UTF-8, but no longer valid.
        let mut raw = buf.into_inner();
        for i in 0..raw.len() - 1 {
            if raw[i..i + 2] == [0xc3, 0xa9] {
                raw[i..i + 2].copy_from_slice(&[0xff, 0xfe]);
            }
        }
        // The unsafe path is still refused when its name is badly encoded.
        let refused = extract_subtitle_payload(&raw, Some("en"), Some(1), Some(1));
        assert!(
            matches!(refused, Err(ProviderError::InvalidPayload(why)) if why.contains("unsafe"))
        );

        let mut safe = raw;
        for i in 0..safe.len() - 2 {
            if &safe[i..i + 3] == b"../" {
                safe[i..i + 3].copy_from_slice(b"ab/");
            }
        }
        let (text, _, _) = extract_subtitle_payload(&safe, Some("en"), Some(1), Some(1)).unwrap();
        assert!(text.contains("One"));
    }

    #[test]
    fn zip_extractor_blocks_zip_slip_and_selects_episode_in_season_pack() {
        // Zip-Slip path traversal rejected
        let mut slip_buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut slip_buf);
            zw.start_file("../../etc/evil.srt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"1\n00:00:01,000 --> 00:00:02,000\nevil\n")
                .unwrap();
            zw.finish().unwrap();
        }
        let err = extract_subtitle_payload(slip_buf.get_ref(), Some("en"), None, None).unwrap_err();
        assert!(err.to_string().contains("Zip-Slip"));

        // Season pack picks S01E03 over S01E01
        let mut pack_buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut pack_buf);
            zw.start_file("Show.S01E01.srt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"1\n00:00:01,000 --> 00:00:02,000\nEpisode 1\n")
                .unwrap();
            zw.start_file("Show.S01E03.srt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"1\n00:00:01,000 --> 00:00:02,000\nEpisode 3\n")
                .unwrap();
            zw.finish().unwrap();
        }
        let (content, fmt, _) =
            extract_subtitle_payload(pack_buf.get_ref(), Some("en"), Some(1), Some(3)).unwrap();
        assert_eq!(fmt, SidecarSubtitleFormat::Srt);
        assert!(content.contains("Episode 3"));
    }

    #[tokio::test]
    async fn db_0021_crud_profiles_tracks_blacklist_history_and_provider_state() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("sub_crud.db")).unwrap();
        let now = Utc::now();

        // Seed catalog item + media file
        db.with_conn({
            let now_s = fmt_utc(now);
            move |conn| {
                conn.execute(
                    "INSERT INTO catalog_items (id, kind, title, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES ('ci-1', 'movie', 'Dune', 1, 'default', '/movies', 'available', '{}', ?1, ?1)",
                    params![now_s],
                ).unwrap();
                conn.execute(
                    "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, imported_at)
                     VALUES ('mf-1', 'ci-1', '/movies/Dune.mkv', 1000, 1, 1, '1080p', 100, ?1)",
                    params![now_s],
                ).unwrap();
                Ok(())
            }
        }).await.unwrap();

        // Default profile exists from 0021
        let def = get_default_subtitle_language_profile(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(def.id, "default-en");
        assert!(delete_subtitle_language_profile(&db, "default-en")
            .await
            .is_err());

        let custom = SubtitleLanguageProfile {
            id: "prof-es".into(),
            name: "Spanish Forced".into(),
            is_default: false,
            only_forced: true,
            items: vec![LanguageProfileItem {
                lang: "es".into(),
                forced: true,
                hi: HearingImpairedPolicy::Exclude,
                audio_exclude: false,
            }],
            ..Default::default()
        };
        upsert_subtitle_language_profile(&db, &custom)
            .await
            .unwrap();
        set_item_subtitle_profile(&db, "ci-1", Some("prof-es"), false)
            .await
            .unwrap();
        let eff = resolve_effective_profile_for_item(&db, "ci-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(eff.id, "prof-es");

        // Disable item overrides
        set_item_subtitle_profile(&db, "ci-1", Some("prof-es"), true)
            .await
            .unwrap();
        assert!(resolve_effective_profile_for_item(&db, "ci-1")
            .await
            .unwrap()
            .is_none());

        // Track + Blacklist + History + Provider state
        let track = SubtitleTrackRow {
            id: "tr-1".into(),
            media_file_id: "mf-1".into(),
            catalog_item_id: "ci-1".into(),
            path: "/movies/Dune.es.forced.srt".into(),
            language: "es".into(),
            format: "srt".into(),
            forced: true,
            hearing_impaired: false,
            provider: Some("opensubtitles".into()),
            provider_sub_id: Some("999".into()),
            release_name: Some("Dune.2021.1080p".into()),
            score: Some(92),
            hash_matched: false,
            synced: false,
            sync_engine: "none".into(),
            sync_offset_ms: None,
            sync_error: None,
            size_bytes: 512,
            sha256: None,
            created_at: now,
            updated_at: now,
        };
        upsert_subtitle_track(&db, &track).await.unwrap();
        assert_eq!(
            list_subtitle_tracks_for_file(&db, "mf-1")
                .await
                .unwrap()
                .len(),
            1
        );

        add_to_subtitle_blacklist(
            &db,
            &SubtitleBlacklistRow {
                id: "bl-1".into(),
                media_file_id: "mf-1".into(),
                catalog_item_id: "ci-1".into(),
                provider: "opensubtitles".into(),
                provider_sub_id: "999".into(),
                language: "es".into(),
                release_name: Some("Dune.2021.1080p".into()),
                reason: "out_of_sync".into(),
                created_at: now,
            },
        )
        .await
        .unwrap();
        assert!(is_subtitle_blacklisted(&db, "mf-1", "opensubtitles", "999")
            .await
            .unwrap());

        record_subtitle_history(
            &db,
            &SubtitleHistoryRow {
                id: "hist-1".into(),
                catalog_item_id: Some("ci-1".into()),
                media_file_id: Some("mf-1".into()),
                action: "downloaded".into(),
                language: "es".into(),
                forced: true,
                hearing_impaired: false,
                provider: Some("opensubtitles".into()),
                provider_sub_id: Some("999".into()),
                score: Some(92),
                sync_engine: Some("none".into()),
                detail_json: json!({ "encoding": "utf-8" }),
                created_at: now,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            list_subtitle_history(&db, Some("ci-1"), 10, 0)
                .await
                .unwrap()
                .len(),
            1
        );

        upsert_subtitle_provider_state(
            &db,
            &SubtitleProviderStateRow {
                provider: "opensubtitles".into(),
                enabled: true,
                daily_remaining: Some(19),
                daily_reset_at: None,
                backoff_until: None,
                consecutive_fails: 0,
                last_error: None,
                last_success_at: Some(now),
                updated_at: now,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            get_subtitle_provider_state(&db, "opensubtitles")
                .await
                .unwrap()
                .unwrap()
                .daily_remaining,
            Some(19)
        );
    }

    #[tokio::test]
    async fn opensubtitles_mock_jwt_login_and_quota_406_circuit_breaker() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first = req.lines().next().unwrap_or("");
                let (status, body) = if first.starts_with("POST /login") {
                    (
                        "200 OK",
                        json!({ "token": "jwt-123", "base_url": format!("http://{addr}") })
                            .to_string(),
                    )
                } else if first.starts_with("GET /subtitles") {
                    assert_eq!(first, "GET /subtitles?episode_number=1&foreign_parts_only=exclude&hearing_impaired=exclude&languages=en&moviebytesize=100000&moviehash=0000000000000001&parent_imdb_id=903747&season_number=1&type=episode HTTP/1.1");
                    (
                        "200 OK",
                        json!({
                            "data": [{
                                "attributes": {
                                    "language": "en",
                                    "release": "Show.S01E01.1080p.WEB-DL-NTb",
                                    "moviehash_match": true,
                                    "download_count": 500,
                                    "files": [{ "file_id": 77, "file_name": "Show.S01E01.srt" }]
                                }
                            },
                            {
                                "attributes": {
                                    "language": "en",
                                    "release": "NTb",
                                    "files": [{ "file_id": 81 }],
                                    "feature_details": { "imdb_id": 959621, "parent_imdb_id": 903747 }
                                }
                            },
                            { "attributes": { "files": [{ "file_id": 78 }] } },
                            { "attributes": { "language": "und", "files": [{ "file_id": 79 }] } },
                            { "attributes": { "language": "fr", "files": [{ "file_id": 80 }] } }]
                        })
                        .to_string(),
                    )
                } else if first.starts_with("POST /download") {
                    (
                        "406 Not Acceptable",
                        json!({ "message": "daily limit reached", "reset_time_utc": (Utc::now() + ChronoDuration::hours(1)).to_rfc3339() }).to_string(),
                    )
                } else {
                    ("404 Not Found", "{}".to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("os_provider.db")).unwrap();
        let prov = OpenSubtitlesV1Provider::new(db.clone(), HttpClientPool::new().unwrap())
            .with_credentials(Some("key".into()), Some("user".into()), Some("pass".into()))
            .with_base_url(format!("http://{addr}"), true);

        let q = SubtitleSearchQuery {
            media_file_id: "mf-1".into(),
            catalog_item_id: "ci-1".into(),
            media_kind: MediaKind::Tv,
            title: "Show".into(),
            year: None,
            season: Some(1),
            episode: Some(1),
            imdb_id: Some("tt0903747".into()),
            tmdb_id: None,
            tvdb_id: None,
            language: "en".into(),
            forced: false,
            hi_policy: HearingImpairedPolicy::Exclude,
            moviehash: Some("0000000000000001".into()),
            moviebytesize: Some(100_000),
            video_path: None,
            release_name: None,
            release_group: None,
            edition: None,
            quality_label: None,
        };
        let mut movie = q.clone();
        movie.media_kind = MediaKind::Movie;
        movie.hi_policy = HearingImpairedPolicy::Include;
        movie.moviehash = None;
        movie.moviebytesize = None;
        movie.imdb_id = Some("tt0133093".into());
        movie.tmdb_id = Some(603);
        assert_eq!(
            opensubtitles::search_url(DEFAULT_OPENSUBTITLES_BASE, &movie)
                .unwrap()
                .query(),
            Some("foreign_parts_only=exclude&imdb_id=133093&languages=en&tmdb_id=603&type=movie")
        );
        movie.tmdb_id = None;
        movie.imdb_id = None;
        movie.title = " Test Show ".into();
        assert_eq!(
            opensubtitles::search_url(DEFAULT_OPENSUBTITLES_BASE, &movie)
                .unwrap()
                .query(),
            Some("foreign_parts_only=exclude&languages=en&query=test+show&type=movie")
        );
        let start = std::time::Instant::now();
        let res = prov.search(&q).await.unwrap();
        assert_eq!(res.candidates.len(), 2);
        assert!(!res.candidates[0].imdb_match);
        assert!(res.candidates[1].imdb_match, "matched by the show's ID");
        assert!(res.candidates[0].moviehash_match);

        let dl_err = prov
            .download(&res.candidates[0], Some(1), Some(1))
            .await
            .unwrap_err();
        assert!(matches!(dl_err, ProviderError::RateLimited { .. }));
        let st = get_subtitle_provider_state(&db, "opensubtitles")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st.daily_remaining, Some(0));
        let until = st.backoff_until.unwrap();
        assert!(until > Utc::now() + ChronoDuration::minutes(59));
        assert!(start.elapsed() >= Duration::from_millis(980));
        srv.await.unwrap();
        record_subtitle_provider_success(&db, "opensubtitles")
            .await
            .unwrap();
        let retry = OpenSubtitlesV1Provider::new(db.clone(), HttpClientPool::new().unwrap())
            .with_credentials(Some("key".into()), None, None)
            .with_base_url(format!("http://{addr}"), true);
        // No listener remains. Another provider instance must refuse the POST locally.
        assert!(
            matches!(retry.download(&res.candidates[0], Some(1), Some(1)).await,
            Err(ProviderError::RateLimited { daily_reset_at: Some(t), .. }) if t == until)
        );
    }

    #[tokio::test]
    async fn opensubtitles_last_download_finishes_before_cooldown_and_login_429_stops_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let raw_subtitle = "1\n00:00:01,000 --> 00:00:03,000\nHello, world!\n";
            let last = json!({"remaining":0,"link":"/file","reset_time_utc":"bad"}).to_string();
            for (path, status, body) in [
                ("POST /login ", "429 Too Many Requests", "{}"),
                ("POST /download ", "200 OK", last.as_str()),
                ("GET /file ", "200 OK", raw_subtitle),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                assert!(request.starts_with(&path.to_lowercase()));
                assert_eq!(request.contains("api-key:"), path != "GET /file ");
                let response = format!("HTTP/1.1 {status}\r\nRetry-After: 120\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let candidate = SubtitleCandidate {
            provider: "opensubtitles".into(),
            provider_sub_id: "77".into(),
            language: "en".into(),
            format: "srt".into(),
            forced: false,
            hearing_impaired: false,
            release_name: "Example".into(),
            uploader: None,
            download_count: 1,
            moviehash_match: true,
            imdb_match: false,
            tmdb_match: false,
            season: None,
            episode: None,
            year: None,
            download_ref: "77".into(),
            metadata_json: Value::Null,
        };
        let base = format!("http://{addr}");
        let login_db = Database::open_in_memory().unwrap();
        let login = OpenSubtitlesV1Provider::new(login_db.clone(), HttpClientPool::new().unwrap())
            .with_base_url(&base, true)
            .with_credentials(Some("key".into()), Some("user".into()), Some("pass".into()));
        assert!(matches!(login.download(&candidate,None,None).await,
            Err(ProviderError::RateLimited { retry_after: Some(d),.. }) if d.as_secs() >= 118 && d.as_secs() <= 120));
        let limited = get_subtitle_provider_state(&login_db, "opensubtitles")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(limited.daily_remaining, None);
        let db = Database::open_in_memory().unwrap();
        let key_only = OpenSubtitlesV1Provider::new(db.clone(), HttpClientPool::new().unwrap())
            .with_base_url(&base, true)
            .with_credentials(Some("key".into()), None, None);
        let file = key_only.download(&candidate, None, None).await.unwrap();
        assert!(file.content.contains("Hello, world!"));
        server.await.unwrap();
        assert!(matches!(
            key_only.download(&candidate, None, None).await,
            Err(ProviderError::RateLimited { .. })
        ));
        let saved = get_subtitle_provider_state(&db, "opensubtitles")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.daily_remaining, Some(0));
        assert!(saved.daily_reset_at.unwrap() > Utc::now());
    }

    #[tokio::test]
    async fn subdl_and_podnapisi_mock_search_and_zip_download() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut zip_buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut zip_buf);
            zw.start_file("Movie.2025.en.srt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"1\n00:00:01,000 --> 00:00:02,000\nZip Hello\n")
                .unwrap();
            zw.finish().unwrap();
        }
        let zip_bytes = zip_buf.into_inner();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let zb = zip_bytes.clone();
        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first = req.lines().next().unwrap_or("");
                if first.starts_with("GET /api/subtitles") {
                    let body = json!({
                        "subtitles": [{
                            "sd_id": 55,
                            "release_name": "Movie.2025.1080p.WEB-DL-GRP",
                            "lang": "EN",
                            "hi": false,
                            "url": "/dl/55.zip"
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if first.starts_with("GET /subtitles/search/old") {
                    let xml = "<results><subtitle><pid>p99</pid><title>Movie</title><release>Movie.2025.1080p-GRP</release><language>en</language><flags></flags><downloads>120</downloads></subtitle></results>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        xml.len(),
                        xml
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        zb.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&zb).await;
                }
                let _ = sock.shutdown().await;
            }
        });

        let pool = HttpClientPool::new().unwrap();
        let subdl = SubdlProvider::new(pool.clone())
            .with_api_key(Some("subdl-k".into()))
            .with_base_urls(format!("http://{addr}/api"), format!("http://{addr}"), true);
        let pod = PodnapisiProvider::new(pool).with_base_url(format!("http://{addr}"), true);

        let q = SubtitleSearchQuery {
            media_file_id: "mf-z".into(),
            catalog_item_id: "ci-z".into(),
            media_kind: MediaKind::Movie,
            title: "Movie".into(),
            year: Some(2025),
            season: None,
            episode: None,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            language: "en".into(),
            forced: false,
            hi_policy: HearingImpairedPolicy::Exclude,
            moviehash: None,
            moviebytesize: None,
            video_path: None,
            release_name: None,
            release_group: None,
            edition: None,
            quality_label: None,
        };

        let s_out = subdl.search(&q).await.unwrap();
        assert_eq!(s_out.candidates.len(), 1);
        let s_dl = subdl
            .download(&s_out.candidates[0], None, None)
            .await
            .unwrap();
        assert!(s_dl.content.contains("Zip Hello"));

        let p_out = pod.search(&q).await.unwrap();
        assert_eq!(p_out.candidates.len(), 1);
        let p_dl = pod
            .download(&p_out.candidates[0], None, None)
            .await
            .unwrap();
        assert!(p_dl.content.contains("Zip Hello"));

        srv.abort();
    }

    #[tokio::test]
    async fn gestdown_provider_searches_caches_show_uuid_and_downloads_srt() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let (ct, body) = if req.contains("/shows/external/tvdb/371980") {
                    (
                        "application/json",
                        r#"{"shows":[{"id":"show-uuid-1","name":"Severance"}]}"#.to_string(),
                    )
                } else if req.contains("/subtitles/get/show-uuid-1/2/1/eng") {
                    (
                        "application/json",
                        r#"{"matchingSubtitles":[{"subtitleId":"sub-99","language":"en","version":"NTb","hearingImpaired":false,"downloadUri":"/subtitles/download/sub-99","downloadCount":42}]}"#.to_string(),
                    )
                } else if req.contains("/subtitles/download/sub-99") {
                    (
                        "text/plain",
                        "1\n00:00:01,000 --> 00:00:03,000\nGestdown Hello\n".to_string(),
                    )
                } else {
                    ("application/json", "{}".to_string())
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let pool = HttpClientPool::new().unwrap();
        let gest = GestdownProvider::new(pool).with_base_url(format!("http://{addr}"), true);
        let q = SubtitleSearchQuery {
            media_file_id: "mf-g".into(),
            catalog_item_id: "ci-g".into(),
            media_kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            season: Some(2),
            episode: Some(1),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: Some(371980),
            language: "en".into(),
            forced: false,
            hi_policy: HearingImpairedPolicy::Exclude,
            moviehash: None,
            moviebytesize: None,
            video_path: None,
            release_name: None,
            release_group: None,
            edition: None,
            quality_label: None,
        };

        let out = gest.search(&q).await.unwrap();
        assert_eq!(out.candidates.len(), 1);
        assert_eq!(out.candidates[0].provider, "gestdown");
        assert_eq!(out.candidates[0].provider_sub_id, "sub-99");
        // The version names only the release group, so the show must count as matched by ID.
        let score = score_candidate(&q, &out.candidates[0], None);
        assert!(score.score_pct >= 70, "{score:?}");
        let dl = gest
            .download(&out.candidates[0], Some(2), Some(1))
            .await
            .unwrap();
        assert!(dl.content.contains("Gestdown Hello"));

        srv.abort();
    }

    #[tokio::test]
    async fn unconfigured_providers_are_excluded_without_errors_and_network_errors_back_off() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("provider_backoff.db")).unwrap();
        let pool = HttpClientPool::new().unwrap();

        let pod_hits = Arc::new(AtomicUsize::new(0));
        let fail_mode = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits_srv = Arc::clone(&pod_hits);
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
                    let xml = "<results><subtitle><pid>p1</pid><title>Show</title><release>Show.2025.1080p</release><language>en</language><flags></flags><downloads>10</downloads></subtitle></results>";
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

        let os = OpenSubtitlesV1Provider::new(db.clone(), pool.clone());
        let subdl = SubdlProvider::new(pool.clone()).with_api_key(Some("   ".into()));
        let pod = PodnapisiProvider::new(pool).with_base_url(format!("http://{addr}"), true);
        assert!(!os.is_configured());
        assert!(!subdl.is_configured());
        assert!(pod.is_configured());

        let providers: Vec<Arc<dyn SubtitleProvider>> =
            vec![Arc::new(os), Arc::new(subdl), Arc::new(pod)];

        let q = SubtitleSearchQuery {
            media_file_id: "mf-b".into(),
            catalog_item_id: "ci-b".into(),
            media_kind: MediaKind::Movie,
            title: "Show".into(),
            year: Some(2025),
            season: None,
            episode: None,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            language: "en".into(),
            forced: false,
            hi_policy: HearingImpairedPolicy::Exclude,
            moviehash: None,
            moviebytesize: None,
            video_path: None,
            release_name: None,
            release_group: None,
            edition: None,
            quality_label: None,
        };

        // 1. First search: opensubtitles/subdl excluded silently; only podnapisi runs and fails -> 60s backoff.
        let s1 = search_providers_parallel_with_status(&db, &providers, &q, None).await;
        assert_eq!(s1.searched_count, 1);
        assert_eq!(s1.diagnostics.len(), 1);
        assert_eq!(s1.diagnostics[0].0, "podnapisi");
        assert!(s1.deferred_backoff_until.is_some());
        assert_eq!(pod_hits.load(Ordering::SeqCst), 1);
        assert!(get_subtitle_provider_state(&db, "opensubtitles")
            .await
            .unwrap()
            .is_none());
        assert!(get_subtitle_provider_state(&db, "subdl")
            .await
            .unwrap()
            .is_none());
        let st1 = get_subtitle_provider_state(&db, "podnapisi")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st1.consecutive_fails, 1);
        assert!(st1.backoff_until.is_some());

        // 2. Subsequent search while in cooldown makes 0 HTTP requests and reports deferred cooldown.
        let s2 = search_providers_parallel_with_status(&db, &providers, &q, None).await;
        assert_eq!(s2.searched_count, 0);
        assert!(s2.diagnostics.is_empty());
        assert!(s2.deferred_backoff_until.is_some());
        assert_eq!(pod_hits.load(Ordering::SeqCst), 1);

        // 3. Expire cooldown -> second failure doubles backoff to 120s.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE subtitle_provider_state SET backoff_until = '2020-01-01T00:00:00Z' WHERE provider = 'podnapisi'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let s3 = search_providers_parallel_with_status(&db, &providers, &q, None).await;
        assert_eq!(s3.searched_count, 1);
        assert_eq!(s3.diagnostics.len(), 1);
        let st2 = get_subtitle_provider_state(&db, "podnapisi")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st2.consecutive_fails, 2);
        let delta_secs = st2
            .backoff_until
            .unwrap()
            .signed_duration_since(Utc::now())
            .num_seconds();
        assert!((100..=125).contains(&delta_secs));

        // 4. Provider recovers -> resets consecutive_fails and clears backoff_until.
        fail_mode.store(false, Ordering::SeqCst);
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE subtitle_provider_state SET backoff_until = '2020-01-01T00:00:00Z' WHERE provider = 'podnapisi'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let s4 = search_providers_parallel_with_status(&db, &providers, &q, None).await;
        assert_eq!(s4.searched_count, 1);
        assert!(s4.diagnostics.is_empty());
        assert_eq!(s4.candidates.len(), 1);
        let st3 = get_subtitle_provider_state(&db, "podnapisi")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st3.consecutive_fails, 0);
        assert!(st3.backoff_until.is_none());
        assert!(st3.last_error.is_none());

        srv.abort();
    }

    #[test]
    fn cached_jwt_debug_redacts_secrets_and_opensubtitles_base_url_is_pinned() {
        let jwt = CachedJwt {
            api_key: SecretString::new("os-api-key-sentinel-999"),
            token: SecretString::new("os-jwt-token-sentinel-888"),
            base_url: Some("https://vip-api.opensubtitles.com/api/v1".into()),
            expires_at: Utc::now() + ChronoDuration::hours(1),
        };
        let dbg = format!("{jwt:?}");
        assert!(!dbg.contains("os-api-key-sentinel-999"));
        assert!(!dbg.contains("os-jwt-token-sentinel-888"));
        assert!(dbg.contains("[REDACTED]"));

        assert_eq!(
            validate_opensubtitles_login_base_url(
                "vip-api.opensubtitles.com",
                DEFAULT_OPENSUBTITLES_BASE,
                false,
            )
            .unwrap(),
            "https://vip-api.opensubtitles.com/api/v1"
        );
        assert_eq!(
            validate_opensubtitles_login_base_url(
                "https://opensubtitles.com/api/v1",
                DEFAULT_OPENSUBTITLES_BASE,
                false,
            )
            .unwrap(),
            "https://opensubtitles.com/api/v1"
        );
        for bad in [
            "https://evil.example/api/v1",
            "https://opensubtitles.com.evil.example/api/v1",
            "http://api.opensubtitles.com/api/v1",
            "https://user:pass@api.opensubtitles.com/api/v1",
            "http://127.0.0.1:8080/api/v1",
            "ftp://api.opensubtitles.com/api/v1",
        ] {
            assert!(
                validate_opensubtitles_login_base_url(bad, DEFAULT_OPENSUBTITLES_BASE, false)
                    .is_err(),
                "expected rejection for '{bad}'"
            );
        }
        // Even with allow_private=true (local mock tests), cross-origin base_url is rejected.
        assert!(validate_opensubtitles_login_base_url(
            "https://evil.example/api/v1",
            "http://127.0.0.1:12345",
            true,
        )
        .is_err());
    }

    #[tokio::test]
    async fn read_response_capped_aborts_chunked_overflow_and_providers_refuse_redirects() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Chunked response with NO Content-Length exceeding cap must be rejected while streaming.
        let chunk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let chunk_addr = chunk_listener.local_addr().unwrap();
        let chunk_srv = tokio::spawn(async move {
            if let Ok((mut s, _)) = chunk_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let piece = vec![b'A'; 1024];
                for _ in 0..8 {
                    let hdr = format!("{:x}\r\n", piece.len());
                    if s.write_all(hdr.as_bytes()).await.is_err() {
                        break;
                    }
                    if s.write_all(&piece).await.is_err() {
                        break;
                    }
                    if s.write_all(b"\r\n").await.is_err() {
                        break;
                    }
                }
                let _ = s.write_all(b"0\r\n\r\n").await;
            }
        });

        let pool = HttpClientPool::shared().clone();
        let resp = provider_http_client(&pool, true)
            .get(format!("http://{chunk_addr}/stream"))
            .send()
            .await
            .unwrap();
        let cap_err = read_response_capped(resp, 2048)
            .await
            .expect_err("chunked overflow must error");
        assert!(matches!(cap_err, ProviderError::InvalidPayload(_)));
        chunk_srv.abort();

        // Redirect from mock Podnapisi download endpoint must NOT be followed to trap server.
        let trap_hit = Arc::new(AtomicBool::new(false));
        let trap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trap_addr = trap_listener.local_addr().unwrap();
        let trap_flag = Arc::clone(&trap_hit);
        let trap_srv = tokio::spawn(async move {
            if let Ok((mut s, _)) = trap_listener.accept().await {
                trap_flag.store(true, Ordering::SeqCst);
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            }
        });
        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let redir_srv = tokio::spawn(async move {
            if let Ok((mut s, _)) = redir_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{trap_addr}/internal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let pod = PodnapisiProvider::new(pool).with_base_url(format!("http://{redir_addr}"), true);
        let cand = SubtitleCandidate {
            provider: "podnapisi".into(),
            provider_sub_id: "p1".into(),
            language: "en".into(),
            format: "srt".into(),
            forced: false,
            hearing_impaired: false,
            release_name: "Demo".into(),
            uploader: None,
            download_count: 1,
            moviehash_match: false,
            imdb_match: false,
            tmdb_match: false,
            season: None,
            episode: None,
            year: None,
            download_ref: "/en/subtitles/p1/download".into(),
            metadata_json: json!({}),
        };
        let dl_err = pod.download(&cand, None, None).await;
        assert!(dl_err.is_err(), "redirect must not succeed as 200");
        assert!(
            !trap_hit.load(Ordering::SeqCst),
            "provider followed HTTP redirect into trap server"
        );
        redir_srv.abort();
        trap_srv.abort();
    }

    #[tokio::test]
    async fn embedded_track_extractor_caps_stdout_without_buffering_unbounded() {
        let dir = tempfile::tempdir().unwrap();
        let dummy_video = dir.path().join("demo.mkv");
        std::fs::write(&dummy_video, b"x").unwrap();
        // On macOS, spawning a freshly-written executable script in tempdir can stall
        // behind `syspolicyd` verification; BSD `/usr/bin/yes` is OS-signed and streams
        // `-v\n` continuously past `MAX_SUBTITLE_BYTES` in milliseconds.
        let fake_bin = if cfg!(target_os = "macos") && Path::new("/usr/bin/yes").exists() {
            "/usr/bin/yes".to_string()
        } else {
            let script = dir.path().join("fake-ffmpeg.sh");
            // Emit > MAX_SUBTITLE_BYTES (4 MiB) to stdout using dd from /dev/zero.
            std::fs::write(
                &script,
                "#!/bin/sh\nexec dd if=/dev/zero bs=65536 count=80 2>/dev/null\n",
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            script.to_string_lossy().to_string()
        };
        let db = Database::open_in_memory().unwrap();
        let budget = monarr_kernel::ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        let extractor = EmbeddedTrackExtractor::new(db, admission, fake_bin);
        let err = extractor
            .extract_track_to_srt(&dummy_video, 0, "en")
            .await
            .expect_err("oversized ffmpeg stdout must be rejected");
        assert!(
            matches!(err, MonarrError::Policy(_)),
            "expected Policy cap error, got {err:?}"
        );
    }

    #[tokio::test]
    async fn list_subtitle_history_filters_restricted_catalog_and_file_links_before_pagination() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("sub_hist_visibility.db")).unwrap();
        let now = Utc::now();

        db.with_conn({
            let now_s = fmt_utc(now);
            move |conn| {
                for (id, kind, title, root) in [
                    ("ci-pub", "movie", "Public Movie", "/movies"),
                    ("ci-adult", "adult", "Adult Item", "/adult"),
                    ("ci-xxx", " XXX ", "XXX Item", "/xxx"),
                ] {
                    conn.execute(
                        "INSERT INTO catalog_items (id, kind, title, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                         VALUES (?1, ?2, ?3, 1, 'default', ?4, 'available', '{}', ?5, ?5)",
                        params![id, kind, title, root, now_s],
                    )
                    .unwrap();
                }
                for (id, cid, path, ino) in [
                    ("mf-pub", "ci-pub", "/movies/Public.mkv", 1_i64),
                    ("mf-adult", "ci-adult", "/adult/Adult.mkv", 2_i64),
                    ("mf-xxx", "ci-xxx", "/xxx/Xxx.mkv", 3_i64),
                ] {
                    conn.execute(
                        "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, imported_at)
                         VALUES (?1, ?2, ?3, 1000, 1, ?4, '1080p', 100, ?5)",
                        params![id, cid, path, ino, now_s],
                    )
                    .unwrap();
                }
                Ok(())
            }
        })
        .await
        .unwrap();

        let mk_row = |id: &str,
                      cid: Option<&str>,
                      mfid: Option<&str>,
                      offset_secs: i64,
                      secret: Option<&str>| SubtitleHistoryRow {
            id: id.into(),
            catalog_item_id: cid.map(str::to_string),
            media_file_id: mfid.map(str::to_string),
            action: "downloaded".into(),
            language: "en".into(),
            forced: false,
            hearing_impaired: false,
            provider: Some("opensubtitles".into()),
            provider_sub_id: Some(format!("sub-{id}")),
            score: Some(90),
            sync_engine: Some("none".into()),
            detail_json: match secret {
                Some(s) => json!({ "secret": s }),
                None => json!({ "note": id }),
            },
            created_at: now - ChronoDuration::seconds(offset_secs),
        };

        for row in [
            mk_row("h-pub-direct", Some("ci-pub"), Some("mf-pub"), 1, None),
            mk_row(
                "h-adult-direct",
                Some("ci-adult"),
                None,
                2,
                Some("leak-adult-direct"),
            ),
            mk_row("h-pub-file-only", None, Some("mf-pub"), 3, None),
            mk_row(
                "h-adult-file-only",
                None,
                Some("mf-adult"),
                4,
                Some("leak-adult-file"),
            ),
            mk_row(
                "h-xxx-file-only",
                None,
                Some("mf-xxx"),
                5,
                Some("leak-xxx-file"),
            ),
            mk_row(
                "h-conflict",
                Some("ci-pub"),
                Some("mf-adult"),
                6,
                Some("leak-conflict"),
            ),
            mk_row("h-orphan", None, None, 7, None),
        ] {
            record_subtitle_history(&db, &row).await.unwrap();
        }

        let all_visible = list_subtitle_history(&db, None, 50, 0).await.unwrap();
        let all_ids: Vec<&str> = all_visible.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(all_ids, vec!["h-pub-direct", "h-pub-file-only", "h-orphan"]);
        for row in &all_visible {
            assert!(!row.detail_json.to_string().contains("leak-"));
        }

        let page1 = list_subtitle_history(&db, None, 2, 0).await.unwrap();
        let page2 = list_subtitle_history(&db, None, 2, 2).await.unwrap();
        assert_eq!(
            page1.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["h-pub-direct", "h-pub-file-only"]
        );
        assert_eq!(
            page2.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["h-orphan"]
        );

        let pub_direct = list_subtitle_history(&db, Some("ci-pub"), 50, 0)
            .await
            .unwrap();
        assert_eq!(
            pub_direct.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["h-pub-direct"]
        );

        let hidden_direct = list_subtitle_history(&db, Some("ci-adult"), 50, 0)
            .await
            .unwrap();
        let unknown_direct = list_subtitle_history(&db, Some("ci-unknown"), 50, 0)
            .await
            .unwrap();
        assert!(hidden_direct.is_empty());
        assert_eq!(hidden_direct.len(), unknown_direct.len());
    }

    async fn seed_track_sync_fixture(
        db: &Database,
        catalog_item_id: &str,
        kind: &str,
        media_file_id: &str,
        track_id: &str,
        track_path: &str,
        ts: DateTime<Utc>,
    ) -> SubtitleTrackRow {
        let ts_s = fmt_utc(ts);
        let cid = catalog_item_id.to_string();
        let kind_s = kind.to_string();
        let mfid = media_file_id.to_string();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES (?1, ?2, 'Test Movie', 1, 'default', '/movies', 'available', '{}', ?3, ?3)",
                params![cid, kind_s, ts_s],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, imported_at)
                 VALUES (?1, ?2, '/movies/Test.mkv', 1000, 1, 42, '1080p', 100, ?3)",
                params![mfid, cid, ts_s],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        let track = SubtitleTrackRow {
            id: track_id.to_string(),
            media_file_id: media_file_id.to_string(),
            catalog_item_id: catalog_item_id.to_string(),
            path: track_path.to_string(),
            language: "en".to_string(),
            format: "srt".to_string(),
            forced: false,
            hearing_impaired: false,
            provider: Some("opensubtitles".to_string()),
            provider_sub_id: Some("sub-1".to_string()),
            release_name: Some("Test.2025".to_string()),
            score: Some(90),
            hash_matched: false,
            synced: false,
            sync_engine: "none".to_string(),
            sync_offset_ms: None,
            sync_error: None,
            size_bytes: 128,
            sha256: Some("abc".to_string()),
            created_at: ts,
            updated_at: ts,
        };
        upsert_subtitle_track(db, &track).await.unwrap();
        track
    }

    #[tokio::test]
    async fn subtitle_track_sync_records_state_history_and_receipt_updated_at_on_success() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("track_sync_ok.db")).unwrap();
        let old_ts = Utc::now() - ChronoDuration::hours(1);
        let old_ts_s = fmt_utc(old_ts);
        let track = seed_track_sync_fixture(
            &db,
            "ci-sync-ok",
            "movie",
            "mf-sync-ok",
            "tr-sync-ok",
            "/movies/Test.en.srt",
            old_ts,
        )
        .await;

        let receipt_key = format!("publication.subtitle.v1.{}", track.path);
        db.set_kv(
            &receipt_key,
            &json!({
                "job_id": "job-1",
                "owner": "worker-1",
                "media_file_id": track.media_file_id,
                "catalog_item_id": track.catalog_item_id,
                "video_path": "/movies/Test.mkv",
                "video_revision": "rev-1",
                "dest_path": track.path,
                "track_id": track.id,
                "state": "committed",
                "old_existed": true,
                "old_revision": "rev-old",
                "old_sha256": "sha-old",
                "backup_path": null,
                "backup_revision": null,
                "staged_path": "/movies/.tmp.srt",
                "staged_revision": "rev-staged",
                "staged_sha256": "sha-staged",
                "hold_reason": null,
                "updated_at": old_ts_s,
            }),
        )
        .await
        .unwrap();

        let outcome = crate::SyncOutcome {
            synced: true,
            sync_engine: "rust_ref".to_string(),
            sync_offset_ms: Some(125),
            confidence: Some(0.95),
            error: None,
        };
        let hist = SubtitleHistoryRow {
            id: "sh-sync-ok-1".to_string(),
            catalog_item_id: Some(track.catalog_item_id.clone()),
            media_file_id: Some(track.media_file_id.clone()),
            action: "synced".to_string(),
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
            created_at: Utc::now(),
        };

        record_track_sync_result(&db, &track, &outcome, &hist)
            .await
            .unwrap();

        let updated = get_subtitle_track(&db, &track.id).await.unwrap().unwrap();
        assert!(updated.synced);
        assert_eq!(updated.sync_engine, "rust_ref");
        assert_eq!(updated.sync_offset_ms, Some(125));
        assert_eq!(updated.sync_error, None);
        assert!(updated.updated_at > old_ts);

        let history = list_subtitle_history(&db, Some(&track.catalog_item_id), 10, 0)
            .await
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, hist.id);
        assert_eq!(history[0].action, "synced");
        assert_eq!(history[0].sync_engine.as_deref(), Some("rust_ref"));
        assert_eq!(history[0].detail_json, hist.detail_json);

        let receipt = db.get_kv(&receipt_key).await.unwrap().unwrap();
        assert_eq!(
            receipt["updated_at"].as_str(),
            Some(fmt_utc(updated.updated_at).as_str())
        );
    }

    #[tokio::test]
    async fn subtitle_track_sync_rolls_back_when_history_insert_fails() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("track_sync_fail_hist.db")).unwrap();
        let old_ts = Utc::now() - ChronoDuration::hours(1);
        let old_ts_s = fmt_utc(old_ts);
        let track = seed_track_sync_fixture(
            &db,
            "ci-sync-fail",
            "movie",
            "mf-sync-fail",
            "tr-sync-fail",
            "/movies/Fail.en.srt",
            old_ts,
        )
        .await;

        let receipt_key = format!("publication.subtitle.v1.{}", track.path);
        db.set_kv(
            &receipt_key,
            &json!({
                "track_id": track.id,
                "media_file_id": track.media_file_id,
                "catalog_item_id": track.catalog_item_id,
                "state": "committed",
                "updated_at": old_ts_s,
            }),
        )
        .await
        .unwrap();

        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_sub_hist BEFORE INSERT ON subtitle_history
                 BEGIN
                     SELECT RAISE(ABORT, 'injected history failure');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let outcome = crate::SyncOutcome {
            synced: true,
            sync_engine: "rust_ref".to_string(),
            sync_offset_ms: Some(250),
            confidence: Some(0.9),
            error: None,
        };
        let hist = SubtitleHistoryRow {
            id: "sh-sync-fail-1".to_string(),
            catalog_item_id: Some(track.catalog_item_id.clone()),
            media_file_id: Some(track.media_file_id.clone()),
            action: "synced".to_string(),
            language: track.language.clone(),
            forced: track.forced,
            hearing_impaired: track.hearing_impaired,
            provider: track.provider.clone(),
            provider_sub_id: track.provider_sub_id.clone(),
            score: track.score,
            sync_engine: Some(outcome.sync_engine.clone()),
            detail_json: json!({ "offset_ms": 250 }),
            created_at: Utc::now(),
        };

        let err = record_track_sync_result(&db, &track, &outcome, &hist)
            .await
            .expect_err("injected history failure must fail transaction");
        assert!(err.to_string().contains("injected history failure"));

        let unchanged = get_subtitle_track(&db, &track.id).await.unwrap().unwrap();
        assert!(!unchanged.synced);
        assert_eq!(unchanged.sync_engine, "none");
        assert_eq!(unchanged.sync_offset_ms, None);
        assert_eq!(fmt_utc(unchanged.updated_at), old_ts_s);

        let receipt = db.get_kv(&receipt_key).await.unwrap().unwrap();
        assert_eq!(receipt["updated_at"].as_str(), Some(old_ts_s.as_str()));

        let history = list_subtitle_history(&db, Some(&track.catalog_item_id), 10, 0)
            .await
            .unwrap();
        assert!(history.is_empty());
    }

    #[tokio::test]
    async fn subtitle_track_sync_rejects_stale_ownership_and_visibility() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("track_sync_stale.db")).unwrap();
        let old_ts = Utc::now() - ChronoDuration::hours(1);
        let track = seed_track_sync_fixture(
            &db,
            "ci-sync-stale",
            "movie",
            "mf-sync-stale",
            "tr-sync-stale",
            "/movies/Stale.en.srt",
            old_ts,
        )
        .await;

        let outcome = crate::SyncOutcome {
            synced: true,
            sync_engine: "rust_ref".to_string(),
            sync_offset_ms: Some(50),
            confidence: Some(0.9),
            error: None,
        };
        let make_hist = |id: &str, cid: &str, mfid: &str| SubtitleHistoryRow {
            id: id.to_string(),
            catalog_item_id: Some(cid.to_string()),
            media_file_id: Some(mfid.to_string()),
            action: "synced".to_string(),
            language: "en".to_string(),
            forced: false,
            hearing_impaired: false,
            provider: Some("opensubtitles".to_string()),
            provider_sub_id: Some("sub-1".to_string()),
            score: Some(90),
            sync_engine: Some("rust_ref".to_string()),
            detail_json: json!({}),
            created_at: Utc::now(),
        };

        // 1. History row ownership mismatch.
        let bad_hist = make_hist("sh-bad-owner", "ci-other", &track.media_file_id);
        assert!(record_track_sync_result(&db, &track, &outcome, &bad_hist)
            .await
            .is_err());

        // 2. Stale track path.
        let mut stale_path_track = track.clone();
        stale_path_track.path = "/movies/Other.en.srt".to_string();
        let hist_ok = make_hist(
            "sh-stale-path",
            &track.catalog_item_id,
            &track.media_file_id,
        );
        assert!(
            record_track_sync_result(&db, &stale_path_track, &outcome, &hist_ok)
                .await
                .is_err()
        );

        // 3. Superseded media_file.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE media_files SET superseded = 1 WHERE id = 'mf-sync-stale'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(record_track_sync_result(&db, &track, &outcome, &hist_ok)
            .await
            .is_err());

        // 4. Restricted catalog_item visibility.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE media_files SET superseded = 0 WHERE id = 'mf-sync-stale'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "UPDATE catalog_items SET kind = 'adult' WHERE id = 'ci-sync-stale'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(record_track_sync_result(&db, &track, &outcome, &hist_ok)
            .await
            .is_err());

        let unchanged = get_subtitle_track(&db, &track.id).await.unwrap().unwrap();
        assert!(!unchanged.synced);
        assert_eq!(unchanged.sync_engine, "none");
        let hist_count: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM subtitle_history", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(hist_count, 0);
    }

    #[tokio::test]
    async fn subtitle_track_sync_tx_updates_sha256_and_size_on_success_and_preserves_on_failure() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("track_sync_tx_hash.db")).unwrap();
        let old_ts = Utc::now() - ChronoDuration::hours(1);
        let track = seed_track_sync_fixture(
            &db,
            "ci-sync-tx-hash",
            "movie",
            "mf-sync-tx-hash",
            "tr-sync-tx-hash",
            "/movies/TxHash.en.srt",
            old_ts,
        )
        .await;
        let new_sha = "a".repeat(64);

        let fail_outcome = crate::SyncOutcome {
            synced: false,
            sync_engine: "rust_ref".to_string(),
            sync_offset_ms: None,
            confidence: None,
            error: Some("alignment failed".to_string()),
        };
        let fail_hist = SubtitleHistoryRow {
            id: "sh-tx-fail-1".to_string(),
            catalog_item_id: Some(track.catalog_item_id.clone()),
            media_file_id: Some(track.media_file_id.clone()),
            action: "sync_failed".to_string(),
            language: track.language.clone(),
            forced: track.forced,
            hearing_impaired: track.hearing_impaired,
            provider: track.provider.clone(),
            provider_sub_id: track.provider_sub_id.clone(),
            score: track.score,
            sync_engine: Some(fail_outcome.sync_engine.clone()),
            detail_json: json!({ "error": fail_outcome.error }),
            created_at: Utc::now(),
        };

        db.with_conn({
            let t = track.clone();
            let o = fail_outcome.clone();
            let h = fail_hist.clone();
            let sha = new_sha.clone();
            move |conn| {
                let tx = conn
                    .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                record_track_sync_result_tx(&tx, &t, &o, &h, Some((&sha, 999)))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let after_fail = get_subtitle_track(&db, &track.id).await.unwrap().unwrap();
        assert!(!after_fail.synced);
        assert_eq!(after_fail.sync_error.as_deref(), Some("alignment failed"));
        assert_eq!(after_fail.sha256, track.sha256);
        assert_eq!(after_fail.size_bytes, track.size_bytes);

        let ok_outcome = crate::SyncOutcome {
            synced: true,
            sync_engine: "rust_ref".to_string(),
            sync_offset_ms: Some(150),
            confidence: Some(0.95),
            error: None,
        };
        let ok_hist = SubtitleHistoryRow {
            id: "sh-tx-ok-1".to_string(),
            catalog_item_id: Some(after_fail.catalog_item_id.clone()),
            media_file_id: Some(after_fail.media_file_id.clone()),
            action: "synced".to_string(),
            language: after_fail.language.clone(),
            forced: after_fail.forced,
            hearing_impaired: after_fail.hearing_impaired,
            provider: after_fail.provider.clone(),
            provider_sub_id: after_fail.provider_sub_id.clone(),
            score: after_fail.score,
            sync_engine: Some(ok_outcome.sync_engine.clone()),
            detail_json: json!({ "offset_ms": 150 }),
            created_at: Utc::now(),
        };

        // Pass `after_fail` whose `updated_at` matches the current row in DB.
        db.with_conn({
            let t = after_fail.clone();
            let o = ok_outcome.clone();
            let h = ok_hist.clone();
            let sha = new_sha.clone();
            move |conn| {
                let tx = conn
                    .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                record_track_sync_result_tx(&tx, &t, &o, &h, Some((&sha, 512)))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let after_ok = get_subtitle_track(&db, &track.id).await.unwrap().unwrap();
        assert!(after_ok.synced);
        assert_eq!(after_ok.sync_error, None);
        assert_eq!(after_ok.sync_offset_ms, Some(150));
        assert_eq!(after_ok.sha256.as_deref(), Some(new_sha.as_str()));
        assert_eq!(after_ok.size_bytes, 512);

        let history = list_subtitle_history(&db, Some(&track.catalog_item_id), 10, 0)
            .await
            .unwrap();
        assert_eq!(history.len(), 2);
    }

    #[tokio::test]
    async fn subtitle_track_sync_tx_rejects_stale_updated_at_and_rolls_back() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("track_sync_tx_stale.db")).unwrap();
        let old_ts = Utc::now() - ChronoDuration::hours(2);
        let newer_ts = Utc::now() - ChronoDuration::hours(1);
        let newer_ts_s = fmt_utc(newer_ts);
        let track = seed_track_sync_fixture(
            &db,
            "ci-sync-tx-stale",
            "movie",
            "mf-sync-tx-stale",
            "tr-sync-tx-stale",
            "/movies/TxStale.en.srt",
            old_ts,
        )
        .await;
        let new_sha = "b".repeat(64);

        // Simulate concurrent/manual edit advancing `updated_at`.
        db.with_conn({
            let tid = track.id.clone();
            let ts_s = newer_ts_s.clone();
            move |conn| {
                conn.execute(
                    "UPDATE subtitle_tracks SET updated_at = ?2 WHERE id = ?1",
                    params![tid, ts_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let ok_outcome = crate::SyncOutcome {
            synced: true,
            sync_engine: "rust_ref".to_string(),
            sync_offset_ms: Some(75),
            confidence: Some(0.9),
            error: None,
        };
        let hist = SubtitleHistoryRow {
            id: "sh-tx-stale-1".to_string(),
            catalog_item_id: Some(track.catalog_item_id.clone()),
            media_file_id: Some(track.media_file_id.clone()),
            action: "synced".to_string(),
            language: track.language.clone(),
            forced: track.forced,
            hearing_impaired: track.hearing_impaired,
            provider: track.provider.clone(),
            provider_sub_id: track.provider_sub_id.clone(),
            score: track.score,
            sync_engine: Some("rust_ref".to_string()),
            detail_json: json!({}),
            created_at: Utc::now(),
        };

        let stale_err = db
            .with_conn({
                let t = track.clone();
                let o = ok_outcome.clone();
                let h = hist.clone();
                let sha = new_sha.clone();
                move |conn| {
                    let tx = conn
                        .transaction_with_behavior(
                            monarr_db::rusqlite::TransactionBehavior::Immediate,
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    record_track_sync_result_tx(&tx, &t, &o, &h, Some((&sha, 512)))?;
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                }
            })
            .await
            .expect_err("stale track.updated_at must be rejected");
        assert!(stale_err
            .to_string()
            .contains("no longer matches active visible media file"));

        let after_stale = get_subtitle_track(&db, &track.id).await.unwrap().unwrap();
        assert!(!after_stale.synced);
        assert_eq!(after_stale.sha256, track.sha256);
        assert_eq!(after_stale.size_bytes, track.size_bytes);
        assert_eq!(fmt_utc(after_stale.updated_at), newer_ts_s);

        // Also verify full rollback (including sha256/size_bytes) if history insert fails.
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_sub_hist_tx BEFORE INSERT ON subtitle_history
                 BEGIN
                     SELECT RAISE(ABORT, 'injected tx history failure');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let rollback_err = db
            .with_conn({
                let t = after_stale.clone();
                let o = ok_outcome.clone();
                let h = hist.clone();
                let sha = new_sha.clone();
                move |conn| {
                    let tx = conn
                        .transaction_with_behavior(
                            monarr_db::rusqlite::TransactionBehavior::Immediate,
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    record_track_sync_result_tx(&tx, &t, &o, &h, Some((&sha, 512)))?;
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                }
            })
            .await
            .expect_err("injected history failure must roll back tx");
        assert!(rollback_err
            .to_string()
            .contains("injected tx history failure"));

        let after_rb = get_subtitle_track(&db, &track.id).await.unwrap().unwrap();
        assert!(!after_rb.synced);
        assert_eq!(after_rb.sha256, track.sha256);
        assert_eq!(after_rb.size_bytes, track.size_bytes);
        assert_eq!(fmt_utc(after_rb.updated_at), newer_ts_s);
        assert!(
            list_subtitle_history(&db, Some(&track.catalog_item_id), 10, 0)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn provider_download_pins_origins_and_validates_segments() {
        let pool = HttpClientPool::new().unwrap();
        let subdl = SubdlProvider::new(pool.clone()).with_api_key(Some("k".into()));
        let gestdown = GestdownProvider::new(pool.clone());
        let podnapisi = PodnapisiProvider::new(pool);

        let make_cand = |provider: &str, download_ref: &str| SubtitleCandidate {
            provider: provider.to_string(),
            provider_sub_id: "1".to_string(),
            language: "en".to_string(),
            format: "srt".to_string(),
            forced: false,
            hearing_impaired: false,
            release_name: "Show.S01E01.1080p.WEB-DL-GRP".to_string(),
            uploader: None,
            download_count: 1,
            moviehash_match: false,
            imdb_match: false,
            tmdb_match: false,
            season: Some(1),
            episode: Some(1),
            year: None,
            download_ref: download_ref.to_string(),
            metadata_json: json!({}),
        };

        for bad in [
            "https://evil.example/a.srt",
            "@evil.example/a.srt",
            ".evil.example/a.srt",
            "//evil.example/a.srt",
            "../../admin#",
            "/sub/1.srt?x=1",
            "/sub/1.srt#frag",
        ] {
            assert!(matches!(
                subdl.download(&make_cand("subdl", bad), None, None).await,
                Err(ProviderError::InvalidPayload(_))
            ));
            assert!(matches!(
                gestdown
                    .download(&make_cand("gestdown", bad), None, None)
                    .await,
                Err(ProviderError::InvalidPayload(_))
            ));
            assert!(matches!(
                podnapisi
                    .download(&make_cand("podnapisi", bad), None, None)
                    .await,
                Err(ProviderError::InvalidPayload(_))
            ));
        }

        // validate_opensubtitles_login_base_url rejects ? and #
        assert!(validate_opensubtitles_login_base_url(
            "https://api.opensubtitles.com/api/v1?x=1",
            DEFAULT_OPENSUBTITLES_BASE,
            false
        )
        .is_err());
        assert!(validate_opensubtitles_login_base_url(
            "https://api.opensubtitles.com/api/v1#frag",
            DEFAULT_OPENSUBTITLES_BASE,
            false
        )
        .is_err());
    }

    #[test]
    fn xml_unescape_single_pass_zip_boundary_and_release_group_suffixes() {
        assert_eq!(xml_unescape("&amp;lt;tag&amp;gt;"), "&lt;tag&gt;");
        assert_eq!(xml_unescape("Tom &amp; Jerry &apos;99"), "Tom & Jerry '99");

        // Boundary-checked episode matching: s01e01 must NOT match s01e010.
        assert!(zip_entry_matches_episode("Show.S01E01.srt", 1, 1));
        assert!(!zip_entry_matches_episode("Show.S01E010.srt", 1, 1));
        assert!(zip_entry_matches_episode("Show.1x01.srt", 1, 1));
        assert!(!zip_entry_matches_episode("Show.1x010.srt", 1, 1));

        // Unmatched season pack must fail closed instead of returning first .srt.
        let mut pack_buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut pack_buf);
            zw.start_file("Show.S01E010.srt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"1\n00:00:01,000 --> 00:00:02,000\nEpisode 10\n")
                .unwrap();
            zw.finish().unwrap();
        }
        assert!(matches!(
            extract_subtitle_payload(pack_buf.get_ref(), Some("en"), Some(1), Some(1)),
            Err(ProviderError::InvalidPayload(_))
        ));

        // Binary VobSub header rejected.
        assert!(matches!(
            extract_subtitle_payload(
                &[0x00, 0x00, 0x01, 0xBA, 0x44, 0x00],
                Some("en"),
                None,
                None
            ),
            Err(ProviderError::InvalidPayload(_))
        ));

        // Format suffixes must not be misclassified as release groups.
        assert_eq!(
            extract_release_tokens("Movie.2024.1080p.WEB-DL").release_group,
            None
        );
        assert_eq!(
            extract_release_tokens("Movie.2024.1080p.Blu-Ray").release_group,
            None
        );
        assert_eq!(
            extract_release_tokens("Movie.2024.DTS-HD.SRT").release_group,
            None
        );
        assert_eq!(
            extract_release_tokens("Movie.2024.1080p.WEB-DL-NTb.srt").release_group,
            Some("ntb".to_string())
        );

        // P2-05: 65,000-entry EOCD bomb rejected prior to central-directory allocation.
        let mut bomb = Vec::with_capacity(64);
        bomb.extend_from_slice(b"PK\x03\x04");
        bomb.extend_from_slice(&[0u8; 26]);
        bomb.extend_from_slice(b"PK\x05\x06");
        bomb.extend_from_slice(&[0u8; 4]); // disk numbers
        bomb.extend_from_slice(&65_000u16.to_le_bytes());
        bomb.extend_from_slice(&65_000u16.to_le_bytes());
        bomb.extend_from_slice(&0u32.to_le_bytes());
        bomb.extend_from_slice(&30u32.to_le_bytes());
        bomb.extend_from_slice(&0u16.to_le_bytes());
        let bomb_err = extract_subtitle_payload(&bomb, Some("en"), None, None).unwrap_err();
        assert!(bomb_err.to_string().contains("entry cap"));

        // P2-05: Windows-packed backslash relative subdirectory works, while ..\ traversal fails closed.
        let mut win_buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut win_buf);
            zw.start_file("Subs\\movie.en.srt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"1\n00:00:01,000 --> 00:00:02,000\nWindows Archive\n")
                .unwrap();
            zw.finish().unwrap();
        }
        let (win_txt, win_fmt, _) =
            extract_subtitle_payload(win_buf.get_ref(), Some("en"), None, None).unwrap();
        assert_eq!(win_fmt, SidecarSubtitleFormat::Srt);
        assert!(win_txt.contains("Windows Archive"));

        let mut win_slip = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut win_slip);
            zw.start_file("..\\..\\evil.srt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"1\n00:00:01,000 --> 00:00:02,000\nevil\n")
                .unwrap();
            zw.finish().unwrap();
        }
        assert!(extract_subtitle_payload(win_slip.get_ref(), Some("en"), None, None).is_err());
    }
}
