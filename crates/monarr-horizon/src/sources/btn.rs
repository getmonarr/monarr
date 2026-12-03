use crate::sources::{RawSighting, SourceBatchResult};
use chrono::{DateTime, Duration, Utc};
use monarr_core::{redact_url_secrets, MonarrError, Result};
use monarr_db::Database;
use monarr_indexers::btn_rpc::BtnJsonRpcClient;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tracing::warn;

const BTN_SERIES_CACHE_KV_KEY: &str = "horizon:btn_series_cache";
const MAX_SERIES_ENRICH_PER_SYNC: usize = 10;
const SERIES_CACHE_TTL_DAYS: i64 = 7;
const MAX_CACHED_SERIES: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedBtnSeriesDetail {
    pub id: u64,
    pub name: String,
    pub group_count: u64,
    pub torrent_count: u64,
    pub seeders: u64,
    pub tvdb_id: Option<u64>,
    pub imdb_id: Option<String>,
    pub status: String,
    pub fetched_at_rfc3339: String,
}

fn sanitize_banner_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    let redacted = redact_url_secrets(trimmed);
    if redacted == "[REDACTED_URL]" {
        None
    } else {
        Some(redacted)
    }
}

pub async fn collect(client: &BtnJsonRpcClient, db: &Database) -> Result<SourceBatchResult> {
    let new_series = client.get_new_series().await?;
    let now = Utc::now();

    let mut cache: HashMap<String, CachedBtnSeriesDetail> = db
        .get_kv(BTN_SERIES_CACHE_KV_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();

    let mut entries: Vec<_> = new_series.series.into_values().collect();
    entries.sort_by(|a, b| b.id.cmp(&a.id));

    let mut enriched_this_run = 0usize;
    let mut stop_enrichment = false;
    let mut sightings = Vec::with_capacity(entries.len());

    for entry in entries {
        if entry.id == 0 || entry.name.trim().is_empty() {
            continue;
        }
        let key = entry.id.to_string();
        let fresh_cached = cache.get(&key).and_then(|c| {
            DateTime::parse_from_rfc3339(&c.fetched_at_rfc3339)
                .ok()
                .filter(|dt| now - dt.with_timezone(&Utc) < Duration::days(SERIES_CACHE_TTL_DAYS))
                .map(|_| c.clone())
        });

        let detail = if let Some(c) = fresh_cached {
            Some(c)
        } else if !stop_enrichment && enriched_this_run < MAX_SERIES_ENRICH_PER_SYNC {
            match client.get_series_by_id(entry.id).await {
                Ok(Some(d)) => {
                    enriched_this_run += 1;
                    let cached = CachedBtnSeriesDetail {
                        id: if d.id > 0 { d.id } else { entry.id },
                        name: if d.name.trim().is_empty() {
                            entry.name.clone()
                        } else {
                            d.name.trim().to_string()
                        },
                        group_count: d.group_count,
                        torrent_count: d.torrent_count,
                        seeders: d.seeders,
                        tvdb_id: d.tvdb_id,
                        imdb_id: d.imdb_id,
                        status: d.status,
                        fetched_at_rfc3339: now.to_rfc3339(),
                    };
                    cache.insert(key.clone(), cached.clone());
                    Some(cached)
                }
                Ok(None) => None,
                Err(e @ MonarrError::Policy(_)) => {
                    warn!(series_id = entry.id, error = %e, "halting BTN getSeriesById enrichment on policy error");
                    stop_enrichment = true;
                    cache.get(&key).cloned()
                }
                Err(e) => {
                    warn!(series_id = entry.id, error = %e, "pausing BTN getSeriesById enrichment for this sync");
                    stop_enrichment = true;
                    cache.get(&key).cloned()
                }
            }
        } else {
            cache.get(&key).cloned()
        };

        let title = detail
            .as_ref()
            .map(|d| d.name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| entry.name.trim().to_string());
        let seeders = detail.as_ref().map(|d| d.seeders).unwrap_or(0);
        let torrent_count = detail.as_ref().map(|d| d.torrent_count).unwrap_or(0);
        let status_opt = detail
            .as_ref()
            .map(|d| d.status.trim().to_string())
            .filter(|s| !s.is_empty());

        let excerpt = detail.as_ref().map(|d| {
            let st = if d.status.trim().is_empty() {
                "Unknown"
            } else {
                d.status.trim()
            };
            format!(
                "BTN series ({st}) — {} torrents, {} seeders",
                d.torrent_count, d.seeders
            )
        });

        sightings.push(RawSighting {
            source: "btn".to_string(),
            source_key: format!("btn:series:{}", entry.id),
            kind: "tv".to_string(),
            title,
            year: None,
            imdb_id: detail.as_ref().and_then(|d| d.imdb_id.clone()),
            tmdb_id: None,
            tvdb_id: detail.as_ref().and_then(|d| d.tvdb_id),
            tvmaze_id: None,
            milestone: "title_addition".to_string(),
            premiere_kind: Some("new_series".to_string()),
            season: None,
            episode: None,
            episode_title: None,
            observed_time_utc: None,
            has_exact_time: false,
            network: None,
            genre: None,
            poster_url: None,
            backdrop_url: sanitize_banner_url(&entry.banner),
            popularity_users: if torrent_count > 0 || seeders > 0 {
                u32::try_from(seeders).unwrap_or(u32::MAX)
            } else {
                0
            },
            series_status: status_opt,
            is_new_series: true,
            source_added_at: Some(now),
            source_url: format!("https://broadcasthe.net/series.php?id={}", entry.id),
            excerpt,
            ..Default::default()
        });
    }

    if cache.len() > MAX_CACHED_SERIES {
        let mut by_date: Vec<(String, String)> = cache
            .iter()
            .map(|(k, v)| (v.fetched_at_rfc3339.clone(), k.clone()))
            .collect();
        by_date.sort();
        let excess = cache.len().saturating_sub(MAX_CACHED_SERIES);
        for (_, old_key) in by_date.into_iter().take(excess) {
            cache.remove(&old_key);
        }
    }
    if let Ok(cache_val) = serde_json::to_value(&cache) {
        if let Err(e) = db.set_kv(BTN_SERIES_CACHE_KV_KEY, &cache_val).await {
            warn!(error = %e, "failed persisting horizon:btn_series_cache");
        }
    }

    Ok(SourceBatchResult {
        source: "btn".to_string(),
        sightings,
        http_fetched: false,
        ..Default::default()
    })
}
