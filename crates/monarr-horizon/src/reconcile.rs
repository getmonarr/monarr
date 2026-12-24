use crate::sources::{EpguidesEntry, RawSighting};
use chrono::{Duration, Utc};
use monarr_core::Result;
use monarr_db::horizon::{
    normalize_title_key, HorizonConflictRow, HorizonEventRow, HorizonObservationRow,
    HorizonTitleRow,
};
use monarr_db::Database;
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

pub fn merge_heat_signals(existing: &Value, sighting: &RawSighting) -> Value {
    let mut obj = existing.as_object().cloned().unwrap_or_default();

    if sighting.popularity_users > 0 {
        if sighting.source == "btn" {
            let prev = obj.get("btn_seeders").and_then(Value::as_u64).unwrap_or(0);
            obj.insert(
                "btn_seeders".into(),
                json!(prev.max(u64::from(sighting.popularity_users))),
            );
        } else if sighting.source == "pogdesign" || sighting.tvmaze_weight.is_none() {
            let prev = obj
                .get("pogdesign_users")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            obj.insert(
                "pogdesign_users".into(),
                json!(prev.max(u64::from(sighting.popularity_users))),
            );
        }
    }

    if let Some(w) = sighting.tvmaze_weight {
        if w > 0 {
            let prev = obj
                .get("tvmaze_weight")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            obj.insert(
                "tvmaze_weight".into(),
                json!(prev.max(u64::from(w.min(100)))),
            );
        }
    }

    if let Some(pop) = sighting.tmdb_popularity {
        if pop > 0.0 {
            let prev = obj
                .get("tmdb_popularity")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            obj.insert("tmdb_popularity".into(), json!(prev.max(pop)));
        }
    }

    if let Some(rank) = sighting.tmdb_trending_rank {
        if rank > 0 {
            let prev = obj
                .get("tmdb_trending_rank")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX);
            obj.insert(
                "tmdb_trending_rank".into(),
                json!(prev.min(u64::from(rank))),
            );
        }
    }

    Value::Object(obj)
}

pub fn compute_heat_score(signals: &Value, rating: Option<f64>, source_count: u32) -> u32 {
    let mut weighted_sum = 0.0_f64;
    let mut weight_total = 0.0_f64;

    if let Some(w) = signals.get("tvmaze_weight").and_then(Value::as_f64) {
        if w > 0.0 {
            let sub = w.clamp(0.0, 100.0);
            weighted_sum += sub * 0.35;
            weight_total += 0.35;
        }
    }

    if let Some(users) = signals.get("pogdesign_users").and_then(Value::as_f64) {
        if users > 0.0 {
            // Log-normalize PogDesign user tracking: ~30k users -> 100
            let sub = (((users + 1.0).log10() / 4.5) * 100.0).clamp(0.0, 100.0);
            weighted_sum += sub * 0.30;
            weight_total += 0.30;
        }
    }

    let tmdb_rank_sub = signals
        .get("tmdb_trending_rank")
        .and_then(Value::as_f64)
        .filter(|&r| r > 0.0)
        .map(|r| (100.0 - (r - 1.0) * 3.0).clamp(25.0, 100.0));
    let tmdb_pop_sub = signals
        .get("tmdb_popularity")
        .and_then(Value::as_f64)
        .filter(|&p| p > 0.0)
        .map(|p| (((p + 1.0).log10() / 3.0) * 100.0).clamp(0.0, 100.0));
    if let Some(sub) = tmdb_rank_sub.or(tmdb_pop_sub) {
        weighted_sum += sub * 0.25;
        weight_total += 0.25;
    }

    if let Some(mentions) = signals.get("reddit_mentions").and_then(Value::as_u64) {
        if mentions > 0 {
            let sub = match mentions {
                1 => 45.0,
                2 => 68.0,
                3 => 82.0,
                4 => 92.0,
                _ => 100.0,
            };
            weighted_sum += sub * 0.25;
            weight_total += 0.25;
        }
    }

    if let Some(seeders) = signals.get("btn_seeders").and_then(Value::as_f64) {
        if seeders > 0.0 {
            let sub = (((seeders + 1.0).log10() / 3.0) * 100.0).clamp(0.0, 100.0);
            weighted_sum += sub * 0.15;
            weight_total += 0.15;
        }
    }

    if weight_total <= 0.0 {
        return 0;
    }

    let base = weighted_sum / weight_total;
    let corroboration_bonus = f64::from(source_count.saturating_sub(1).min(3) * 4);
    let rating_bonus = match rating {
        Some(r) if r >= 8.0 => 5.0,
        Some(r) if r >= 7.5 => 2.0,
        _ => 0.0,
    };

    (base + corroboration_bonus + rating_bonus)
        .round()
        .clamp(0.0, 100.0) as u32
}

#[derive(Debug, Default, serde::Serialize)]
pub struct ReconcileSummary {
    pub observations_upserted: usize,
    pub titles_touched: usize,
    pub events_upserted: usize,
    pub conflicts_opened: usize,
    pub library_linked: usize,
}

static TRAILING_YEAR_RE: OnceLock<Regex> = OnceLock::new();

pub fn is_synthetic_overview(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    lower.contains("pogdesign countdown:")
        || lower.contains("(via http")
        || lower.contains("btn series (")
        || lower.contains("font/bbrbr")
        || lower.contains("/font/b")
        || lower.contains("bfont color=")
}

fn clean_real_overview(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !is_synthetic_overview(s))
}

fn pick_preferred_artwork(existing: Option<String>, incoming: Option<String>) -> Option<String> {
    let clean_ex = existing
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let clean_in = incoming
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match (clean_ex, clean_in) {
        (None, inc) => inc,
        (Some(ex), Some(inc)) if ex.contains("pogd.es") && !inc.contains("pogd.es") => Some(inc),
        (Some(ex), _) => Some(ex),
    }
}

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
    if sightings.is_empty() && !link_catalog {
        return Ok(ReconcileSummary::default());
    }

    let epguides_map: HashMap<String, (Option<u64>, Option<String>)> = epguides_entries
        .iter()
        .map(|e| (e.normalized_title.clone(), (e.tvmaze_id, e.network.clone())))
        .collect();

    let (summary, converged_conflict_ids) = db
        .horizon_in_tx(move |tx| {
        let mut summary = ReconcileSummary::default();
        let mut converged_conflict_ids: Vec<String> = Vec::new();
        let mut touched_titles = HashSet::new();
        let mut touched_events = HashSet::new();
        let mut title_heat_cache: HashMap<String, (Value, Option<f64>)> = HashMap::new();
        let mut event_flags_by_id: HashMap<String, BTreeSet<String>> = HashMap::new();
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
                if let Some((eg_tvmaze, eg_network)) = epguides_map.get(norm_title.as_str()) {
                    if s.tvmaze_id.is_none() {
                        s.tvmaze_id = *eg_tvmaze;
                    }
                    if s.network.is_none() {
                        s.network = eg_network.clone();
                    }
                }
            }

            // Entity resolution priority:
            // 1) external IDs -> 2) (kind, norm_title, year) -> 3) single unambiguous (kind, norm_title)
            let mut matched = tx.find_title_by_external_id(
                &s.kind,
                s.imdb_id.as_deref(),
                s.tmdb_id,
                s.tvdb_id,
                s.tvmaze_id,
            )?;

            let mut ambiguity_candidates: Option<Vec<HorizonTitleRow>> = None;
            if matched.is_none() {
                let candidates = tx.find_titles_by_normalized(&s.kind, &norm_title)?;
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
                if ambiguity_candidates.is_some() {
                    // Someone may have merged this title before.
                    let id = canonical_title_id(&s, &norm_title, year);
                    matched = tx.merged_title(&id)?;
                }
            }

            let title_id = if let Some(existing) = matched {
                let merged_signals = merge_heat_signals(&existing.heat_signals, &s);
                let merged_rating = existing.rating.or(s.rating);
                let computed_heat = compute_heat_score(&merged_signals, merged_rating, 1);
                title_heat_cache
                    .insert(existing.id.clone(), (merged_signals.clone(), merged_rating));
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
                    overview: clean_real_overview(existing.overview)
                        .or_else(|| clean_real_overview(s.excerpt.clone())),
                    poster_url: pick_preferred_artwork(existing.poster_url, s.poster_url.clone()),
                    backdrop_url: pick_preferred_artwork(
                        existing.backdrop_url,
                        s.backdrop_url.clone(),
                    ),
                    popularity_users: existing.popularity_users.max(s.popularity_users),
                    heat_score: existing.heat_score.max(computed_heat),
                    heat_signals: merged_signals,
                    show_type: existing.show_type.or_else(|| s.show_type.clone()),
                    language: existing.language.or_else(|| s.language.clone()),
                    rating: merged_rating,
                    series_status: existing.series_status.or_else(|| s.series_status.clone()),
                    is_streaming: existing.is_streaming || s.is_streaming,
                    air_schedule: existing.air_schedule.or_else(|| s.air_schedule.clone()),
                    is_new_series: existing.is_new_series || s.is_new_series,
                    first_seen_at: existing.first_seen_at,
                    source_added_at: s.source_added_at.or(existing.source_added_at),
                    status: existing.status,
                    curation_state: existing.curation_state,
                    catalog_item_id: existing.catalog_item_id,
                    updated_at: now,
                };
                tx.upsert_title(&updated)?;
                updated.id
            } else {
                let new_id = canonical_title_id(&s, &norm_title, year);
                let merged_signals = merge_heat_signals(&json!({}), &s);
                let computed_heat = compute_heat_score(&merged_signals, s.rating, 1);
                title_heat_cache.insert(new_id.clone(), (merged_signals.clone(), s.rating));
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
                    overview: clean_real_overview(s.excerpt.clone()),
                    poster_url: s.poster_url.clone(),
                    backdrop_url: s.backdrop_url.clone(),
                    popularity_users: s.popularity_users,
                    heat_score: computed_heat,
                    heat_signals: merged_signals,
                    show_type: s.show_type.clone(),
                    language: s.language.clone(),
                    rating: s.rating,
                    series_status: s.series_status.clone(),
                    is_streaming: s.is_streaming,
                    air_schedule: s.air_schedule.clone(),
                    is_new_series: s.is_new_series,
                    first_seen_at: now,
                    source_added_at: s.source_added_at,
                    status: "upcoming".to_string(),
                    curation_state: "active".to_string(),
                    catalog_item_id: None,
                    updated_at: now,
                };
                tx.upsert_title(&new_row)?;

                if let Some(cands) = ambiguity_candidates {
                    let mut cand_ids: Vec<String> = cands.into_iter().map(|c| c.id).collect();
                    cand_ids.push(new_id.clone());
                    let conf_id = format!("conf:entity:{new_id}");
                    tx.upsert_conflict(&HorizonConflictRow {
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
                    })?;
                    summary.conflicts_opened += 1;
                }

                new_id
            };

            touched_titles.insert(title_id.clone());

            let matched_event_id = if let Some(obs_time) = s.observed_time_utc {
                let ym = obs_time.format("%Y-%m").to_string();
                let ev_id = if s.kind == "tv" {
                    if s.premiere_kind.as_deref() == Some("returning_season") && s.season.is_none()
                    {
                        if let Some(batch_id) = batch_premieres.get(&(title_id.clone(), ym.clone()))
                        {
                            batch_id.clone()
                        } else if let Some(existing_prem) =
                            tx.find_matching_premiere_event(&title_id, obs_time)?
                        {
                            existing_prem.id
                        } else {
                            format!("{title_id}:returning:{ym}")
                        }
                    } else {
                        let id = match (s.season, s.episode) {
                            (Some(season), Some(episode)) if !(season == 0 && episode == 0) => {
                                format!("{title_id}:s{season:02}e{episode:02}")
                            }
                            (season_opt, ep_opt) => {
                                let mut h = Sha256::new();
                                h.update(s.source_key.as_bytes());
                                h.update(b"|");
                                h.update(s.milestone.as_bytes());
                                h.update(b"|");
                                h.update(s.premiere_kind.as_deref().unwrap_or("").as_bytes());
                                h.update(b"|");
                                h.update(
                                    s.episode_title
                                        .as_deref()
                                        .unwrap_or("")
                                        .trim()
                                        .to_ascii_lowercase()
                                        .as_bytes(),
                                );
                                h.update(b"|");
                                h.update(obs_time.format("%Y-%m-%d").to_string().as_bytes());
                                let digest = hex::encode(h.finalize());
                                match (season_opt, ep_opt) {
                                    (Some(season), None) if season > 0 => {
                                        format!("{title_id}:s{season:02}:tba:{}", &digest[..12])
                                    }
                                    _ => format!("{title_id}:tba:{}", &digest[..12]),
                                }
                            }
                        };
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
                excerpt: clean_real_overview(s.excerpt.clone()),
                content_hash: s.content_hash(),
                matched_title_id: Some(title_id.clone()),
                matched_event_id: matched_event_id.clone(),
                observed_at: now,
            };
            tx.upsert_observation(&obs_row)?;
            summary.observations_upserted += 1;
            if let Some(ev_id) = matched_event_id {
                if !s.episode_flags.is_empty() {
                    event_flags_by_id
                        .entry(ev_id.clone())
                        .or_default()
                        .extend(s.episode_flags.iter().cloned());
                }
                touched_events.insert((title_id, ev_id));
            }
        }

        // Reconcile every touched event across all its observations using batched reads
        let event_ids: Vec<String> = touched_events.iter().map(|(_, eid)| eid.clone()).collect();
        let mut obs_by_event = tx.observations_for_events_batch(&event_ids)?;
        let existing_events = tx.get_events_batch(&event_ids)?;

        let threshold =
            Duration::try_hours(conflict_threshold_hours.max(1)).unwrap_or(Duration::MAX);
        for (title_id, event_id) in touched_events {
            let obs = obs_by_event.remove(&event_id).unwrap_or_default();
            let dated_obs: Vec<&HorizonObservationRow> = obs
                .iter()
                .filter(|o| o.observed_time_utc.is_some())
                .collect();
            if dated_obs.is_empty() {
                continue;
            }
            let existing_ev = existing_events.get(&event_id);
            let pinned_id = existing_ev.and_then(|e| e.pinned_observation_id.clone());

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

            let distinct_sources: HashSet<&str> =
                dated_obs.iter().map(|o| o.source.as_str()).collect();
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
            let overview = obs
                .iter()
                .find_map(|o| clean_real_overview(o.excerpt.clone()));
            let season = obs.iter().find_map(|o| o.season);
            let episode = obs.iter().find_map(|o| o.episode);
            let premiere_kind = obs
                .iter()
                .filter_map(|o| o.premiere_kind.as_deref())
                .find(|pk| *pk == "new_series" || *pk == "returning_season")
                .map(str::to_string)
                .or_else(|| winner.premiere_kind.clone());

            let mut flags_set = event_flags_by_id.remove(&event_id).unwrap_or_default();
            if let Some(ex) = existing_ev {
                for f in &ex.episode_flags {
                    flags_set.insert(f.clone());
                }
            }
            if season == Some(0) {
                flags_set.insert("special".to_string());
            }
            if let Some(ref et) = ep_title {
                let l = et.to_ascii_lowercase();
                if l.contains("season finale") || l.contains("series finale") {
                    flags_set.insert("finale".to_string());
                }
            }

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
                episode_flags: flags_set.into_iter().collect(),
                primary_source: winner.source.clone(),
                source_count: distinct_sources.len() as u32,
                confidence,
                pinned_observation_id: pinned_id.clone(),
                updated_at: now,
            };
            tx.upsert_event(&ev_row)?;
            summary.events_upserted += 1;

            if distinct_sources.len() > 1 {
                if let Some((signals, rating)) = title_heat_cache.get(&title_id) {
                    let boosted =
                        compute_heat_score(signals, *rating, distinct_sources.len() as u32);
                    if boosted > 0 {
                        let _ = tx.update_title_heat(&title_id, boosted, signals);
                    }
                }
            }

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
                tx.upsert_conflict(&HorizonConflictRow {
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
                })?;
                summary.conflicts_opened += 1;
            } else if pinned_id.is_none() && disagreeing.is_empty() {
                converged_conflict_ids.push(format!("conf:date:{event_id}"));
            }
        }

        summary.titles_touched = touched_titles.len();
        if link_catalog {
            summary.library_linked = tx.link_catalog_items(write_catalog_metadata)?;
        }

        Ok((summary, converged_conflict_ids))
    })
    .await?;

    if !converged_conflict_ids.is_empty() {
        let now_str = Utc::now().to_rfc3339();
        let res_str = serde_json::to_string(&json!({
            "decision": "sources_converged",
            "auto_resolved": true
        }))
        .unwrap_or_else(|_| "{}".to_string());
        let _ = db
            .with_conn(move |conn| {
                for conf_id in converged_conflict_ids {
                    conn.execute(
                        "UPDATE horizon_conflicts
                         SET status = 'resolved_auto', resolution_json = ?2, updated_at = ?3
                         WHERE id = ?1 AND status = 'open'",
                        monarr_db::rusqlite::params![conf_id, res_str, now_str],
                    )
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                }
                Ok(())
            })
            .await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heat_score_normalizes_sources_and_adds_reddit_and_rating_boost() {
        assert_eq!(compute_heat_score(&json!({}), None, 1), 0);

        // TVMaze weight 90 alone -> 90
        assert_eq!(
            compute_heat_score(&json!({ "tvmaze_weight": 90 }), None, 1),
            90
        );

        // PogDesign 10,000 users (~log10(10001)/4.5*100 = 88.9) -> ~89
        let pog_only = compute_heat_score(&json!({ "pogdesign_users": 10000 }), None, 1);
        assert!((85..=93).contains(&pog_only), "pog_only={pog_only}");

        // Partial + Reddit + multi-source + 8.4 rating -> high blazing heat
        let combined = compute_heat_score(
            &json!({
                "tvmaze_weight": 85,
                "pogdesign_users": 4000,
                "reddit_mentions": 3
            }),
            Some(8.4),
            2,
        );
        assert!(combined >= 85, "combined={combined}");
    }

    #[test]
    fn merge_heat_signals_keeps_tvmaze_separate_from_pogdesign_users() {
        let tvm = RawSighting {
            source: "tvmaze".into(),
            tvmaze_weight: Some(92),
            popularity_users: 0,
            ..Default::default()
        };
        let pog = RawSighting {
            source: "pogdesign".into(),
            popularity_users: 4200,
            ..Default::default()
        };
        let s1 = merge_heat_signals(&json!({}), &tvm);
        let s2 = merge_heat_signals(&s1, &pog);
        assert_eq!(s2["tvmaze_weight"], 92);
        assert_eq!(s2["pogdesign_users"], 4200);
    }
}
