use crate::Database;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use monarr_core::{MonarrError, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonTitleRow {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub normalized_title: String,
    pub year: Option<u16>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub tvmaze_id: Option<u64>,
    pub network: Option<String>,
    pub genre: Option<String>,
    pub overview: Option<String>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub popularity_users: u32,
    #[serde(default)]
    pub heat_score: u32,
    #[serde(default)]
    pub heat_signals: Value,
    #[serde(default)]
    pub show_type: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub rating: Option<f64>,
    #[serde(default)]
    pub series_status: Option<String>,
    #[serde(default)]
    pub is_streaming: bool,
    pub air_schedule: Option<String>,
    pub is_new_series: bool,
    pub first_seen_at: DateTime<Utc>,
    pub source_added_at: Option<DateTime<Utc>>,
    pub status: String,
    pub curation_state: String,
    pub catalog_item_id: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonEventRow {
    pub id: String,
    pub title_id: String,
    pub kind: String,
    pub milestone: String,
    pub premiere_kind: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub episode_title: Option<String>,
    pub release_time_utc: DateTime<Utc>,
    pub has_exact_time: bool,
    pub overview: Option<String>,
    #[serde(default)]
    pub episode_flags: Vec<String>,
    pub primary_source: String,
    pub source_count: u32,
    pub confidence: f64,
    pub pinned_observation_id: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonNextEventView {
    pub event_id: String,
    pub title_id: String,
    pub kind: String,
    pub title: String,
    pub year: Option<u16>,
    pub milestone: String,
    pub premiere_kind: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub episode_title: Option<String>,
    pub release_time_utc: DateTime<Utc>,
    pub has_exact_time: bool,
    pub network: Option<String>,
    pub genre: Option<String>,
    pub overview: Option<String>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub popularity_users: u32,
    #[serde(default)]
    pub heat_score: u32,
    #[serde(default)]
    pub heat_signals: Value,
    #[serde(default)]
    pub show_type: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub rating: Option<f64>,
    #[serde(default)]
    pub series_status: Option<String>,
    #[serde(default)]
    pub is_streaming: bool,
    #[serde(default)]
    pub is_new_series: bool,
    #[serde(default)]
    pub episode_flags: Vec<String>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub tvmaze_id: Option<u64>,
    pub primary_source: String,
    pub source_count: u32,
    pub confidence: f64,
    pub pinned_observation_id: Option<String>,
    pub in_library: bool,
    pub catalog_item_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonMilestoneChip {
    pub event_id: String,
    pub milestone: String,
    pub premiere_kind: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub episode_title: Option<String>,
    pub release_time_utc: DateTime<Utc>,
    pub has_exact_time: bool,
    pub primary_source: String,
    pub source_count: u32,
    pub confidence: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonCardView {
    pub title_id: String,
    pub kind: String,
    pub title: String,
    pub year: Option<u16>,
    pub genre: Option<String>,
    pub network: Option<String>,
    pub overview: Option<String>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub popularity_users: u32,
    #[serde(default)]
    pub heat_score: u32,
    #[serde(default)]
    pub heat_signals: Value,
    #[serde(default)]
    pub show_type: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub rating: Option<f64>,
    #[serde(default)]
    pub series_status: Option<String>,
    #[serde(default)]
    pub is_streaming: bool,
    pub air_schedule: Option<String>,
    pub is_new_series: bool,
    pub curation_state: String,
    pub first_seen_at: DateTime<Utc>,
    pub source_added_at: Option<DateTime<Utc>>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub tvmaze_id: Option<u64>,
    pub in_library: bool,
    pub catalog_item_id: Option<String>,
    pub premiere_kind: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub episode_title: Option<String>,
    pub release_time_utc: Option<DateTime<Utc>>,
    pub has_exact_time: bool,
    pub milestone: Option<String>,
    pub primary_source: Option<String>,
    pub source_count: u32,
    pub confidence: f64,
    pub milestones: Vec<HorizonMilestoneChip>,
}

#[derive(Debug, Clone, Default)]
pub struct HorizonRecentQuery {
    pub kind: Option<String>,
    pub premiere_kind: Option<String>,
    pub genre: Option<String>,
    pub network: Option<String>,
    pub in_library_only: bool,
    pub hide_in_library: bool,
    pub include_ignored: bool,
    pub q: Option<String>,
    pub sort: Option<String>, // "recent" | "popularity"
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Default)]
pub struct HorizonTmdbEnrichment {
    pub title_id: String,
    pub tmdb_id: Option<u64>,
    pub imdb_id: Option<String>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub overview: Option<String>,
    pub rating: Option<f64>,
    pub genre: Option<String>,
    pub year: Option<u16>,
    pub language: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HorizonPremieresQuery {
    pub year: i32,
    pub month: u32,
    pub kind: Option<String>,
    pub milestone: Option<String>,
    pub network: Option<String>,
    pub genre: Option<String>,
    pub language: Option<String>,
    pub hide_in_library: bool,
    pub sort: Option<String>, // "date" | "popularity"
    pub q: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonMonthlyPremieresView {
    pub month: String,
    pub month_label: String,
    pub prev_month: String,
    pub next_month: String,
    pub new_tv: Vec<HorizonCardView>,
    pub returning_tv: Vec<HorizonCardView>,
    pub movies: Vec<HorizonCardView>,
    pub available_networks: Vec<String>,
    pub available_genres: Vec<String>,
    #[serde(default)]
    pub available_languages: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonObservationRow {
    pub id: String,
    pub source: String,
    pub kind: String,
    pub raw_title: String,
    pub normalized_title: String,
    pub year: Option<u16>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub tvmaze_id: Option<u64>,
    pub milestone: String,
    pub premiere_kind: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub episode_title: Option<String>,
    pub observed_time_utc: Option<DateTime<Utc>>,
    pub has_exact_time: bool,
    pub network: Option<String>,
    pub genre: Option<String>,
    pub backdrop_url: Option<String>,
    pub popularity_users: u32,
    pub air_schedule: Option<String>,
    pub source_url: String,
    pub excerpt: Option<String>,
    pub content_hash: String,
    pub matched_title_id: Option<String>,
    pub matched_event_id: Option<String>,
    pub observed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonConflictRow {
    pub id: String,
    pub conflict_kind: String,
    pub status: String,
    pub title_id: Option<String>,
    pub event_id: Option<String>,
    pub summary: String,
    pub observation_ids: Vec<String>,
    pub candidate_title_ids: Vec<String>,
    pub resolution_json: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonSourceStateRow {
    pub source: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_item_count: u32,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonAuditRow {
    pub id: i64,
    pub conflict_id: Option<String>,
    pub actor: String,
    pub decision: String,
    pub outcome: String,
    pub confidence: Option<f64>,
    pub reasoning: Option<String>,
    pub detail_json: Value,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default)]
pub struct HorizonNextQuery {
    pub kind: Option<String>,
    pub milestone: Option<String>,
    pub in_library_only: bool,
    pub premieres_only: bool,
    pub from_utc: Option<DateTime<Utc>>,
    pub to_utc: Option<DateTime<Utc>>,
    pub q: Option<String>,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonStats {
    pub titles_total: u64,
    pub tv_titles: u64,
    pub movie_titles: u64,
    pub upcoming_events: u64,
    pub open_conflicts: u64,
    pub in_library_titles: u64,
}

fn parse_dt(raw: String) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn parse_opt_dt(raw: Option<String>) -> Option<DateTime<Utc>> {
    raw.and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|d| d.with_timezone(&Utc))
}

fn parse_json_obj(raw: Option<String>) -> Value {
    raw.and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}))
}

fn parse_json_str_vec(raw: Option<String>) -> Vec<String> {
    raw.and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default()
}

const TITLE_SELECT_COLS: &str = "id, kind, title, normalized_title, year, imdb_id, tmdb_id, tvdb_id, tvmaze_id, \
    network, genre, overview, poster_url, backdrop_url, popularity_users, \
    heat_score, heat_signals_json, show_type, language, rating, series_status, is_streaming, \
    air_schedule, is_new_series, first_seen_at, source_added_at, status, curation_state, catalog_item_id, updated_at";

struct RawHorizonTitle {
    id: String,
    kind: String,
    title: String,
    normalized_title: String,
    year: Option<i64>,
    imdb_id: Option<String>,
    tmdb_id: Option<i64>,
    tvdb_id: Option<i64>,
    tvmaze_id: Option<i64>,
    network: Option<String>,
    genre: Option<String>,
    overview: Option<String>,
    poster_url: Option<String>,
    backdrop_url: Option<String>,
    popularity_users: i64,
    heat_score: i64,
    heat_signals_json: Option<String>,
    show_type: Option<String>,
    language: Option<String>,
    rating: Option<f64>,
    series_status: Option<String>,
    is_streaming: i64,
    air_schedule: Option<String>,
    is_new_series: i64,
    first_seen_at: String,
    source_added_at: Option<String>,
    status: String,
    curation_state: String,
    catalog_item_id: Option<String>,
    updated_at: String,
}

fn map_raw_title_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawHorizonTitle> {
    Ok(RawHorizonTitle {
        id: row.get(0)?,
        kind: row.get(1)?,
        title: row.get(2)?,
        normalized_title: row.get(3)?,
        year: row.get(4)?,
        imdb_id: row.get(5)?,
        tmdb_id: row.get(6)?,
        tvdb_id: row.get(7)?,
        tvmaze_id: row.get(8)?,
        network: row.get(9)?,
        genre: row.get(10)?,
        overview: row.get(11)?,
        poster_url: row.get(12)?,
        backdrop_url: row.get(13)?,
        popularity_users: row.get::<_, i64>(14).unwrap_or(0),
        heat_score: row.get::<_, i64>(15).unwrap_or(0),
        heat_signals_json: row.get::<_, Option<String>>(16).ok().flatten(),
        show_type: row.get(17)?,
        language: row.get(18)?,
        rating: row.get(19)?,
        series_status: row.get(20)?,
        is_streaming: row.get::<_, i64>(21).unwrap_or(0),
        air_schedule: row.get(22)?,
        is_new_series: row.get::<_, i64>(23).unwrap_or(0),
        first_seen_at: row.get(24)?,
        source_added_at: row.get(25)?,
        status: row.get(26)?,
        curation_state: row.get(27)?,
        catalog_item_id: row.get(28)?,
        updated_at: row.get(29)?,
    })
}

fn build_title_row(r: RawHorizonTitle) -> HorizonTitleRow {
    HorizonTitleRow {
        id: r.id,
        kind: r.kind,
        title: r.title,
        normalized_title: r.normalized_title,
        year: r.year.map(|y| y as u16),
        imdb_id: r.imdb_id,
        tmdb_id: r.tmdb_id.map(|v| v as u64),
        tvdb_id: r.tvdb_id.map(|v| v as u64),
        tvmaze_id: r.tvmaze_id.map(|v| v as u64),
        network: r.network,
        genre: r.genre,
        overview: r.overview,
        poster_url: r.poster_url,
        backdrop_url: r.backdrop_url,
        popularity_users: r.popularity_users.max(0) as u32,
        heat_score: r.heat_score.clamp(0, 100) as u32,
        heat_signals: parse_json_obj(r.heat_signals_json),
        show_type: r.show_type,
        language: r.language,
        rating: r.rating,
        series_status: r.series_status,
        is_streaming: r.is_streaming != 0,
        air_schedule: r.air_schedule,
        is_new_series: r.is_new_series != 0,
        first_seen_at: parse_dt(r.first_seen_at),
        source_added_at: parse_opt_dt(r.source_added_at),
        status: r.status,
        curation_state: r.curation_state,
        catalog_item_id: r.catalog_item_id,
        updated_at: parse_dt(r.updated_at),
    }
}

fn map_title_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HorizonTitleRow> {
    map_raw_title_row(row).map(build_title_row)
}

struct RawHorizonObservation {
    id: String,
    source: String,
    kind: String,
    raw_title: String,
    normalized_title: String,
    year: Option<i64>,
    imdb_id: Option<String>,
    tmdb_id: Option<i64>,
    tvdb_id: Option<i64>,
    tvmaze_id: Option<i64>,
    milestone: String,
    premiere_kind: Option<String>,
    season: Option<i32>,
    episode: Option<i32>,
    episode_title: Option<String>,
    observed_time_utc: Option<String>,
    has_exact_time: i64,
    network: Option<String>,
    genre: Option<String>,
    backdrop_url: Option<String>,
    popularity_users: i64,
    air_schedule: Option<String>,
    source_url: String,
    excerpt: Option<String>,
    content_hash: String,
    matched_title_id: Option<String>,
    matched_event_id: Option<String>,
    observed_at: String,
}

fn map_raw_observation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawHorizonObservation> {
    Ok(RawHorizonObservation {
        id: row.get(0)?,
        source: row.get(1)?,
        kind: row.get(2)?,
        raw_title: row.get(3)?,
        normalized_title: row.get(4)?,
        year: row.get(5)?,
        imdb_id: row.get(6)?,
        tmdb_id: row.get(7)?,
        tvdb_id: row.get(8)?,
        tvmaze_id: row.get(9)?,
        milestone: row.get(10)?,
        premiere_kind: row.get(11)?,
        season: row.get(12)?,
        episode: row.get(13)?,
        episode_title: row.get(14)?,
        observed_time_utc: row.get(15)?,
        has_exact_time: row.get(16)?,
        network: row.get(17)?,
        genre: row.get(18)?,
        backdrop_url: row.get(19)?,
        popularity_users: row.get::<_, i64>(20).unwrap_or(0),
        air_schedule: row.get(21)?,
        source_url: row.get(22)?,
        excerpt: row.get(23)?,
        content_hash: row.get(24)?,
        matched_title_id: row.get(25)?,
        matched_event_id: row.get(26)?,
        observed_at: row.get(27)?,
    })
}

fn build_observation_row(r: RawHorizonObservation) -> HorizonObservationRow {
    HorizonObservationRow {
        id: r.id,
        source: r.source,
        kind: r.kind,
        raw_title: r.raw_title,
        normalized_title: r.normalized_title,
        year: r.year.map(|y| y as u16),
        imdb_id: r.imdb_id,
        tmdb_id: r.tmdb_id.map(|v| v as u64),
        tvdb_id: r.tvdb_id.map(|v| v as u64),
        tvmaze_id: r.tvmaze_id.map(|v| v as u64),
        milestone: r.milestone,
        premiere_kind: r.premiere_kind,
        season: r.season,
        episode: r.episode,
        episode_title: r.episode_title,
        observed_time_utc: parse_opt_dt(r.observed_time_utc),
        has_exact_time: r.has_exact_time != 0,
        network: r.network,
        genre: r.genre,
        backdrop_url: r.backdrop_url,
        popularity_users: r.popularity_users.max(0) as u32,
        air_schedule: r.air_schedule,
        source_url: r.source_url,
        excerpt: r.excerpt,
        content_hash: r.content_hash,
        matched_title_id: r.matched_title_id,
        matched_event_id: r.matched_event_id,
        observed_at: parse_dt(r.observed_at),
    }
}

fn map_observation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HorizonObservationRow> {
    map_raw_observation_row(row).map(build_observation_row)
}

const OBS_SELECT_COLS: &str = "id, source, kind, raw_title, normalized_title, year, imdb_id, tmdb_id, tvdb_id, tvmaze_id, \
    milestone, premiere_kind, season, episode, episode_title, observed_time_utc, has_exact_time, \
    network, genre, backdrop_url, popularity_users, air_schedule, source_url, excerpt, content_hash, \
    matched_title_id, matched_event_id, observed_at";

struct RawHorizonConflict {
    id: String,
    conflict_kind: String,
    status: String,
    title_id: Option<String>,
    event_id: Option<String>,
    summary: String,
    obs_json: String,
    cand_json: String,
    res_json: Option<String>,
    created_at: String,
    updated_at: String,
}

fn map_raw_conflict_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawHorizonConflict> {
    Ok(RawHorizonConflict {
        id: row.get(0)?,
        conflict_kind: row.get(1)?,
        status: row.get(2)?,
        title_id: row.get(3)?,
        event_id: row.get(4)?,
        summary: row.get(5)?,
        obs_json: row.get(6)?,
        cand_json: row.get(7)?,
        res_json: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn build_conflict_row(r: RawHorizonConflict) -> HorizonConflictRow {
    HorizonConflictRow {
        id: r.id,
        conflict_kind: r.conflict_kind,
        status: r.status,
        title_id: r.title_id,
        event_id: r.event_id,
        summary: r.summary,
        observation_ids: serde_json::from_str(&r.obs_json).unwrap_or_default(),
        candidate_title_ids: serde_json::from_str(&r.cand_json).unwrap_or_default(),
        resolution_json: r.res_json.and_then(|s| serde_json::from_str(&s).ok()),
        created_at: parse_dt(r.created_at),
        updated_at: parse_dt(r.updated_at),
    }
}

fn map_conflict_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HorizonConflictRow> {
    map_raw_conflict_row(row).map(build_conflict_row)
}

type RawMilestoneChipTuple = (
    String,
    String,
    String,
    Option<String>,
    Option<i32>,
    Option<i32>,
    Option<String>,
    String,
    i64,
    String,
    i64,
    f64,
);

fn load_raw_milestones_for_titles(
    conn: &rusqlite::Connection,
    title_ids: &[String],
) -> Result<Vec<RawMilestoneChipTuple>> {
    let mut raw = Vec::new();
    if title_ids.is_empty() {
        return Ok(raw);
    }
    for chunk in title_ids.chunks(200) {
        let placeholders = (1..=chunk.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT title_id, id, milestone, premiere_kind, season, episode, episode_title,
                    release_time_utc, has_exact_time, primary_source, source_count, confidence
             FROM (
                 SELECT title_id, id, milestone, premiere_kind, season, episode, episode_title,
                        release_time_utc, has_exact_time, primary_source, source_count, confidence,
                        ROW_NUMBER() OVER (PARTITION BY title_id ORDER BY release_time_utc ASC) AS rn
                 FROM horizon_events
                 WHERE title_id IN ({placeholders})
             )
             WHERE rn <= 10
             ORDER BY title_id ASC, release_time_utc ASC"
        );
        let mut stmt = conn
            .prepare_cached(&sql)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let params_vec: Vec<&dyn rusqlite::ToSql> =
            chunk.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let rows = crate::collect_rows(&mut stmt, params_vec.as_slice(), |r| {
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
        })?;
        raw.extend(rows);
    }
    Ok(raw)
}

fn build_milestones_map(
    title_ids: &[String],
    raw: Vec<RawMilestoneChipTuple>,
) -> HashMap<String, Vec<HorizonMilestoneChip>> {
    let mut map: HashMap<String, Vec<HorizonMilestoneChip>> =
        HashMap::with_capacity(title_ids.len());
    for tid in title_ids {
        map.entry(tid.clone()).or_default();
    }
    for r in raw {
        let chip = HorizonMilestoneChip {
            event_id: r.1,
            milestone: r.2,
            premiere_kind: r.3,
            season: r.4,
            episode: r.5,
            episode_title: r.6,
            release_time_utc: parse_dt(r.7),
            has_exact_time: r.8 != 0,
            primary_source: r.9,
            source_count: r.10 as u32,
            confidence: r.11,
        };
        map.entry(r.0).or_default().push(chip);
    }
    map
}

fn exec_horizon_upsert_title(conn: &rusqlite::Connection, row: &HorizonTitleRow) -> Result<()> {
    let signals_json = if row.heat_signals.is_object() {
        serde_json::to_string(&row.heat_signals).unwrap_or_else(|_| "{}".to_string())
    } else {
        "{}".to_string()
    };
    let mut stmt = conn
        .prepare_cached(
            "INSERT INTO horizon_titles (
                id, kind, title, normalized_title, year, imdb_id, tmdb_id, tvdb_id, tvmaze_id,
                network, genre, overview, poster_url, backdrop_url, popularity_users,
                heat_score, heat_signals_json, show_type, language, rating, series_status, is_streaming,
                air_schedule, is_new_series, first_seen_at, source_added_at, status, curation_state, catalog_item_id, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30)
            ON CONFLICT(id) DO UPDATE SET
                title = COALESCE(NULLIF(excluded.title, ''), horizon_titles.title),
                normalized_title = COALESCE(NULLIF(excluded.normalized_title, ''), horizon_titles.normalized_title),
                year = COALESCE(excluded.year, horizon_titles.year),
                imdb_id = COALESCE(excluded.imdb_id, horizon_titles.imdb_id),
                tmdb_id = COALESCE(excluded.tmdb_id, horizon_titles.tmdb_id),
                tvdb_id = COALESCE(excluded.tvdb_id, horizon_titles.tvdb_id),
                tvmaze_id = COALESCE(excluded.tvmaze_id, horizon_titles.tvmaze_id),
                network = COALESCE(excluded.network, horizon_titles.network),
                genre = COALESCE(excluded.genre, horizon_titles.genre),
                overview = COALESCE(excluded.overview, horizon_titles.overview),
                poster_url = COALESCE(excluded.poster_url, horizon_titles.poster_url),
                backdrop_url = COALESCE(excluded.backdrop_url, horizon_titles.backdrop_url),
                popularity_users = MAX(horizon_titles.popularity_users, excluded.popularity_users),
                heat_score = excluded.heat_score,
                heat_signals_json = excluded.heat_signals_json,
                show_type = COALESCE(excluded.show_type, horizon_titles.show_type),
                language = COALESCE(excluded.language, horizon_titles.language),
                rating = COALESCE(excluded.rating, horizon_titles.rating),
                series_status = COALESCE(excluded.series_status, horizon_titles.series_status),
                is_streaming = MAX(horizon_titles.is_streaming, excluded.is_streaming),
                air_schedule = COALESCE(excluded.air_schedule, horizon_titles.air_schedule),
                is_new_series = MAX(horizon_titles.is_new_series, excluded.is_new_series),
                source_added_at = COALESCE(excluded.source_added_at, horizon_titles.source_added_at),
                status = excluded.status,
                catalog_item_id = COALESCE(excluded.catalog_item_id, horizon_titles.catalog_item_id),
                updated_at = excluded.updated_at",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    stmt.execute(params![
        row.id,
        row.kind,
        row.title,
        row.normalized_title,
        row.year.map(|y| y as i64),
        row.imdb_id,
        row.tmdb_id.map(|v| v as i64),
        row.tvdb_id.map(|v| v as i64),
        row.tvmaze_id.map(|v| v as i64),
        row.network,
        row.genre,
        row.overview,
        row.poster_url,
        row.backdrop_url,
        i64::from(row.popularity_users),
        i64::from(row.heat_score.min(100)),
        signals_json,
        row.show_type,
        row.language,
        row.rating,
        row.series_status,
        i64::from(row.is_streaming),
        row.air_schedule,
        i64::from(row.is_new_series),
        row.first_seen_at.to_rfc3339(),
        row.source_added_at.map(|d| d.to_rfc3339()),
        row.status,
        row.curation_state,
        row.catalog_item_id,
        row.updated_at.to_rfc3339(),
    ])
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

fn exec_horizon_update_title_heat(
    conn: &rusqlite::Connection,
    title_id: &str,
    heat_score: u32,
    heat_signals: &Value,
) -> Result<()> {
    let score = i64::from(heat_score.min(100));
    let signals_json = serde_json::to_string(heat_signals).unwrap_or_else(|_| "{}".to_string());
    let mut stmt = conn
        .prepare_cached(
            "UPDATE horizon_titles SET heat_score = ?2, heat_signals_json = ?3, updated_at = ?4 WHERE id = ?1",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    stmt.execute(params![
        title_id,
        score,
        signals_json,
        Utc::now().to_rfc3339()
    ])
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

fn exec_horizon_find_title_by_external_id(
    conn: &rusqlite::Connection,
    kind: &str,
    imdb_id: Option<&str>,
    tmdb_id: Option<u64>,
    tvdb_id: Option<u64>,
    tvmaze_id: Option<u64>,
) -> Result<Option<HorizonTitleRow>> {
    if let Some(imdb) = imdb_id {
        let sql = format!(
            "SELECT {TITLE_SELECT_COLS} FROM horizon_titles WHERE kind = ?1 AND imdb_id = ?2 LIMIT 1"
        );
        let mut stmt = conn
            .prepare_cached(&sql)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if let Some(found) = stmt
            .query_row(params![kind, imdb], map_title_row)
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?
        {
            return Ok(Some(found));
        }
    }
    if let Some(tvm) = tvmaze_id {
        let sql = format!(
            "SELECT {TITLE_SELECT_COLS} FROM horizon_titles WHERE kind = ?1 AND tvmaze_id = ?2 LIMIT 1"
        );
        let mut stmt = conn
            .prepare_cached(&sql)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if let Some(found) = stmt
            .query_row(params![kind, tvm as i64], map_title_row)
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?
        {
            return Ok(Some(found));
        }
    }
    if let Some(tvdb) = tvdb_id {
        let sql = format!(
            "SELECT {TITLE_SELECT_COLS} FROM horizon_titles WHERE kind = ?1 AND tvdb_id = ?2 LIMIT 1"
        );
        let mut stmt = conn
            .prepare_cached(&sql)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if let Some(found) = stmt
            .query_row(params![kind, tvdb as i64], map_title_row)
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?
        {
            return Ok(Some(found));
        }
    }
    if let Some(tmdb) = tmdb_id {
        let sql = format!(
            "SELECT {TITLE_SELECT_COLS} FROM horizon_titles WHERE kind = ?1 AND tmdb_id = ?2 LIMIT 1"
        );
        let mut stmt = conn
            .prepare_cached(&sql)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if let Some(found) = stmt
            .query_row(params![kind, tmdb as i64], map_title_row)
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?
        {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn exec_horizon_find_titles_by_normalized(
    conn: &rusqlite::Connection,
    kind: &str,
    normalized_title: &str,
) -> Result<Vec<HorizonTitleRow>> {
    let sql = format!(
        "SELECT {TITLE_SELECT_COLS} FROM horizon_titles WHERE kind = ?1 AND normalized_title = ?2"
    );
    let mut stmt = conn
        .prepare_cached(&sql)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let rows = stmt
        .query_map(params![kind, normalized_title], map_title_row)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| MonarrError::Database(e.to_string()))
}

fn map_event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HorizonEventRow> {
    Ok(HorizonEventRow {
        id: row.get(0)?,
        title_id: row.get(1)?,
        kind: row.get(2)?,
        milestone: row.get(3)?,
        premiere_kind: row.get(4)?,
        season: row.get(5)?,
        episode: row.get(6)?,
        episode_title: row.get(7)?,
        release_time_utc: parse_dt(row.get(8)?),
        has_exact_time: row.get::<_, i64>(9)? != 0,
        overview: row.get(10)?,
        episode_flags: parse_json_str_vec(row.get::<_, Option<String>>(11).ok().flatten()),
        primary_source: row.get(12)?,
        source_count: row.get::<_, i64>(13)? as u32,
        confidence: row.get(14)?,
        pinned_observation_id: row.get(15)?,
        updated_at: parse_dt(row.get(16)?),
    })
}

fn exec_horizon_find_matching_premiere_event(
    conn: &rusqlite::Connection,
    title_id: &str,
    target_time: DateTime<Utc>,
) -> Result<Option<HorizonEventRow>> {
    let lo = (target_time - chrono::Duration::days(10)).to_rfc3339();
    let hi = (target_time + chrono::Duration::days(10)).to_rfc3339();
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, title_id, kind, milestone, premiere_kind, season, episode, episode_title,
                    release_time_utc, has_exact_time, overview, episode_flags_json, primary_source,
                    source_count, confidence, pinned_observation_id, updated_at
             FROM horizon_events
             WHERE title_id = ?1
               AND release_time_utc >= ?2
               AND release_time_utc <= ?3
               AND (premiere_kind IN ('returning_season', 'new_series') OR episode = 1)
             ORDER BY release_time_utc ASC
             LIMIT 1",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    stmt.query_row(params![title_id, lo, hi], map_event_row)
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
}

fn exec_horizon_get_event(
    conn: &rusqlite::Connection,
    event_id: &str,
) -> Result<Option<HorizonEventRow>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, title_id, kind, milestone, premiere_kind, season, episode, episode_title,
                    release_time_utc, has_exact_time, overview, episode_flags_json, primary_source,
                    source_count, confidence, pinned_observation_id, updated_at
             FROM horizon_events WHERE id = ?1",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    stmt.query_row(params![event_id], map_event_row)
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
}

fn exec_horizon_upsert_event(conn: &rusqlite::Connection, row: &HorizonEventRow) -> Result<()> {
    let flags_json = serde_json::to_string(&row.episode_flags).unwrap_or_else(|_| "[]".into());
    let mut stmt = conn
        .prepare_cached(
            "INSERT INTO horizon_events (
                id, title_id, kind, milestone, premiere_kind, season, episode, episode_title,
                release_time_utc, has_exact_time, overview, episode_flags_json, primary_source,
                source_count, confidence, pinned_observation_id, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
            ON CONFLICT(id) DO UPDATE SET
                premiere_kind = COALESCE(excluded.premiere_kind, horizon_events.premiere_kind),
                season = COALESCE(excluded.season, horizon_events.season),
                episode = COALESCE(excluded.episode, horizon_events.episode),
                episode_title = COALESCE(NULLIF(excluded.episode_title, ''), horizon_events.episode_title),
                release_time_utc = excluded.release_time_utc,
                has_exact_time = excluded.has_exact_time,
                overview = COALESCE(excluded.overview, horizon_events.overview),
                episode_flags_json = CASE WHEN excluded.episode_flags_json != '[]' THEN excluded.episode_flags_json ELSE horizon_events.episode_flags_json END,
                primary_source = excluded.primary_source,
                source_count = excluded.source_count,
                confidence = excluded.confidence,
                pinned_observation_id = COALESCE(excluded.pinned_observation_id, horizon_events.pinned_observation_id),
                updated_at = excluded.updated_at",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    stmt.execute(params![
        row.id,
        row.title_id,
        row.kind,
        row.milestone,
        row.premiere_kind,
        row.season,
        row.episode,
        row.episode_title,
        row.release_time_utc.to_rfc3339(),
        i64::from(row.has_exact_time),
        row.overview,
        flags_json,
        row.primary_source,
        row.source_count as i64,
        row.confidence,
        row.pinned_observation_id,
        row.updated_at.to_rfc3339(),
    ])
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

fn exec_horizon_upsert_observation(
    conn: &rusqlite::Connection,
    row: &HorizonObservationRow,
) -> Result<()> {
    let mut stmt = conn
        .prepare_cached(
            "INSERT INTO horizon_observations (
                id, source, kind, raw_title, normalized_title, year, imdb_id, tmdb_id, tvdb_id, tvmaze_id,
                milestone, premiere_kind, season, episode, episode_title, observed_time_utc, has_exact_time,
                network, genre, backdrop_url, popularity_users, air_schedule, source_url, excerpt, content_hash,
                matched_title_id, matched_event_id, observed_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28)
            ON CONFLICT(id) DO UPDATE SET
                raw_title = excluded.raw_title,
                normalized_title = excluded.normalized_title,
                year = COALESCE(excluded.year, horizon_observations.year),
                imdb_id = COALESCE(excluded.imdb_id, horizon_observations.imdb_id),
                tmdb_id = COALESCE(excluded.tmdb_id, horizon_observations.tmdb_id),
                tvdb_id = COALESCE(excluded.tvdb_id, horizon_observations.tvdb_id),
                tvmaze_id = COALESCE(excluded.tvmaze_id, horizon_observations.tvmaze_id),
                premiere_kind = COALESCE(excluded.premiere_kind, horizon_observations.premiere_kind),
                episode_title = COALESCE(excluded.episode_title, horizon_observations.episode_title),
                observed_time_utc = COALESCE(excluded.observed_time_utc, horizon_observations.observed_time_utc),
                has_exact_time = excluded.has_exact_time,
                network = COALESCE(excluded.network, horizon_observations.network),
                genre = COALESCE(excluded.genre, horizon_observations.genre),
                backdrop_url = COALESCE(excluded.backdrop_url, horizon_observations.backdrop_url),
                popularity_users = MAX(horizon_observations.popularity_users, excluded.popularity_users),
                air_schedule = COALESCE(excluded.air_schedule, horizon_observations.air_schedule),
                source_url = excluded.source_url,
                excerpt = COALESCE(excluded.excerpt, horizon_observations.excerpt),
                content_hash = excluded.content_hash,
                matched_title_id = COALESCE(excluded.matched_title_id, horizon_observations.matched_title_id),
                matched_event_id = COALESCE(excluded.matched_event_id, horizon_observations.matched_event_id),
                observed_at = excluded.observed_at",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    stmt.execute(params![
        row.id,
        row.source,
        row.kind,
        row.raw_title,
        row.normalized_title,
        row.year.map(|y| y as i64),
        row.imdb_id,
        row.tmdb_id.map(|v| v as i64),
        row.tvdb_id.map(|v| v as i64),
        row.tvmaze_id.map(|v| v as i64),
        row.milestone,
        row.premiere_kind,
        row.season,
        row.episode,
        row.episode_title,
        row.observed_time_utc.map(|d| d.to_rfc3339()),
        i64::from(row.has_exact_time),
        row.network,
        row.genre,
        row.backdrop_url,
        i64::from(row.popularity_users),
        row.air_schedule,
        row.source_url,
        row.excerpt,
        row.content_hash,
        row.matched_title_id,
        row.matched_event_id,
        row.observed_at.to_rfc3339(),
    ])
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

fn exec_horizon_upsert_conflict(
    conn: &rusqlite::Connection,
    row: &HorizonConflictRow,
) -> Result<()> {
    let obs_json = serde_json::to_string(&row.observation_ids)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let cand_json = serde_json::to_string(&row.candidate_title_ids)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let res_json = row
        .resolution_json
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut stmt = conn
        .prepare_cached(
            "INSERT INTO horizon_conflicts (
                id, conflict_kind, status, title_id, event_id, summary,
                observation_ids_json, candidate_title_ids_json, resolution_json,
                created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            ON CONFLICT(id) DO UPDATE SET
                summary = excluded.summary,
                observation_ids_json = excluded.observation_ids_json,
                candidate_title_ids_json = excluded.candidate_title_ids_json,
                -- 'resolved_auto' only means that the sources agreed for a while.
                resolution_json = CASE WHEN horizon_conflicts.status = 'resolved_auto'
                    THEN excluded.resolution_json ELSE horizon_conflicts.resolution_json END,
                status = CASE WHEN horizon_conflicts.status = 'resolved_auto'
                    THEN excluded.status ELSE horizon_conflicts.status END,
                updated_at = excluded.updated_at",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    stmt.execute(params![
        row.id,
        row.conflict_kind,
        row.status,
        row.title_id,
        row.event_id,
        row.summary,
        obs_json,
        cand_json,
        res_json,
        row.created_at.to_rfc3339(),
        row.updated_at.to_rfc3339(),
    ])
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

fn exec_horizon_link_catalog_items(
    conn: &rusqlite::Connection,
    write_catalog_metadata: bool,
) -> Result<usize> {
    struct CatalogLinkRow {
        id: String,
        kind: String,
        title: String,
        year: Option<i64>,
        external_id: Option<String>,
        imdb_id: Option<String>,
        tmdb_id: Option<u64>,
        tvdb_id: Option<u64>,
        tvmaze_id: Option<u64>,
        metadata_json: String,
    }

    fn json_opt_u64(v: rusqlite::types::Value) -> Option<u64> {
        match v {
            rusqlite::types::Value::Integer(i) if i > 0 => Some(i as u64),
            rusqlite::types::Value::Real(f) if f > 0.0 => Some(f as u64),
            rusqlite::types::Value::Text(s) => s.trim().parse::<u64>().ok().filter(|&n| n > 0),
            _ => None,
        }
    }

    let mut cat_stmt = conn
        .prepare(
            "SELECT id, kind, title, year, external_id,
                    CASE WHEN json_valid(metadata_json) THEN json_extract(metadata_json, '$.imdb_id') END,
                    CASE WHEN json_valid(metadata_json) THEN json_extract(metadata_json, '$.tmdb_id') END,
                    CASE WHEN json_valid(metadata_json) THEN json_extract(metadata_json, '$.tvdb_id') END,
                    CASE WHEN json_valid(metadata_json) THEN json_extract(metadata_json, '$.tvmaze_id') END,
                    metadata_json
             FROM catalog_items
             WHERE kind IN ('tv', 'movie')",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let cat_rows: Vec<CatalogLinkRow> = cat_stmt
        .query_map([], |r| {
            Ok(CatalogLinkRow {
                id: r.get(0)?,
                kind: r.get(1)?,
                title: r.get(2)?,
                year: r.get(3)?,
                external_id: r.get(4)?,
                imdb_id: r.get::<_, Option<String>>(5)?,
                tmdb_id: json_opt_u64(r.get(6)?),
                tvdb_id: json_opt_u64(r.get(7)?),
                tvmaze_id: json_opt_u64(r.get(8)?),
                metadata_json: r
                    .get::<_, Option<String>>(9)?
                    .unwrap_or_else(|| "{}".to_string()),
            })
        })
        .map_err(|e| MonarrError::Database(e.to_string()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| MonarrError::Database(e.to_string()))?;

    if cat_rows.is_empty() {
        return Ok(0);
    }

    let mut by_imdb: HashMap<(String, String), String> = HashMap::new();
    let mut by_tvdb: HashMap<(String, i64), String> = HashMap::new();
    let mut by_tmdb: HashMap<(String, i64), String> = HashMap::new();
    let mut by_tvmaze: HashMap<(String, i64), String> = HashMap::new();
    let mut by_norm_year: HashMap<(String, String, i64), String> = HashMap::new();
    let mut by_norm: HashMap<(String, String), String> = HashMap::new();

    {
        let mut h_stmt = conn
            .prepare(
                "SELECT id, kind, normalized_title, year, imdb_id, tmdb_id, tvdb_id, tvmaze_id
                 FROM horizon_titles",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let h_rows = h_stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                    r.get::<_, Option<i64>>(7)?,
                ))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        for r in h_rows {
            let (id, kind, norm, year, imdb, tmdb, tvdb, tvmaze) =
                r.map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some(im) = imdb.filter(|s| !s.is_empty()) {
                by_imdb
                    .entry((kind.clone(), im))
                    .or_insert_with(|| id.clone());
            }
            if let Some(tv) = tvdb {
                by_tvdb
                    .entry((kind.clone(), tv))
                    .or_insert_with(|| id.clone());
            }
            if let Some(tm) = tmdb {
                by_tmdb
                    .entry((kind.clone(), tm))
                    .or_insert_with(|| id.clone());
            }
            if let Some(mz) = tvmaze {
                by_tvmaze
                    .entry((kind.clone(), mz))
                    .or_insert_with(|| id.clone());
            }
            if let Some(y) = year {
                by_norm_year
                    .entry((kind.clone(), norm.clone(), y))
                    .or_insert_with(|| id.clone());
            }
            by_norm.entry((kind, norm)).or_insert(id);
        }
    }

    let mut matched: Vec<(String, String, String)> = Vec::new();
    for cat in cat_rows {
        let imdb = cat.imdb_id.filter(|s| !s.is_empty()).or_else(|| {
            cat.external_id
                .as_deref()
                .and_then(|s| s.strip_prefix("imdb:").map(str::to_string))
        });
        let tmdb = cat.tmdb_id.or_else(|| {
            cat.external_id
                .as_deref()
                .and_then(|s| s.strip_prefix("tmdb:"))
                .and_then(|v| v.parse().ok())
        });
        let tvdb = cat.tvdb_id.or_else(|| {
            cat.external_id
                .as_deref()
                .and_then(|s| s.strip_prefix("tvdb:"))
                .and_then(|v| v.parse().ok())
        });
        let tvmaze = cat.tvmaze_id;
        let norm = normalize_title_key(&cat.title);

        let matched_title_id = imdb
            .and_then(|im| by_imdb.get(&(cat.kind.clone(), im)).cloned())
            .or_else(|| tvdb.and_then(|id| by_tvdb.get(&(cat.kind.clone(), id as i64)).cloned()))
            .or_else(|| tmdb.and_then(|id| by_tmdb.get(&(cat.kind.clone(), id as i64)).cloned()))
            .or_else(|| {
                tvmaze.and_then(|id| by_tvmaze.get(&(cat.kind.clone(), id as i64)).cloned())
            })
            .or_else(|| {
                if let Some(y) = cat.year {
                    by_norm_year
                        .get(&(cat.kind.clone(), norm.clone(), y))
                        .cloned()
                } else {
                    by_norm.get(&(cat.kind.clone(), norm)).cloned()
                }
            });

        if let Some(title_id) = matched_title_id {
            matched.push((title_id, cat.id, cat.metadata_json));
        }
    }

    if matched.is_empty() {
        return Ok(0);
    }

    let mut upd_title = conn
        .prepare_cached("UPDATE horizon_titles SET catalog_item_id = ?2 WHERE id = ?1")
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    for (title_id, cat_id, _) in &matched {
        upd_title
            .execute(params![title_id, cat_id])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
    }

    if write_catalog_metadata {
        let mut unique_tids: Vec<String> = matched.iter().map(|(t, _, _)| t.clone()).collect();
        unique_tids.sort();
        unique_tids.dedup();
        let mut milestones_by_title: HashMap<String, Vec<Value>> = HashMap::new();
        for chunk in unique_tids.chunks(200) {
            let placeholders = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT title_id, milestone, release_time_utc, has_exact_time, primary_source, confidence
                 FROM (
                     SELECT title_id, milestone, release_time_utc, has_exact_time, primary_source, confidence,
                            ROW_NUMBER() OVER (PARTITION BY title_id ORDER BY release_time_utc ASC) AS rn
                     FROM horizon_events
                     WHERE title_id IN ({placeholders})
                 )
                 WHERE rn <= 12
                 ORDER BY title_id ASC, release_time_utc ASC"
            );
            let mut ev_stmt = conn
                .prepare(&sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let params_vec: Vec<&dyn rusqlite::ToSql> =
                chunk.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
            let rows = ev_stmt
                .query_map(params_vec.as_slice(), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        serde_json::json!({
                            "milestone": r.get::<_, String>(1)?,
                            "release_time_utc": r.get::<_, String>(2)?,
                            "has_exact_time": r.get::<_, i64>(3)? != 0,
                            "source": r.get::<_, String>(4)?,
                            "confidence": r.get::<_, f64>(5)?,
                        }),
                    ))
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in rows {
                let (tid, v) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                milestones_by_title.entry(tid).or_default().push(v);
            }
        }

        let now_s = Utc::now().to_rfc3339();
        let mut upd_cat = conn
            .prepare_cached(
                "UPDATE catalog_items SET metadata_json = ?2, updated_at = ?3 WHERE id = ?1",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        for (title_id, cat_id, existing_meta) in &matched {
            if let Some(milestones) = milestones_by_title.get(title_id) {
                if !milestones.is_empty() {
                    let meta: Value = if existing_meta.trim().is_empty() {
                        Value::Object(Default::default())
                    } else {
                        match serde_json::from_str(existing_meta) {
                            Ok(v) => v,
                            Err(err) => {
                                tracing::warn!(
                                    catalog_item_id = %cat_id,
                                    error = %err,
                                    "skipping horizon metadata write on corrupt catalog metadata_json"
                                );
                                continue;
                            }
                        }
                    };
                    let mut meta_obj = meta.as_object().cloned().unwrap_or_default();
                    meta_obj.insert(
                        "horizon".to_string(),
                        serde_json::json!({
                            "title_id": title_id,
                            "milestones": milestones,
                            "synced_at": now_s,
                        }),
                    );
                    let updated_meta = serde_json::to_string(&Value::Object(meta_obj))
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    upd_cat
                        .execute(params![cat_id, updated_meta, now_s])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
        }
    }

    Ok(matched.len())
}

pub struct HorizonBatchTx<'a>(&'a rusqlite::Connection);

impl<'a> HorizonBatchTx<'a> {
    pub fn find_title_by_external_id(
        &self,
        kind: &str,
        imdb_id: Option<&str>,
        tmdb_id: Option<u64>,
        tvdb_id: Option<u64>,
        tvmaze_id: Option<u64>,
    ) -> Result<Option<HorizonTitleRow>> {
        exec_horizon_find_title_by_external_id(self.0, kind, imdb_id, tmdb_id, tvdb_id, tvmaze_id)
    }

    pub fn find_titles_by_normalized(
        &self,
        kind: &str,
        normalized_title: &str,
    ) -> Result<Vec<HorizonTitleRow>> {
        exec_horizon_find_titles_by_normalized(self.0, kind, normalized_title)
    }

    /// The title that an earlier merge put `title_id` into, if it still exists.
    pub fn merged_title(&self, title_id: &str) -> Result<Option<HorizonTitleRow>> {
        let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
        let title_sql = format!("SELECT {TITLE_SELECT_COLS} FROM horizon_titles WHERE id = ?1");
        let mut id = title_id.to_string();
        for _ in 0..8 {
            let target = self
                .0
                .query_row(
                    "SELECT json_extract(resolution_json, '$.target_title_id')
                     FROM horizon_conflicts
                     WHERE conflict_kind = 'entity_ambiguity' AND status != 'open'
                       AND json_extract(resolution_json, '$.decision') = 'merge_entities'
                       AND COALESCE(json_extract(resolution_json, '$.source_title_id'), title_id) = ?1
                     ORDER BY updated_at DESC LIMIT 1",
                    params![id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(db_err)?
                .flatten();
            let Some(target) = target else {
                return Ok(None);
            };
            let title = self
                .0
                .query_row(&title_sql, params![target], map_title_row)
                .optional()
                .map_err(db_err)?;
            if title.is_some() {
                return Ok(title);
            }
            id = target;
        }
        Ok(None)
    }

    pub fn upsert_title(&self, row: &HorizonTitleRow) -> Result<()> {
        exec_horizon_upsert_title(self.0, row)
    }

    pub fn update_title_heat(
        &self,
        title_id: &str,
        heat_score: u32,
        heat_signals: &Value,
    ) -> Result<()> {
        exec_horizon_update_title_heat(self.0, title_id, heat_score, heat_signals)
    }

    pub fn upsert_conflict(&self, row: &HorizonConflictRow) -> Result<()> {
        exec_horizon_upsert_conflict(self.0, row)
    }

    pub fn find_matching_premiere_event(
        &self,
        title_id: &str,
        target_time: DateTime<Utc>,
    ) -> Result<Option<HorizonEventRow>> {
        exec_horizon_find_matching_premiere_event(self.0, title_id, target_time)
    }

    pub fn upsert_observation(&self, row: &HorizonObservationRow) -> Result<()> {
        exec_horizon_upsert_observation(self.0, row)
    }

    pub fn observations_for_events_batch(
        &self,
        event_ids: &[String],
    ) -> Result<HashMap<String, Vec<HorizonObservationRow>>> {
        let mut out: HashMap<String, Vec<HorizonObservationRow>> = HashMap::new();
        for chunk in event_ids.chunks(200) {
            let placeholders = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT {OBS_SELECT_COLS} FROM horizon_observations
                 WHERE matched_event_id IN ({placeholders})
                 ORDER BY observed_at DESC"
            );
            let mut stmt = self
                .0
                .prepare(&sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let params_vec: Vec<&dyn rusqlite::ToSql> =
                chunk.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
            let rows = stmt
                .query_map(params_vec.as_slice(), map_observation_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in rows {
                let row = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                if let Some(ref eid) = row.matched_event_id {
                    out.entry(eid.clone()).or_default().push(row);
                }
            }
        }
        Ok(out)
    }

    pub fn get_events_batch(
        &self,
        event_ids: &[String],
    ) -> Result<HashMap<String, HorizonEventRow>> {
        let mut out: HashMap<String, HorizonEventRow> = HashMap::new();
        for chunk in event_ids.chunks(200) {
            let placeholders = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id, title_id, kind, milestone, premiere_kind, season, episode, episode_title,
                        release_time_utc, has_exact_time, overview, episode_flags_json, primary_source,
                        source_count, confidence, pinned_observation_id, updated_at
                 FROM horizon_events WHERE id IN ({placeholders})"
            );
            let mut stmt = self
                .0
                .prepare(&sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let params_vec: Vec<&dyn rusqlite::ToSql> =
                chunk.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
            let rows = stmt
                .query_map(params_vec.as_slice(), map_event_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in rows {
                let row = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                out.insert(row.id.clone(), row);
            }
        }
        Ok(out)
    }

    pub fn upsert_event(&self, row: &HorizonEventRow) -> Result<()> {
        exec_horizon_upsert_event(self.0, row)
    }

    pub fn link_catalog_items(&self, write_catalog_metadata: bool) -> Result<usize> {
        exec_horizon_link_catalog_items(self.0, write_catalog_metadata)
    }
}

impl Database {
    pub async fn horizon_in_tx<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&HorizonBatchTx<'_>) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let batch_tx = HorizonBatchTx(&tx);
            let res = f(&batch_tx)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(res)
        })
        .await
    }

    pub async fn horizon_upsert_title(&self, row: &HorizonTitleRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| exec_horizon_upsert_title(conn, &row))
            .await
    }

    pub async fn horizon_update_title_heat(
        &self,
        title_id: &str,
        heat_score: u32,
        heat_signals: &Value,
    ) -> Result<()> {
        let tid = title_id.to_string();
        let signals = heat_signals.clone();
        self.with_conn(move |conn| exec_horizon_update_title_heat(conn, &tid, heat_score, &signals))
            .await
    }

    pub async fn horizon_list_active_title_keys(
        &self,
    ) -> Result<Vec<(String, String, String, Value, Option<f64>, u32)>> {
        self.with_conn_map(
            |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT t.id, t.kind, t.normalized_title, t.heat_signals_json, t.rating,
                                COALESCE((SELECT MAX(e.source_count) FROM horizon_events e WHERE e.title_id = t.id), 1)
                         FROM horizon_titles t
                         WHERE t.curation_state != 'ignored'",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                crate::collect_rows(&mut stmt, [], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3).ok().flatten(),
                        r.get::<_, Option<f64>>(4)?,
                        r.get::<_, i64>(5).unwrap_or(1),
                    ))
                })
            },
            |raw| {
                Ok(raw
                    .into_iter()
                    .map(|r| (r.0, r.1, r.2, parse_json_obj(r.3), r.4, r.5.max(1) as u32))
                    .collect())
            },
        )
        .await
    }

    pub async fn horizon_set_title_curation_state(
        &self,
        title_id: &str,
        state: &str,
    ) -> Result<()> {
        let title_id = title_id.to_string();
        let state = state.to_string();
        self.with_conn(move |conn| {
            let changed = conn
                .execute(
                    "UPDATE horizon_titles SET curation_state = ?2, updated_at = ?3 WHERE id = ?1",
                    params![title_id, state, Utc::now().to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if changed == 0 {
                return Err(MonarrError::NotFound(format!(
                    "horizon title '{title_id}' not found"
                )));
            }
            Ok(())
        })
        .await
    }

    pub async fn horizon_link_single_title_to_catalog(
        &self,
        title_id: &str,
        catalog_item_id: &str,
    ) -> Result<()> {
        let tid = title_id.to_string();
        let cid = catalog_item_id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE horizon_titles SET catalog_item_id = ?2, updated_at = ?3 WHERE id = ?1",
                params![tid, cid, Utc::now().to_rfc3339()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn horizon_get_title(&self, title_id: &str) -> Result<Option<HorizonTitleRow>> {
        let title_id = title_id.to_string();
        self.with_conn(move |conn| {
            let sql = format!("SELECT {TITLE_SELECT_COLS} FROM horizon_titles WHERE id = ?1");
            conn.query_row(&sql, params![title_id], map_title_row)
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn horizon_find_title_by_external_id(
        &self,
        kind: &str,
        imdb_id: Option<&str>,
        tmdb_id: Option<u64>,
        tvdb_id: Option<u64>,
        tvmaze_id: Option<u64>,
    ) -> Result<Option<HorizonTitleRow>> {
        let kind = kind.to_string();
        let imdb_id = imdb_id.map(str::to_string);
        self.with_conn(move |conn| {
            exec_horizon_find_title_by_external_id(
                conn,
                &kind,
                imdb_id.as_deref(),
                tmdb_id,
                tvdb_id,
                tvmaze_id,
            )
        })
        .await
    }

    pub async fn horizon_find_titles_by_normalized(
        &self,
        kind: &str,
        normalized_title: &str,
    ) -> Result<Vec<HorizonTitleRow>> {
        let kind = kind.to_string();
        let norm = normalized_title.to_string();
        self.with_conn(move |conn| exec_horizon_find_titles_by_normalized(conn, &kind, &norm))
            .await
    }

    pub async fn horizon_find_matching_premiere_event(
        &self,
        title_id: &str,
        target_time: DateTime<Utc>,
    ) -> Result<Option<HorizonEventRow>> {
        let tid = title_id.to_string();
        self.with_conn(move |conn| {
            exec_horizon_find_matching_premiere_event(conn, &tid, target_time)
        })
        .await
    }

    pub async fn horizon_get_event(&self, event_id: &str) -> Result<Option<HorizonEventRow>> {
        let event_id = event_id.to_string();
        self.with_conn(move |conn| exec_horizon_get_event(conn, &event_id))
            .await
    }

    pub async fn horizon_upsert_event(&self, row: &HorizonEventRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| exec_horizon_upsert_event(conn, &row))
            .await
    }

    pub async fn horizon_upsert_observation(&self, row: &HorizonObservationRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| exec_horizon_upsert_observation(conn, &row))
            .await
    }

    pub async fn horizon_observations_for_event(
        &self,
        event_id: &str,
    ) -> Result<Vec<HorizonObservationRow>> {
        let event_id = event_id.to_string();
        self.with_conn_map(
            move |conn| {
                let sql = format!(
                    "SELECT {OBS_SELECT_COLS} FROM horizon_observations WHERE matched_event_id = ?1 ORDER BY observed_at DESC"
                );
                let mut stmt = conn
                    .prepare_cached(&sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                crate::collect_rows(&mut stmt, params![event_id], map_raw_observation_row)
            },
            |raw| Ok(raw.into_iter().map(build_observation_row).collect()),
        )
        .await
    }

    pub async fn horizon_get_observations_by_ids(
        &self,
        ids: &[String],
    ) -> Result<Vec<HorizonObservationRow>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = ids.to_vec();
        self.with_conn_map(
            move |conn| {
                let mut out = Vec::with_capacity(ids.len());
                let sql =
                    format!("SELECT {OBS_SELECT_COLS} FROM horizon_observations WHERE id = ?1");
                let mut stmt = conn
                    .prepare_cached(&sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for id in &ids {
                    if let Some(row) = stmt
                        .query_row(params![id], map_raw_observation_row)
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?
                    {
                        out.push(row);
                    }
                }
                Ok(out)
            },
            |raw| Ok(raw.into_iter().map(build_observation_row).collect()),
        )
        .await
    }

    pub async fn horizon_list_next_events(
        &self,
        q: HorizonNextQuery,
    ) -> Result<(Vec<HorizonNextEventView>, usize)> {
        let mut clauses = vec!["t.curation_state != 'ignored'".to_string()];
        let mut sql_params: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(ref kind) = q.kind {
            if !kind.is_empty() {
                sql_params.push(rusqlite::types::Value::Text(kind.clone()));
                clauses.push(format!("e.kind = ?{}", sql_params.len()));
            }
        }
        if let Some(ref milestone) = q.milestone {
            if !milestone.is_empty() {
                sql_params.push(rusqlite::types::Value::Text(milestone.clone()));
                clauses.push(format!("e.milestone = ?{}", sql_params.len()));
            }
        }
        if q.in_library_only {
            clauses.push("t.catalog_item_id IS NOT NULL".to_string());
        }
        if q.premieres_only {
            clauses.push(
                "(e.kind = 'movie' OR e.premiere_kind IN ('new_series', 'returning_season') OR e.episode = 1)"
                    .to_string(),
            );
        }
        if let Some(from) = q.from_utc {
            sql_params.push(rusqlite::types::Value::Text(from.to_rfc3339()));
            clauses.push(format!(
                "julianday(e.release_time_utc) >= julianday(?{})",
                sql_params.len()
            ));
        }
        if let Some(to) = q.to_utc {
            sql_params.push(rusqlite::types::Value::Text(to.to_rfc3339()));
            clauses.push(format!(
                "julianday(e.release_time_utc) <= julianday(?{})",
                sql_params.len()
            ));
        }
        if let Some(ref search) = q.q {
            let s = search.trim().to_ascii_lowercase();
            if !s.is_empty() {
                sql_params.push(rusqlite::types::Value::Text(format!("%{s}%")));
                let idx = sql_params.len();
                clauses.push(format!(
                    "(LOWER(t.title) LIKE ?{idx} OR LOWER(COALESCE(e.episode_title, '')) LIKE ?{idx} OR LOWER(COALESCE(t.network, '')) LIKE ?{idx})"
                ));
            }
        }

        let where_sql = clauses.join(" AND ");
        let count_sql = format!(
            "SELECT COUNT(*) FROM horizon_events e JOIN horizon_titles t ON t.id = e.title_id WHERE {where_sql}"
        );
        let limit = q.limit.clamp(1, 500);

        struct RawNextEvent {
            event_id: String,
            title_id: String,
            kind: String,
            title: String,
            year: Option<i64>,
            milestone: String,
            premiere_kind: Option<String>,
            season: Option<i32>,
            episode: Option<i32>,
            episode_title: Option<String>,
            release_time_utc: String,
            has_exact_time: i64,
            network: Option<String>,
            genre: Option<String>,
            overview: Option<String>,
            poster_url: Option<String>,
            backdrop_url: Option<String>,
            popularity_users: i64,
            heat_score: i64,
            heat_signals_json: Option<String>,
            show_type: Option<String>,
            language: Option<String>,
            rating: Option<f64>,
            series_status: Option<String>,
            is_streaming: i64,
            is_new_series: i64,
            episode_flags_json: Option<String>,
            imdb_id: Option<String>,
            tmdb_id: Option<i64>,
            tvdb_id: Option<i64>,
            tvmaze_id: Option<i64>,
            primary_source: String,
            source_count: i64,
            confidence: f64,
            pinned_observation_id: Option<String>,
            catalog_item_id: Option<String>,
        }

        self.with_conn_map(
            move |conn| {
                let mut count_stmt = conn
                    .prepare_cached(&count_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let total: usize = count_stmt
                    .query_row(rusqlite::params_from_iter(sql_params.iter()), |r| {
                        r.get::<_, i64>(0)
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))? as usize;

                let mut data_params = sql_params;
                data_params.push(rusqlite::types::Value::Integer(limit as i64));
                let lim_idx = data_params.len();
                data_params.push(rusqlite::types::Value::Integer(
                    i64::try_from(q.offset).unwrap_or(i64::MAX),
                ));
                let off_idx = data_params.len();

                let data_sql = format!(
                    "SELECT e.id, e.title_id, e.kind, t.title, t.year, e.milestone, e.premiere_kind, e.season, e.episode,
                            e.episode_title, e.release_time_utc, e.has_exact_time, t.network, t.genre,
                            COALESCE(e.overview, t.overview), t.poster_url, t.backdrop_url, t.popularity_users,
                            t.heat_score, t.heat_signals_json, t.show_type, t.language, t.rating, t.series_status, t.is_streaming,
                            t.is_new_series, e.episode_flags_json,
                            t.imdb_id, t.tmdb_id, t.tvdb_id, t.tvmaze_id,
                            e.primary_source, e.source_count, e.confidence, e.pinned_observation_id,
                            t.catalog_item_id
                     FROM horizon_events e
                     JOIN horizon_titles t ON t.id = e.title_id
                     WHERE {where_sql}
                     ORDER BY julianday(e.release_time_utc) ASC, t.heat_score DESC, t.title ASC
                     LIMIT ?{lim_idx} OFFSET ?{off_idx}"
                );

                let mut stmt = conn
                    .prepare_cached(&data_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let raw_items = crate::collect_rows(
                    &mut stmt,
                    rusqlite::params_from_iter(data_params.iter()),
                    |row| {
                        Ok(RawNextEvent {
                            event_id: row.get(0)?,
                            title_id: row.get(1)?,
                            kind: row.get(2)?,
                            title: row.get(3)?,
                            year: row.get(4)?,
                            milestone: row.get(5)?,
                            premiere_kind: row.get(6)?,
                            season: row.get(7)?,
                            episode: row.get(8)?,
                            episode_title: row.get(9)?,
                            release_time_utc: row.get(10)?,
                            has_exact_time: row.get(11)?,
                            network: row.get(12)?,
                            genre: row.get(13)?,
                            overview: row.get(14)?,
                            poster_url: row.get(15)?,
                            backdrop_url: row.get(16)?,
                            popularity_users: row.get::<_, i64>(17).unwrap_or(0),
                            heat_score: row.get::<_, i64>(18).unwrap_or(0),
                            heat_signals_json: row.get::<_, Option<String>>(19).ok().flatten(),
                            show_type: row.get(20)?,
                            language: row.get(21)?,
                            rating: row.get(22)?,
                            series_status: row.get(23)?,
                            is_streaming: row.get::<_, i64>(24).unwrap_or(0),
                            is_new_series: row.get::<_, i64>(25).unwrap_or(0),
                            episode_flags_json: row.get::<_, Option<String>>(26).ok().flatten(),
                            imdb_id: row.get(27)?,
                            tmdb_id: row.get(28)?,
                            tvdb_id: row.get(29)?,
                            tvmaze_id: row.get(30)?,
                            primary_source: row.get(31)?,
                            source_count: row.get(32)?,
                            confidence: row.get(33)?,
                            pinned_observation_id: row.get(34)?,
                            catalog_item_id: row.get(35)?,
                        })
                    },
                )?;
                Ok((raw_items, total))
            },
            |(raw_items, total)| {
                let items = raw_items
                    .into_iter()
                    .map(|r| HorizonNextEventView {
                        event_id: r.event_id,
                        title_id: r.title_id,
                        kind: r.kind,
                        title: r.title,
                        year: r.year.map(|y| y as u16),
                        milestone: r.milestone,
                        premiere_kind: r.premiere_kind,
                        season: r.season,
                        episode: r.episode,
                        episode_title: r.episode_title,
                        release_time_utc: parse_dt(r.release_time_utc),
                        has_exact_time: r.has_exact_time != 0,
                        network: r.network,
                        genre: r.genre,
                        overview: r.overview,
                        poster_url: r.poster_url,
                        backdrop_url: r.backdrop_url,
                        popularity_users: r.popularity_users.max(0) as u32,
                        heat_score: r.heat_score.clamp(0, 100) as u32,
                        heat_signals: parse_json_obj(r.heat_signals_json),
                        show_type: r.show_type,
                        language: r.language,
                        rating: r.rating,
                        series_status: r.series_status,
                        is_streaming: r.is_streaming != 0,
                        is_new_series: r.is_new_series != 0,
                        episode_flags: parse_json_str_vec(r.episode_flags_json),
                        imdb_id: r.imdb_id,
                        tmdb_id: r.tmdb_id.map(|v| v as u64),
                        tvdb_id: r.tvdb_id.map(|v| v as u64),
                        tvmaze_id: r.tvmaze_id.map(|v| v as u64),
                        primary_source: r.primary_source,
                        source_count: r.source_count as u32,
                        confidence: r.confidence,
                        pinned_observation_id: r.pinned_observation_id,
                        in_library: r.catalog_item_id.is_some(),
                        catalog_item_id: r.catalog_item_id,
                    })
                    .collect();
                Ok((items, total))
            },
        )
        .await
    }

    pub async fn horizon_list_recent_additions(
        &self,
        q: HorizonRecentQuery,
    ) -> Result<(Vec<HorizonCardView>, usize, Vec<String>, Vec<String>)> {
        let mut clauses = Vec::new();
        if !q.include_ignored {
            clauses.push("t.curation_state != 'ignored'".to_string());
        } else {
            clauses.push("1=1".to_string());
        }
        let mut sql_params: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(ref kind) = q.kind {
            if !kind.is_empty() {
                sql_params.push(rusqlite::types::Value::Text(kind.clone()));
                clauses.push(format!("t.kind = ?{}", sql_params.len()));
            }
        }
        if let Some(ref pk) = q.premiere_kind {
            match pk.trim().to_ascii_lowercase().as_str() {
                "series_premiere" | "new_series" => {
                    clauses.push(
                        "(t.kind = 'tv' AND (t.is_new_series = 1 OR EXISTS (\
                         SELECT 1 FROM horizon_events e \
                         WHERE e.title_id = t.id \
                           AND (e.premiere_kind = 'new_series' OR (e.season = 1 AND e.episode = 1))\
                        )))"
                        .to_string(),
                    );
                }
                "season_premiere" | "returning_season" => {
                    clauses.push(
                        "(t.kind = 'tv' AND EXISTS (\
                         SELECT 1 FROM horizon_events e \
                         WHERE e.title_id = t.id \
                           AND (e.premiere_kind = 'returning_season' OR (e.season > 1 AND e.episode = 1))\
                        ))"
                        .to_string(),
                    );
                }
                "movie" | "movies" => {
                    clauses.push("t.kind = 'movie'".to_string());
                }
                _ => {}
            }
        }
        if let Some(ref genre) = q.genre {
            let g = genre.trim().to_ascii_lowercase();
            if !g.is_empty() {
                sql_params.push(rusqlite::types::Value::Text(format!("%{g}%")));
                clauses.push(format!(
                    "LOWER(COALESCE(t.genre, '')) LIKE ?{}",
                    sql_params.len()
                ));
            }
        }
        if let Some(ref network) = q.network {
            let n = network.trim().to_ascii_lowercase();
            if !n.is_empty() {
                sql_params.push(rusqlite::types::Value::Text(format!("%{n}%")));
                clauses.push(format!(
                    "LOWER(COALESCE(t.network, '')) LIKE ?{}",
                    sql_params.len()
                ));
            }
        }
        if q.in_library_only {
            clauses.push("t.catalog_item_id IS NOT NULL".to_string());
        }
        if q.hide_in_library {
            clauses.push("t.catalog_item_id IS NULL".to_string());
        }
        if let Some(ref search) = q.q {
            let s = search.trim().to_ascii_lowercase();
            if !s.is_empty() {
                sql_params.push(rusqlite::types::Value::Text(format!("%{s}%")));
                let idx = sql_params.len();
                clauses.push(format!(
                    "(LOWER(t.title) LIKE ?{idx} OR LOWER(COALESCE(t.overview, '')) LIKE ?{idx} OR LOWER(COALESCE(t.network, '')) LIKE ?{idx} OR LOWER(COALESCE(t.genre, '')) LIKE ?{idx})"
                ));
            }
        }

        let where_sql = clauses.join(" AND ");
        let count_sql = format!("SELECT COUNT(*) FROM horizon_titles t WHERE {where_sql}");
        let order_sql = match q.sort.as_deref() {
            Some("popularity") => {
                "t.popularity_users DESC, COALESCE(t.source_added_at, t.first_seen_at) DESC, t.title ASC"
            }
            _ => "COALESCE(t.source_added_at, t.first_seen_at) DESC, t.popularity_users DESC, t.title ASC",
        };
        let limit = q.limit.clamp(1, 200);

        self.with_conn_map(
            move |conn| {
                let mut count_stmt = conn
                    .prepare_cached(&count_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let total: usize = count_stmt
                    .query_row(rusqlite::params_from_iter(sql_params.iter()), |r| {
                        r.get::<_, i64>(0)
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))? as usize;

                let mut data_params = sql_params;
                data_params.push(rusqlite::types::Value::Integer(limit as i64));
                let lim_idx = data_params.len();
                data_params.push(rusqlite::types::Value::Integer(
                    i64::try_from(q.offset).unwrap_or(i64::MAX),
                ));
                let off_idx = data_params.len();

                let data_sql = format!(
                    "SELECT {TITLE_SELECT_COLS} FROM horizon_titles t WHERE {where_sql} ORDER BY {order_sql} LIMIT ?{lim_idx} OFFSET ?{off_idx}"
                );
                let mut stmt = conn
                    .prepare_cached(&data_sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let raw_titles = crate::collect_rows(
                    &mut stmt,
                    rusqlite::params_from_iter(data_params.iter()),
                    map_raw_title_row,
                )?;
                let title_ids: Vec<String> = raw_titles.iter().map(|t| t.id.clone()).collect();
                let raw_milestones = load_raw_milestones_for_titles(conn, &title_ids)?;

                let mut raw_networks = Vec::new();
                if let Ok(mut n_stmt) = conn.prepare_cached(
                    "SELECT DISTINCT network FROM horizon_titles WHERE network IS NOT NULL AND network != '' ORDER BY network ASC LIMIT 120",
                ) {
                    if let Ok(rows) = crate::collect_rows(&mut n_stmt, [], |r| r.get::<_, String>(0))
                    {
                        raw_networks = rows;
                    }
                }
                let mut raw_genres = Vec::new();
                if let Ok(mut g_stmt) = conn.prepare_cached(
                    "SELECT DISTINCT genre FROM horizon_titles WHERE genre IS NOT NULL AND genre != '' LIMIT 200",
                ) {
                    if let Ok(rows) = crate::collect_rows(&mut g_stmt, [], |r| r.get::<_, String>(0))
                    {
                        raw_genres = rows;
                    }
                }

                Ok((raw_titles, total, title_ids, raw_milestones, raw_networks, raw_genres))
            },
            |(raw_titles, total, title_ids, raw_milestones, raw_networks, raw_genres)| {
                let mut milestone_map = build_milestones_map(&title_ids, raw_milestones);
                let networks: BTreeSet<String> = raw_networks.into_iter().collect();
                let mut genres = BTreeSet::new();
                for g in raw_genres {
                    for part in g.split([',', '/']) {
                        let p = part.trim();
                        if !p.is_empty() {
                            genres.insert(p.to_string());
                        }
                    }
                }
                let cards = raw_titles
                    .into_iter()
                    .map(build_title_row)
                    .map(|t| {
                        let chips = milestone_map.remove(&t.id).unwrap_or_default();
                        let first = chips.first();
                        HorizonCardView {
                            title_id: t.id,
                            kind: t.kind,
                            title: t.title,
                            year: t.year,
                            genre: t.genre,
                            network: t.network,
                            overview: t.overview,
                            poster_url: t.poster_url,
                            backdrop_url: t.backdrop_url,
                            popularity_users: t.popularity_users,
                            heat_score: t.heat_score,
                            heat_signals: t.heat_signals,
                            show_type: t.show_type,
                            language: t.language,
                            rating: t.rating,
                            series_status: t.series_status,
                            is_streaming: t.is_streaming,
                            air_schedule: t.air_schedule,
                            is_new_series: t.is_new_series,
                            curation_state: t.curation_state,
                            first_seen_at: t.first_seen_at,
                            source_added_at: t.source_added_at,
                            imdb_id: t.imdb_id,
                            tmdb_id: t.tmdb_id,
                            tvdb_id: t.tvdb_id,
                            tvmaze_id: t.tvmaze_id,
                            in_library: t.catalog_item_id.is_some(),
                            catalog_item_id: t.catalog_item_id,
                            premiere_kind: first
                                .and_then(|c| c.premiere_kind.clone())
                                .filter(|pk| pk != "episode")
                                .or_else(|| {
                                    if t.is_new_series {
                                        Some("new_series".into())
                                    } else {
                                        chips.iter().find_map(|c| {
                                            c.premiere_kind
                                                .as_deref()
                                                .filter(|pk| {
                                                    *pk == "new_series" || *pk == "returning_season"
                                                })
                                                .map(str::to_string)
                                                .or_else(|| match (c.season, c.episode) {
                                                    (Some(1), Some(1)) => {
                                                        Some("new_series".into())
                                                    }
                                                    (Some(s), Some(1)) if s > 1 => {
                                                        Some("returning_season".into())
                                                    }
                                                    _ => None,
                                                })
                                        })
                                    }
                                })
                                .or_else(|| first.and_then(|c| c.premiere_kind.clone())),
                            season: first.and_then(|c| c.season),
                            episode: first.and_then(|c| c.episode),
                            episode_title: first.and_then(|c| c.episode_title.clone()),
                            release_time_utc: first.map(|c| c.release_time_utc),
                            has_exact_time: first.is_some_and(|c| c.has_exact_time),
                            milestone: first.map(|c| c.milestone.clone()),
                            primary_source: first.map(|c| c.primary_source.clone()),
                            source_count: first.map(|c| c.source_count).unwrap_or(0),
                            confidence: first.map(|c| c.confidence).unwrap_or(0.0),
                            milestones: chips,
                        }
                    })
                    .collect();

                Ok((
                    cards,
                    total,
                    networks.into_iter().collect(),
                    genres.into_iter().collect(),
                ))
            },
        )
        .await
    }

    pub async fn horizon_list_monthly_premieres(
        &self,
        q: HorizonPremieresQuery,
    ) -> Result<HorizonMonthlyPremieresView> {
        let month = q.month.clamp(1, 12);
        let year = q.year.clamp(1970, 2100);
        let start_nd = NaiveDate::from_ymd_opt(year, month, 1)
            .ok_or_else(|| MonarrError::Parse("invalid month".into()))?;
        let (next_y, next_m) = if month == 12 {
            (year + 1, 1)
        } else {
            (year, month + 1)
        };
        let (prev_y, prev_m) = if month == 1 {
            (year - 1, 12)
        } else {
            (year, month - 1)
        };
        let end_nd = NaiveDate::from_ymd_opt(next_y, next_m, 1)
            .ok_or_else(|| MonarrError::Parse("invalid next month".into()))?;
        let start_utc = Utc.from_utc_datetime(&start_nd.and_hms_opt(0, 0, 0).expect("midnight"));
        let end_utc = Utc.from_utc_datetime(&end_nd.and_hms_opt(0, 0, 0).expect("midnight"));
        let month_label = start_nd.format("%B %Y").to_string();
        let month_str = format!("{year:04}-{month:02}");
        let prev_month = format!("{prev_y:04}-{prev_m:02}");
        let next_month = format!("{next_y:04}-{next_m:02}");

        let mut clauses = vec![
            "t.curation_state != 'ignored'".to_string(),
            "julianday(e.release_time_utc) >= julianday(?1)".to_string(),
            "julianday(e.release_time_utc) < julianday(?2)".to_string(),
            "(e.kind = 'movie' OR e.premiere_kind IN ('new_series', 'returning_season') OR e.episode = 1)".to_string(),
        ];
        let mut sql_params: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Text(start_utc.to_rfc3339()),
            rusqlite::types::Value::Text(end_utc.to_rfc3339()),
        ];

        if let Some(ref kind) = q.kind {
            if !kind.is_empty() {
                sql_params.push(rusqlite::types::Value::Text(kind.clone()));
                clauses.push(format!("e.kind = ?{}", sql_params.len()));
            }
        }
        if let Some(ref milestone) = q.milestone {
            if !milestone.is_empty() {
                sql_params.push(rusqlite::types::Value::Text(milestone.clone()));
                clauses.push(format!("e.milestone = ?{}", sql_params.len()));
            }
        }
        if let Some(ref network) = q.network {
            let n = network.trim().to_ascii_lowercase();
            if !n.is_empty() {
                sql_params.push(rusqlite::types::Value::Text(format!("%{n}%")));
                clauses.push(format!(
                    "LOWER(COALESCE(t.network, '')) LIKE ?{}",
                    sql_params.len()
                ));
            }
        }
        if let Some(ref genre) = q.genre {
            let g = genre.trim().to_ascii_lowercase();
            if !g.is_empty() {
                sql_params.push(rusqlite::types::Value::Text(format!("%{g}%")));
                clauses.push(format!(
                    "LOWER(COALESCE(t.genre, '')) LIKE ?{}",
                    sql_params.len()
                ));
            }
        }
        if let Some(ref language) = q.language {
            let lang = language.trim().to_ascii_lowercase();
            if !lang.is_empty() {
                sql_params.push(rusqlite::types::Value::Text(lang));
                clauses.push(format!(
                    "LOWER(COALESCE(t.language, '')) = ?{}",
                    sql_params.len()
                ));
            }
        }
        if q.hide_in_library {
            clauses.push("t.catalog_item_id IS NULL".to_string());
        }
        if let Some(ref search) = q.q {
            let s = search.trim().to_ascii_lowercase();
            if !s.is_empty() {
                sql_params.push(rusqlite::types::Value::Text(format!("%{s}%")));
                let idx = sql_params.len();
                clauses.push(format!(
                    "(LOWER(t.title) LIKE ?{idx} OR LOWER(COALESCE(e.overview, t.overview, '')) LIKE ?{idx} OR LOWER(COALESCE(t.network, '')) LIKE ?{idx})"
                ));
            }
        }

        let where_sql = clauses.join(" AND ");
        let sql = format!(
            "SELECT e.id, e.title_id, e.kind, t.title, t.year, e.milestone, e.premiere_kind,
                    e.season, e.episode, e.episode_title, e.release_time_utc, e.has_exact_time,
                    t.network, t.genre, COALESCE(e.overview, t.overview), t.poster_url, t.backdrop_url,
                    t.popularity_users, t.heat_score, t.heat_signals_json, t.show_type, t.language, t.rating, t.series_status, t.is_streaming,
                    t.air_schedule, t.is_new_series, t.first_seen_at, t.source_added_at,
                    t.imdb_id, t.tmdb_id, t.tvdb_id, t.tvmaze_id, t.curation_state, t.catalog_item_id,
                    e.primary_source, e.source_count, e.confidence
             FROM horizon_events e
             JOIN horizon_titles t ON t.id = e.title_id
             WHERE {where_sql}
             ORDER BY e.release_time_utc ASC, t.heat_score DESC, t.popularity_users DESC, t.title ASC
             LIMIT 1200"
        );

        struct RawJoinedRow {
            event_id: String,
            title_id: String,
            kind: String,
            title: String,
            year: Option<i64>,
            milestone: String,
            premiere_kind: Option<String>,
            season: Option<i32>,
            episode: Option<i32>,
            episode_title: Option<String>,
            release_time_utc: String,
            has_exact_time: i64,
            network: Option<String>,
            genre: Option<String>,
            overview: Option<String>,
            poster_url: Option<String>,
            backdrop_url: Option<String>,
            popularity_users: i64,
            heat_score: i64,
            heat_signals_json: Option<String>,
            show_type: Option<String>,
            language: Option<String>,
            rating: Option<f64>,
            series_status: Option<String>,
            is_streaming: i64,
            air_schedule: Option<String>,
            is_new_series: i64,
            first_seen_at: String,
            source_added_at: Option<String>,
            imdb_id: Option<String>,
            tmdb_id: Option<i64>,
            tvdb_id: Option<i64>,
            tvmaze_id: Option<i64>,
            curation_state: String,
            catalog_item_id: Option<String>,
            primary_source: String,
            source_count: i64,
            confidence: f64,
        }

        struct JoinedRow {
            event_id: String,
            title_id: String,
            kind: String,
            title: String,
            year: Option<u16>,
            milestone: String,
            premiere_kind: Option<String>,
            season: Option<i32>,
            episode: Option<i32>,
            episode_title: Option<String>,
            release_time_utc: DateTime<Utc>,
            has_exact_time: bool,
            network: Option<String>,
            genre: Option<String>,
            overview: Option<String>,
            poster_url: Option<String>,
            backdrop_url: Option<String>,
            popularity_users: u32,
            heat_score: u32,
            heat_signals: Value,
            show_type: Option<String>,
            language: Option<String>,
            rating: Option<f64>,
            series_status: Option<String>,
            is_streaming: bool,
            air_schedule: Option<String>,
            is_new_series: bool,
            first_seen_at: DateTime<Utc>,
            source_added_at: Option<DateTime<Utc>>,
            imdb_id: Option<String>,
            tmdb_id: Option<u64>,
            tvdb_id: Option<u64>,
            tvmaze_id: Option<u64>,
            curation_state: String,
            catalog_item_id: Option<String>,
            primary_source: String,
            source_count: u32,
            confidence: f64,
        }

        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(&sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                crate::collect_rows(
                    &mut stmt,
                    rusqlite::params_from_iter(sql_params.iter()),
                    |row| {
                        Ok(RawJoinedRow {
                            event_id: row.get(0)?,
                            title_id: row.get(1)?,
                            kind: row.get(2)?,
                            title: row.get(3)?,
                            year: row.get(4)?,
                            milestone: row.get(5)?,
                            premiere_kind: row.get(6)?,
                            season: row.get(7)?,
                            episode: row.get(8)?,
                            episode_title: row.get(9)?,
                            release_time_utc: row.get(10)?,
                            has_exact_time: row.get(11)?,
                            network: row.get(12)?,
                            genre: row.get(13)?,
                            overview: row.get(14)?,
                            poster_url: row.get(15)?,
                            backdrop_url: row.get(16)?,
                            popularity_users: row.get::<_, i64>(17).unwrap_or(0),
                            heat_score: row.get::<_, i64>(18).unwrap_or(0),
                            heat_signals_json: row.get::<_, Option<String>>(19).ok().flatten(),
                            show_type: row.get(20)?,
                            language: row.get(21)?,
                            rating: row.get(22)?,
                            series_status: row.get(23)?,
                            is_streaming: row.get::<_, i64>(24).unwrap_or(0),
                            air_schedule: row.get(25)?,
                            is_new_series: row.get::<_, i64>(26).unwrap_or(0),
                            first_seen_at: row.get(27)?,
                            source_added_at: row.get(28)?,
                            imdb_id: row.get(29)?,
                            tmdb_id: row.get(30)?,
                            tvdb_id: row.get(31)?,
                            tvmaze_id: row.get(32)?,
                            curation_state: row.get(33)?,
                            catalog_item_id: row.get(34)?,
                            primary_source: row.get(35)?,
                            source_count: row.get(36)?,
                            confidence: row.get(37)?,
                        })
                    },
                )
            },
            move |joined_raw| {
                let joined: Vec<JoinedRow> = joined_raw
                    .into_iter()
                    .map(|r| JoinedRow {
                        event_id: r.event_id,
                        title_id: r.title_id,
                        kind: r.kind,
                        title: r.title,
                        year: r.year.map(|y| y as u16),
                        milestone: r.milestone,
                        premiere_kind: r.premiere_kind,
                        season: r.season,
                        episode: r.episode,
                        episode_title: r.episode_title,
                        release_time_utc: parse_dt(r.release_time_utc),
                        has_exact_time: r.has_exact_time != 0,
                        network: r.network,
                        genre: r.genre,
                        overview: r.overview,
                        poster_url: r.poster_url,
                        backdrop_url: r.backdrop_url,
                        popularity_users: r.popularity_users.max(0) as u32,
                        heat_score: r.heat_score.clamp(0, 100) as u32,
                        heat_signals: parse_json_obj(r.heat_signals_json),
                        show_type: r.show_type,
                        language: r.language,
                        rating: r.rating,
                        series_status: r.series_status,
                        is_streaming: r.is_streaming != 0,
                        air_schedule: r.air_schedule,
                        is_new_series: r.is_new_series != 0,
                        first_seen_at: parse_dt(r.first_seen_at),
                        source_added_at: parse_opt_dt(r.source_added_at),
                        imdb_id: r.imdb_id,
                        tmdb_id: r.tmdb_id.map(|v| v as u64),
                        tvdb_id: r.tvdb_id.map(|v| v as u64),
                        tvmaze_id: r.tvmaze_id.map(|v| v as u64),
                        curation_state: r.curation_state,
                        catalog_item_id: r.catalog_item_id,
                        primary_source: r.primary_source,
                        source_count: r.source_count as u32,
                        confidence: r.confidence,
                    })
                    .collect();

                let mut networks = BTreeSet::new();
                let mut genres = BTreeSet::new();
                let mut languages = BTreeSet::new();
                let mut new_tv_map: HashMap<String, HorizonCardView> = HashMap::new();
                let mut ret_tv_map: HashMap<String, HorizonCardView> = HashMap::new();
                let mut movie_map: HashMap<String, HorizonCardView> = HashMap::new();
                let mut movie_order: Vec<String> = Vec::new();
                let mut new_tv_order: Vec<String> = Vec::new();
                let mut ret_tv_order: Vec<String> = Vec::new();

                for r in joined {
                    if let Some(ref net) = r.network {
                        if !net.trim().is_empty() {
                            networks.insert(net.trim().to_string());
                        }
                    }
                    if let Some(ref gen) = r.genre {
                        for part in gen.split([',', '/']) {
                            let p = part.trim();
                            if !p.is_empty() {
                                genres.insert(p.to_string());
                            }
                        }
                    }
                    if let Some(ref lang) = r.language {
                        let l = lang.trim();
                        if !l.is_empty() {
                            languages.insert(l.to_string());
                        }
                    }

                    let chip = HorizonMilestoneChip {
                        event_id: r.event_id.clone(),
                        milestone: r.milestone.clone(),
                        premiere_kind: r.premiere_kind.clone(),
                        season: r.season,
                        episode: r.episode,
                        episode_title: r.episode_title.clone(),
                        release_time_utc: r.release_time_utc,
                        has_exact_time: r.has_exact_time,
                        primary_source: r.primary_source.clone(),
                        source_count: r.source_count,
                        confidence: r.confidence,
                    };

                    if r.kind == "tv" {
                        let is_new = r.premiere_kind.as_deref() == Some("new_series")
                            || (r.season == Some(1) && r.episode == Some(1))
                            // The title keeps this mark after its first season.
                            || (r.is_new_series && r.season.is_none() && r.episode == Some(1));
                        let is_returning = !is_new
                            && (r.premiere_kind.as_deref() == Some("returning_season")
                                || (r.season.unwrap_or(0) > 1 && r.episode == Some(1)));

                        if !is_new && !is_returning {
                            continue;
                        }

                        let (target_map, target_order) = if is_new {
                            (&mut new_tv_map, &mut new_tv_order)
                        } else {
                            (&mut ret_tv_map, &mut ret_tv_order)
                        };

                        if let Some(card) = target_map.get_mut(&r.title_id) {
                            card.milestones.push(chip);
                        } else {
                            target_order.push(r.title_id.clone());
                            target_map.insert(
                                r.title_id.clone(),
                                HorizonCardView {
                                    title_id: r.title_id,
                                    kind: r.kind,
                                    title: r.title,
                                    year: r.year,
                                    genre: r.genre,
                                    network: r.network,
                                    overview: r.overview,
                                    poster_url: r.poster_url,
                                    backdrop_url: r.backdrop_url,
                                    popularity_users: r.popularity_users,
                                    heat_score: r.heat_score,
                                    heat_signals: r.heat_signals,
                                    show_type: r.show_type,
                                    language: r.language,
                                    rating: r.rating,
                                    series_status: r.series_status,
                                    is_streaming: r.is_streaming,
                                    air_schedule: r.air_schedule,
                                    is_new_series: is_new,
                                    curation_state: r.curation_state,
                                    first_seen_at: r.first_seen_at,
                                    source_added_at: r.source_added_at,
                                    imdb_id: r.imdb_id,
                                    tmdb_id: r.tmdb_id,
                                    tvdb_id: r.tvdb_id,
                                    tvmaze_id: r.tvmaze_id,
                                    in_library: r.catalog_item_id.is_some(),
                                    catalog_item_id: r.catalog_item_id,
                                    premiere_kind: Some(
                                        if is_new {
                                            "new_series"
                                        } else {
                                            "returning_season"
                                        }
                                        .to_string(),
                                    ),
                                    season: r.season,
                                    episode: r.episode,
                                    episode_title: r.episode_title,
                                    release_time_utc: Some(r.release_time_utc),
                                    has_exact_time: r.has_exact_time,
                                    milestone: Some(r.milestone),
                                    primary_source: Some(r.primary_source),
                                    source_count: r.source_count,
                                    confidence: r.confidence,
                                    milestones: vec![chip],
                                },
                            );
                        }
                    } else if r.kind == "movie" {
                        if let Some(card) = movie_map.get_mut(&r.title_id) {
                            card.milestones.push(chip);
                        } else {
                            movie_order.push(r.title_id.clone());
                            movie_map.insert(
                                r.title_id.clone(),
                                HorizonCardView {
                                    title_id: r.title_id,
                                    kind: r.kind,
                                    title: r.title,
                                    year: r.year,
                                    genre: r.genre,
                                    network: r.network,
                                    overview: r.overview,
                                    poster_url: r.poster_url,
                                    backdrop_url: r.backdrop_url,
                                    popularity_users: r.popularity_users,
                                    heat_score: r.heat_score,
                                    heat_signals: r.heat_signals,
                                    show_type: r.show_type,
                                    language: r.language,
                                    rating: r.rating,
                                    series_status: r.series_status,
                                    is_streaming: r.is_streaming,
                                    air_schedule: r.air_schedule,
                                    is_new_series: false,
                                    curation_state: r.curation_state,
                                    first_seen_at: r.first_seen_at,
                                    source_added_at: r.source_added_at,
                                    imdb_id: r.imdb_id,
                                    tmdb_id: r.tmdb_id,
                                    tvdb_id: r.tvdb_id,
                                    tvmaze_id: r.tvmaze_id,
                                    in_library: r.catalog_item_id.is_some(),
                                    catalog_item_id: r.catalog_item_id,
                                    premiere_kind: Some(r.milestone.clone()),
                                    season: None,
                                    episode: None,
                                    episode_title: None,
                                    release_time_utc: Some(r.release_time_utc),
                                    has_exact_time: r.has_exact_time,
                                    milestone: Some(r.milestone),
                                    primary_source: Some(r.primary_source),
                                    source_count: r.source_count,
                                    confidence: r.confidence,
                                    milestones: vec![chip],
                                },
                            );
                        }
                    }
                }

                let mut new_tv: Vec<HorizonCardView> = new_tv_order
                    .into_iter()
                    .filter_map(|id| new_tv_map.remove(&id))
                    .collect();
                let mut returning_tv: Vec<HorizonCardView> = ret_tv_order
                    .into_iter()
                    .filter_map(|id| ret_tv_map.remove(&id))
                    .collect();
                let mut movies: Vec<HorizonCardView> = movie_order
                    .into_iter()
                    .filter_map(|id| movie_map.remove(&id))
                    .collect();

                if q.sort.as_deref() == Some("popularity") {
                    let cmp_pop = |a: &HorizonCardView, b: &HorizonCardView| {
                        b.popularity_users
                            .cmp(&a.popularity_users)
                            .then_with(|| a.release_time_utc.cmp(&b.release_time_utc))
                            .then_with(|| a.title.cmp(&b.title))
                    };
                    new_tv.sort_by(cmp_pop);
                    returning_tv.sort_by(cmp_pop);
                    movies.sort_by(cmp_pop);
                }

                Ok(HorizonMonthlyPremieresView {
                    month: month_str,
                    month_label,
                    prev_month,
                    next_month,
                    new_tv,
                    returning_tv,
                    movies,
                    available_networks: networks.into_iter().collect(),
                    available_genres: genres.into_iter().collect(),
                    available_languages: languages.into_iter().collect(),
                })
            },
        )
        .await
    }

    pub async fn horizon_upsert_conflict(&self, row: &HorizonConflictRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| exec_horizon_upsert_conflict(conn, &row))
            .await
    }

    pub async fn horizon_list_conflicts(
        &self,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<HorizonConflictRow>> {
        let status = status.map(str::to_string);
        let limit = limit.clamp(1, 500) as i64;
        self.with_conn_map(
            move |conn| {
                if let Some(st) = status.filter(|s| !s.is_empty() && s != "all") {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT id, conflict_kind, status, title_id, event_id, summary,
                                    observation_ids_json, candidate_title_ids_json, resolution_json,
                                    created_at, updated_at
                             FROM horizon_conflicts WHERE status = ?1
                             ORDER BY created_at DESC LIMIT ?2",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    crate::collect_rows(&mut stmt, params![st, limit], map_raw_conflict_row)
                } else {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT id, conflict_kind, status, title_id, event_id, summary,
                                    observation_ids_json, candidate_title_ids_json, resolution_json,
                                    created_at, updated_at
                             FROM horizon_conflicts
                             ORDER BY CASE status WHEN 'open' THEN 0 ELSE 1 END, created_at DESC LIMIT ?1",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    crate::collect_rows(&mut stmt, params![limit], map_raw_conflict_row)
                }
            },
            |raw| Ok(raw.into_iter().map(build_conflict_row).collect()),
        )
        .await
    }

    /// Open conflicts for the curator: those never asked about first, then the ones
    /// asked about longest ago. Previews do not count, so that a real run after a
    /// preview gets the same conflicts.
    pub async fn horizon_list_conflicts_to_curate(
        &self,
        limit: usize,
    ) -> Result<Vec<HorizonConflictRow>> {
        let limit = limit.clamp(1, 500) as i64;
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT c.id, c.conflict_kind, c.status, c.title_id, c.event_id, c.summary,
                                c.observation_ids_json, c.candidate_title_ids_json, c.resolution_json,
                                c.created_at, c.updated_at
                         FROM horizon_conflicts c
                         LEFT JOIN (
                             SELECT conflict_id, MAX(id) AS last_asked FROM horizon_audit_log
                             WHERE outcome != 'dry_run_preview'
                               AND COALESCE(json_extract(detail_json, '$.dry_run'), 0) = 0
                             GROUP BY conflict_id
                         ) a ON a.conflict_id = c.id
                         WHERE c.status = 'open'
                         ORDER BY COALESCE(a.last_asked, 0) ASC, c.created_at DESC LIMIT ?1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                crate::collect_rows(&mut stmt, params![limit], map_raw_conflict_row)
            },
            |raw| Ok(raw.into_iter().map(build_conflict_row).collect()),
        )
        .await
    }

    pub async fn horizon_get_conflict(&self, id: &str) -> Result<Option<HorizonConflictRow>> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, conflict_kind, status, title_id, event_id, summary,
                        observation_ids_json, candidate_title_ids_json, resolution_json,
                        created_at, updated_at
                 FROM horizon_conflicts WHERE id = ?1",
                params![id],
                map_conflict_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn horizon_resolve_conflict(
        &self,
        id: &str,
        new_status: &str,
        resolution: &Value,
    ) -> Result<()> {
        let id = id.to_string();
        let new_status = new_status.to_string();
        let res_str =
            serde_json::to_string(resolution).map_err(|e| MonarrError::Database(e.to_string()))?;
        self.with_conn(move |conn| {
            let changed = conn
                .execute(
                    "UPDATE horizon_conflicts
                     SET status = ?2, resolution_json = ?3, updated_at = ?4
                     WHERE id = ?1",
                    params![id, new_status, res_str, Utc::now().to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if changed == 0 {
                return Err(MonarrError::NotFound(format!(
                    "horizon conflict '{id}' not found"
                )));
            }
            Ok(())
        })
        .await
    }

    pub async fn horizon_get_source_state(
        &self,
        source: &str,
    ) -> Result<Option<HorizonSourceStateRow>> {
        let source = source.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT source, etag, last_modified, last_sync_at, last_success_at,
                        last_item_count, consecutive_failures, last_error
                 FROM horizon_source_state WHERE source = ?1",
                params![source],
                |row| {
                    Ok(HorizonSourceStateRow {
                        source: row.get(0)?,
                        etag: row.get(1)?,
                        last_modified: row.get(2)?,
                        last_sync_at: parse_opt_dt(row.get(3)?),
                        last_success_at: parse_opt_dt(row.get(4)?),
                        last_item_count: row.get::<_, i64>(5)? as u32,
                        consecutive_failures: row.get::<_, i64>(6)? as u32,
                        last_error: row.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn horizon_list_source_states(&self) -> Result<Vec<HorizonSourceStateRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT source, etag, last_modified, last_sync_at, last_success_at,
                            last_item_count, consecutive_failures, last_error
                     FROM horizon_source_state ORDER BY source ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(HorizonSourceStateRow {
                        source: row.get(0)?,
                        etag: row.get(1)?,
                        last_modified: row.get(2)?,
                        last_sync_at: parse_opt_dt(row.get(3)?),
                        last_success_at: parse_opt_dt(row.get(4)?),
                        last_item_count: row.get::<_, i64>(5)? as u32,
                        consecutive_failures: row.get::<_, i64>(6)? as u32,
                        last_error: row.get(7)?,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn horizon_record_source_state(&self, row: &HorizonSourceStateRow) -> Result<()> {
        let row = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO horizon_source_state (
                    source, etag, last_modified, last_sync_at, last_success_at,
                    last_item_count, consecutive_failures, last_error
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                ON CONFLICT(source) DO UPDATE SET
                    etag = COALESCE(excluded.etag, horizon_source_state.etag),
                    last_modified = COALESCE(excluded.last_modified, horizon_source_state.last_modified),
                    last_sync_at = excluded.last_sync_at,
                    last_success_at = COALESCE(excluded.last_success_at, horizon_source_state.last_success_at),
                    last_item_count = excluded.last_item_count,
                    consecutive_failures = excluded.consecutive_failures,
                    last_error = excluded.last_error",
                params![
                    row.source,
                    row.etag,
                    row.last_modified,
                    row.last_sync_at.map(|d| d.to_rfc3339()),
                    row.last_success_at.map(|d| d.to_rfc3339()),
                    row.last_item_count as i64,
                    row.consecutive_failures as i64,
                    row.last_error,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn horizon_append_audit(
        &self,
        conflict_id: Option<&str>,
        actor: &str,
        decision: &str,
        outcome: &str,
        confidence: Option<f64>,
        reasoning: Option<&str>,
        detail_json: &Value,
    ) -> Result<()> {
        let conflict_id = conflict_id.map(str::to_string);
        let actor = actor.to_string();
        let decision = decision.to_string();
        let outcome = outcome.to_string();
        let reasoning = reasoning.map(str::to_string);
        let detail_str =
            serde_json::to_string(detail_json).map_err(|e| MonarrError::Database(e.to_string()))?;
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO horizon_audit_log (
                    conflict_id, actor, decision, outcome, confidence, reasoning, detail_json, created_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    conflict_id,
                    actor,
                    decision,
                    outcome,
                    confidence,
                    reasoning,
                    detail_str,
                    Utc::now().to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn horizon_list_audit(&self, limit: usize) -> Result<Vec<HorizonAuditRow>> {
        let limit = limit.clamp(1, 500) as i64;
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, conflict_id, actor, decision, outcome, confidence, reasoning, detail_json, created_at
                     FROM horizon_audit_log ORDER BY id DESC LIMIT ?1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![limit], |row| {
                    let detail_str: String = row.get(7)?;
                    Ok(HorizonAuditRow {
                        id: row.get(0)?,
                        conflict_id: row.get(1)?,
                        actor: row.get(2)?,
                        decision: row.get(3)?,
                        outcome: row.get(4)?,
                        confidence: row.get(5)?,
                        reasoning: row.get(6)?,
                        detail_json: serde_json::from_str(&detail_str).unwrap_or(Value::Null),
                        created_at: parse_dt(row.get(8)?),
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn horizon_stats(&self) -> Result<HorizonStats> {
        let now_str = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            let titles_total: i64 = conn
                .query_row("SELECT COUNT(*) FROM horizon_titles", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let tv_titles: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM horizon_titles WHERE kind = 'tv'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let movie_titles: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM horizon_titles WHERE kind = 'movie'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let upcoming_events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM horizon_events WHERE release_time_utc >= ?1",
                    params![now_str],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let open_conflicts: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM horizon_conflicts WHERE status = 'open'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let in_library_titles: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM horizon_titles WHERE catalog_item_id IS NOT NULL",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(HorizonStats {
                titles_total: titles_total as u64,
                tv_titles: tv_titles as u64,
                movie_titles: movie_titles as u64,
                upcoming_events: upcoming_events as u64,
                open_conflicts: open_conflicts as u64,
                in_library_titles: in_library_titles as u64,
            })
        })
        .await
    }

    /// Link `horizon_titles.catalog_item_id` against existing `catalog_items` by external IDs or normalized title.
    /// Optionally enriches `catalog_items.metadata_json["horizon"]` when `write_catalog_metadata` is true.
    pub async fn horizon_link_catalog_items(&self, write_catalog_metadata: bool) -> Result<usize> {
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let linked = exec_horizon_link_catalog_items(&tx, write_catalog_metadata)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(linked)
        })
        .await
    }

    pub async fn horizon_merge_titles(
        &self,
        source_title_id: &str,
        target_title_id: &str,
    ) -> Result<()> {
        if source_title_id == target_title_id {
            return Ok(());
        }
        let src = source_title_id.to_string();
        let dst = target_title_id.to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let dst_exists: Option<String> = tx
                .query_row(
                    "SELECT id FROM horizon_titles WHERE id = ?1",
                    params![dst],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if dst_exists.is_none() {
                return Err(MonarrError::NotFound(format!(
                    "target horizon title '{dst}' not found"
                )));
            }
            // Event ids start with their title's id. The next sync looks for the target's.
            let moved_id = |column: &str| {
                format!(
                    "CASE WHEN substr({column}, 1, length(?1) + 1) = ?1 || ':'
                          THEN ?2 || substr({column}, length(?1) + 1) ELSE {column} END"
                )
            };
            let event_id = moved_id("event_id");
            for sql in [
                // Without these ids the next sync would not recognise the source title.
                "UPDATE horizon_titles AS d
                 SET year = COALESCE(d.year, s.year),
                     imdb_id = COALESCE(NULLIF(d.imdb_id, ''), s.imdb_id),
                     tmdb_id = COALESCE(d.tmdb_id, s.tmdb_id),
                     tvdb_id = COALESCE(d.tvdb_id, s.tvdb_id),
                     tvmaze_id = COALESCE(d.tvmaze_id, s.tvmaze_id),
                     network = COALESCE(d.network, s.network),
                     genre = COALESCE(d.genre, s.genre),
                     overview = COALESCE(NULLIF(d.overview, ''), s.overview),
                     poster_url = COALESCE(NULLIF(d.poster_url, ''), s.poster_url),
                     backdrop_url = COALESCE(NULLIF(d.backdrop_url, ''), s.backdrop_url),
                     popularity_users = MAX(d.popularity_users, s.popularity_users),
                     catalog_item_id = COALESCE(d.catalog_item_id, s.catalog_item_id)
                 FROM horizon_titles AS s
                 WHERE s.id = ?1 AND d.id = ?2"
                    .to_string(),
                format!(
                    "UPDATE horizon_observations
                     SET matched_title_id = ?2, matched_event_id = {}
                     WHERE matched_title_id = ?1",
                    moved_id("matched_event_id")
                ),
                format!(
                    "UPDATE OR IGNORE horizon_events SET title_id = ?2, id = {}
                     WHERE title_id = ?1",
                    moved_id("id")
                ),
                format!(
                    "UPDATE OR IGNORE horizon_conflicts
                     SET id = 'conf:date:' || {event_id}, title_id = ?2, event_id = {event_id}
                     WHERE conflict_kind = 'date_discrepancy' AND title_id = ?1"
                ),
            ] {
                tx.execute(&sql, params![src, dst])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            for sql in [
                "DELETE FROM horizon_conflicts
                 WHERE conflict_kind = 'date_discrepancy' AND title_id = ?1",
                "DELETE FROM horizon_titles WHERE id = ?1",
            ] {
                tx.execute(sql, params![src])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn horizon_cleanup_synthetic_overviews(&self) -> Result<(usize, usize)> {
        const COND_OVERVIEW: &str = "(LOWER(overview) LIKE '%pogdesign countdown:%' \
            OR LOWER(overview) LIKE '%(via http%' \
            OR LOWER(overview) LIKE '%btn series (%' \
            OR LOWER(overview) LIKE '%font/bbrbr%' \
            OR LOWER(overview) LIKE '%/font/b%' \
            OR LOWER(overview) LIKE '%bfont color=%')";
        const COND_EXCERPT: &str = "(LOWER(excerpt) LIKE '%pogdesign countdown:%' \
            OR LOWER(excerpt) LIKE '%(via http%' \
            OR LOWER(excerpt) LIKE '%btn series (%' \
            OR LOWER(excerpt) LIKE '%font/bbrbr%' \
            OR LOWER(excerpt) LIKE '%/font/b%' \
            OR LOWER(excerpt) LIKE '%bfont color=%')";
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let titles_cleared = tx
                .execute(
                    &format!(
                        "UPDATE horizon_titles SET overview = NULL WHERE overview IS NOT NULL AND {COND_OVERVIEW}"
                    ),
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let events_cleared = tx
                .execute(
                    &format!(
                        "UPDATE horizon_events SET overview = NULL WHERE overview IS NOT NULL AND {COND_OVERVIEW}"
                    ),
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let _obs_cleared = tx
                .execute(
                    &format!(
                        "UPDATE horizon_observations SET excerpt = NULL WHERE excerpt IS NOT NULL AND {COND_EXCERPT}"
                    ),
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((titles_cleared, events_cleared))
        })
        .await
    }

    pub async fn horizon_list_titles_for_tmdb_enrichment(
        &self,
        limit: usize,
    ) -> Result<Vec<HorizonTitleRow>> {
        let limit = limit.clamp(1, 5000) as i64;
        let window_start = (Utc::now() - chrono::Duration::days(2)).to_rfc3339();
        self.with_conn_map(
            move |conn| {
                let sql = format!(
                    "SELECT {TITLE_SELECT_COLS} FROM horizon_titles t
                     WHERE t.curation_state != 'ignored'
                       AND (
                           t.poster_url IS NULL OR t.poster_url = '' OR t.poster_url LIKE '%pogd.es%'
                           OR t.tmdb_id IS NULL
                           OR t.overview IS NULL OR t.overview = ''
                       )
                     ORDER BY
                       CASE WHEN EXISTS (
                           SELECT 1 FROM horizon_events e
                           WHERE e.title_id = t.id AND julianday(e.release_time_utc) >= julianday(?1)
                       ) THEN 0 ELSE 1 END ASC,
                       CASE WHEN t.kind = 'movie' THEN 0 ELSE 1 END ASC,
                       CASE WHEN EXISTS (
                           SELECT 1 FROM horizon_events e
                           WHERE e.title_id = t.id AND julianday(e.release_time_utc) >= julianday(?1)
                             AND (e.premiere_kind IN ('new_series', 'returning_season') OR e.episode = 1)
                       ) THEN 0 ELSE 1 END ASC,
                       CASE WHEN t.poster_url IS NULL OR t.poster_url = '' THEN 0 ELSE 1 END ASC,
                       t.heat_score DESC,
                       t.popularity_users DESC,
                       COALESCE(t.source_added_at, t.first_seen_at) DESC
                     LIMIT ?2"
                );
                let mut stmt = conn
                    .prepare_cached(&sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                crate::collect_rows(&mut stmt, params![window_start, limit], map_raw_title_row)
            },
            |raw| Ok(raw.into_iter().map(build_title_row).collect()),
        )
        .await
    }

    pub async fn horizon_apply_tmdb_enrichment(&self, patch: HorizonTmdbEnrichment) -> Result<()> {
        let now_s = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE horizon_titles
                 SET tmdb_id = COALESCE(tmdb_id, ?2),
                     imdb_id = COALESCE(NULLIF(imdb_id, ''), ?3),
                     poster_url = CASE
                         WHEN ?4 IS NOT NULL AND (poster_url IS NULL OR poster_url = '' OR poster_url LIKE '%pogd.es%')
                         THEN ?4 ELSE poster_url END,
                     backdrop_url = CASE
                         WHEN ?5 IS NOT NULL AND (backdrop_url IS NULL OR backdrop_url = '' OR backdrop_url LIKE '%pogd.es%')
                         THEN ?5 ELSE backdrop_url END,
                     overview = COALESCE(NULLIF(overview, ''), ?6),
                     rating = COALESCE(rating, ?7),
                     genre = COALESCE(NULLIF(genre, ''), ?8),
                     year = COALESCE(year, ?9),
                     language = COALESCE(NULLIF(language, ''), ?10),
                     updated_at = ?11
                 WHERE id = ?1",
                params![
                    patch.title_id,
                    patch.tmdb_id.map(|v| v as i64),
                    patch.imdb_id,
                    patch.poster_url,
                    patch.backdrop_url,
                    patch.overview,
                    patch.rating,
                    patch.genre,
                    patch.year.map(|y| y as i64),
                    patch.language,
                    now_s,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }
}

pub fn normalize_title_key(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    let mut cleaned = String::with_capacity(lower.len());
    let mut prev_space = false;
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() {
            cleaned.push(ch);
            prev_space = false;
        } else if !prev_space && !cleaned.is_empty() {
            cleaned.push(' ');
            prev_space = true;
        }
    }
    let trimmed = cleaned.trim();
    let stripped = trimmed
        .strip_prefix("the ")
        .or_else(|| trimmed.strip_prefix("a "))
        .or_else(|| trimmed.strip_prefix("an "))
        .unwrap_or(trimmed);
    stripped.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[tokio::test]
    async fn recent_additions_filters_by_premiere_kind() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc.with_ymd_and_hms(2026, 12, 5, 12, 0, 0).unwrap();

        let mk_title = |id: &str, kind: &str, title: &str, is_new: bool| HorizonTitleRow {
            id: id.into(),
            kind: kind.into(),
            title: title.into(),
            normalized_title: normalize_title_key(title),
            year: Some(2026),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            network: None,
            genre: None,
            overview: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 10,
            heat_score: 50,
            heat_signals: serde_json::json!({}),
            show_type: None,
            language: None,
            rating: None,
            series_status: None,
            is_streaming: false,
            air_schedule: None,
            is_new_series: is_new,
            first_seen_at: now,
            source_added_at: Some(now),
            status: "upcoming".into(),
            curation_state: "active".into(),
            catalog_item_id: None,
            updated_at: now,
        };

        db.horizon_upsert_title(&mk_title("tv:new", "tv", "Brand New Show", true))
            .await
            .unwrap();
        db.horizon_upsert_title(&mk_title("tv:s1e1", "tv", "Pilot Without Flag", false))
            .await
            .unwrap();
        db.horizon_upsert_event(&HorizonEventRow {
            id: "tv:s1e1:s01e01".into(),
            title_id: "tv:s1e1".into(),
            kind: "tv".into(),
            milestone: "episode_air".into(),
            premiere_kind: None,
            season: Some(1),
            episode: Some(1),
            episode_title: None,
            release_time_utc: now,
            has_exact_time: false,
            overview: None,
            episode_flags: vec![],
            primary_source: "tvmaze".into(),
            source_count: 1,
            confidence: 0.9,
            pinned_observation_id: None,
            updated_at: now,
        })
        .await
        .unwrap();

        db.horizon_upsert_title(&mk_title("tv:ret", "tv", "Returning Show", false))
            .await
            .unwrap();
        db.horizon_upsert_event(&HorizonEventRow {
            id: "tv:ret:s03e01".into(),
            title_id: "tv:ret".into(),
            kind: "tv".into(),
            milestone: "episode_air".into(),
            premiere_kind: Some("returning_season".into()),
            season: Some(3),
            episode: Some(1),
            episode_title: None,
            release_time_utc: now,
            has_exact_time: false,
            overview: None,
            episode_flags: vec![],
            primary_source: "tvmaze".into(),
            source_count: 1,
            confidence: 0.9,
            pinned_observation_id: None,
            updated_at: now,
        })
        .await
        .unwrap();

        db.horizon_upsert_title(&mk_title("movie:m1", "movie", "Winter Film", false))
            .await
            .unwrap();

        let (series, _, _, _) = db
            .horizon_list_recent_additions(HorizonRecentQuery {
                premiere_kind: Some("series_premiere".into()),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        let series_ids: Vec<&str> = series.iter().map(|c| c.title_id.as_str()).collect();
        assert!(series_ids.contains(&"tv:new"));
        assert!(series_ids.contains(&"tv:s1e1"));
        assert_eq!(series_ids.len(), 2);

        let (season, _, _, _) = db
            .horizon_list_recent_additions(HorizonRecentQuery {
                premiere_kind: Some("season_premiere".into()),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(season.len(), 1);
        assert_eq!(season[0].title_id, "tv:ret");

        let (movies, _, _, _) = db
            .horizon_list_recent_additions(HorizonRecentQuery {
                premiere_kind: Some("movie".into()),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(movies.len(), 1);
        assert_eq!(movies[0].title_id, "movie:m1");
    }

    #[tokio::test]
    async fn horizon_self_merge_preserves_title_and_events_and_clamps_offset() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        db.horizon_upsert_title(&HorizonTitleRow {
            id: "tv:self".into(),
            kind: "tv".into(),
            title: "Self Merge".into(),
            normalized_title: "self merge".into(),
            year: Some(2026),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            network: None,
            genre: None,
            overview: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 0,
            heat_score: 0,
            heat_signals: serde_json::json!({}),
            show_type: None,
            language: None,
            rating: None,
            series_status: None,
            is_streaming: false,
            air_schedule: None,
            is_new_series: false,
            first_seen_at: now,
            source_added_at: None,
            status: "upcoming".into(),
            curation_state: "active".into(),
            catalog_item_id: None,
            updated_at: now,
        })
        .await
        .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO horizon_events (
                    id, title_id, kind, milestone, release_time_utc, has_exact_time,
                    primary_source, source_count, confidence, updated_at
                 ) VALUES ('ev-self', 'tv:self', 'tv', 'premiere', '2026-06-01T00:00:00Z', 1, 'test', 1, 1.0, '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        db.horizon_merge_titles("tv:self", "tv:self").await.unwrap();
        let ev_count: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM horizon_events WHERE title_id = 'tv:self'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(ev_count, 1);

        let (rows, _) = db
            .horizon_list_next_events(HorizonNextQuery {
                offset: usize::MAX,
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn horizon_tmdb_language_backfill_and_premieres_language_filter() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
        let mk_title = |id: &str, title: &str, lang: Option<&str>| HorizonTitleRow {
            id: id.into(),
            kind: "tv".into(),
            title: title.into(),
            normalized_title: normalize_title_key(title),
            year: Some(2026),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            network: Some("Netflix".into()),
            genre: Some("Drama".into()),
            overview: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 0,
            heat_score: 50,
            heat_signals: serde_json::json!({}),
            show_type: None,
            language: lang.map(str::to_string),
            rating: None,
            series_status: None,
            is_streaming: true,
            air_schedule: None,
            is_new_series: true,
            first_seen_at: now,
            source_added_at: None,
            status: "upcoming".into(),
            curation_state: "active".into(),
            catalog_item_id: None,
            updated_at: now,
        };
        let mk_ev = |id: &str, tid: &str| HorizonEventRow {
            id: id.into(),
            title_id: tid.into(),
            kind: "tv".into(),
            milestone: "episode_air".into(),
            premiere_kind: Some("new_series".into()),
            season: Some(1),
            episode: Some(1),
            episode_title: None,
            release_time_utc: now,
            has_exact_time: false,
            overview: None,
            episode_flags: vec![],
            primary_source: "tvmaze".into(),
            source_count: 1,
            confidence: 0.9,
            pinned_observation_id: None,
            updated_at: now,
        };

        db.horizon_upsert_title(&mk_title("tv:untagged", "Untagged Show", None))
            .await
            .unwrap();
        db.horizon_upsert_title(&mk_title("tv:ja", "Tokyo Show", Some("ja")))
            .await
            .unwrap();
        db.horizon_upsert_event(&mk_ev("ev:1", "tv:untagged"))
            .await
            .unwrap();
        db.horizon_upsert_event(&mk_ev("ev:2", "tv:ja"))
            .await
            .unwrap();

        // Backfills missing language without overwriting existing language.
        db.horizon_apply_tmdb_enrichment(HorizonTmdbEnrichment {
            title_id: "tv:untagged".into(),
            language: Some("en".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        db.horizon_apply_tmdb_enrichment(HorizonTmdbEnrichment {
            title_id: "tv:ja".into(),
            language: Some("en".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(
            db.horizon_get_title("tv:untagged")
                .await
                .unwrap()
                .unwrap()
                .language
                .as_deref(),
            Some("en")
        );
        assert_eq!(
            db.horizon_get_title("tv:ja")
                .await
                .unwrap()
                .unwrap()
                .language
                .as_deref(),
            Some("ja")
        );

        let all = db
            .horizon_list_monthly_premieres(HorizonPremieresQuery {
                year: 2026,
                month: 12,
                kind: None,
                milestone: None,
                network: None,
                genre: None,
                language: None,
                hide_in_library: false,
                sort: None,
                q: None,
            })
            .await
            .unwrap();
        assert_eq!(all.available_languages, vec!["en", "ja"]);
        assert_eq!(all.new_tv.len(), 2);

        let only_en = db
            .horizon_list_monthly_premieres(HorizonPremieresQuery {
                year: 2026,
                month: 12,
                kind: None,
                milestone: None,
                network: None,
                genre: None,
                language: Some("EN".into()),
                hide_in_library: false,
                sort: None,
                q: None,
            })
            .await
            .unwrap();
        assert_eq!(only_en.new_tv.len(), 1);
        assert_eq!(only_en.new_tv[0].title_id, "tv:untagged");

        // SQL metacharacters are bound as text parameters and return empty cleanly.
        let sqli = db
            .horizon_list_monthly_premieres(HorizonPremieresQuery {
                year: 2026,
                month: 12,
                kind: None,
                milestone: None,
                network: None,
                genre: None,
                language: Some("' OR '1'='1".into()),
                hide_in_library: false,
                sort: None,
                q: None,
            })
            .await
            .unwrap();
        assert!(sqli.new_tv.is_empty());
    }
}
