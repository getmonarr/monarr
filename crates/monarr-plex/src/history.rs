#[cfg(test)]
mod atomic_tests;
pub mod projection;
pub use projection::{
    read_history_aggregate, read_history_projection, server_scope_for_client,
    HistoryAggregateProjection, HistoryCompleteness, HistoryPrincipal, HistoryProjection,
    HistoryProjectionQuery, ProjectedHistoryEntry,
};

use crate::client::PlexClient;
use monarr_core::{EventBus, MonarrError, MonarrEvent, Result, WatchTelemetryEvent};
use monarr_db::rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use monarr_db::Database;
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use url::Url;
use uuid::Uuid;

const PLEX_ITEM_VISIBLE_SQL: &str = "(
    NOT (
        (
            plex_items.catalog_item_id IS NOT NULL
            AND TRIM(plex_items.catalog_item_id) != ''
            AND EXISTS (
                SELECT 1
                FROM catalog_items c
                WHERE TRIM(c.id) = TRIM(plex_items.catalog_item_id)
                  AND monarr_restricted_kind(c.kind)
            )
        )
        OR (
            plex_items.catalog_node_id IS NOT NULL
            AND TRIM(plex_items.catalog_node_id) != ''
            AND EXISTS (
                SELECT 1
                FROM catalog_nodes n
                JOIN catalog_items c ON TRIM(c.id) = TRIM(n.catalog_item_id)
                WHERE TRIM(n.id) = TRIM(plex_items.catalog_node_id)
                  AND monarr_restricted_kind(c.kind)
            )
        )
    )
)";

const KV_SCOPED_WATERMARK_PREFIX: &str = "plex.history_watermark.v2.";
const HISTORY_PAGE_SIZE: usize = 200;
/// Per-run page budget. A larger backlog resumes from the persisted watermark on the next run.
const MAX_HISTORY_PAGES: usize = 50;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ScopedHistoryWatermark {
    viewed_at_epoch: i64,
    scope_fingerprint: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    per_library: HashMap<String, i64>,
}

fn normalized_origin(raw: &str) -> String {
    if let Ok(parsed) = Url::parse(raw.trim()) {
        let scheme = parsed.scheme();
        let host = parsed.host_str().unwrap_or("");
        let path = parsed.path().trim_end_matches('/');
        return match parsed.port_or_known_default() {
            Some(port) => format!("{scheme}://{host}:{port}{path}"),
            None => format!("{scheme}://{host}{path}"),
        };
    }
    raw.trim().trim_end_matches('/').to_string()
}

pub(crate) async fn resolve_server_scope(client: &PlexClient) -> Result<String> {
    match client.identity().await {
        Ok(id) if !id.machine_identifier.trim().is_empty() => {
            Ok(format!("machine:{}", id.machine_identifier.trim()))
        }
        Ok(_) | Err(MonarrError::NotFound(_) | MonarrError::Parse(_)) => {
            Ok(format!("origin:{}", normalized_origin(client.base_url())))
        }
        Err(e) => Err(e),
    }
}

async fn resolve_library_scope(db: &Database) -> Result<Vec<String>> {
    let sections = db.list_plex_sections().await?;
    let mut keys: Vec<String> = sections
        .into_iter()
        .map(
            |s| match s.uuid.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
                Some(uuid) => format!("{}:{uuid}", s.section_key.trim()),
                None => s.section_key.trim().to_string(),
            },
        )
        .filter(|k| !k.is_empty())
        .collect();
    keys.sort();
    keys.dedup();
    Ok(keys)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let sum = digest(&SHA256, bytes);
    let mut hex = String::with_capacity(sum.as_ref().len() * 2);
    for b in sum.as_ref() {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn scope_fingerprint(
    server_scope: &str,
    library_scope: &[String],
    account_scope: Option<&str>,
) -> String {
    let canonical = serde_json::json!({
        "server": server_scope,
        "libraries": library_scope,
        "account": account_scope,
    });
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    sha256_hex(&bytes)
}

fn watermark_kv_key(scope_fingerprint: &str) -> String {
    format!("{KV_SCOPED_WATERMARK_PREFIX}{scope_fingerprint}")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlexHistorySyncReport {
    pub fetched: usize,
    pub ingested: usize,
    pub skipped_duplicates: usize,
    pub unlinked: usize,
    /// Rows held because an unscoped legacy ingest row exists and server provenance
    /// cannot be proved without risking silent replay or misattribution.
    #[serde(default)]
    pub held_ambiguous_legacy: usize,
    /// True only when the scan reached the final history page. False means newer
    /// history remains unread and must be treated as unknown.
    #[serde(default)]
    pub complete: bool,
}

pub async fn sync_watch_history(
    client: &PlexClient,
    db: &Database,
    events: &EventBus,
    mask_usernames: bool,
) -> Result<PlexHistorySyncReport> {
    sync_watch_history_bounded_scoped(
        client,
        db,
        events,
        mask_usernames,
        None,
        HISTORY_PAGE_SIZE,
        MAX_HISTORY_PAGES,
    )
    .await
}

pub async fn sync_watch_history_scoped(
    client: &PlexClient,
    db: &Database,
    events: &EventBus,
    mask_usernames: bool,
    account_scope: Option<&str>,
) -> Result<PlexHistorySyncReport> {
    sync_watch_history_bounded_scoped(
        client,
        db,
        events,
        mask_usernames,
        account_scope,
        HISTORY_PAGE_SIZE,
        MAX_HISTORY_PAGES,
    )
    .await
}

#[cfg(test)]
async fn sync_watch_history_bounded(
    client: &PlexClient,
    db: &Database,
    events: &EventBus,
    mask_usernames: bool,
    page_size: usize,
    max_pages: usize,
) -> Result<PlexHistorySyncReport> {
    sync_watch_history_bounded_scoped(
        client,
        db,
        events,
        mask_usernames,
        None,
        page_size,
        max_pages,
    )
    .await
}

const KV_SELECT_SQL: &str = "SELECT value_json FROM kv_settings WHERE key = ?1";

fn get_kv_tx(tx: &Transaction<'_>, key: &str) -> Result<Option<serde_json::Value>> {
    let mut stmt = tx
        .prepare_cached(KV_SELECT_SQL)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let raw = stmt
        .query_row(params![key], |row| row.get::<_, String>(0))
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    raw.map(|s| {
        serde_json::from_str(&s)
            .map_err(|e| MonarrError::Parse(format!("invalid kv json for {key}: {e}")))
    })
    .transpose()
}

fn cursor_moved_since_snapshot(
    snapshot_since_epoch: Option<i64>,
    tx_since_epoch: Option<i64>,
) -> bool {
    snapshot_since_epoch != tx_since_epoch
}

async fn sync_watch_history_bounded_scoped(
    client: &PlexClient,
    db: &Database,
    events: &EventBus,
    mask_usernames: bool,
    account_scope: Option<&str>,
    page_size: usize,
    max_pages: usize,
) -> Result<PlexHistorySyncReport> {
    let clean_account = account_scope.map(str::trim).filter(|s| !s.is_empty());
    let server_scope = resolve_server_scope(client).await?;
    let server_fp = sha256_hex(server_scope.as_bytes());
    let library_scope = resolve_library_scope(db).await?;
    let scope_fp = scope_fingerprint(&server_scope, &library_scope, clean_account);
    let scope_kv_key = watermark_kv_key(&scope_fp);
    let existing_wm = db
        .get_kv(&scope_kv_key)
        .await?
        .and_then(|v| serde_json::from_value::<ScopedHistoryWatermark>(v).ok())
        .filter(|wm| wm.scope_fingerprint == scope_fp);
    let since_epoch = existing_wm.as_ref().map(|wm| wm.viewed_at_epoch);
    // Plex may read `viewedAt>` as strictly greater. Query one second below the watermark so
    // plays sharing the watermark second are re-read. The dedup key absorbs the overlap.
    let query_since = since_epoch.map(|w| w.saturating_sub(1));

    let mut records = Vec::new();
    let mut start = 0usize;
    let mut complete = false;
    for _ in 0..max_pages {
        if page_size == 0 {
            complete = true;
            break;
        }
        let (page, raw_len) = match client.history(query_since, start, page_size).await {
            Ok(res) => res,
            Err(e) if start > 0 && !matches!(e, MonarrError::Policy(_)) => {
                tracing::warn!(
                    error = %monarr_core::redact_audit_detail(&e.to_string()),
                    start,
                    "plex history page fetch failed after partial progress; marking sync incomplete"
                );
                break;
            }
            Err(e) => return Err(e),
        };
        records.extend(page);
        if raw_len == 0 || raw_len < page_size {
            complete = true;
            break;
        }
        start = start.saturating_add(raw_len);
    }
    let page_complete = complete;

    if records.iter().any(|r| r.account_name.trim().is_empty()) {
        let acct_names = client.list_accounts().await.unwrap_or_default();
        for rec in &mut records {
            if rec.account_name.trim().is_empty() {
                rec.account_name = acct_names
                    .get(rec.account_id.trim())
                    .cloned()
                    .unwrap_or_else(|| "Plex User".to_string());
            }
        }
    }

    // Pages are requested oldest-first, so a page-capped scan has read every play older than
    // its last row. Advancing to that row's second is safe because the next run re-reads it.
    // If the server ignored the sort order, only a scan that reached the final page may advance.
    let ascending = records
        .windows(2)
        .all(|w| w[0].viewed_at.timestamp() <= w[1].viewed_at.timestamp());
    let next_watermark = if complete || ascending {
        records.iter().map(|r| r.viewed_at.timestamp()).max()
    } else {
        None
    };

    let mut report = PlexHistorySyncReport {
        fetched: records.len(),
        complete,
        ..Default::default()
    };

    let mut cat_by_rk: HashMap<String, String> = HashMap::new();
    let mut section_by_rk: HashMap<String, String> = HashMap::new();
    let mut file_path_by_rk: HashMap<String, String> = HashMap::new();
    let mut known_plex_only_rks: HashSet<String> = HashSet::new();
    let mut media_files_by_cat: HashMap<String, Vec<(String, String)>> = HashMap::new();
    if !records.is_empty() {
        let mut needed_rks: Vec<String> = Vec::with_capacity(records.len() * 2);
        for rec in &records {
            if !rec.rating_key.trim().is_empty() {
                needed_rks.push(rec.rating_key.clone());
            }
            if let Some(pk) = rec
                .parent_rating_key
                .as_ref()
                .filter(|k| !k.trim().is_empty())
            {
                needed_rks.push(pk.clone());
            }
        }
        needed_rks.sort();
        needed_rks.dedup();
        if !needed_rks.is_empty() {
            let lookup_rows = db
                .with_conn(move |conn| {
                    let db_err =
                        |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                    let mut out = Vec::new();
                    for chunk in needed_rks.chunks(400) {
                        let placeholders = std::iter::repeat_n("?", chunk.len())
                            .collect::<Vec<_>>()
                            .join(",");
                        let sql = format!(
                            "SELECT rating_key, section_key, catalog_item_id, file_path
                             FROM plex_items
                             WHERE rating_key IN ({placeholders})
                               AND {PLEX_ITEM_VISIBLE_SQL}"
                        );
                        let mut stmt = conn.prepare(&sql).map_err(db_err)?;
                        let params_iter =
                            monarr_db::rusqlite::params_from_iter(chunk.iter().map(String::as_str));
                        let rows = stmt
                            .query_map(params_iter, |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, Option<String>>(2)?,
                                    r.get::<_, Option<String>>(3)?,
                                ))
                            })
                            .map_err(db_err)?;
                        for row in rows {
                            out.push(row.map_err(db_err)?);
                        }
                    }
                    Ok(out)
                })
                .await?;
            for (rk, sk, cid_opt, fp_opt) in lookup_rows {
                section_by_rk.insert(rk.clone(), sk);
                if let Some(fp) = fp_opt.filter(|s| !s.is_empty()) {
                    file_path_by_rk.insert(rk.clone(), fp);
                }
                if let Some(cid) = cid_opt {
                    cat_by_rk.insert(rk, cid);
                } else {
                    known_plex_only_rks.insert(rk);
                }
            }
        }
        for rec in &records {
            let cat_id_opt = cat_by_rk.get(&rec.rating_key).or_else(|| {
                rec.parent_rating_key
                    .as_ref()
                    .and_then(|pk| cat_by_rk.get(pk))
            });
            if let Some(cat_id) = cat_id_opt {
                if !media_files_by_cat.contains_key(cat_id) {
                    let entries = db
                        .list_media_files(Some(cat_id.clone()))
                        .await?
                        .into_iter()
                        .map(|f| (f.id, f.path.to_string_lossy().into_owned()))
                        .collect();
                    media_files_by_cat.insert(cat_id.clone(), entries);
                }
            }
        }
    }

    let clean_account_owned = clean_account.map(str::to_string);
    let (report, pending_bus_events) = db
        .with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let tx_existing_wm = get_kv_tx(&tx, &scope_kv_key)?
                .and_then(|v| serde_json::from_value::<ScopedHistoryWatermark>(v).ok())
                .filter(|wm| wm.scope_fingerprint == scope_fp);
            let tx_since_epoch = tx_existing_wm.as_ref().map(|wm| wm.viewed_at_epoch);

            if cursor_moved_since_snapshot(since_epoch, tx_since_epoch) {
                return Err(MonarrError::Policy(
                    "stale plex history scan: watermark cursor moved during fetch; retry".into(),
                ));
            }

            let mut per_library_max: HashMap<String, i64> = HashMap::new();
            let mut projected_events: Vec<projection::ProjectionIngestEvent> = Vec::new();
            let mut pending_bus_events: Vec<MonarrEvent> = Vec::new();
            let mut earliest_uncertain_ts: Option<i64> = None;

            for rec in records {
                let ep_ts = rec.viewed_at.timestamp();
                let section_key = section_by_rk
                    .get(&rec.rating_key)
                    .or_else(|| {
                        rec.parent_rating_key
                            .as_ref()
                            .and_then(|pk| section_by_rk.get(pk))
                    })
                    .cloned();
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
                    let is_known_plex_only = known_plex_only_rks.contains(&rec.rating_key)
                        || rec
                            .parent_rating_key
                            .as_ref()
                            .is_some_and(|pk| known_plex_only_rks.contains(pk));
                    // Hold the watermark for transient sync gaps (absent from plex_items on a
                    // non-page-capped scan), but never let a known Plex-only item or an older
                    // unlinked play in a page-capped ascending scan permanently freeze ingestion.
                    if !is_known_plex_only && (page_complete || !ascending) {
                        earliest_uncertain_ts =
                            Some(earliest_uncertain_ts.map_or(ep_ts, |prev| prev.min(ep_ts)));
                    }
                    continue;
                };

                if complete || ascending {
                    if let Some(ref sk) = section_key {
                        per_library_max
                            .entry(sk.clone())
                            .and_modify(|prev| *prev = (*prev).max(ep_ts))
                            .or_insert(ep_ts);
                    }
                }

                let normalized_account = rec.account_id.trim();
                let legacy_dedup_key =
                    format!("{}:{}:{}", rec.rating_key, normalized_account, ep_ts);
                let dedup_key = format!("srv:{server_fp}:{legacy_dedup_key}");
                let profile = if mask_usernames {
                    let first = rec.account_name.chars().next().unwrap_or('*');
                    format!("{first}***")
                } else {
                    rec.account_name.clone()
                };

                match Database::record_plex_watch_ingested_scoped_if_new_tx(
                    &tx,
                    &dedup_key,
                    &legacy_dedup_key,
                    &rec.rating_key,
                    &profile,
                    rec.viewed_at,
                    Some(&cat_id),
                )? {
                    Some(true) => {}
                    Some(false) => {
                        report.skipped_duplicates += 1;
                        if let Some(sk) = section_key {
                            if !normalized_account.is_empty()
                                && clean_account_owned
                                    .as_deref()
                                    .is_none_or(|acct| normalized_account == acct)
                            {
                                projected_events.push(projection::ProjectionIngestEvent {
                                    dedup_key,
                                    rating_key: rec.rating_key.clone(),
                                    section_key: sk,
                                    catalog_item_id: cat_id,
                                    title: rec.title,
                                    account_id: normalized_account.to_string(),
                                    viewed_at_epoch: ep_ts,
                                });
                            }
                        }
                        continue;
                    }
                    None => {
                        report.held_ambiguous_legacy += 1;
                        earliest_uncertain_ts =
                            Some(earliest_uncertain_ts.map_or(ep_ts, |prev| prev.min(ep_ts)));
                        continue;
                    }
                }

                if let Some(sk) = section_key {
                    if !normalized_account.is_empty() {
                        projected_events.push(projection::ProjectionIngestEvent {
                            dedup_key,
                            rating_key: rec.rating_key.clone(),
                            section_key: sk,
                            catalog_item_id: cat_id.clone(),
                            title: rec.title.clone(),
                            account_id: normalized_account.to_string(),
                            viewed_at_epoch: ep_ts,
                        });
                    }
                }

                let media_file_id = if rec.item_type.eq_ignore_ascii_case("episode") {
                    file_path_by_rk
                        .get(&rec.rating_key)
                        .and_then(|ep_fp| {
                            media_files_by_cat.get(&cat_id).and_then(|files| {
                                files
                                    .iter()
                                    .find(|(_, path)| path == ep_fp)
                                    .map(|(id, _)| id.clone())
                            })
                        })
                        .unwrap_or_else(|| format!("plex:{}", rec.rating_key))
                } else {
                    media_files_by_cat
                        .get(&cat_id)
                        .and_then(|files| files.first().map(|(id, _)| id.clone()))
                        .unwrap_or_else(|| format!("plex:{}", rec.rating_key))
                };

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
                Database::insert_watch_event_tx(&tx, &ev)?;
                pending_bus_events.push(MonarrEvent::WatchEventRecorded {
                    catalog_item_id: cat_id,
                    media_file_id,
                    profile_name: profile,
                    completed: true,
                    at: rec.viewed_at,
                });
                report.ingested += 1;
            }

            if report.unlinked > 0 || report.held_ambiguous_legacy > 0 {
                complete = false;
                report.complete = false;
            }
            let effective_next_watermark = match (next_watermark, earliest_uncertain_ts) {
                (Some(wm), Some(uncertain_ts)) => Some(wm.min(uncertain_ts)),
                (wm, _) => wm,
            };
            let advanced_wm = effective_next_watermark
                .filter(|next| tx_since_epoch.is_none_or(|prev| *next > prev));
            if let Some(next) = advanced_wm {
                let mut merged_per_lib = tx_existing_wm
                    .as_ref()
                    .map(|wm| wm.per_library.clone())
                    .unwrap_or_default();
                for (sec, ts) in per_library_max {
                    let capped_ts = ts.min(next);
                    merged_per_lib
                        .entry(sec)
                        .and_modify(|prev| *prev = (*prev).max(capped_ts))
                        .or_insert(capped_ts);
                }
                let updated = ScopedHistoryWatermark {
                    viewed_at_epoch: next,
                    scope_fingerprint: scope_fp,
                    per_library: merged_per_lib,
                };
                let val = serde_json::to_value(&updated).map_err(|e| {
                    MonarrError::Parse(format!("failed to serialize scoped history watermark: {e}"))
                })?;
                Database::set_kv_tx(&tx, &scope_kv_key, &val)?;
            }

            projection::record_sync_projection_tx(
                &tx,
                &server_scope,
                clean_account_owned.as_deref(),
                complete,
                advanced_wm.or(tx_since_epoch),
                &projected_events,
            )?;

            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((report, pending_bus_events))
        })
        .await?;

    for ev in pending_bus_events {
        events.publish(ev);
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
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use std::sync::Arc;

    pub(super) const BASE_TS: i64 = 1_700_000_000;

    pub(super) async fn seed_linked_movie(db: &Database) {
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
    }

    /// Mock history endpoint over `(viewed_at offset, account id)` plays. It honors container
    /// paging and reads `viewedAt>` strictly, the reading that drops equal-second plays.
    /// With `honor_sort` false it always answers newest-first like a server ignoring `sort`.
    async fn spawn_history_fixture(
        plays: Vec<(i64, i64)>,
        honor_sort: bool,
    ) -> (PlexClient, tokio::task::JoinHandle<()>) {
        let plays = Arc::new(plays);
        let app = Router::new().route(
            "/status/sessions/history/all",
            get(
                move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                    let plays = plays.clone();
                    async move {
                        let header = |name: &str| {
                            headers
                                .get(name)
                                .and_then(|v| v.to_str().ok())
                                .and_then(|s| s.parse::<usize>().ok())
                        };
                        let start = header("X-Plex-Container-Start").unwrap_or(0);
                        let size = header("X-Plex-Container-Size").unwrap_or(200);
                        let since = q.get("viewedAt>").and_then(|s| s.parse::<i64>().ok());
                        let mut rows: Vec<(i64, i64)> = plays
                            .iter()
                            .map(|(offset, account)| (BASE_TS + offset, *account))
                            .filter(|(ts, _)| since.is_none_or(|s| *ts > s))
                            .collect();
                        rows.sort_by_key(|(ts, _)| *ts);
                        let newest_first =
                            !honor_sort || q.get("sort").is_none_or(|s| s.ends_with(":desc"));
                        if newest_first {
                            rows.reverse();
                        }
                        let items: Vec<Value> = rows
                            .into_iter()
                            .skip(start)
                            .take(size)
                            .map(|(ts, account)| {
                                json!({
                                    "ratingKey": "rk-1",
                                    "title": "Arrival",
                                    "type": "movie",
                                    "accountID": account,
                                    "account": format!("User{account}"),
                                    "viewedAt": ts
                                })
                            })
                            .collect();
                        Json(json!({ "MediaContainer": { "Metadata": items } }))
                    }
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
        (client, server)
    }

    async fn watermark_record(
        client: &PlexClient,
        db: &Database,
        account_scope: Option<&str>,
    ) -> Option<ScopedHistoryWatermark> {
        let clean_account = account_scope.map(str::trim).filter(|s| !s.is_empty());
        let server_scope = resolve_server_scope(client).await.unwrap();
        let library_scope = resolve_library_scope(db).await.unwrap();
        let fp = scope_fingerprint(&server_scope, &library_scope, clean_account);
        let key = watermark_kv_key(&fp);
        db.get_kv(&key)
            .await
            .unwrap()
            .and_then(|v| serde_json::from_value::<ScopedHistoryWatermark>(v).ok())
    }

    async fn watermark(client: &PlexClient, db: &Database) -> Option<i64> {
        watermark_record(client, db, None)
            .await
            .map(|wm| wm.viewed_at_epoch)
    }

    /// Seven plays with three sharing one second across a page boundary.
    fn equal_second_plays() -> Vec<(i64, i64)> {
        vec![(0, 1), (1, 2), (2, 3), (2, 4), (2, 5), (3, 6), (4, 7)]
    }

    #[tokio::test]
    async fn page_capped_history_scan_resumes_without_losing_older_or_equal_second_plays() {
        let (client, server) = spawn_history_fixture(equal_second_plays(), true).await;
        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;
        let bus = EventBus::default();

        // Two pages of two rows read four of seven plays and must report the gap.
        let first = sync_watch_history_bounded(&client, &db, &bus, false, 2, 2)
            .await
            .unwrap();
        assert!(!first.complete);
        assert_eq!(first.ingested, 4);
        // Never past the unread play that shares the last read second.
        assert_eq!(watermark(&client, &db).await, Some(BASE_TS + 2));

        let second = sync_watch_history_bounded(&client, &db, &bus, false, 2, 2)
            .await
            .unwrap();
        assert!(!second.complete);
        assert_eq!(second.ingested, 2);
        assert_eq!(second.skipped_duplicates, 2);

        let third = sync_watch_history_bounded(&client, &db, &bus, false, 2, 2)
            .await
            .unwrap();
        assert!(third.complete);
        assert_eq!(third.ingested, 1);
        assert_eq!(watermark(&client, &db).await, Some(BASE_TS + 4));

        let replay = sync_watch_history_bounded(&client, &db, &bus, false, 2, 2)
            .await
            .unwrap();
        assert!(replay.complete);
        assert_eq!(replay.ingested, 0);
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 7);

        server.abort();
    }

    #[tokio::test]
    async fn page_capped_scan_on_server_ignoring_sort_keeps_watermark() {
        let (client, server) = spawn_history_fixture(equal_second_plays(), false).await;
        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;
        let bus = EventBus::default();

        // Newest-first rows with the final page missing must not move the watermark.
        let truncated = sync_watch_history_bounded(&client, &db, &bus, false, 2, 2)
            .await
            .unwrap();
        assert!(!truncated.complete);
        assert_eq!(truncated.ingested, 4);
        assert_eq!(watermark(&client, &db).await, None);

        // A scan that reaches the final page picks up the older plays exactly once.
        let full = sync_watch_history_bounded(&client, &db, &bus, false, 2, 4)
            .await
            .unwrap();
        assert!(full.complete);
        assert_eq!(full.ingested, 3);
        assert_eq!(full.skipped_duplicates, 4);
        assert_eq!(watermark(&client, &db).await, Some(BASE_TS + 4));
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 7);

        server.abort();
    }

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
        seed_linked_movie(&db).await;

        let rep = sync_watch_history(&client, &db, &EventBus::default(), false)
            .await
            .unwrap();
        assert!(rep.complete);
        assert_eq!(rep.fetched, 250);
        assert_eq!(rep.ingested, 250);
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 250);

        server.abort();
    }

    pub(super) async fn spawn_scoped_history_fixture(
        machine_id: &str,
        rating_key: &str,
        plays: Vec<(i64, i64)>,
    ) -> (PlexClient, tokio::task::JoinHandle<()>) {
        let plays = Arc::new(plays);
        let mid = machine_id.to_string();
        let rk = rating_key.to_string();
        let app = Router::new()
            .route(
                "/identity",
                get(move || {
                    let mid = mid.clone();
                    async move {
                        Json(json!({
                            "MediaContainer": {
                                "machineIdentifier": mid,
                                "friendlyName": "Fixture",
                                "version": "1.0"
                            }
                        }))
                    }
                }),
            )
            .route(
                "/status/sessions/history/all",
                get(
                    move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                        let plays = plays.clone();
                        let rk = rk.clone();
                        async move {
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
                            let since = q.get("viewedAt>").and_then(|s| s.parse::<i64>().ok());
                            let mut rows: Vec<(i64, i64)> = plays
                                .iter()
                                .map(|(offset, account)| (BASE_TS + offset, *account))
                                .filter(|(ts, _)| since.is_none_or(|s| *ts > s))
                                .collect();
                            rows.sort_by_key(|(ts, _)| *ts);
                            let items: Vec<Value> = rows
                                .into_iter()
                                .skip(start)
                                .take(size)
                                .map(|(ts, account)| {
                                    json!({
                                        "ratingKey": rk,
                                        "title": "Arrival",
                                        "type": "movie",
                                        "accountID": account,
                                        "account": format!("User{account}"),
                                        "viewedAt": ts
                                    })
                                })
                                .collect();
                            Json(json!({ "MediaContainer": { "Metadata": items } }))
                        }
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
            SecretString::new("tok-secret-credential"),
            "cid".into(),
        )
        .unwrap();
        (client, server)
    }

    #[tokio::test]
    async fn scoped_watermark_ignores_legacy_global_marker_and_avoids_credentials() {
        let (client, server) =
            spawn_scoped_history_fixture("srv-1", "rk-1", vec![(1, 1), (2, 2), (3, 3)]).await;
        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;
        // Legacy global watermark ahead of all plays must not be reused.
        db.set_kv("plex.last_history_viewed_at", &Value::from(BASE_TS + 100))
            .await
            .unwrap();

        let rep = sync_watch_history_scoped(
            &client,
            &db,
            &EventBus::default(),
            false,
            Some("acct-raw-1"),
        )
        .await
        .unwrap();
        assert!(rep.complete);
        assert_eq!(rep.ingested, 3);

        let wm = watermark_record(&client, &db, Some("acct-raw-1"))
            .await
            .unwrap();
        assert_eq!(wm.viewed_at_epoch, BASE_TS + 3);
        assert_eq!(wm.scope_fingerprint.len(), 64);
        assert_eq!(wm.per_library.get("1").copied(), Some(BASE_TS + 3));
        let serialized = serde_json::to_string(&wm).unwrap();
        assert!(!serialized.contains("tok-secret-credential"));
        assert!(!serialized.contains("srv-1"));
        assert!(!serialized.contains("acct-raw-1"));
        assert!(!serialized.contains("127.0.0.1"));

        // Origin-fallback server (no /identity) must not persist normalized origin URLs either.
        let (origin_client, origin_server) = spawn_history_fixture(vec![(4, 4)], true).await;
        let rep_origin = sync_watch_history_scoped(
            &origin_client,
            &db,
            &EventBus::default(),
            false,
            Some("acct-raw-2"),
        )
        .await
        .unwrap();
        assert_eq!(rep_origin.ingested, 1);
        let origin_wm = watermark_record(&origin_client, &db, Some("acct-raw-2"))
            .await
            .unwrap();
        let origin_serialized = serde_json::to_string(&origin_wm).unwrap();
        assert!(!origin_serialized.contains("http://"));
        assert!(!origin_serialized.contains("127.0.0.1"));
        assert!(!origin_serialized.contains("acct-raw-2"));

        origin_server.abort();
        server.abort();
    }

    #[tokio::test]
    async fn scoped_watermark_isolates_source_library_and_account_switches() {
        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;
        let bus = EventBus::default();

        // 1. Sync Server A up to BASE_TS + 10.
        let (client_a, server_a) =
            spawn_scoped_history_fixture("srv-a", "rk-1", vec![(10, 1)]).await;
        let rep_a = sync_watch_history_scoped(&client_a, &db, &bus, false, Some("acct-1"))
            .await
            .unwrap();
        assert_eq!(rep_a.ingested, 1);
        assert_eq!(
            watermark_record(&client_a, &db, Some("acct-1"))
                .await
                .unwrap()
                .viewed_at_epoch,
            BASE_TS + 10
        );

        // 2. Switch account on same server & library: older play at BASE_TS + 2 must still ingest.
        let (client_a2, server_a2) =
            spawn_scoped_history_fixture("srv-a", "rk-1", vec![(2, 2)]).await;
        let rep_acct = sync_watch_history_scoped(&client_a2, &db, &bus, false, Some("acct-2"))
            .await
            .unwrap();
        assert_eq!(rep_acct.ingested, 1);

        // 3. Switch source server (srv-b) with older play at BASE_TS + 3: must not reuse srv-a watermark.
        let (client_b, server_b) =
            spawn_scoped_history_fixture("srv-b", "rk-1", vec![(3, 3)]).await;
        let rep_b = sync_watch_history_scoped(&client_b, &db, &bus, false, Some("acct-1"))
            .await
            .unwrap();
        assert_eq!(rep_b.ingested, 1);

        // 4. Switch library scope on srv-a (section 2 / sec-2) with older play at BASE_TS + 4.
        let now = Utc::now();
        db.upsert_plex_sections_batch(&[PlexSectionRow {
            section_key: "2".into(),
            title: "Movies 2".into(),
            section_type: "movie".into(),
            uuid: Some("sec-2".into()),
            locations: vec!["/movies2".into()],
            item_count: 1,
            last_synced_at: now,
        }])
        .await
        .unwrap();
        db.upsert_plex_items_batch(&[PlexItemRow {
            rating_key: "rk-2".into(),
            section_key: "2".into(),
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
        let (client_a_lib2, server_a_lib2) =
            spawn_scoped_history_fixture("srv-a", "rk-2", vec![(4, 4)]).await;
        let rep_lib2 = sync_watch_history_scoped(&client_a_lib2, &db, &bus, false, Some("acct-1"))
            .await
            .unwrap();
        assert_eq!(rep_lib2.ingested, 1);
        assert_eq!(
            watermark_record(&client_a_lib2, &db, Some("acct-1"))
                .await
                .unwrap()
                .per_library
                .get("2")
                .copied(),
            Some(BASE_TS + 4)
        );
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 4);

        server_a.abort();
        server_a2.abort();
        server_b.abort();
        server_a_lib2.abort();
    }

    #[tokio::test]
    async fn equal_ids_at_same_second_on_two_servers_both_ingest_and_repeat_dedups() {
        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;
        let bus = EventBus::default();

        let (client_a, server_a) =
            spawn_scoped_history_fixture("srv-a", "rk-1", vec![(5, 1)]).await;
        let (client_b, server_b) =
            spawn_scoped_history_fixture("srv-b", "rk-1", vec![(5, 1)]).await;

        let rep_a = sync_watch_history(&client_a, &db, &bus, false)
            .await
            .unwrap();
        assert_eq!(rep_a.ingested, 1);
        assert_eq!(rep_a.skipped_duplicates, 0);
        assert_eq!(rep_a.held_ambiguous_legacy, 0);

        let rep_b = sync_watch_history(&client_b, &db, &bus, false)
            .await
            .unwrap();
        assert_eq!(rep_b.ingested, 1);
        assert_eq!(rep_b.skipped_duplicates, 0);
        assert_eq!(rep_b.held_ambiguous_legacy, 0);
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 2);

        let rep_a_repeat = sync_watch_history(&client_a, &db, &bus, false)
            .await
            .unwrap();
        assert_eq!(rep_a_repeat.ingested, 0);
        assert_eq!(rep_a_repeat.skipped_duplicates, 1);

        let rep_b_repeat = sync_watch_history(&client_b, &db, &bus, false)
            .await
            .unwrap();
        assert_eq!(rep_b_repeat.ingested, 0);
        assert_eq!(rep_b_repeat.skipped_duplicates, 1);
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 2);

        server_a.abort();
        server_b.abort();
    }

    #[tokio::test]
    async fn ambiguous_unscoped_legacy_ingest_row_is_held_not_replayed_or_claimed() {
        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;
        let bus = EventBus::default();

        let legacy_ts = chrono::DateTime::from_timestamp(BASE_TS + 5, 0).unwrap();
        assert!(db
            .record_plex_watch_ingested_if_new(
                "rk-1:1:1700000005",
                "rk-1",
                "User1",
                legacy_ts,
                Some("cat-1"),
            )
            .await
            .unwrap());

        let (client_a, server_a) =
            spawn_scoped_history_fixture("srv-a", "rk-1", vec![(5, 1), (6, 2)]).await;
        let (client_b, server_b) =
            spawn_scoped_history_fixture("srv-b", "rk-1", vec![(5, 1)]).await;

        let rep_a = sync_watch_history(&client_a, &db, &bus, false)
            .await
            .unwrap();
        assert_eq!(rep_a.held_ambiguous_legacy, 1);
        assert_eq!(rep_a.ingested, 1);

        let rep_b = sync_watch_history(&client_b, &db, &bus, false)
            .await
            .unwrap();
        assert_eq!(rep_b.held_ambiguous_legacy, 1);
        assert_eq!(rep_b.ingested, 0);
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 1);

        server_a.abort();
        server_b.abort();
    }

    #[tokio::test]
    async fn truncated_final_page_recovers_without_advancing_cursor_or_duplicating() {
        use axum::{http::StatusCode, response::IntoResponse};
        use std::sync::atomic::{AtomicBool, Ordering};

        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "cat-2".into(),
            kind: MediaKind::Movie,
            title: "Dune".into(),
            year: Some(2021),
            external_id: Some("tmdb:438631".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/movies2"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_plex_sections_batch(&[PlexSectionRow {
            section_key: "2".into(),
            title: "Movies 2".into(),
            section_type: "movie".into(),
            uuid: Some("sec-2".into()),
            locations: vec!["/movies2".into()],
            item_count: 1,
            last_synced_at: now,
        }])
        .await
        .unwrap();
        db.upsert_plex_items_batch(&[PlexItemRow {
            rating_key: "rk-2".into(),
            section_key: "2".into(),
            item_type: "movie".into(),
            parent_rating_key: None,
            title: "Dune".into(),
            year: Some(2021),
            catalog_item_id: Some("cat-2".into()),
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

        let mut plays: Vec<(&'static str, i64, i64)> = Vec::with_capacity(450);
        // Page 0 (200 rows): 198 sequential plays + 1 duplicate stop + 1 overlapping session.
        for offset in 0..198 {
            plays.push(("rk-1", offset, 1));
        }
        plays.push(("rk-1", 50, 1));
        plays.push(("rk-1", 100, 2));
        // Page 1 (200 rows): 199 sequential plays + 1 overlapping play in library 2.
        for offset in 198..397 {
            plays.push(("rk-1", offset, 1));
        }
        plays.push(("rk-2", 396, 1));
        // Page 2 (50 rows): 30 plays in library 1, then 20 plays in library 2.
        for offset in 397..427 {
            plays.push(("rk-1", offset, 1));
        }
        for offset in 427..447 {
            plays.push(("rk-2", offset, 2));
        }
        assert_eq!(plays.len(), 450);

        let plays = Arc::new(plays);
        let truncate_final = Arc::new(AtomicBool::new(true));
        let truncate_ref = truncate_final.clone();
        let app = Router::new()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "srv-p16a",
                            "friendlyName": "Fixture",
                            "version": "1.0"
                        }
                    }))
                }),
            )
            .route(
                "/status/sessions/history/all",
                get(
                    move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                        let plays = plays.clone();
                        let truncate_final = truncate_ref.clone();
                        async move {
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
                            if truncate_final.load(Ordering::SeqCst) && start >= 400 {
                                return (StatusCode::OK, "{\"MediaContainer\":").into_response();
                            }
                            let since = q.get("viewedAt>").and_then(|s| s.parse::<i64>().ok());
                            let mut rows: Vec<(&'static str, i64, i64)> = plays
                                .iter()
                                .map(|(rk, offset, acct)| (*rk, BASE_TS + offset, *acct))
                                .filter(|(_, ts, _)| since.is_none_or(|s| *ts > s))
                                .collect();
                            rows.sort_by_key(|(_, ts, _)| *ts);
                            let items: Vec<Value> = rows
                                .into_iter()
                                .skip(start)
                                .take(size)
                                .map(|(rk, ts, acct)| {
                                    json!({
                                        "ratingKey": rk,
                                        "title": if rk == "rk-1" { "Arrival" } else { "Dune" },
                                        "type": "movie",
                                        "accountID": acct,
                                        "account": format!("User{acct}"),
                                        "viewedAt": ts
                                    })
                                })
                                .collect();
                            Json(json!({ "MediaContainer": { "Metadata": items } })).into_response()
                        }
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
        let bus = EventBus::default();

        // 1. Truncated final page after two full pages marks incomplete and caps cursor at 396.
        let rep1 = sync_watch_history_scoped(&client, &db, &bus, false, Some("acct-p16a"))
            .await
            .unwrap();
        assert!(!rep1.complete);
        assert_eq!(rep1.fetched, 400);
        assert_eq!(rep1.ingested, 399);
        assert_eq!(rep1.skipped_duplicates, 1);

        let wm1 = watermark_record(&client, &db, Some("acct-p16a"))
            .await
            .unwrap();
        assert_eq!(wm1.viewed_at_epoch, BASE_TS + 396);
        assert_eq!(wm1.per_library.get("1").copied(), Some(BASE_TS + 396));
        assert_eq!(wm1.per_library.get("2").copied(), Some(BASE_TS + 396));

        // 2. Repeat after recovery against the same library/account/server completes cleanly.
        truncate_final.store(false, Ordering::SeqCst);
        let rep2 = sync_watch_history_scoped(&client, &db, &bus, false, Some("acct-p16a"))
            .await
            .unwrap();
        assert!(rep2.complete);
        assert_eq!(rep2.ingested, 50);
        assert_eq!(rep2.skipped_duplicates, 2);

        let wm2 = watermark_record(&client, &db, Some("acct-p16a"))
            .await
            .unwrap();
        assert_eq!(wm2.viewed_at_epoch, BASE_TS + 446);
        assert_eq!(wm2.per_library.get("1").copied(), Some(BASE_TS + 426));
        assert_eq!(wm2.per_library.get("2").copied(), Some(BASE_TS + 446));
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 428);
        assert_eq!(db.list_watch_events("cat-2").await.unwrap().len(), 21);

        // 3. Subsequent sync is a clean no-op.
        let rep3 = sync_watch_history_scoped(&client, &db, &bus, false, Some("acct-p16a"))
            .await
            .unwrap();
        assert!(rep3.complete);
        assert_eq!(rep3.ingested, 0);
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 428);
        assert_eq!(db.list_watch_events("cat-2").await.unwrap().len(), 21);

        server.abort();
    }

    #[tokio::test]
    async fn unlinked_row_holds_watermark_marks_incomplete_and_recovers_after_linking() {
        let plays = Arc::new(vec![
            ("rk-1", 1i64, 1i64),
            ("rk-unlinked", 2, 2),
            ("rk-1", 3, 3),
        ]);
        let plays_ref = plays.clone();
        let app = Router::new()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "srv-unlinked",
                            "friendlyName": "Fixture",
                            "version": "1.0"
                        }
                    }))
                }),
            )
            .route(
                "/status/sessions/history/all",
                get(
                    move |_headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                        let plays = plays_ref.clone();
                        async move {
                            let since = q.get("viewedAt>").and_then(|s| s.parse::<i64>().ok());
                            let items: Vec<Value> = plays
                                .iter()
                                .map(|(rk, offset, acct)| (*rk, BASE_TS + offset, *acct))
                                .filter(|(_, ts, _)| since.is_none_or(|s| *ts > s))
                                .map(|(rk, ts, acct)| {
                                    json!({
                                        "ratingKey": rk,
                                        "title": "Arrival",
                                        "type": "movie",
                                        "accountID": acct,
                                        "account": format!("User{acct}"),
                                        "viewedAt": ts
                                    })
                                })
                                .collect();
                            Json(json!({ "MediaContainer": { "Metadata": items } }))
                        }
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
        seed_linked_movie(&db).await;
        let bus = EventBus::default();

        let rep1 = sync_watch_history(&client, &db, &bus, false).await.unwrap();
        assert!(!rep1.complete);
        assert_eq!(rep1.unlinked, 1);
        assert_eq!(rep1.ingested, 2);
        assert_eq!(watermark(&client, &db).await, Some(BASE_TS + 2));
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 2);

        let now = Utc::now();
        db.upsert_plex_items_batch(&[PlexItemRow {
            rating_key: "rk-unlinked".into(),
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

        let rep2 = sync_watch_history(&client, &db, &bus, false).await.unwrap();
        assert!(rep2.complete);
        assert_eq!(rep2.unlinked, 0);
        assert_eq!(rep2.ingested, 1);
        assert_eq!(rep2.skipped_duplicates, 1);
        assert_eq!(watermark(&client, &db).await, Some(BASE_TS + 3));
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 3);

        server.abort();
    }

    #[tokio::test]
    async fn held_ambiguous_legacy_row_marks_projection_incomplete_and_clamps_watermark() {
        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;
        let bus = EventBus::default();

        let legacy_ts = chrono::DateTime::from_timestamp(BASE_TS + 5, 0).unwrap();
        assert!(db
            .record_plex_watch_ingested_if_new(
                "rk-1:1:1700000005",
                "rk-1",
                "User1",
                legacy_ts,
                Some("cat-1"),
            )
            .await
            .unwrap());

        let (client, server) =
            spawn_scoped_history_fixture("srv-legacy-proj", "rk-1", vec![(5, 1), (6, 1)]).await;
        let server_scope = resolve_server_scope(&client).await.unwrap();

        let rep = sync_watch_history_scoped(&client, &db, &bus, false, Some("1"))
            .await
            .unwrap();
        assert!(!rep.complete);
        assert_eq!(rep.held_ambiguous_legacy, 1);
        assert_eq!(rep.ingested, 1);
        assert_eq!(
            watermark_record(&client, &db, Some("1"))
                .await
                .unwrap()
                .viewed_at_epoch,
            BASE_TS + 5
        );

        let principal = HistoryPrincipal {
            principal_id: "principal-1".into(),
            server_scope: server_scope.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "1".into(),
            allow_titles: true,
        };
        let query = HistoryProjectionQuery {
            target_principal_id: "principal-1".into(),
            server_scope,
            section_key: None,
            account_scope: "1".into(),
            include_titles: true,
        };

        let agg = read_history_aggregate(&db, &principal, &query)
            .await
            .unwrap();
        assert_eq!(agg.completeness, HistoryCompleteness::Unknown);
        assert_eq!(agg.total_count, None);
        assert_eq!(agg.observed_count, 1);

        let proj = read_history_projection(&db, &principal, &query)
            .await
            .unwrap();
        assert_eq!(proj.completeness, HistoryCompleteness::Unknown);
        assert_eq!(proj.total_count, None);
        assert_eq!(proj.observed_count, 1);

        server.abort();
    }

    #[tokio::test]
    async fn stale_scan_rejected_when_newer_cursor_commits_during_fetch() {
        use std::sync::atomic::{AtomicBool, Ordering};

        assert!(!cursor_moved_since_snapshot(None, None));
        assert!(!cursor_moved_since_snapshot(Some(10), Some(10)));
        assert!(cursor_moved_since_snapshot(None, Some(10)));
        assert!(cursor_moved_since_snapshot(Some(10), Some(20)));
        assert!(cursor_moved_since_snapshot(Some(20), None));

        let db = Arc::new(Database::open_in_memory().unwrap());
        seed_linked_movie(&db).await;
        let bus = Arc::new(EventBus::default());

        let (newer_client, newer_server) =
            spawn_scoped_history_fixture("srv-stale", "rk-1", vec![(20, 1)]).await;
        let newer_client = Arc::new(newer_client);

        let injected = Arc::new(AtomicBool::new(false));
        let db_for_handler = db.clone();
        let bus_for_handler = bus.clone();
        let newer_for_handler = newer_client.clone();
        let injected_for_handler = injected.clone();

        let app = Router::new()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "srv-stale",
                            "friendlyName": "Fixture",
                            "version": "1.0"
                        }
                    }))
                }),
            )
            .route(
                "/status/sessions/history/all",
                get(move || {
                    let db = db_for_handler.clone();
                    let bus = bus_for_handler.clone();
                    let newer_client = newer_for_handler.clone();
                    let injected = injected_for_handler.clone();
                    async move {
                        if !injected.swap(true, Ordering::SeqCst) {
                            let newer_rep = sync_watch_history_scoped(
                                &newer_client,
                                &db,
                                &bus,
                                false,
                                Some("1"),
                            )
                            .await
                            .unwrap();
                            assert!(newer_rep.complete);
                            assert_eq!(newer_rep.ingested, 1);
                        }
                        // Stale snapshot includes an older play plus an unlinked row that would
                        // regress completeness to Unknown if not rejected.
                        Json(json!({
                            "MediaContainer": {
                                "Metadata": [
                                    {
                                        "ratingKey": "rk-1",
                                        "title": "Arrival",
                                        "type": "movie",
                                        "accountID": 1,
                                        "account": "User1",
                                        "viewedAt": BASE_TS + 5
                                    },
                                    {
                                        "ratingKey": "rk-unlinked",
                                        "title": "Arrival",
                                        "type": "movie",
                                        "accountID": 1,
                                        "account": "User1",
                                        "viewedAt": BASE_TS + 6
                                    }
                                ]
                            }
                        }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stale_server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let stale_client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();

        let err = sync_watch_history_scoped(&stale_client, &db, &bus, false, Some("1"))
            .await
            .expect_err("stale scan with moved cursor must be rejected");
        assert!(matches!(err, MonarrError::Policy(_)));

        // Newer projection completeness, watermark, and events remain intact with no stale writes.
        let server_scope = resolve_server_scope(&stale_client).await.unwrap();
        let principal = HistoryPrincipal {
            principal_id: "principal-1".into(),
            server_scope: server_scope.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "1".into(),
            allow_titles: true,
        };
        let query = HistoryProjectionQuery {
            target_principal_id: "principal-1".into(),
            server_scope,
            section_key: None,
            account_scope: "1".into(),
            include_titles: true,
        };
        let agg = read_history_aggregate(&db, &principal, &query)
            .await
            .unwrap();
        assert_eq!(agg.completeness, HistoryCompleteness::Complete);
        assert_eq!(agg.observed_count, 1);
        assert_eq!(agg.total_count, Some(1));
        assert_eq!(agg.watermark_epoch, Some(BASE_TS + 20));
        assert_eq!(
            watermark_record(&stale_client, &db, Some("1"))
                .await
                .unwrap()
                .viewed_at_epoch,
            BASE_TS + 20
        );
        assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 1);

        stale_server.abort();
        newer_server.abort();
    }

    #[tokio::test]
    async fn plex_only_item_never_freezes_cursor_episodes_match_exact_file_and_accounts_resolve() {
        let now = Utc::now();
        let db = Database::open_in_memory().unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "show-1".into(),
            kind: MediaKind::Tv,
            title: "Show".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "hd".into(),
            root_path: PathBuf::from("/tv/Show"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&monarr_db::MediaFileEntry {
            id: "mf-e1".into(),
            catalog_item_id: "show-1".into(),
            path: PathBuf::from("/tv/Show/S01E01.mkv"),
            size_bytes: 1000,
            dev: 1,
            ino: 1,
            quality_label: "1080p".into(),
            score: 1,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&monarr_db::MediaFileEntry {
            id: "mf-e2".into(),
            catalog_item_id: "show-1".into(),
            path: PathBuf::from("/tv/Show/S01E02.mkv"),
            size_bytes: 1000,
            dev: 1,
            ino: 2,
            quality_label: "1080p".into(),
            score: 1,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        db.upsert_plex_sections_batch(&[PlexSectionRow {
            section_key: "2".into(),
            title: "TV".into(),
            section_type: "show".into(),
            uuid: Some("uuid-tv".into()),
            locations: vec!["/tv".into()],
            item_count: 3,
            last_synced_at: now,
        }])
        .await
        .unwrap();
        db.upsert_plex_items_batch(&[
            PlexItemRow {
                rating_key: "rk-only".into(),
                section_key: "2".into(),
                item_type: "movie".into(),
                parent_rating_key: None,
                title: "Plex Only".into(),
                year: Some(2020),
                catalog_item_id: None,
                catalog_node_id: None,
                match_confidence: None,
                file_path: None,
                guids: vec![],
                thumb_path: None,
                art_path: None,
                view_count: 1,
                last_viewed_at: None,
                added_at: None,
                updated_at: now,
            },
            PlexItemRow {
                rating_key: "rk-e1".into(),
                section_key: "2".into(),
                item_type: "episode".into(),
                parent_rating_key: None,
                title: "E1".into(),
                year: Some(2024),
                catalog_item_id: Some("show-1".into()),
                catalog_node_id: None,
                match_confidence: Some("path".into()),
                file_path: Some("/tv/Show/S01E01.mkv".into()),
                guids: vec![],
                thumb_path: None,
                art_path: None,
                view_count: 1,
                last_viewed_at: None,
                added_at: None,
                updated_at: now,
            },
            PlexItemRow {
                rating_key: "rk-e2".into(),
                section_key: "2".into(),
                item_type: "episode".into(),
                parent_rating_key: None,
                title: "E2".into(),
                year: Some(2024),
                catalog_item_id: Some("show-1".into()),
                catalog_node_id: None,
                match_confidence: Some("path".into()),
                file_path: Some("/tv/Show/S01E02.mkv".into()),
                guids: vec![],
                thumb_path: None,
                art_path: None,
                view_count: 1,
                last_viewed_at: None,
                added_at: None,
                updated_at: now,
            },
        ])
        .await
        .unwrap();

        let mut plays = vec![json!({
            "ratingKey": "rk-only",
            "title": "Plex Only",
            "type": "movie",
            "accountID": 7,
            "viewedAt": BASE_TS
        })];
        for i in 1..=25i64 {
            let rk = if i % 2 == 0 { "rk-e2" } else { "rk-e1" };
            plays.push(json!({
                "ratingKey": rk,
                "title": "Ep",
                "type": "episode",
                "accountID": 7,
                "viewedAt": BASE_TS + i
            }));
        }
        let plays = Arc::new(plays);
        let app = Router::new()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({ "MediaContainer": { "machineIdentifier": "srv-plx08" } }))
                }),
            )
            .route(
                "/accounts",
                get(|| async {
                    Json(json!({ "MediaContainer": { "Account": [{ "id": 7, "name": "Bob" }] } }))
                }),
            )
            .route(
                "/status/sessions/history/all",
                get(
                    move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                        let plays = Arc::clone(&plays);
                        async move {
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
                            let since = q.get("viewedAt>").and_then(|s| s.parse::<i64>().ok());
                            let slice: Vec<Value> = plays
                                .iter()
                                .filter(|p| {
                                    let ts = p["viewedAt"].as_i64().unwrap();
                                    since.is_none_or(|s| ts > s)
                                })
                                .skip(start)
                                .take(size)
                                .cloned()
                                .collect();
                            Json(json!({ "MediaContainer": { "Metadata": slice } }))
                        }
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
        let bus = EventBus::default();

        // Page-capped runs (page_size=5, max_pages=2 => 10 rows/run) must advance past
        // the Plex-only row at BASE_TS and eventually ingest play BASE_TS + 25.
        for _ in 0..4 {
            let _ = sync_watch_history_bounded(&client, &db, &bus, false, 5, 2)
                .await
                .unwrap();
        }
        let events = db.list_watch_events("show-1").await.unwrap();
        assert_eq!(events.len(), 25);
        assert!(events.iter().all(|e| e.profile_name == "Bob"));
        assert!(events.iter().any(|e| e.media_file_id == "mf-e1"));
        assert!(events.iter().any(|e| e.media_file_id == "mf-e2"));
        assert!(events
            .iter()
            .any(|e| e.watched_at.timestamp() == BASE_TS + 25));

        server.abort();
    }
}
