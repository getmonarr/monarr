use crate::sources::{RawSighting, SourceBatchResult};
use chrono::{DateTime, Duration, Utc};
use monarr_core::{redact_url_secrets, MonarrError, Result};
use monarr_db::Database;
use monarr_indexers::btn_rpc::BtnJsonRpcClient;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tracing::warn;

const BTN_SERIES_CACHE_KV_KEY: &str = "horizon:btn_series_cache";
const BTN_ENRICH_CURSOR_KV_KEY: &str = "horizon:btn_enrich_cursor";
const BTN_SERIES_MISS_COOLDOWN_KV_KEY: &str = "horizon:btn_series_miss_cooldowns";
const MAX_SERIES_ENRICH_PER_SYNC: usize = 10;
const SERIES_CACHE_TTL_DAYS: i64 = 7;
const SERIES_MISS_COOLDOWN_HOURS: i64 = 24;
const MAX_CACHED_SERIES: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MissCooldownEntry {
    pub misses: u32,
    pub last_miss_rfc3339: String,
}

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
    collect_with_now(client, db, Utc::now()).await
}

pub async fn collect_with_now(
    client: &BtnJsonRpcClient,
    db: &Database,
    now: DateTime<Utc>,
) -> Result<SourceBatchResult> {
    let new_series = client.get_new_series().await?;

    let mut cache: HashMap<String, CachedBtnSeriesDetail> = db
        .get_kv(BTN_SERIES_CACHE_KV_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let mut miss_cooldowns: HashMap<String, MissCooldownEntry> = db
        .get_kv(BTN_SERIES_MISS_COOLDOWN_KV_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    miss_cooldowns.retain(|_, entry| {
        DateTime::parse_from_rfc3339(&entry.last_miss_rfc3339)
            .ok()
            .is_some_and(|dt| {
                now - dt.with_timezone(&Utc) < Duration::hours(SERIES_MISS_COOLDOWN_HOURS)
            })
    });
    let saved_cursor: Option<u64> = db
        .get_kv(BTN_ENRICH_CURSOR_KV_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.as_u64());

    let mut entries: Vec<_> = new_series.series.into_values().collect();
    // Order ascending so persisted cursor (`last_id`) cleanly advances across cycles and resumes
    // fairly after errors/quota deferral without starving lower IDs.
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    if let Some(cursor_id) = saved_cursor {
        if let Some(pos) = entries.iter().position(|e| e.id >= cursor_id) {
            entries.rotate_left(pos);
        }
    }

    let mut enriched_this_run = 0usize;
    let mut stop_enrichment = false;
    let mut deferred_cursor: Option<u64> = None;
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
        let miss_cooling_down = miss_cooldowns.get(&key).is_some_and(|entry| {
            entry.misses >= 2
                && DateTime::parse_from_rfc3339(&entry.last_miss_rfc3339)
                    .ok()
                    .is_some_and(|dt| {
                        now - dt.with_timezone(&Utc) < Duration::hours(SERIES_MISS_COOLDOWN_HOURS)
                    })
        });

        let detail = if let Some(c) = fresh_cached {
            Some(c)
        } else if miss_cooling_down {
            cache.get(&key).cloned()
        } else if !stop_enrichment && enriched_this_run < MAX_SERIES_ENRICH_PER_SYNC {
            match client.get_series_by_id(entry.id).await {
                Ok(Some(d)) => {
                    enriched_this_run += 1;
                    miss_cooldowns.remove(&key);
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
                Ok(None) => {
                    enriched_this_run += 1;
                    let entry_cd = miss_cooldowns
                        .entry(key.clone())
                        .or_insert(MissCooldownEntry {
                            misses: 0,
                            last_miss_rfc3339: now.to_rfc3339(),
                        });
                    entry_cd.misses = entry_cd.misses.saturating_add(1);
                    entry_cd.last_miss_rfc3339 = now.to_rfc3339();
                    None
                }
                Err(e @ MonarrError::Policy(_)) => {
                    warn!(series_id = entry.id, error = %e, "halting BTN getSeriesById enrichment on policy error");
                    stop_enrichment = true;
                    deferred_cursor.get_or_insert(entry.id);
                    cache.get(&key).cloned()
                }
                Err(e) => {
                    warn!(series_id = entry.id, error = %e, "pausing BTN getSeriesById enrichment for this sync");
                    stop_enrichment = true;
                    deferred_cursor.get_or_insert(entry.id);
                    cache.get(&key).cloned()
                }
            }
        } else {
            if !stop_enrichment && enriched_this_run >= MAX_SERIES_ENRICH_PER_SYNC {
                deferred_cursor.get_or_insert(entry.id);
            }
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
            excerpt: None,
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
    if let Ok(miss_val) = serde_json::to_value(&miss_cooldowns) {
        let _ = db.set_kv(BTN_SERIES_MISS_COOLDOWN_KV_KEY, &miss_val).await;
    }
    let cursor_val = deferred_cursor
        .map(serde_json::Value::from)
        .unwrap_or(serde_json::Value::Null);
    let _ = db.set_kv(BTN_ENRICH_CURSOR_KV_KEY, &cursor_val).await;

    Ok(SourceBatchResult {
        source: "btn".to_string(),
        sightings,
        http_fetched: false,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, routing::post, Json, Router};
    use serde_json::{json, Value};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    #[tokio::test]
    async fn btn_horizon_persists_deferred_enrichment_cursor_and_resumes_fairly() {
        let fail_second = Arc::new(AtomicBool::new(true));
        let detail_calls = Arc::new(tokio::sync::Mutex::new(Vec::<u64>::new()));
        let fail_flag = Arc::clone(&fail_second);
        let calls_ref = Arc::clone(&detail_calls);

        let app = Router::new()
            .route(
                "/",
                post(move |State(()): State<()>, Json(body): Json<Value>| {
                    let fail_flag = Arc::clone(&fail_flag);
                    let calls_ref = Arc::clone(&calls_ref);
                    async move {
                        let method = body["method"].as_str().unwrap_or("");
                        let id = body["id"].clone();
                        match method {
                            "getNewSeries" => Json(json!({
                                "id": id,
                                "result": {
                                    "series": {
                                        "101": { "ID": 101, "Name": "Show One" },
                                        "102": { "ID": 102, "Name": "Show Two" },
                                        "103": { "ID": 103, "Name": "Show Three" },
                                        "104": { "ID": 104, "Name": "Show Four" }
                                    }
                                },
                                "error": null
                            })),
                            "getSeriesById" => {
                                let sid = body["params"][1].as_u64().unwrap_or(0);
                                calls_ref.lock().await.push(sid);
                                if sid == 104 {
                                    return Json(json!({
                                        "id": id,
                                        "result": null,
                                        "error": { "code": 1002, "message": "Series not found" }
                                    }));
                                }
                                if sid == 102 && fail_flag.load(Ordering::SeqCst) {
                                    return Json(json!({
                                        "id": id,
                                        "result": null,
                                        "error": { "code": -32002, "message": "quota exceeded" }
                                    }));
                                }
                                Json(json!({
                                    "id": id,
                                    "result": {
                                        "id": sid.to_string(),
                                        "name": format!("Show {sid}"),
                                        "tvdb_id": (sid * 10).to_string()
                                    },
                                    "error": null
                                }))
                            }
                            other => Json(json!({
                                "id": id,
                                "error": { "code": -32601, "message": format!("unknown {other}") }
                            })),
                        }
                    }
                }),
            )
            .with_state(());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = monarr_core::config::IndexerConfig {
            id: "btn-horizon-test".into(),
            name: "BTN".into(),
            kind: monarr_core::config::IndexerKind::BtnJsonRpc,
            url: format!("http://{addr}/"),
            api_key: Some(monarr_core::SecretString::new("btn_secret_key")),
            ..Default::default()
        };
        let client = BtnJsonRpcClient::from_config(&cfg).unwrap();
        let db = Database::open_in_memory().unwrap();
        let t0 = Utc::now();

        // Sync 1: 101 enriches cleanly; 102 hits error -> cursor stays at 102, 103 & 104 skipped cleanly.
        let batch1 = collect_with_now(&client, &db, t0).await.unwrap();
        assert_eq!(batch1.sightings.len(), 4);
        assert_eq!(*detail_calls.lock().await, vec![101, 102]);
        assert_eq!(
            db.get_kv(BTN_ENRICH_CURSOR_KV_KEY).await.unwrap(),
            Some(json!(102))
        );

        // Sync 2: failure clears -> resumes directly at 102 (no re-fetch of cached 101!), then 103 & 104 (1st miss), clears cursor.
        fail_second.store(false, Ordering::SeqCst);
        let batch2 = collect_with_now(&client, &db, t0 + Duration::minutes(5))
            .await
            .unwrap();
        assert_eq!(batch2.sightings.len(), 4);
        assert_eq!(*detail_calls.lock().await, vec![101, 102, 102, 103, 104]);
        assert_eq!(
            db.get_kv(BTN_ENRICH_CURSOR_KV_KEY).await.unwrap(),
            Some(Value::Null)
        );

        // Sync 3: 101/102/103 cached; 104 suffers 2nd miss -> enters 24h persisted miss cooldown.
        let _batch3 = collect_with_now(&client, &db, t0 + Duration::minutes(10))
            .await
            .unwrap();
        assert_eq!(
            *detail_calls.lock().await,
            vec![101, 102, 102, 103, 104, 104]
        );

        // Sync 4 (+1h): 104 is skipped due to persisted 24h miss cooldown (0 extra calls).
        let _batch4 = collect_with_now(&client, &db, t0 + Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(
            *detail_calls.lock().await,
            vec![101, 102, 102, 103, 104, 104]
        );

        // Sync 5 (+25h): 24h miss cooldown expired -> retries 104 cleanly.
        let _batch5 = collect_with_now(&client, &db, t0 + Duration::hours(25))
            .await
            .unwrap();
        assert_eq!(
            *detail_calls.lock().await,
            vec![101, 102, 102, 103, 104, 104, 104]
        );
    }
}
