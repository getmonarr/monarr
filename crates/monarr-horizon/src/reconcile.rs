use crate::sources::{EpguidesEntry, RawSighting};
use chrono::{Duration, Utc};
use monarr_core::Result;
use monarr_db::horizon::{
    normalize_title_key, HorizonConflictRow, HorizonEventRow, HorizonObservationRow,
    HorizonTitleRow,
};
use monarr_db::Database;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

#[derive(Debug, Default, serde::Serialize)]
pub struct ReconcileSummary {
    pub observations_upserted: usize,
    pub titles_touched: usize,
    pub events_upserted: usize,
    pub conflicts_opened: usize,
    pub library_linked: usize,
}

static TRAILING_YEAR_RE: OnceLock<Regex> = OnceLock::new();

pub fn source_authority_weight(source: &str, kind: &str, milestone: &str) -> f64 {
    match (kind, milestone, source) {
        ("tv", "episode_air", "tvmaze") => 0.90,
        ("tv", "episode_air", "tvdb") => 0.88,
        ("tv", "episode_air", "pogdesign") => 0.85,
        ("tv", "episode_air", "tmdb") => 0.80,
        ("tv", "episode_air", "epguides") => 0.70,
        ("tv", "episode_air", "wikipedia") => 0.65,

        ("movie", "digital", "dvdsreleasedates") => 0.90,
        ("movie", "digital", "tmdb") => 0.85,
        ("movie", "digital", "wikipedia") => 0.70,

        ("movie", "physical_4k" | "physical_bluray", "bluray_rss") => 0.92,
        ("movie", "physical_4k" | "physical_bluray", "dvdsreleasedates") => 0.88,
        ("movie", "physical_4k" | "physical_bluray", "tmdb") => 0.80,

        ("movie", "theatrical", "the_numbers") => 0.90,
        ("movie", "theatrical", "tmdb") => 0.88,
        ("movie", "theatrical", "dvdsreleasedates") => 0.82,
        ("movie", "theatrical", "wikipedia") => 0.75,

        ("movie", "streaming", "tmdb") => 0.88,
        ("movie", "streaming", "the_numbers") => 0.85,
        ("movie", "streaming", "wikipedia") => 0.80,
        ("movie", "streaming", "dvdsreleasedates") => 0.78,

        _ => 0.65,
    }
}

pub fn clean_title_and_year(
    raw: &str,
    existing_year: Option<u16>,
) -> (String, String, Option<u16>) {
    let yr_re = TRAILING_YEAR_RE
        .get_or_init(|| Regex::new(r"\s*\((\d{4})\)\s*$").expect("valid trailing year regex"));
    let extracted_year = yr_re
        .captures(raw.trim())
        .and_then(|c| c[1].parse::<u16>().ok());
    let clean = yr_re.replace(raw.trim(), "").trim().to_string();
    let norm = normalize_title_key(&clean);
    (clean, norm, existing_year.or(extracted_year))
}

fn canonical_title_id(sighting: &RawSighting, norm_title: &str, year: Option<u16>) -> String {
    if let Some(ref imdb) = sighting.imdb_id {
        return format!("{}:imdb:{imdb}", sighting.kind);
    }
    if let Some(tvm) = sighting.tvmaze_id {
        return format!("{}:tvmaze:{tvm}", sighting.kind);
    }
    if let Some(tvdb) = sighting.tvdb_id {
        return format!("{}:tvdb:{tvdb}", sighting.kind);
    }
    if let Some(tmdb) = sighting.tmdb_id {
        return format!("{}:tmdb:{tmdb}", sighting.kind);
    }
    let mut h = Sha256::new();
    h.update(sighting.kind.as_bytes());
    h.update(b"|");
    h.update(norm_title.as_bytes());
    h.update(b"|");
    h.update(year.map(|y| y.to_string()).unwrap_or_default().as_bytes());
    let hex = hex::encode(h.finalize());
    format!("{}:slug:{}", sighting.kind, &hex[..16])
}

pub async fn reconcile_sightings(
    db: &Database,
    sightings: Vec<RawSighting>,
    epguides_entries: &[EpguidesEntry],
    conflict_threshold_hours: i64,
    enrich_library: bool,
    lock_runtime_mutations: bool,
) -> Result<ReconcileSummary> {
    reconcile_sightings_batch(
        db,
        sightings,
        epguides_entries,
        conflict_threshold_hours,
        enrich_library && !lock_runtime_mutations,
        true,
    )
    .await
}

pub async fn reconcile_sightings_batch(
    db: &Database,
    sightings: Vec<RawSighting>,
    epguides_entries: &[EpguidesEntry],
    conflict_threshold_hours: i64,
    write_catalog_metadata: bool,
    link_catalog: bool,
) -> Result<ReconcileSummary> {
    let epguides_map: HashMap<&str, &EpguidesEntry> = epguides_entries
        .iter()
        .map(|e| (e.normalized_title.as_str(), e))
        .collect();

    let mut summary = ReconcileSummary::default();
    let mut touched_titles = HashSet::new();
    let mut touched_events = HashSet::new();
    let mut batch_premieres: HashMap<(String, String), String> = HashMap::new();
    let now = Utc::now();

    for mut s in sightings {
        let (clean_title, norm_title, year) = clean_title_and_year(&s.title, s.year);
        if norm_title.is_empty() {
            continue;
        }
        s.title = clean_title.clone();
        s.year = year;

        if s.kind == "tv" {
            if let Some(eg) = epguides_map.get(norm_title.as_str()) {
                if s.tvmaze_id.is_none() {
                    s.tvmaze_id = eg.tvmaze_id;
                }
                if s.network.is_none() {
                    s.network = eg.network.clone();
                }
            }
        }

        // Entity resolution priority:
        // 1) external IDs -> 2) (kind, norm_title, year) -> 3) single unambiguous (kind, norm_title)
        let mut matched = db
            .horizon_find_title_by_external_id(
                &s.kind,
                s.imdb_id.as_deref(),
                s.tmdb_id,
                s.tvdb_id,
                s.tvmaze_id,
            )
            .await?;

        let mut ambiguity_candidates: Option<Vec<HorizonTitleRow>> = None;
        if matched.is_none() {
            let candidates = db
                .horizon_find_titles_by_normalized(&s.kind, &norm_title)
                .await?;
            if candidates.len() == 1 {
                let c = &candidates[0];
                if let (Some(cy), Some(sy)) = (c.year, year) {
                    if (cy as i32 - sy as i32).abs() <= 1 {
                        matched = Some(c.clone());
                    } else {
                        ambiguity_candidates = Some(candidates);
                    }
                } else {
                    matched = Some(c.clone());
                }
            } else if candidates.len() > 1 {
                let year_matches: Vec<_> = candidates
                    .iter()
                    .filter(|c| match (c.year, year) {
                        (Some(cy), Some(sy)) => (cy as i32 - sy as i32).abs() <= 1,
                        _ => false,
                    })
                    .cloned()
                    .collect();
                if year_matches.len() == 1 {
                    matched = Some(year_matches[0].clone());
                } else {
                    ambiguity_candidates = Some(candidates);
                }
            }
        }

        let title_id = if let Some(existing) = matched {
            let updated = HorizonTitleRow {
                id: existing.id.clone(),
                kind: existing.kind,
                title: existing.title,
                normalized_title: existing.normalized_title,
                year: existing.year.or(year),
                imdb_id: existing.imdb_id.or_else(|| s.imdb_id.clone()),
                tmdb_id: existing.tmdb_id.or(s.tmdb_id),
                tvdb_id: existing.tvdb_id.or(s.tvdb_id),
                tvmaze_id: existing.tvmaze_id.or(s.tvmaze_id),
                network: existing.network.or_else(|| s.network.clone()),
                genre: existing.genre.or_else(|| s.genre.clone()),
                overview: existing.overview.or_else(|| s.excerpt.clone()),
                poster_url: existing.poster_url.or_else(|| s.poster_url.clone()),
                backdrop_url: existing.backdrop_url.or_else(|| s.backdrop_url.clone()),
                popularity_users: existing.popularity_users.max(s.popularity_users),
                air_schedule: existing.air_schedule.or_else(|| s.air_schedule.clone()),
                is_new_series: existing.is_new_series || s.is_new_series,
                first_seen_at: existing.first_seen_at,
                source_added_at: s.source_added_at.or(existing.source_added_at),
                status: existing.status,
                curation_state: existing.curation_state,
                catalog_item_id: existing.catalog_item_id,
                updated_at: now,
            };
            db.horizon_upsert_title(&updated).await?;
            updated.id
        } else {
            let new_id = canonical_title_id(&s, &norm_title, year);
            let new_row = HorizonTitleRow {
                id: new_id.clone(),
                kind: s.kind.clone(),
                title: clean_title.clone(),
                normalized_title: norm_title.clone(),
                year,
                imdb_id: s.imdb_id.clone(),
                tmdb_id: s.tmdb_id,
                tvdb_id: s.tvdb_id,
                tvmaze_id: s.tvmaze_id,
                network: s.network.clone(),
                genre: s.genre.clone(),
                overview: s.excerpt.clone(),
                poster_url: s.poster_url.clone(),
                backdrop_url: s.backdrop_url.clone(),
                popularity_users: s.popularity_users,
                air_schedule: s.air_schedule.clone(),
                is_new_series: s.is_new_series,
                first_seen_at: now,
                source_added_at: s.source_added_at,
                status: "upcoming".to_string(),
                curation_state: "active".to_string(),
                catalog_item_id: None,
                updated_at: now,
            };
            db.horizon_upsert_title(&new_row).await?;

            if let Some(cands) = ambiguity_candidates {
                let mut cand_ids: Vec<String> = cands.into_iter().map(|c| c.id).collect();
                cand_ids.push(new_id.clone());
                let conf_id = format!("conf:entity:{new_id}");
                db.horizon_upsert_conflict(&HorizonConflictRow {
                    id: conf_id,
                    conflict_kind: "entity_ambiguity".to_string(),
                    status: "open".to_string(),
                    title_id: Some(new_id.clone()),
                    event_id: None,
                    summary: format!(
                        "Ambiguous {} title '{}' (year={:?}) matched multiple candidates without shared external ID",
                        s.kind, clean_title, year
                    ),
                    observation_ids: vec![s.observation_id()],
                    candidate_title_ids: cand_ids,
                    resolution_json: None,
                    created_at: now,
                    updated_at: now,
                })
                .await?;
                summary.conflicts_opened += 1;
            }

            new_id
        };

        touched_titles.insert(title_id.clone());

        let matched_event_id = if let Some(obs_time) = s.observed_time_utc {
            let ym = obs_time.format("%Y-%m").to_string();
            let ev_id = if s.kind == "tv" {
                if s.premiere_kind.as_deref() == Some("returning_season") && s.season.is_none() {
                    if let Some(batch_id) = batch_premieres.get(&(title_id.clone(), ym.clone())) {
                        batch_id.clone()
                    } else if let Some(existing_prem) = db
                        .horizon_find_matching_premiere_event(&title_id, obs_time)
                        .await?
                    {
                        existing_prem.id
                    } else {
                        format!("{title_id}:returning:{ym}")
                    }
                } else {
                    let id = format!(
                        "{title_id}:s{:02}e{:02}",
                        s.season.unwrap_or(0),
                        s.episode.unwrap_or(0)
                    );
                    if s.episode == Some(1)
                        || matches!(
                            s.premiere_kind.as_deref(),
                            Some("new_series" | "returning_season")
                        )
                    {
                        batch_premieres.insert((title_id.clone(), ym), id.clone());
                    }
                    id
                }
            } else {
                format!("{title_id}:{}", s.milestone)
            };
            Some(ev_id)
        } else {
            None
        };

        let obs_id = s.observation_id();
        let obs_row = HorizonObservationRow {
            id: obs_id,
            source: s.source.clone(),
            kind: s.kind.clone(),
            raw_title: s.title.clone(),
            normalized_title: norm_title,
            year: s.year,
            imdb_id: s.imdb_id.clone(),
            tmdb_id: s.tmdb_id,
            tvdb_id: s.tvdb_id,
            tvmaze_id: s.tvmaze_id,
            milestone: s.milestone.clone(),
            premiere_kind: s.premiere_kind.clone(),
            season: s.season,
            episode: s.episode,
            episode_title: s.episode_title.clone(),
            observed_time_utc: s.observed_time_utc,
            has_exact_time: s.has_exact_time,
            network: s.network.clone(),
            genre: s.genre.clone(),
            backdrop_url: s.backdrop_url.clone(),
            popularity_users: s.popularity_users,
            air_schedule: s.air_schedule.clone(),
            source_url: s.source_url.clone(),
            excerpt: s.excerpt.clone(),
            content_hash: s.content_hash(),
            matched_title_id: Some(title_id.clone()),
            matched_event_id: matched_event_id.clone(),
            observed_at: now,
        };
        db.horizon_upsert_observation(&obs_row).await?;
        summary.observations_upserted += 1;
        if let Some(ev_id) = matched_event_id {
            touched_events.insert((title_id, ev_id));
        }
    }

    // Reconcile every touched event across all its observations
    let threshold = Duration::hours(conflict_threshold_hours.max(1));
    for (title_id, event_id) in touched_events {
        let obs = db.horizon_observations_for_event(&event_id).await?;
        let dated_obs: Vec<&HorizonObservationRow> = obs
            .iter()
            .filter(|o| o.observed_time_utc.is_some())
            .collect();
        if dated_obs.is_empty() {
            continue;
        }
        let existing_ev = db.horizon_get_event(&event_id).await?;
        let pinned_id = existing_ev
            .as_ref()
            .and_then(|e| e.pinned_observation_id.clone());

        let winner = if let Some(ref pid) = pinned_id {
            dated_obs
                .iter()
                .copied()
                .find(|o| &o.id == pid)
                .unwrap_or_else(|| pick_best_observation(&dated_obs))
        } else {
            pick_best_observation(&dated_obs)
        };
        let winner_time = winner
            .observed_time_utc
            .expect("dated_obs has observed_time_utc");

        let distinct_sources: HashSet<&str> = dated_obs.iter().map(|o| o.source.as_str()).collect();
        let agreeing_sources: HashSet<&str> = dated_obs
            .iter()
            .filter(|o| {
                o.observed_time_utc
                    .is_some_and(|t| (t - winner_time).abs() <= threshold)
            })
            .map(|o| o.source.as_str())
            .collect();
        let disagreeing: Vec<&HorizonObservationRow> = dated_obs
            .iter()
            .copied()
            .filter(|o| {
                o.observed_time_utc
                    .is_some_and(|t| (t - winner_time).abs() > threshold)
            })
            .collect();

        let base_w = source_authority_weight(&winner.source, &winner.kind, &winner.milestone);
        let consensus_bonus = 0.04 * (agreeing_sources.len().saturating_sub(1) as f64);
        let conflict_penalty = if !disagreeing.is_empty() && pinned_id.is_none() {
            0.15
        } else {
            0.0
        };
        let confidence = (base_w + consensus_bonus - conflict_penalty).clamp(0.1, 0.99);

        let ep_title = obs.iter().find_map(|o| o.episode_title.clone());
        let overview = obs.iter().find_map(|o| o.excerpt.clone());
        let season = obs.iter().find_map(|o| o.season);
        let episode = obs.iter().find_map(|o| o.episode);
        let premiere_kind = obs
            .iter()
            .filter_map(|o| o.premiere_kind.as_deref())
            .find(|pk| *pk == "new_series" || *pk == "returning_season")
            .map(str::to_string)
            .or_else(|| winner.premiere_kind.clone());

        let ev_row = HorizonEventRow {
            id: event_id.clone(),
            title_id: title_id.clone(),
            kind: winner.kind.clone(),
            milestone: winner.milestone.clone(),
            premiere_kind,
            season,
            episode,
            episode_title: ep_title,
            release_time_utc: winner_time,
            has_exact_time: winner.has_exact_time,
            overview,
            primary_source: winner.source.clone(),
            source_count: distinct_sources.len() as u32,
            confidence,
            pinned_observation_id: pinned_id.clone(),
            updated_at: now,
        };
        db.horizon_upsert_event(&ev_row).await?;
        summary.events_upserted += 1;

        if pinned_id.is_none() && !disagreeing.is_empty() {
            let conf_id = format!("conf:date:{event_id}");
            let obs_ids: Vec<String> = obs.iter().map(|o| o.id.clone()).collect();
            let detail_summary = format!(
                "Date discrepancy > {}h for {} ({}) across {} sources",
                conflict_threshold_hours,
                winner.raw_title,
                winner.milestone,
                distinct_sources.len()
            );
            db.horizon_upsert_conflict(&HorizonConflictRow {
                id: conf_id,
                conflict_kind: "date_discrepancy".to_string(),
                status: "open".to_string(),
                title_id: Some(title_id),
                event_id: Some(event_id),
                summary: detail_summary,
                observation_ids: obs_ids,
                candidate_title_ids: Vec::new(),
                resolution_json: None,
                created_at: now,
                updated_at: now,
            })
            .await?;
            summary.conflicts_opened += 1;
        }
    }

    summary.titles_touched = touched_titles.len();
    if link_catalog {
        summary.library_linked = db
            .horizon_link_catalog_items(write_catalog_metadata)
            .await?;
    }

    Ok(summary)
}

fn pick_best_observation<'a>(obs: &[&'a HorizonObservationRow]) -> &'a HorizonObservationRow {
    obs.iter()
        .copied()
        .max_by(|a, b| {
            let wa = source_authority_weight(&a.source, &a.kind, &a.milestone)
                + if a.has_exact_time { 0.02 } else { 0.0 };
            let wb = source_authority_weight(&b.source, &b.kind, &b.milestone)
                + if b.has_exact_time { 0.02 } else { 0.0 };
            wa.partial_cmp(&wb).unwrap_or(std::cmp::Ordering::Equal)
        })
        .expect("non-empty observations")
}

pub async fn record_parser_drift_if_needed(
    db: &Database,
    source: &str,
    prev_count: u32,
    new_count: u32,
) -> Result<bool> {
    if prev_count > 0 && new_count == 0 {
        let now = Utc::now();
        db.horizon_upsert_conflict(&HorizonConflictRow {
            id: format!("conf:drift:{source}"),
            conflict_kind: "parser_drift".to_string(),
            status: "open".to_string(),
            title_id: None,
            event_id: None,
            summary: format!(
                "Source '{source}' returned 0 items after previously returning {prev_count} items (possible HTML/layout drift)"
            ),
            observation_ids: Vec::new(),
            candidate_title_ids: Vec::new(),
            resolution_json: None,
            created_at: now,
            updated_at: now,
        })
        .await?;
        return Ok(true);
    }
    Ok(false)
}
