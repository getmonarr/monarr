use super::*;
use axum::{extract::Query, http::HeaderMap, routing::get, Json, Router};
use chrono::Utc;
use monarr_core::{CatalogItem, EventBus, MediaKind, MonarrError, MonarrEvent, SecretString};
use monarr_db::plex::{PlexItemRow, PlexSectionRow};
use monarr_db::Database;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

const BASE_TS: i64 = 1_700_000_000;

async fn seed_linked_movie(db: &Database) {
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

async fn spawn_scoped_history_fixture(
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

async fn table_count(db: &Database, table: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    db.with_conn(move |conn| {
        conn.query_row(&sql, [], |row| row.get::<_, i64>(0))
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap()
}

fn principal_for(server_scope: &str, account: &str) -> HistoryPrincipal {
    HistoryPrincipal {
        principal_id: format!("principal-{account}"),
        server_scope: server_scope.to_string(),
        allowed_libraries: vec!["1".into()],
        account_scope: account.to_string(),
        allow_titles: true,
    }
}

fn query_for(server_scope: &str, account: &str) -> HistoryProjectionQuery {
    HistoryProjectionQuery {
        target_principal_id: format!("principal-{account}"),
        server_scope: server_scope.to_string(),
        section_key: None,
        account_scope: account.to_string(),
        include_titles: true,
    }
}

async fn assert_atomic_rollback_and_retry_recovery(
    trigger_name: &str,
    create_trigger_sql: &'static str,
) {
    let db = Database::open_in_memory().unwrap();
    seed_linked_movie(&db).await;
    let (client, server) =
        spawn_scoped_history_fixture("srv-atomic", "rk-1", vec![(10, 1), (20, 2)]).await;
    let server_scope = resolve_server_scope(&client).await.unwrap();

    db.with_conn(move |conn| {
        conn.execute_batch(create_trigger_sql)
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();

    let bus = EventBus::default();
    let mut rx = bus.subscribe();

    let err = sync_watch_history(&client, &db, &bus, false)
        .await
        .expect_err("injected trigger failure must abort sync transaction");
    assert!(
        !err.to_string().is_empty(),
        "expected non-empty error from trigger failure"
    );

    // No residual claims, watch events, scoped watermark, account projections, or EventBus emissions.
    assert_eq!(table_count(&db, "plex_watch_ingested").await, 0);
    assert_eq!(table_count(&db, "watch_events").await, 0);
    assert!(db.list_watch_events("cat-1").await.unwrap().is_empty());
    assert!(watermark_record(&client, &db, None).await.is_none());
    for acct in ["1", "2"] {
        let proj = read_history_projection(
            &db,
            &principal_for(&server_scope, acct),
            &query_for(&server_scope, acct),
        )
        .await
        .unwrap();
        assert_eq!(proj.completeness, HistoryCompleteness::Unknown);
        assert_eq!(proj.observed_count, 0);
        assert_eq!(proj.watermark_epoch, None);
        assert!(proj.entries.is_empty());
    }
    assert!(rx.try_recv().is_err());
    assert!(bus.recent(10).is_empty());

    // Remove injected trigger and retry: both plays must ingest cleanly once.
    let drop_sql = format!("DROP TRIGGER IF EXISTS {trigger_name};");
    db.with_conn(move |conn| {
        conn.execute_batch(&drop_sql)
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();

    let rep = sync_watch_history(&client, &db, &bus, false).await.unwrap();
    assert!(rep.complete);
    assert_eq!(rep.ingested, 2);
    assert_eq!(rep.skipped_duplicates, 0);
    assert_eq!(table_count(&db, "plex_watch_ingested").await, 2);
    assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 2);

    let wm = watermark_record(&client, &db, None).await.unwrap();
    assert_eq!(wm.viewed_at_epoch, BASE_TS + 20);

    let proj_1 = read_history_projection(
        &db,
        &principal_for(&server_scope, "1"),
        &query_for(&server_scope, "1"),
    )
    .await
    .unwrap();
    assert_eq!(proj_1.completeness, HistoryCompleteness::Complete);
    assert_eq!(proj_1.observed_count, 1);
    assert_eq!(proj_1.entries[0].viewed_at_epoch, BASE_TS + 10);

    let proj_2 = read_history_projection(
        &db,
        &principal_for(&server_scope, "2"),
        &query_for(&server_scope, "2"),
    )
    .await
    .unwrap();
    assert_eq!(proj_2.completeness, HistoryCompleteness::Complete);
    assert_eq!(proj_2.observed_count, 1);
    assert_eq!(proj_2.entries[0].viewed_at_epoch, BASE_TS + 20);

    assert!(matches!(
        rx.try_recv().unwrap(),
        MonarrEvent::WatchEventRecorded { .. }
    ));
    assert!(matches!(
        rx.try_recv().unwrap(),
        MonarrEvent::WatchEventRecorded { .. }
    ));
    assert!(rx.try_recv().is_err());
    assert_eq!(bus.recent(10).len(), 2);

    // Repeated sync is a deduplicated no-op.
    let repeat = sync_watch_history(&client, &db, &bus, false).await.unwrap();
    assert!(repeat.complete);
    assert_eq!(repeat.ingested, 0);
    assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 2);
    assert_eq!(bus.recent(10).len(), 2);

    server.abort();
}

#[tokio::test]
async fn trigger_failure_on_watch_events_rolls_back_atomically_and_retries() {
    assert_atomic_rollback_and_retry_recovery(
        "trg_fail_second_watch_event",
        "CREATE TRIGGER trg_fail_second_watch_event
         BEFORE INSERT ON watch_events
         WHEN (SELECT COUNT(*) FROM watch_events) >= 1
         BEGIN
             SELECT RAISE(ABORT, 'injected watch_events failure');
         END;",
    )
    .await;
}

#[tokio::test]
async fn trigger_failure_on_scoped_watermark_rolls_back_atomically_and_retries() {
    assert_atomic_rollback_and_retry_recovery(
        "trg_fail_scoped_watermark_kv",
        "CREATE TRIGGER trg_fail_scoped_watermark_kv
         BEFORE INSERT ON kv_settings
         WHEN NEW.key LIKE 'plex.history_watermark.v2.%'
         BEGIN
             SELECT RAISE(ABORT, 'injected scoped watermark failure');
         END;",
    )
    .await;
}

#[tokio::test]
async fn trigger_failure_on_account_projection_rolls_back_atomically_and_retries() {
    assert_atomic_rollback_and_retry_recovery(
        "trg_fail_account_projection_kv",
        "CREATE TRIGGER trg_fail_account_projection_kv
         BEFORE INSERT ON kv_settings
         WHEN NEW.key LIKE 'plex.history_projection.v1.%'
         BEGIN
             SELECT RAISE(ABORT, 'injected account projection failure');
         END;",
    )
    .await;
}

#[tokio::test]
async fn scoped_account_2_first_then_1_projects_1_when_upstream_sent_both_and_dedups() {
    let db = Database::open_in_memory().unwrap();
    seed_linked_movie(&db).await;
    let (client, server) =
        spawn_scoped_history_fixture("srv-acct-order", "rk-1", vec![(10, 1), (20, 2)]).await;
    let server_scope = resolve_server_scope(&client).await.unwrap();
    let bus = EventBus::default();

    // 1. Sync scoped account 2 first while upstream returns both account 1 and account 2 plays.
    let rep_2 = sync_watch_history_scoped(&client, &db, &bus, false, Some("2"))
        .await
        .unwrap();
    assert!(rep_2.complete);
    assert_eq!(rep_2.ingested, 2);
    assert_eq!(rep_2.skipped_duplicates, 0);

    let proj_2 = read_history_projection(
        &db,
        &principal_for(&server_scope, "2"),
        &query_for(&server_scope, "2"),
    )
    .await
    .unwrap();
    assert_eq!(proj_2.completeness, HistoryCompleteness::Complete);
    assert_eq!(proj_2.observed_count, 1);
    assert_eq!(proj_2.entries[0].account_id, "2");
    assert_eq!(proj_2.entries[0].viewed_at_epoch, BASE_TS + 20);
    assert_eq!(proj_2.watermark_epoch, Some(BASE_TS + 20));

    // Account 1 has not been synced yet, so its projection remains empty/unknown.
    let proj_1_before = read_history_projection(
        &db,
        &principal_for(&server_scope, "1"),
        &query_for(&server_scope, "1"),
    )
    .await
    .unwrap();
    assert_eq!(proj_1_before.completeness, HistoryCompleteness::Unknown);
    assert_eq!(proj_1_before.observed_count, 0);

    // 2. Sync scoped account 1 next against the same upstream feed: watch_events dedups,
    //    but account 1's projection must still receive its play.
    let rep_1 = sync_watch_history_scoped(&client, &db, &bus, false, Some("1"))
        .await
        .unwrap();
    assert!(rep_1.complete);
    assert_eq!(rep_1.ingested, 0);
    assert_eq!(rep_1.skipped_duplicates, 2);
    assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 2);

    let proj_1 = read_history_projection(
        &db,
        &principal_for(&server_scope, "1"),
        &query_for(&server_scope, "1"),
    )
    .await
    .unwrap();
    assert_eq!(proj_1.completeness, HistoryCompleteness::Complete);
    assert_eq!(proj_1.observed_count, 1);
    assert_eq!(proj_1.entries[0].account_id, "1");
    assert_eq!(proj_1.entries[0].viewed_at_epoch, BASE_TS + 10);
    assert_eq!(proj_1.watermark_epoch, Some(BASE_TS + 10));

    // 3. Repeated feed syncs for both accounts deduplicate without duplicating watch_events or projections.
    let rep_2_repeat = sync_watch_history_scoped(&client, &db, &bus, false, Some("2"))
        .await
        .unwrap();
    assert!(rep_2_repeat.complete);
    assert_eq!(rep_2_repeat.ingested, 0);

    let rep_1_repeat = sync_watch_history_scoped(&client, &db, &bus, false, Some("1"))
        .await
        .unwrap();
    assert!(rep_1_repeat.complete);
    assert_eq!(rep_1_repeat.ingested, 0);

    assert_eq!(db.list_watch_events("cat-1").await.unwrap().len(), 2);
    assert_eq!(
        read_history_projection(
            &db,
            &principal_for(&server_scope, "1"),
            &query_for(&server_scope, "1"),
        )
        .await
        .unwrap()
        .observed_count,
        1
    );
    assert_eq!(
        read_history_projection(
            &db,
            &principal_for(&server_scope, "2"),
            &query_for(&server_scope, "2"),
        )
        .await
        .unwrap()
        .observed_count,
        1
    );

    server.abort();
}
