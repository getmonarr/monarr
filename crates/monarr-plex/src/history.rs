use crate::client::PlexClient;
use monarr_core::{EventBus, MonarrEvent, Result, WatchTelemetryEvent};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use uuid::Uuid;

const KV_WATERMARK_KEY: &str = "plex.last_history_viewed_at";
const HISTORY_PAGE_SIZE: usize = 200;
const MAX_HISTORY_PAGES: usize = 50;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlexHistorySyncReport {
    pub fetched: usize,
    pub ingested: usize,
    pub skipped_duplicates: usize,
    pub unlinked: usize,
}

pub async fn sync_watch_history(
    client: &PlexClient,
    db: &Database,
    events: &EventBus,
    mask_usernames: bool,
) -> Result<PlexHistorySyncReport> {
    let since_epoch = db.get_kv(KV_WATERMARK_KEY).await?.and_then(|v| v.as_i64());

    let mut records = Vec::new();
    let mut start = 0usize;
    for _ in 0..MAX_HISTORY_PAGES {
        let page = client
            .history(since_epoch, start, HISTORY_PAGE_SIZE)
            .await?;
        let page_len = page.len();
        records.extend(page);
        if page_len < HISTORY_PAGE_SIZE {
            break;
        }
        start = start.saturating_add(page_len);
    }
    let mut report = PlexHistorySyncReport {
        fetched: records.len(),
        ..Default::default()
    };
    if records.is_empty() {
        return Ok(report);
    }

    let plex_items = db.list_plex_items(None).await?;
    let mut cat_by_rk: HashMap<String, String> = HashMap::new();
    for p in plex_items {
        if let Some(cid) = p.catalog_item_id {
            cat_by_rk.insert(p.rating_key, cid);
        }
    }

    let mut max_epoch = since_epoch.unwrap_or(0);
    for rec in records {
        let ep_ts = rec.viewed_at.timestamp();
        if ep_ts > max_epoch {
            max_epoch = ep_ts;
        }
        let cat_id_opt = cat_by_rk
            .get(&rec.rating_key)
            .or_else(|| {
                rec.parent_rating_key
                    .as_ref()
                    .and_then(|pk| cat_by_rk.get(pk))
            })
            .cloned();

        let Some(cat_id) = cat_id_opt else {
            report.unlinked += 1;
            continue;
        };

        let dedup_key = format!("{}:{}:{}", rec.rating_key, rec.account_id, ep_ts);
        let profile = if mask_usernames {
            let first = rec.account_name.chars().next().unwrap_or('*');
            format!("{first}***")
        } else {
            rec.account_name.clone()
        };

        let is_new = db
            .record_plex_watch_ingested_if_new(
                &dedup_key,
                &rec.rating_key,
                &profile,
                rec.viewed_at,
                Some(&cat_id),
            )
            .await?;
        if !is_new {
            report.skipped_duplicates += 1;
            continue;
        }

        let media_file_id = db
            .list_media_files(Some(cat_id.clone()))
            .await?
            .into_iter()
            .next()
            .map(|f| f.id)
            .unwrap_or_else(|| format!("plex:{}", rec.rating_key));

        let ev = WatchTelemetryEvent {
            id: Uuid::new_v4().to_string(),
            catalog_item_id: cat_id.clone(),
            media_file_id: media_file_id.clone(),
            profile_name: profile.clone(),
            position_secs: 1.0,
            duration_secs: 1.0,
            completed: true,
            watched_at: rec.viewed_at,
        };
        db.insert_watch_event(&ev).await?;
        events.publish(MonarrEvent::WatchEventRecorded {
            catalog_item_id: cat_id,
            media_file_id,
            profile_name: profile,
            completed: true,
            at: rec.viewed_at,
        });
        report.ingested += 1;
    }

    if max_epoch > since_epoch.unwrap_or(0) {
        let _ = db.set_kv(KV_WATERMARK_KEY, &Value::from(max_epoch)).await;
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Query, http::HeaderMap, routing::get, Json, Router};
    use chrono::Utc;
    use monarr_core::{CatalogItem, MediaKind, SecretString};
    use monarr_db::plex::{PlexItemRow, PlexSectionRow};
    use serde_json::json;
    use std::path::PathBuf;

    #[tokio::test]
    async fn sync_watch_history_paginates_beyond_200_records() {
        let app = Router::new().route(
            "/status/sessions/history/all",
            get(
                |headers: HeaderMap, _q: Query<HashMap<String, String>>| async move {
                    let start: usize = headers
                        .get("X-Plex-Container-Start")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let size: usize = headers
                        .get("X-Plex-Container-Size")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(200);
                    let total = 250usize;
                    let end = (start + size).min(total);
                    let items: Vec<Value> = (start..end)
                        .map(|idx| {
                            json!({
                                "ratingKey": "rk-1",
                                "title": "Arrival",
                                "type": "movie",
                                "accountID": idx as i64 + 1,
                                "account": format!("User{idx}"),
                                "viewedAt": 1_700_000_000i64 + idx as i64
                            })
                        })
                        .collect();
                    Json(json!({ "MediaContainer": { "Metadata": items } }))
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "cat-1".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tmdb:329865".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/movies"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_plex_sections_batch(&[PlexSectionRow {
            section_key: "1".into(),
            title: "Movies".into(),
            section_type: "movie".into(),
            uuid: Some("sec-1".into()),
            locations: vec!["/movies".into()],
            item_count: 1,
            last_synced_at: now,
        }])
        .await
        .unwrap();
        db.upsert_plex_items_batch(&[PlexItemRow {
            rating_key: "rk-1".into(),
            section_key: "1".into(),
            item_type: "movie".into(),
            parent_rating_key: None,
            title: "Arrival".into(),
            year: Some(2016),
            catalog_item_id: Some("cat-1".into()),
            catalog_node_id: None,
            match_confidence: Some("exact_guid".into()),
            file_path: None,
            guids: vec![],
            thumb_path: None,
            art_path: None,
            view_count: 1,
            last_viewed_at: Some(now),
            added_at: Some(now),
            updated_at: now,
        }])
        .await
        .unwrap();

        let rep = sync_watch_history(&client, &db, &EventBus::default(), false)
            .await
            .unwrap();
        assert_eq!(rep.fetched, 250);
        assert_eq!(rep.ingested, 250);
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 250);

        server.abort();
    }
}
