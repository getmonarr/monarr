use crate::sports_replay::ReplayGate;
use chrono::{DateTime, Utc};
use monarr_core::sports::{
    IncomingReplay, RecordingRef, ReplayVariant, ReplayVerification, SportsCalendar,
    SportsEventStatus,
};
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, MonarrError, NodeStatus, Result,
};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, Transaction};
use monarr_db::sports::{load_calendar_opt, save_calendar_tx};
use monarr_db::{MediaFileEntry, MediaRevision};
use std::collections::BTreeSet;

fn conflict() -> MonarrError {
    MonarrError::Policy("media publication ownership or identity conflict".into())
}

fn db_error(e: monarr_db::rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn parse_rfc3339_utc(raw: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|_| conflict())
}

fn load_catalog_node(conn: &Connection, node_id: &str) -> Result<CatalogNode> {
    let row = conn
        .query_row(
            "SELECT id, catalog_item_id, parent_node_id, node_kind, index_number,
                    secondary_index, title, monitored, air_or_release_at, status,
                    cutoff_met, domain_meta_json, created_at, updated_at
             FROM catalog_nodes WHERE id = ?1",
            params![node_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<i32>>(4)?,
                    r.get::<_, Option<i32>>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, i64>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, String>(12)?,
                    r.get::<_, String>(13)?,
                ))
            },
        )
        .optional()
        .map_err(db_error)?
        .ok_or_else(conflict)?;

    let node_kind = CatalogNodeKind::parse_strict(&row.3).ok_or_else(conflict)?;
    let air_or_release_at = row.8.as_deref().map(parse_rfc3339_utc).transpose()?;
    let status = NodeStatus::parse(&row.9);
    let domain_meta = serde_json::from_str(&row.11).map_err(|_| conflict())?;
    let created_at = parse_rfc3339_utc(&row.12)?;
    let updated_at = parse_rfc3339_utc(&row.13)?;

    Ok(CatalogNode {
        id: row.0,
        catalog_item_id: row.1,
        parent_node_id: row.2,
        node_kind,
        index_number: row.4,
        secondary_index: row.5,
        title: row.6,
        monitored: row.7 != 0,
        air_or_release_at,
        status,
        cutoff_met: row.10 != 0,
        domain_meta,
        created_at,
        updated_at,
    })
}

/// Resolve and validate the `sports_replay_v1` gate for a TV transfer binding.
///
/// Plain non-event transfers, renames, and non-TV items return `Ok(None)` without
/// touching the persisted sports calendar. Unmarked incoming `Event` targets or
/// mismatched/unmonitored gates fail closed.
fn load_event_gate(
    conn: &Connection,
    item: &CatalogItem,
    binding_id: Option<&str>,
    rename: bool,
) -> Result<Option<(ReplayGate, CatalogNode)>> {
    if rename || item.kind != MediaKind::Tv {
        return Ok(None);
    }
    let Some(binding_id) = binding_id else {
        return Ok(None);
    };
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT catalog_item_id, node_ids_json, grab_explanation_json
             FROM transfer_bindings WHERE id = ?1",
            params![binding_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(db_error)?;
    let Some((binding_item_id, node_ids_json, explanation_json)) = row else {
        return Err(conflict());
    };
    let explanation: serde_json::Value =
        serde_json::from_str(&explanation_json).map_err(|_| conflict())?;
    let Some(gate_val) = explanation.get("sports_replay_v1").filter(|v| !v.is_null()) else {
        let targets_event: bool = conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM catalog_nodes n
                    JOIN json_each(?1) j ON n.id = j.value
                    WHERE n.node_kind = 'event'
                )",
                params![node_ids_json],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if targets_event {
            return Err(conflict());
        }
        return Ok(None);
    };

    let gate: ReplayGate = serde_json::from_value(gate_val.clone()).map_err(|_| conflict())?;
    if binding_item_id != item.id || !item.monitored || gate.node_id.is_empty() {
        return Err(conflict());
    }
    let node_ids: Vec<String> = serde_json::from_str(&node_ids_json).map_err(|_| conflict())?;
    if node_ids.len() != 1 || node_ids[0] != gate.node_id {
        return Err(conflict());
    }

    let node = load_catalog_node(conn, &gate.node_id)?;
    if node.catalog_item_id != item.id
        || node.node_kind != CatalogNodeKind::Event
        || !node.monitored
        || node.status == NodeStatus::Unmonitored
    {
        return Err(conflict());
    }

    Ok(Some((gate, node)))
}

fn validate_active_event(
    calendar: &SportsCalendar,
    item: &CatalogItem,
    gate: &ReplayGate,
    node: &CatalogNode,
) -> Result<()> {
    let record = calendar.get(&gate.event_id).ok_or_else(conflict)?;
    record.validate_catalog_node(node)?;
    if record.canonical_id != gate.event_id
        || record.catalog_item_id != item.id
        || record.catalog_node_id != gate.node_id
        || !record.holds.is_empty()
        || !record.replay_holds.is_empty()
        || record.is_fulfilled()
        || record.active_revision.revision != gate.revision
        || matches!(
            record.active_revision.status,
            SportsEventStatus::Postponed | SportsEventStatus::Cancelled
        )
    {
        return Err(conflict());
    }
    Ok(())
}

/// Verify sports replay gate and active calendar eligibility inside the publication transaction.
pub(super) fn verify_event_policy(
    conn: &Connection,
    item: &CatalogItem,
    binding_id: Option<&str>,
    rename: bool,
) -> Result<()> {
    let Some((gate, node)) = load_event_gate(conn, item, binding_id, rename)? else {
        return Ok(());
    };
    let calendar = load_calendar_opt(conn)?.ok_or_else(conflict)?;
    validate_active_event(&calendar, item, &gate, &node)
}

/// Atomically plan and persist full-event sports replay fulfillment in the commit transaction.
pub(super) fn commit_event_replay(
    tx: &Transaction<'_>,
    item: &CatalogItem,
    file: &MediaFileEntry,
    revision: &MediaRevision,
    binding_id: Option<&str>,
    rename: bool,
) -> Result<()> {
    let Some((gate, node)) = load_event_gate(tx, item, binding_id, rename)? else {
        return Ok(());
    };
    let mut calendar = load_calendar_opt(tx)?.ok_or_else(conflict)?;
    validate_active_event(&calendar, item, &gate, &node)?;

    let now = Utc::now();
    let recording = RecordingRef::new(
        file.id.as_str(),
        Some(file.id.clone()),
        None,
        file.imported_at,
        gate.revision,
    )?;
    let verification = ReplayVerification::new(now, "media_revision", Some(revision.sha256()))?;
    let incoming = IncomingReplay {
        canonical_id: gate.event_id.clone(),
        approved_revision: gate.revision,
        variant: ReplayVariant::FullEvent,
        recording,
        verification: Some(verification),
        aliases: BTreeSet::new(),
    };
    let plan = calendar.plan_replay(&incoming, now)?;
    calendar.apply_planned_replay(plan)?;

    let updated = calendar.get(&gate.event_id).ok_or_else(conflict)?;
    updated.validate_catalog_node(&node)?;
    if !updated.is_fulfilled()
        || !updated.holds.is_empty()
        || !updated.replay_holds.is_empty()
        || updated.active_revision.revision != gate.revision
        || updated.catalog_item_id != item.id
        || updated.catalog_node_id != gate.node_id
    {
        return Err(conflict());
    }

    save_calendar_tx(tx, &calendar)
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::tests::manager_with_db;
    use super::*;
    use chrono::TimeZone;
    use monarr_core::sports::{
        EventScheduleWindow, IncomingSportsEvent, ProviderId, SportsEventRevision,
    };
    use monarr_db::rusqlite::TransactionBehavior;
    use monarr_db::Database;
    use monarr_storage::StorageEngine;
    use serde_json::json;
    use std::path::PathBuf;

    fn sample_event(
        provider_id: &ProviderId,
        item_id: &str,
        node_id: &str,
        revision: u64,
        status: SportsEventStatus,
    ) -> IncomingSportsEvent {
        let start = Utc.with_ymd_and_hms(2026, 5, 1, 19, 0, 0).unwrap();
        IncomingSportsEvent {
            canonical_id: provider_id.clone(),
            catalog_item_id: item_id.to_string(),
            catalog_node_id: node_id.to_string(),
            revision: SportsEventRevision {
                revision,
                title: "City vs United".to_string(),
                competition: "Premier League".to_string(),
                home_competitor: Some("City".to_string()),
                away_competitor: Some("United".to_string()),
                doubleheader_game: None,
                schedule: EventScheduleWindow::new(start, 0, Some("UTC".to_string()), Some(120))
                    .unwrap(),
                status,
                postponed_to_utc: None,
                aliases: BTreeSet::new(),
                source_updated_at: start,
            },
            recording_refs: Vec::new(),
        }
    }

    async fn persist_calendar(db: &Database, calendar: SportsCalendar) {
        db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            save_calendar_tx(&tx, &calendar)?;
            tx.commit().map_err(db_error)
        })
        .await
        .unwrap();
    }

    async fn insert_binding(
        db: &Database,
        id: &str,
        info_hash: &str,
        item_id: &str,
        node_ids: &[&str],
        explanation: serde_json::Value,
    ) {
        let id = id.to_string();
        let info_hash = info_hash.to_ascii_lowercase();
        let item_id = item_id.to_string();
        let node_ids_json = serde_json::to_string(node_ids).unwrap();
        let exp_json = serde_json::to_string(&explanation).unwrap();
        let now = Utc::now().to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO transfer_bindings (
                    id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                    release_title, grab_score, grab_cf_score, grab_explanation_json, state,
                    hnr_protected, blocklisted, blocklist_reason, created_at, updated_at, attempt_id
                 ) VALUES (?1, ?2, ?3, ?4, 'idx-1', 'Premier.League.2026.05.01.City.vs.United.Full.Event.1080p',
                    100, 0, ?5, 'ready_to_import', 0, 0, NULL, ?6, ?6, '')",
                params![id, info_hash, item_id, node_ids_json, exp_json, now],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn sports_event_publication_commits_media_file_revision_and_fulfills_calendar_atomically()
    {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("sports_commit.db");
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let downloads_dir = dir.path().join("downloads");
        let show_dir = tv_root.join("Premier League");
        std::fs::create_dir_all(&show_dir).unwrap();
        std::fs::create_dir_all(&movie_root).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let src =
            downloads_dir.join("Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.mkv");
        let dest = show_dir.join("Premier League - 2026-05-01 - City vs United.mkv");
        std::fs::write(&src, b"full-event-replay-bytes").unwrap();
        let expected = StorageEngine::inspect_file(&src).unwrap();

        let now = Utc::now();
        let item = CatalogItem {
            id: "tv:sports-1".into(),
            kind: MediaKind::Tv,
            title: "Premier League".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: show_dir.clone(),
            status: "continuing".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node = CatalogNode {
            id: "node-event-1".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Event,
            index_number: None,
            secondary_index: None,
            title: "City vs United".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };

        let ev_id = ProviderId::new("sportradar", "ev-commit-1").unwrap();
        let mut cal = SportsCalendar::new();
        let plan = cal
            .plan_apply(
                &sample_event(&ev_id, &item.id, &node.id, 2, SportsEventStatus::Completed),
                now,
            )
            .unwrap();
        cal.apply_planned(plan).unwrap();

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&node))
            .await
            .unwrap();
        persist_calendar(&db, cal).await;

        let hash = "1111111111111111111111111111111111111111";
        let gate = ReplayGate {
            event_id: ev_id.clone(),
            revision: 2,
            node_id: node.id.clone(),
        };
        insert_binding(
            &db,
            "bind-ev-1",
            hash,
            &item.id,
            &[&node.id],
            json!({ "sports_replay_v1": gate }),
        )
        .await;

        let mgr = manager_with_db(tv_root, movie_root, db.clone());
        mgr.set_storage_download_roots(vec![downloads_dir]);
        mgr.set_storage_media_roots(vec![show_dir.parent().unwrap().to_path_buf()]);

        let (file_id, _outcome) = crate::IMPORT_BINDING
            .scope(
                "bind-ev-1".to_string(),
                mgr.publish_video_import(
                    &item,
                    &src,
                    expected,
                    dest.clone(),
                    Some(hash.to_string()),
                    "WEBDL-1080p".into(),
                    100,
                ),
            )
            .await
            .unwrap();

        let file = db.verified_media_file(&file_id).await.unwrap().unwrap();
        assert_eq!(file.path, dest);
        let rev = Database::capture_media_revision(&file).await.unwrap();
        let stored_sha: Vec<u8> = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT sha256 FROM media_file_revisions WHERE media_file_id = ?1",
                    params![&file_id],
                    |r| r.get(0),
                )
                .map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(
            stored_sha
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            rev.sha256()
        );

        let updated_cal = db
            .with_conn(|conn| load_calendar_opt(conn))
            .await
            .unwrap()
            .unwrap();
        let record = updated_cal.get(&ev_id).unwrap();
        assert!(record.is_fulfilled());
        assert_eq!(record.active_revision.revision, 2);
    }

    #[tokio::test]
    async fn sports_event_publication_rejects_unmarked_stale_cancelled_and_competing_and_rolls_back(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("sports_rejects.db");
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let downloads_dir = dir.path().join("downloads");
        let show_dir = tv_root.join("Premier League");
        std::fs::create_dir_all(&show_dir).unwrap();
        std::fs::create_dir_all(&movie_root).unwrap();
        std::fs::create_dir_all(&downloads_dir).unwrap();

        let now = Utc::now();
        let item = CatalogItem {
            id: "tv:sports-2".into(),
            kind: MediaKind::Tv,
            title: "Premier League".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: show_dir.clone(),
            status: "continuing".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let ev_node = CatalogNode {
            id: "node-ev-2".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Event,
            index_number: None,
            secondary_index: None,
            title: "City vs United".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        let ep_node = CatalogNode {
            id: "node-ep-2".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Episode 1".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };

        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_items_batch(std::slice::from_ref(&item))
            .await
            .unwrap();
        db.upsert_catalog_nodes_batch(&[ev_node.clone(), ep_node.clone()])
            .await
            .unwrap();

        let ev_id = ProviderId::new("sportradar", "ev-reject-2").unwrap();
        let mut cal = SportsCalendar::new();
        let plan = cal
            .plan_apply(
                &sample_event(
                    &ev_id,
                    &item.id,
                    &ev_node.id,
                    2,
                    SportsEventStatus::Completed,
                ),
                now,
            )
            .unwrap();
        cal.apply_planned(plan).unwrap();
        persist_calendar(&db, cal.clone()).await;

        let mgr = manager_with_db(tv_root, movie_root, db.clone());
        mgr.set_storage_download_roots(vec![downloads_dir.clone()]);
        mgr.set_storage_media_roots(vec![show_dir.parent().unwrap().to_path_buf()]);

        // 1. Unmarked incoming Event transfer is rejected before intent commit.
        let src1 = downloads_dir.join("unmarked.mkv");
        std::fs::write(&src1, b"unmarked-bytes").unwrap();
        let id1 = StorageEngine::inspect_file(&src1).unwrap();
        let h1 = "2222222222222222222222222222222222222221";
        insert_binding(
            &db,
            "bind-unmarked",
            h1,
            &item.id,
            &[&ev_node.id],
            json!({}),
        )
        .await;
        let err = crate::IMPORT_BINDING
            .scope(
                "bind-unmarked".to_string(),
                mgr.publish_video_import(
                    &item,
                    &src1,
                    id1,
                    show_dir.join("unmarked.mkv"),
                    Some(h1.into()),
                    "WEBDL-1080p".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap()
            .is_empty());

        // 2. Stale revision gate is rejected and rolls back.
        let src2 = downloads_dir.join("stale.mkv");
        std::fs::write(&src2, b"stale-bytes").unwrap();
        let id2 = StorageEngine::inspect_file(&src2).unwrap();
        let h2 = "2222222222222222222222222222222222222222";
        insert_binding(
            &db,
            "bind-stale",
            h2,
            &item.id,
            &[&ev_node.id],
            json!({
                "sports_replay_v1": ReplayGate {
                    event_id: ev_id.clone(),
                    revision: 1,
                    node_id: ev_node.id.clone(),
                }
            }),
        )
        .await;
        let err = crate::IMPORT_BINDING
            .scope(
                "bind-stale".to_string(),
                mgr.publish_video_import(
                    &item,
                    &src2,
                    id2,
                    show_dir.join("stale.mkv"),
                    Some(h2.into()),
                    "WEBDL-1080p".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap()
            .is_empty());

        // 3. Cancelled event is rejected.
        let mut cancelled_cal = cal.clone();
        let cancel_plan = cancelled_cal
            .plan_apply(
                &sample_event(
                    &ev_id,
                    &item.id,
                    &ev_node.id,
                    3,
                    SportsEventStatus::Cancelled,
                ),
                now,
            )
            .unwrap();
        cancelled_cal.apply_planned(cancel_plan).unwrap();
        persist_calendar(&db, cancelled_cal).await;

        let src3 = downloads_dir.join("cancelled.mkv");
        std::fs::write(&src3, b"cancelled-bytes").unwrap();
        let id3 = StorageEngine::inspect_file(&src3).unwrap();
        let h3 = "2222222222222222222222222222222222222223";
        insert_binding(
            &db,
            "bind-cancelled",
            h3,
            &item.id,
            &[&ev_node.id],
            json!({
                "sports_replay_v1": ReplayGate {
                    event_id: ev_id.clone(),
                    revision: 3,
                    node_id: ev_node.id.clone(),
                }
            }),
        )
        .await;
        let err = crate::IMPORT_BINDING
            .scope(
                "bind-cancelled".to_string(),
                mgr.publish_video_import(
                    &item,
                    &src3,
                    id3,
                    show_dir.join("cancelled.mkv"),
                    Some(h3.into()),
                    "WEBDL-1080p".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap()
            .is_empty());

        // 4. Competing fulfillment is rejected.
        let mut fulfilled_cal = cal;
        let rec =
            RecordingRef::new("rec-existing", Some("mf-existing".into()), None, now, 2).unwrap();
        let ver = ReplayVerification::new(now, "probe", None).unwrap();
        let rplan = fulfilled_cal
            .plan_replay(
                &IncomingReplay {
                    canonical_id: ev_id.clone(),
                    approved_revision: 2,
                    variant: ReplayVariant::FullEvent,
                    recording: rec,
                    verification: Some(ver),
                    aliases: BTreeSet::new(),
                },
                now,
            )
            .unwrap();
        fulfilled_cal.apply_planned_replay(rplan).unwrap();
        persist_calendar(&db, fulfilled_cal).await;

        let src4 = downloads_dir.join("competing.mkv");
        std::fs::write(&src4, b"competing-bytes").unwrap();
        let id4 = StorageEngine::inspect_file(&src4).unwrap();
        let h4 = "2222222222222222222222222222222222222224";
        insert_binding(
            &db,
            "bind-competing",
            h4,
            &item.id,
            &[&ev_node.id],
            json!({
                "sports_replay_v1": ReplayGate {
                    event_id: ev_id.clone(),
                    revision: 2,
                    node_id: ev_node.id.clone(),
                }
            }),
        )
        .await;
        let err = crate::IMPORT_BINDING
            .scope(
                "bind-competing".to_string(),
                mgr.publish_video_import(
                    &item,
                    &src4,
                    id4,
                    show_dir.join("competing.mkv"),
                    Some(h4.into()),
                    "WEBDL-1080p".into(),
                    100,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap()
            .is_empty());

        // 5. Plain ordinary TV episode transfer succeeds unchanged.
        let src5 = downloads_dir.join("ordinary_ep.mkv");
        let dest5 = show_dir.join("Ordinary.S01E01.mkv");
        std::fs::write(&src5, b"ordinary-episode-bytes").unwrap();
        let id5 = StorageEngine::inspect_file(&src5).unwrap();
        let h5 = "2222222222222222222222222222222222222225";
        insert_binding(&db, "bind-ep", h5, &item.id, &[&ep_node.id], json!({})).await;
        let (ep_file_id, _) = crate::IMPORT_BINDING
            .scope(
                "bind-ep".to_string(),
                mgr.publish_video_import(
                    &item,
                    &src5,
                    id5,
                    dest5.clone(),
                    Some(h5.into()),
                    "WEBDL-1080p".into(),
                    100,
                ),
            )
            .await
            .unwrap();
        assert!(db.verified_media_file(&ep_file_id).await.unwrap().is_some());
    }

    #[test]
    fn validate_active_event_rejects_non_event_or_mismatched_catalog_node() {
        let now = Utc::now();
        let item = CatalogItem {
            id: "tv:sports-node-check".into(),
            kind: MediaKind::Tv,
            title: "Premier League".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/tv/Premier League"),
            status: "continuing".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let valid_node = CatalogNode {
            id: "node-ev-check".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Event,
            index_number: None,
            secondary_index: None,
            title: "City vs United".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        let ev_id = ProviderId::new("sportradar", "ev-node-check").unwrap();
        let mut cal = SportsCalendar::new();
        let plan = cal
            .plan_apply(
                &sample_event(
                    &ev_id,
                    &item.id,
                    &valid_node.id,
                    1,
                    SportsEventStatus::Completed,
                ),
                now,
            )
            .unwrap();
        cal.apply_planned(plan).unwrap();
        let gate = ReplayGate {
            event_id: ev_id,
            revision: 1,
            node_id: valid_node.id.clone(),
        };

        assert!(validate_active_event(&cal, &item, &gate, &valid_node).is_ok());

        let mut wrong_kind = valid_node.clone();
        wrong_kind.node_kind = CatalogNodeKind::Episode;
        assert!(matches!(
            validate_active_event(&cal, &item, &gate, &wrong_kind),
            Err(MonarrError::Policy(_))
        ));

        let mut wrong_node_id = valid_node;
        wrong_node_id.id = "node-other".into();
        assert!(matches!(
            validate_active_event(&cal, &item, &gate, &wrong_node_id),
            Err(MonarrError::Policy(_))
        ));
    }
}
