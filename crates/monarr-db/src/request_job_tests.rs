use crate::{Database, UsenetQueueLookup};
use chrono::{DateTime, Duration, Utc};
use monarr_core::{
    CatalogItem, MediaKind, MediaRequestRecord, MonarrError, Result, TransferBackendKind,
    TransferBinding, TransferBindingState, TransferInfo, TransferState,
};
use rusqlite::params;
use serde_json::json;
use std::path::PathBuf;
use tempfile::tempdir;

fn db_err(error: impl std::fmt::Display) -> MonarrError {
    MonarrError::Database(error.to_string())
}

fn sample_catalog_item(id: &str, now: DateTime<Utc>) -> CatalogItem {
    CatalogItem {
        id: id.into(),
        kind: MediaKind::Movie,
        title: "Fixture Movie".into(),
        year: Some(2025),
        external_id: Some("tmdb:12345".into()),
        monitored: true,
        quality_profile: "HD-1080p".into(),
        root_path: PathBuf::from("/media/movies"),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    }
}

fn sample_request(id: &str, item_id: &str, now: DateTime<Utc>) -> MediaRequestRecord {
    MediaRequestRecord {
        id: id.into(),
        kind: MediaKind::Movie,
        title: "Fixture Movie".into(),
        external_id: Some("tmdb:12345".into()),
        requested_by: "user-1".into(),
        status: "approved".into(),
        catalog_item_id: Some(item_id.into()),
        created_at: now,
        updated_at: now,
        user_id: Some("user-1".into()),
        tmdb_id: Some(12345),
        tvdb_id: None,
        season_numbers: None,
        seasons_available: Vec::new(),
        quality_profile: Some("HD-1080p".into()),
        root_path: Some("/media/movies".into()),
        is_4k: false,
        note: None,
        approved_by: Some("auto".into()),
        declined_reason: None,
        media_status: "processing".into(),
        plex_rating_key: None,
        poster_url: None,
        year: Some(2025),
    }
}

fn sample_binding(
    binding_id: &str,
    info_hash: &str,
    item_id: &str,
    now: DateTime<Utc>,
) -> TransferBinding {
    TransferBinding {
        id: binding_id.into(),
        info_hash: info_hash.into(),
        catalog_item_id: item_id.into(),
        node_ids: Vec::new(),
        indexer_id: Some("nzb-indexer".into()),
        release_title: "Fixture.Movie.2025.1080p.WEB-DL".into(),
        grab_score: Some(100),
        grab_cf_score: 0,
        grab_explanation: json!({}),
        state: TransferBindingState::Snatched,
        hnr_protected: false,
        blocklisted: false,
        blocklist_reason: None,
        created_at: now,
        updated_at: now,
    }
}

fn sample_native_usenet_info(info_hash: &str, added_at: DateTime<Utc>) -> TransferInfo {
    TransferInfo {
        id: info_hash.into(),
        info_hash: info_hash.into(),
        name: "Fixture.Movie.2025.1080p.WEB-DL".into(),
        backend: TransferBackendKind::Usenet,
        instance_id: "usenet".into(),
        state: TransferState::Queued,
        added_at,
        ..Default::default()
    }
}

async fn seed_dispatched_request(
    db: &Database,
    item: &CatalogItem,
    req: &MediaRequestRecord,
) -> Result<()> {
    db.upsert_catalog_item(item).await?;
    let req_id = req.id.clone();
    let kind = req.kind.as_str().to_string();
    let title = req.title.clone();
    let ext_id = req.external_id.clone();
    let requested_by = req.requested_by.clone();
    let item_id = item.id.clone();
    let created = req.created_at.to_rfc3339();
    let revision = req.updated_at.to_rfc3339();
    let target_hash = "a".repeat(64);
    db.with_conn(move |conn| {
        let tx = conn.transaction().map_err(db_err)?;
        tx.execute(
            "INSERT INTO media_requests (id, kind, title, external_id, requested_by, status, catalog_item_id, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'approved', ?6, ?7, ?8)",
            params![req_id, kind, title, ext_id, requested_by, item_id, created, revision],
        )
        .map_err(db_err)?;
        tx.execute(
            "INSERT INTO request_reservations (request_id, principal_kind, principal, idempotency_key, fingerprint, provision, created_at, updated_at)
             VALUES (?1, 'user', 'user-1', NULL, 'fp-1', 'pending', ?2, ?2)",
            params![req_id, created],
        )
        .map_err(db_err)?;
        tx.execute(
            "INSERT INTO request_approvals (
                request_id, revision, previous_revision, actor_kind, actor_id, account_revision,
                target_hash, override_exclusion, state, prior_provision, prior_profile, prior_root, updated_at
             ) VALUES (?1, ?2, NULL, 'service', 'auto', NULL, ?3, 0, 'dispatched', 'none', NULL, NULL, ?2)",
            params![req_id, revision, target_hash],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    })
    .await
}

fn sample_native_checkpoint(info: &TransferInfo, binding_id: Option<&str>) -> serde_json::Value {
    let mut checkpoint = json!({
        "info": info,
        "doc": {},
        "file_states": [],
        "completed_segments": [],
    });
    if let Some(binding_id) = binding_id {
        checkpoint["catalog_binding_id"] = json!(binding_id);
    }
    checkpoint
}

async fn request_job_link(
    db: &Database,
    request_id: &str,
    revision: &str,
) -> Result<(String, Option<String>)> {
    let request_id = request_id.to_owned();
    let revision = revision.to_owned();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT binding_id, generation FROM request_provision_jobs WHERE request_id = ?1 AND revision = ?2",
            params![request_id, revision],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(db_err)
    })
    .await
}

async fn count_receipts(db: &Database, request_id: &str, revision: &str) -> Result<i64> {
    let request_id = request_id.to_owned();
    let revision = revision.to_owned();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT count(*) FROM request_provision_receipts WHERE request_id = ?1 AND revision = ?2",
            params![request_id, revision],
            |row| row.get(0),
        )
        .map_err(db_err)
    })
    .await
}

#[tokio::test]
async fn native_usenet_request_job_recovers_once_after_reopen_and_ignores_same_session(
) -> Result<()> {
    let dir = tempdir()?;
    let db_path = dir.path().join("request-jobs.db");
    let now = Utc::now();
    let item = sample_catalog_item("cat-movie-1", now);
    let req = sample_request("req-1", &item.id, now);
    let revision = req.updated_at.to_rfc3339();
    let hash = "0123456789abcdef0123456789abcdef01234567";
    let binding = sample_binding("nzb-bind-1", hash, &item.id, now);
    let info = sample_native_usenet_info(hash, now);
    let checkpoint = sample_native_checkpoint(&info, Some(&binding.id));

    {
        let db = Database::open(&db_path)?;
        seed_dispatched_request(&db, &item, &req).await?;

        let scoped = db.for_request_provision(&req);
        scoped.bind_usenet_intent("usenet", &binding).await?;
        assert!(
            scoped
                .reserve_usenet_submission(&info, &checkpoint, Some(binding.id.clone()))
                .await?
        );
        assert_eq!(
            request_job_link(&db, &req.id, &revision).await?,
            (binding.id.clone(), Some(info.added_at.to_rfc3339()))
        );
        let queue_ids = db
            .native_queue_identities(UsenetQueueLookup::Hashes(vec![hash.into()]))
            .await?;
        assert_eq!(queue_ids.len(), 1);
        assert_eq!(queue_ids[0].info_hash, hash);
        assert_eq!(queue_ids[0].generation, info.added_at.to_rfc3339());

        // Same session must not prematurely materialize a receipt.
        assert_eq!(db.recover_accepted_request_jobs().await?, 0);
        assert_eq!(count_receipts(&db, &req.id, &revision).await?, 0);
    }

    let reopened = Database::open(&db_path)?;
    assert_eq!(reopened.recover_accepted_request_jobs().await?, 1);
    assert_eq!(count_receipts(&reopened, &req.id, &revision).await?, 1);

    // Repeated recovery is idempotent and creates no duplicate receipt.
    assert_eq!(reopened.recover_accepted_request_jobs().await?, 0);
    assert_eq!(count_receipts(&reopened, &req.id, &revision).await?, 1);

    let (cat_id, cat_created): (String, String) = reopened
        .with_conn({
            let req_id = req.id.clone();
            let rev = revision.clone();
            move |conn| {
                conn.query_row(
                    "SELECT catalog_item_id, catalog_created_at
                     FROM request_provision_receipts
                     WHERE request_id = ?1 AND revision = ?2",
                    params![req_id, rev],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(db_err)
            }
        })
        .await?;
    assert_eq!(cat_id, item.id);
    assert_eq!(cat_created, item.created_at.to_rfc3339());
    Ok(())
}

#[tokio::test]
async fn unaccepted_and_mismatched_generation_and_unrelated_jobs_are_not_recovered() -> Result<()> {
    let dir = tempdir()?;
    let db_path = dir.path().join("request-jobs-neg.db");
    let now = Utc::now();

    let item_unaccepted = sample_catalog_item("cat-unaccepted", now);
    let req_unaccepted = sample_request("req-unaccepted", &item_unaccepted.id, now);
    let rev_unaccepted = req_unaccepted.updated_at.to_rfc3339();
    let hash_unaccepted = "1111111111111111111111111111111111111111";
    let bind_unaccepted = sample_binding(
        "nzb-bind-unaccepted",
        hash_unaccepted,
        &item_unaccepted.id,
        now,
    );

    let item_mismatch = sample_catalog_item("cat-mismatch", now);
    let req_mismatch = sample_request("req-mismatch", &item_mismatch.id, now);
    let rev_mismatch = req_mismatch.updated_at.to_rfc3339();
    let hash_mismatch = "2222222222222222222222222222222222222222";
    let bind_mismatch = sample_binding("nzb-bind-mismatch", hash_mismatch, &item_mismatch.id, now);
    let info_mismatch = sample_native_usenet_info(hash_mismatch, now);

    let item_missing_binding = sample_catalog_item("cat-missing-binding", now);
    let req_missing_binding = sample_request("req-missing-binding", &item_missing_binding.id, now);
    let rev_missing_binding = req_missing_binding.updated_at.to_rfc3339();
    let hash_missing_binding = "5555555555555555555555555555555555555555";
    let bind_missing_binding = sample_binding(
        "nzb-bind-missing-binding",
        hash_missing_binding,
        &item_missing_binding.id,
        now,
    );
    let info_missing_binding = sample_native_usenet_info(hash_missing_binding, now);

    let item_sibling = sample_catalog_item("cat-sibling", now);
    let req_sibling = sample_request("req-sibling", &item_sibling.id, now);
    let rev_sibling = req_sibling.updated_at.to_rfc3339();
    let hash_sibling = "3333333333333333333333333333333333333333";
    let bind_sibling = sample_binding("nzb-bind-sibling", hash_sibling, &item_sibling.id, now);
    let info_sibling = sample_native_usenet_info(hash_sibling, now);

    let hash_manual = "4444444444444444444444444444444444444444";
    let info_manual = sample_native_usenet_info(hash_manual, now);

    {
        let db = Database::open(&db_path)?;

        // 1. Bound intent without reservation/acceptance (generation remains NULL).
        seed_dispatched_request(&db, &item_unaccepted, &req_unaccepted).await?;
        db.for_request_provision(&req_unaccepted)
            .bind_usenet_intent("usenet", &bind_unaccepted)
            .await?;
        assert_eq!(
            request_job_link(&db, &req_unaccepted.id, &rev_unaccepted).await?,
            (bind_unaccepted.id.clone(), None)
        );

        // 2. Bound and reserved with catalog_binding_id, then usenet_jobs.generation diverges from request_provision_jobs.
        seed_dispatched_request(&db, &item_mismatch, &req_mismatch).await?;
        let scoped_mismatch = db.for_request_provision(&req_mismatch);
        scoped_mismatch
            .bind_usenet_intent("usenet", &bind_mismatch)
            .await?;
        assert!(
            scoped_mismatch
                .reserve_usenet_submission(
                    &info_mismatch,
                    &sample_native_checkpoint(&info_mismatch, Some(&bind_mismatch.id)),
                    Some(bind_mismatch.id.clone()),
                )
                .await?
        );
        assert_eq!(
            request_job_link(&db, &req_mismatch.id, &rev_mismatch).await?,
            (
                bind_mismatch.id.clone(),
                Some(info_mismatch.added_at.to_rfc3339())
            )
        );
        assert_eq!(
            db.native_queue_identities(UsenetQueueLookup::Hashes(vec![hash_mismatch.into()]))
                .await?
                .len(),
            1
        );
        let stale_gen = (now + Duration::seconds(60)).to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE usenet_jobs SET generation = ?1 WHERE info_hash = ?2",
                params![stale_gen, hash_mismatch],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;

        // 3. Bound and reserved with matching generation/queue ID, but checkpoint lacks catalog_binding_id.
        seed_dispatched_request(&db, &item_missing_binding, &req_missing_binding).await?;
        let scoped_missing_binding = db.for_request_provision(&req_missing_binding);
        scoped_missing_binding
            .bind_usenet_intent("usenet", &bind_missing_binding)
            .await?;
        assert!(
            scoped_missing_binding
                .reserve_usenet_submission(
                    &info_missing_binding,
                    &sample_native_checkpoint(&info_missing_binding, None),
                    Some(bind_missing_binding.id.clone()),
                )
                .await?
        );
        assert_eq!(
            request_job_link(&db, &req_missing_binding.id, &rev_missing_binding).await?,
            (
                bind_missing_binding.id.clone(),
                Some(info_missing_binding.added_at.to_rfc3339())
            )
        );
        assert_eq!(
            db.native_queue_identities(UsenetQueueLookup::Hashes(
                vec![hash_missing_binding.into()]
            ))
            .await?
            .len(),
            1
        );

        // 4. Pending request exists, while an unrelated (non-request-scoped) job and manual job are accepted.
        seed_dispatched_request(&db, &item_sibling, &req_sibling).await?;
        db.bind_usenet_intent("usenet", &bind_sibling).await?;
        assert!(
            db.reserve_usenet_submission(
                &info_sibling,
                &sample_native_checkpoint(&info_sibling, Some(&bind_sibling.id)),
                Some(bind_sibling.id.clone()),
            )
            .await?
        );
        assert!(
            db.reserve_named_usenet_job(
                &info_manual,
                &sample_native_checkpoint(&info_manual, None),
                "a".repeat(32),
            )
            .await?
        );
    }

    let reopened = Database::open(&db_path)?;
    assert_eq!(reopened.recover_accepted_request_jobs().await?, 0);
    assert_eq!(
        count_receipts(&reopened, &req_unaccepted.id, &rev_unaccepted).await?,
        0
    );
    assert_eq!(
        count_receipts(&reopened, &req_mismatch.id, &rev_mismatch).await?,
        0
    );
    assert_eq!(
        count_receipts(&reopened, &req_missing_binding.id, &rev_missing_binding).await?,
        0
    );
    assert_eq!(
        count_receipts(&reopened, &req_sibling.id, &rev_sibling).await?,
        0
    );
    Ok(())
}
