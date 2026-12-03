use crate::client::PlexClient;
use monarr_core::{EventBus, MonarrEvent, Result, WatchTelemetryEvent};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use uuid::Uuid;

const KV_WATERMARK_KEY: &str = "plex.last_history_viewed_at";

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
    let since_epoch = db
        .get_kv(KV_WATERMARK_KEY)
        .await?
        .and_then(|v| v.as_i64());

    let records = client.history(since_epoch, 0, 200).await?;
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
        let _ = db
            .set_kv(KV_WATERMARK_KEY, &Value::from(max_epoch))
            .await;
    }

    Ok(report)
}
