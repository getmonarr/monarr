//! P08-B durable request provision job recovery tests.
//!
//! Exercises file-backed crash recovery after `accept_torrent` and before
//! request receipt/settlement using `Database::for_request_provision`.

use super::*;
use crate::ops::seerr::{
    AuthService, CreateUserInput, Pbkdf2PasswordHasher, RequestCatalogProvisioner,
    RequestListFilter, RequestsEngine, SeerrUserRecord, UserRole,
};
use monarr_core::{
    CatalogItem, EventBus, MediaKind, RequestsModuleConfig, SecretVault, TransferBackendKind,
    TransferBinding, TransferBindingState, TransferInfo,
};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::Notify;

fn auth_for(db: &Database) -> AuthService {
    AuthService::new(db.clone(), SecretVault::ephemeral())
        .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()))
}

async fn create_account(
    db: &Database,
    username: &str,
    role: UserRole,
    limit: Option<u32>,
) -> SeerrUserRecord {
    auth_for(db)
        .create_user(CreateUserInput {
            username: username.into(),
            email: None,
            display_name: None,
            password: None,
            role,
            permissions: None,
            movie_quota_limit: limit,
            movie_quota_days: Some(7),
            tv_quota_limit: limit,
            tv_quota_days: Some(7),
            auto_approve_movies: false,
            auto_approve_tv: false,
            auto_approve_4k: false,
            allow_4k_requests: false,
            enabled: true,
        })
        .await
        .unwrap()
}

fn movie(title: &str, tmdb_id: u64) -> SubmitRichRequestInput {
    serde_json::from_value(json!({
        "kind": "movie",
        "title": title,
        "tmdb_id": tmdb_id,
    }))
    .unwrap()
}

async fn seed_catalog_item(db: &Database, cid: &str, title: &str) {
    let now = Utc::now();
    db.upsert_catalog_item(&CatalogItem {
        id: cid.to_owned(),
        kind: MediaKind::Movie,
        title: title.to_owned(),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: PathBuf::from(format!("./{cid}")),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();
}

fn torrent_binding(binding_id: &str, cid: &str, hash: &str) -> TransferBinding {
    let now = Utc::now();
    TransferBinding {
        id: binding_id.to_owned(),
        info_hash: hash.to_owned(),
        catalog_item_id: cid.to_owned(),
        node_ids: Vec::new(),
        indexer_id: Some("source".into()),
        release_title: format!("{cid}.2026.1080p"),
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

async fn latest_approval_state(db: &Database, request_id: &str) -> Option<String> {
    let id = request_id.to_owned();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT state FROM request_approvals
             WHERE request_id = ?1
             ORDER BY revision DESC
             LIMIT 1",
            params![id],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)
    })
    .await
    .unwrap()
}

async fn reservation_provision_state(db: &Database, request_id: &str) -> String {
    let id = request_id.to_owned();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT provision FROM request_reservations WHERE request_id = ?1",
            params![id],
            |r| r.get(0),
        )
        .map_err(db_err)
    })
    .await
    .unwrap()
}

async fn job_count(db: &Database, request_id: Option<&str>) -> i64 {
    let id = request_id.map(str::to_owned);
    db.with_conn(move |conn| {
        match id {
            Some(req_id) => conn.query_row(
                "SELECT COUNT(*) FROM request_provision_jobs WHERE request_id = ?1",
                params![req_id],
                |r| r.get(0),
            ),
            None => conn.query_row("SELECT COUNT(*) FROM request_provision_jobs", [], |r| {
                r.get(0)
            }),
        }
        .map_err(db_err)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn p08b_accepted_torrent_job_recovers_after_crash_with_single_link_quota_and_stable_sweep() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("p08b_job_recover.db");
    let db = Database::open(&path).unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    );
    let req_user = create_account(&db, "p08b-job-req", UserRole::Requester, Some(3)).await;
    let mgr = create_account(&db, "p08b-job-mgr", UserRole::Manager, None).await;

    let pending = engine
        .submit_user_request_keyed(
            &req_user,
            movie("Job Recover Film", 920),
            Some("p08b-job-1"),
        )
        .await
        .unwrap();
    let approved = approve(
        &db,
        &pending.id,
        ApproveRequestOptions {
            expected_revision: Some(pending.updated_at),
            moderator_user_id: Some(mgr.id.clone()),
            ..Default::default()
        },
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        latest_approval_state(&db, &pending.id).await.as_deref(),
        Some("ready")
    );
    claim_dispatch(&db, &approved.record, false).await.unwrap();
    assert_eq!(
        latest_approval_state(&db, &pending.id).await.as_deref(),
        Some("dispatched")
    );

    // Unscoped torrent reservation/accept must not create any request_provision_jobs row.
    let unrelated_cid = "cat-unrelated";
    let unrelated_hash = "1111".repeat(10);
    seed_catalog_item(&db, unrelated_cid, "Unrelated Film").await;
    let unrelated_attempt = db
        .reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "qb-1",
            None,
            &torrent_binding("bind-unrelated", unrelated_cid, &unrelated_hash),
            false,
        )
        .await
        .unwrap();
    db.accept_torrent(
        &unrelated_attempt.job_id,
        &TransferInfo {
            id: "remote-unrelated".into(),
            backend: TransferBackendKind::Qbittorrent,
            info_hash: unrelated_hash,
            instance_id: "qb-1".into(),
            tags: vec![unrelated_attempt.marker()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(job_count(&db, None).await, 0);

    // Scoped torrent reservation + accept links the provision job, then we crash before receipt.
    let cid = format!("cat-job-{}", pending.id);
    let hash = "abcd".repeat(10);
    seed_catalog_item(&db, &cid, "Job Recover Film").await;
    let scoped = db.for_request_provision(&approved.record);
    let attempt = scoped
        .reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "qb-1",
            None,
            &torrent_binding("bind-job-1", &cid, &hash),
            false,
        )
        .await
        .unwrap();
    scoped
        .accept_torrent(
            &attempt.job_id,
            &TransferInfo {
                id: "remote-job-1".into(),
                backend: TransferBackendKind::Qbittorrent,
                info_hash: hash,
                instance_id: "qb-1".into(),
                tags: vec![attempt.marker()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(job_count(&db, Some(&pending.id)).await, 1);
    assert_eq!(job_count(&db, None).await, 1);

    drop(scoped);
    drop(engine);
    drop(db);

    let db = Database::open(&path).unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    );
    engine.reconcile_availability(None).await.unwrap();

    let settled = engine.get_request(&pending.id).await.unwrap().unwrap();
    assert_eq!(settled.status, "approved");
    assert_eq!(settled.catalog_item_id.as_deref(), Some(cid.as_str()));
    assert_eq!(
        latest_approval_state(&db, &pending.id).await.as_deref(),
        Some("linked")
    );
    assert_eq!(reservation_provision_state(&db, &pending.id).await, "done");
    assert_eq!(job_count(&db, Some(&pending.id)).await, 1);
    assert_eq!(job_count(&db, None).await, 1);
    assert_eq!(
        engine
            .list_requests_filtered(RequestListFilter {
                user_id: Some(req_user.id.clone()),
                ..Default::default()
            })
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        engine
            .get_user_quota_status(&req_user)
            .await
            .unwrap()
            .movie_used,
        1
    );

    // Zero redispatch after recovery.
    assert!(matches!(
        claim_dispatch(&db, &approved.record, false).await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        claim_dispatch(&db, &settled, false).await,
        Err(MonarrError::Policy(_))
    ));

    // Repeated sweep is stable.
    engine.reconcile_availability(None).await.unwrap();
    let after_second = engine.get_request(&pending.id).await.unwrap().unwrap();
    assert_eq!(after_second.catalog_item_id.as_deref(), Some(cid.as_str()));
    assert_eq!(
        latest_approval_state(&db, &pending.id).await.as_deref(),
        Some("linked")
    );
    assert_eq!(reservation_provision_state(&db, &pending.id).await, "done");
    assert_eq!(job_count(&db, Some(&pending.id)).await, 1);
    assert_eq!(
        engine
            .get_user_quota_status(&req_user)
            .await
            .unwrap()
            .movie_used,
        1
    );
}

#[tokio::test]
async fn p08b_unaccepted_and_wrong_generation_jobs_stay_pending() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("p08b_job_controls.db");
    let db = Database::open(&path).unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    );
    let req_user = create_account(&db, "p08b-ctrl-req", UserRole::Requester, Some(5)).await;
    let mgr = create_account(&db, "p08b-ctrl-mgr", UserRole::Manager, None).await;

    // Control 1: reserved via scoped handle, but never accepted by the transfer client.
    let unaccepted = engine
        .submit_user_request_keyed(
            &req_user,
            movie("Unaccepted Film", 921),
            Some("p08b-ctrl-1"),
        )
        .await
        .unwrap();
    let unaccepted_approved = approve(
        &db,
        &unaccepted.id,
        ApproveRequestOptions {
            expected_revision: Some(unaccepted.updated_at),
            moderator_user_id: Some(mgr.id.clone()),
            ..Default::default()
        },
        false,
    )
    .await
    .unwrap();
    claim_dispatch(&db, &unaccepted_approved.record, false)
        .await
        .unwrap();

    let cid_unaccepted = format!("cat-unaccepted-{}", unaccepted.id);
    let hash_unaccepted = "2222".repeat(10);
    seed_catalog_item(&db, &cid_unaccepted, "Unaccepted Film").await;
    let scoped_unaccepted = db.for_request_provision(&unaccepted_approved.record);
    scoped_unaccepted
        .reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "qb-1",
            None,
            &torrent_binding("bind-unaccepted", &cid_unaccepted, &hash_unaccepted),
            false,
        )
        .await
        .unwrap();

    // Control 2: accepted at generation 1, but job records a different generation.
    let wrong_gen = engine
        .submit_user_request_keyed(&req_user, movie("Wrong Gen Film", 922), Some("p08b-ctrl-2"))
        .await
        .unwrap();
    let wrong_gen_approved = approve(
        &db,
        &wrong_gen.id,
        ApproveRequestOptions {
            expected_revision: Some(wrong_gen.updated_at),
            moderator_user_id: Some(mgr.id.clone()),
            ..Default::default()
        },
        false,
    )
    .await
    .unwrap();
    claim_dispatch(&db, &wrong_gen_approved.record, false)
        .await
        .unwrap();

    let cid_wrong_gen = format!("cat-wrong-gen-{}", wrong_gen.id);
    let hash_wrong_gen = "3333".repeat(10);
    seed_catalog_item(&db, &cid_wrong_gen, "Wrong Gen Film").await;
    let scoped_wrong_gen = db.for_request_provision(&wrong_gen_approved.record);
    let wrong_attempt = scoped_wrong_gen
        .reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "qb-1",
            None,
            &torrent_binding("bind-wrong-gen", &cid_wrong_gen, &hash_wrong_gen),
            false,
        )
        .await
        .unwrap();
    scoped_wrong_gen
        .accept_torrent(
            &wrong_attempt.job_id,
            &TransferInfo {
                id: "remote-wrong-gen".into(),
                backend: TransferBackendKind::Qbittorrent,
                info_hash: hash_wrong_gen,
                instance_id: "qb-1".into(),
                tags: vec![wrong_attempt.marker()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE request_provision_jobs SET generation = '999' WHERE binding_id = 'bind-wrong-gen'",
            [],
        )
        .map_err(db_err)?;
        Ok(())
    })
    .await
    .unwrap();

    drop(scoped_unaccepted);
    drop(scoped_wrong_gen);
    drop(engine);
    drop(db);

    let db = Database::open(&path).unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    );
    engine.reconcile_availability(None).await.unwrap();

    for req_id in [&unaccepted.id, &wrong_gen.id] {
        let req = engine.get_request(req_id).await.unwrap().unwrap();
        assert_eq!(req.status, "approved");
        assert!(req.catalog_item_id.is_none());
        assert_eq!(
            latest_approval_state(&db, req_id).await.as_deref(),
            Some("dispatched")
        );
        assert_eq!(reservation_provision_state(&db, req_id).await, "pending");
    }
}

struct InterruptingProvisioner {
    db: Database,
    calls: Arc<AtomicUsize>,
    accepted: Arc<Notify>,
}

#[async_trait::async_trait]
impl RequestCatalogProvisioner for InterruptingProvisioner {
    async fn provision_request(&self, req: &MediaRequestRecord) -> Result<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let cid = format!("cat-int-{}", req.id);
        let hash = "cafe".repeat(10);
        seed_catalog_item(&self.db, &cid, &req.title).await;
        let scoped = self.db.for_request_provision(req);
        let attempt = scoped
            .reserve_torrent_target(
                TransferBackendKind::Qbittorrent,
                "qb-1",
                None,
                &torrent_binding(&format!("bind-{}", req.id), &cid, &hash),
                false,
            )
            .await?;
        scoped
            .accept_torrent(
                &attempt.job_id,
                &TransferInfo {
                    id: format!("remote-{}", req.id),
                    backend: TransferBackendKind::Qbittorrent,
                    info_hash: hash,
                    instance_id: "qb-1".into(),
                    tags: vec![attempt.marker()],
                    ..Default::default()
                },
            )
            .await?;
        self.accepted.notify_one();
        std::future::pending::<()>().await;
        Ok(cid)
    }
}

async fn row_count(db: &Database, sql: &str) -> i64 {
    let sql = sql.to_owned();
    db.with_conn(move |conn| conn.query_row(&sql, [], |r| r.get(0)).map_err(db_err))
        .await
        .unwrap()
}

#[tokio::test]
async fn p08b_public_approve_interrupted_after_accepted_torrent_recovers_on_reopen() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("p08b_public_interrupt.db");
    let calls = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::new(Notify::new());

    let db = Database::open(&path).unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(Arc::new(InterruptingProvisioner {
        db: db.clone(),
        calls: calls.clone(),
        accepted: accepted.clone(),
    }));
    let req_user = create_account(&db, "p08b-int-req", UserRole::Requester, Some(3)).await;
    let mgr = create_account(&db, "p08b-int-mgr", UserRole::Manager, None).await;

    let key = "p08b-int-1";
    let input = movie("Interrupted Approval Film", 923);
    let pending = engine
        .submit_user_request_keyed(&req_user, input.clone(), Some(key))
        .await
        .unwrap();
    let opts = ApproveRequestOptions {
        expected_revision: Some(pending.updated_at),
        moderator_user_id: Some(mgr.id.clone()),
        ..Default::default()
    };

    {
        let approval_fut = engine.approve_request_with_options(&pending.id, opts.clone());
        tokio::select! {
            res = approval_fut => panic!("approval unexpectedly completed: {res:?}"),
            _ = accepted.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(5)) => {
                panic!("timed out waiting for durable torrent acceptance");
            }
        }
    }

    assert_eq!(
        row_count(&db, "SELECT COUNT(*) FROM request_provision_receipts").await,
        0
    );
    assert_eq!(job_count(&db, Some(&pending.id)).await, 1);
    assert_eq!(
        row_count(&db, "SELECT COUNT(*) FROM torrent_attempts").await,
        1
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Same session must not promote an in-flight job owned by its own session_id.
    engine.reconcile_availability(None).await.unwrap();
    assert_eq!(
        row_count(&db, "SELECT COUNT(*) FROM request_provision_receipts").await,
        0
    );
    let same_session = engine.get_request(&pending.id).await.unwrap().unwrap();
    assert_eq!(same_session.status, "approved");
    assert!(same_session.catalog_item_id.is_none());
    assert_eq!(
        latest_approval_state(&db, &pending.id).await.as_deref(),
        Some("dispatched")
    );
    assert_eq!(
        reservation_provision_state(&db, &pending.id).await,
        "pending"
    );

    drop(engine);
    drop(db);

    let db = Database::open(&path).unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(Arc::new(InterruptingProvisioner {
        db: db.clone(),
        calls: calls.clone(),
        accepted: Arc::new(Notify::new()),
    }));

    engine.reconcile_availability(None).await.unwrap();
    engine.reconcile_availability(None).await.unwrap();

    let replayed_submit = engine
        .submit_user_request_keyed(&req_user, input, Some(key))
        .await
        .unwrap();
    assert_eq!(replayed_submit.id, pending.id);
    assert!(matches!(
        engine.approve_request_with_options(&pending.id, opts).await,
        Err(MonarrError::Policy(_))
    ));

    let expected_cid = format!("cat-int-{}", pending.id);
    let settled = engine.get_request(&pending.id).await.unwrap().unwrap();
    assert_eq!(settled.status, "approved");
    assert_eq!(settled.media_status, "processing");
    assert!(settled.plex_rating_key.is_none());
    assert_eq!(
        settled.catalog_item_id.as_deref(),
        Some(expected_cid.as_str())
    );
    assert_eq!(
        latest_approval_state(&db, &pending.id).await.as_deref(),
        Some("linked")
    );
    assert_eq!(reservation_provision_state(&db, &pending.id).await, "done");
    assert_eq!(job_count(&db, Some(&pending.id)).await, 1);
    assert_eq!(
        row_count(&db, "SELECT COUNT(*) FROM request_provision_receipts").await,
        1
    );
    assert_eq!(
        row_count(&db, "SELECT COUNT(*) FROM torrent_attempts").await,
        1
    );
    assert_eq!(
        engine
            .list_requests_filtered(RequestListFilter {
                user_id: Some(req_user.id.clone()),
                ..Default::default()
            })
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        engine
            .get_user_quota_status(&req_user)
            .await
            .unwrap()
            .movie_used,
        1
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
