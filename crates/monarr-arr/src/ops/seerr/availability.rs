use super::AvailabilityEval;
use chrono::{DateTime, Utc};
use monarr_core::{MediaRequestRecord, MonarrError, Result};
use monarr_db::rusqlite::{params, TransactionBehavior};
use monarr_db::Database;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

fn owner_digest(
    user_id: Option<&str>,
    requested_by: &str,
    created_at: DateTime<Utc>,
) -> Result<[u8; 32]> {
    let key = serde_json::to_vec(&(
        "availability-owner-v1",
        user_id,
        requested_by,
        created_at.timestamp(),
        created_at.timestamp_subsec_nanos(),
    ))
    .map_err(|e| MonarrError::Internal(e.to_string()))?;
    Ok(Sha256::digest(key).into())
}

fn db_error(e: monarr_db::rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

/// Atomically updates `media_requests` with the reconciled availability projection
/// and, on a real status transition for a linked non-restricted request, inserts a
/// durable outbox row into `request_availability_effects` in the same transaction.
pub(super) async fn apply_reconciled_projection(
    db: &Database,
    previous: &MediaRequestRecord,
    change: &AvailabilityEval,
    now: DateTime<Utc>,
) -> Result<bool> {
    let previous = previous.clone();
    let change = change.clone();
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let now_s = now.to_rfc3339();
        let prev_updated_s = previous.updated_at.to_rfc3339();
        let seasons_requested = previous
            .season_numbers
            .as_ref()
            .map(|v| json!(v).to_string());
        let seasons_available = json!(change.seasons_available).to_string();

        // Compare and set the projection only. A decline, deletion or relink
        // while we inspected the files wins over the stale observation.
        let updated = tx
            .execute(
                "UPDATE media_requests
                 SET status=?1, media_status=?2, seasons_available_json=?3,
                     plex_rating_key=?4, updated_at=?5
                 WHERE id=?6 AND status=?7 AND updated_at=?8 AND catalog_item_id=?9 AND is_4k=?10
                   AND kind=?11 AND season_numbers_json IS ?12
                   AND user_id IS ?13 AND requested_by=?14
                   AND EXISTS (SELECT 1 FROM catalog_items WHERE id=?9 AND kind=?11)
                   AND NOT EXISTS (
                       SELECT 1 FROM request_reservations
                       WHERE request_id=?6 AND provision IN ('pending', 'blocked')
                   )",
                params![
                    change.status,
                    change.media_status,
                    seasons_available,
                    change.plex_rating_key,
                    now_s,
                    previous.id,
                    previous.status,
                    prev_updated_s,
                    previous.catalog_item_id,
                    previous.is_4k,
                    previous.kind.as_str(),
                    seasons_requested,
                    previous.user_id,
                    previous.requested_by,
                ],
            )
            .map_err(db_error)?;

        if updated == 1 && previous.status != change.status {
            if let Some(ref catalog_item_id) = previous.catalog_item_id {
                if !previous.kind.is_restricted()
                    && matches!(
                        change.status.as_str(),
                        "approved" | "processing" | "partially_available" | "available"
                    )
                {
                    let owner_digest = owner_digest(
                        previous.user_id.as_deref(),
                        &previous.requested_by,
                        previous.created_at,
                    )?;
                    tx.execute(
                        "INSERT INTO request_availability_effects (
                            id, request_id, revision, catalog_item_id, kind, status, is_4k, season_numbers_json, owner_digest
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        params![
                            Uuid::new_v4().to_string(),
                            previous.id,
                            now_s,
                            catalog_item_id,
                            previous.kind.as_str(),
                            change.status,
                            i64::from(previous.is_4k),
                            seasons_requested,
                            owner_digest.as_slice(),
                        ],
                    )
                    .map_err(db_error)?;
                }
            }
        }

        tx.commit().map_err(db_error)?;
        Ok(updated == 1)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::super::{upsert_full_media_request, RequestsEngine};
    use chrono::Utc;
    use monarr_core::{
        CatalogItem, EventBus, MediaKind, MediaRequestRecord, MonarrError, MonarrEvent,
    };
    use monarr_db::rusqlite::params;
    use monarr_db::{Database, MediaFileEntry};
    use serde_json::json;
    use std::path::Path;
    use tempfile::tempdir;

    async fn add_verified_movie_file(db: &Database, dir: &Path, cid: &str, id: &str) {
        let path = dir.join(format!("{id}.mkv"));
        std::fs::write(&path, b"verified-bytes").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let mut entry = MediaFileEntry::discovered(cid, path.clone(), &meta);
        entry.id = id.to_string();
        entry.quality_label = "WEBDL-1080p".to_string();
        db.insert_media_file(&entry).await.unwrap();
        assert!(db.verified_media_file(id).await.unwrap().is_some());
    }

    fn make_request(
        id: &str,
        status: &str,
        catalog_item_id: Option<&str>,
        is_4k: bool,
    ) -> MediaRequestRecord {
        let now = Utc::now();
        MediaRequestRecord {
            id: id.to_string(),
            kind: MediaKind::Movie,
            title: format!("Movie {id}"),
            external_id: None,
            requested_by: "alice".to_string(),
            status: status.to_string(),
            catalog_item_id: catalog_item_id.map(str::to_owned),
            created_at: now,
            updated_at: now,
            tmdb_id: None,
            tvdb_id: None,
            season_numbers: None,
            seasons_available: Vec::new(),
            quality_profile: None,
            root_path: None,
            note: None,
            user_id: None,
            is_4k,
            approved_by: Some("mod".to_string()),
            declined_reason: None,
            media_status: status.to_string(),
            plex_rating_key: None,
            poster_url: None,
            year: Some(2024),
        }
    }

    #[tokio::test]
    async fn reconcile_availability_projects_durable_effect_and_rolls_back_atomically() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let eng = RequestsEngine::new(Default::default(), db.clone(), events);
        let now = Utc::now();

        let cid = "mov-outbox";
        db.upsert_catalog_item(&CatalogItem {
            id: cid.into(),
            kind: MediaKind::Movie,
            title: "Outbox Movie".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().into(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        add_verified_movie_file(&db, dir.path(), cid, "f-1080").await;

        let req_pending = make_request("req-pending", "pending", Some(cid), false);
        let req_declined = make_request("req-declined", "declined", Some(cid), false);
        let req_unlinked = make_request("req-unlinked", "approved", None, false);
        let req_approved = make_request("req-approved", "approved", Some(cid), false);
        for r in [&req_pending, &req_declined, &req_unlinked, &req_approved] {
            upsert_full_media_request(&db, r).await.unwrap();
        }

        // Real transition: approved -> available inserts one durable effect with exact identity.
        let report = eng.reconcile_availability(Some(cid)).await.unwrap();
        assert_eq!((report.checked, report.transitioned_available), (1, 1));

        let updated_req = eng.get_request("req-approved").await.unwrap().unwrap();
        assert_eq!(updated_req.status, "available");

        type AvailabilityEffectRow = (
            String,
            String,
            String,
            String,
            String,
            i64,
            Option<String>,
            String,
        );
        let rows: Vec<AvailabilityEffectRow> = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT request_id, revision, catalog_item_id, kind, status, is_4k, season_numbers_json, state
                         FROM request_availability_effects",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let iter = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                        ))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                iter.collect::<monarr_db::rusqlite::Result<Vec<_>>>()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "req-approved");
        assert_eq!(rows[0].1, updated_req.updated_at.to_rfc3339());
        assert_eq!(rows[0].2, cid);
        assert_eq!(rows[0].3, "movie");
        assert_eq!(rows[0].4, "available");
        assert_eq!(rows[0].5, 0);
        assert_eq!(rows[0].6, None);
        assert_eq!(rows[0].7, "pending");

        // MediaRequestUpdated with actor=availability_sync was published.
        let ev = rx.try_recv().unwrap();
        assert!(matches!(
            ev,
            MonarrEvent::MediaRequestUpdated {
                ref request_id,
                ref status,
                actor: Some(ref actor),
                ..
            } if request_id == "req-approved" && status == "available" && actor == "availability_sync"
        ));

        // No-op replay must not insert a second effect.
        let replay = eng.reconcile_availability(Some(cid)).await.unwrap();
        assert_eq!(replay.transitioned_available, 0);
        assert!(rx.try_recv().is_err());

        // Rollback before commit: trigger aborting outbox insert must roll back media_requests too.
        let req_rollback = make_request("req-rollback", "approved", Some(cid), false);
        upsert_full_media_request(&db, &req_rollback).await.unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER abort_avail_effect BEFORE INSERT ON request_availability_effects
                 BEGIN SELECT RAISE(ABORT, 'simulated outbox failure'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let err = eng.reconcile_availability(Some(cid)).await.unwrap_err();
        assert!(err.to_string().contains("simulated outbox failure"));

        let after_rollback = eng.get_request("req-rollback").await.unwrap().unwrap();
        assert_eq!(after_rollback.status, "approved");
        assert_eq!(after_rollback.updated_at, req_rollback.updated_at);
        assert!(rx.try_recv().is_err());

        let total_effects: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM request_availability_effects WHERE request_id = ?1",
                    params!["req-rollback"],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(total_effects, 0);
    }

    #[tokio::test]
    async fn apply_reconciled_projection_rejects_stale_owner_mutation() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let cid = "mov-cas-owner";
        db.upsert_catalog_item(&CatalogItem {
            id: cid.into(),
            kind: MediaKind::Movie,
            title: "CAS Owner Movie".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().into(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let mut req = make_request("req-cas-owner", "approved", Some(cid), false);
        req.user_id = Some("user-1".into());
        upsert_full_media_request(&db, &req).await.unwrap();

        // Mutate owner with the same updated_at revision before CAS projection lands.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE media_requests SET user_id = 'user-2', requested_by = 'mallory' WHERE id = 'req-cas-owner'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let eval = super::AvailabilityEval {
            status: "available".into(),
            media_status: "available".into(),
            seasons_available: Vec::new(),
            plex_rating_key: None,
        };
        let applied = super::apply_reconciled_projection(&db, &req, &eval, Utc::now())
            .await
            .unwrap();
        assert!(!applied);

        let effects: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM request_availability_effects WHERE request_id = 'req-cas-owner'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(effects, 0);
    }
}
