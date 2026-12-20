//! P08-A reservation tests for keyed request submission.
//!
//! These cover the final quota slot race, idempotent replay across a restart,
//! key reuse with a different request, separation between an authenticated user
//! and a token label with the same name, and provisioning against a saved row.

use super::*;
use monarr_core::SecretVault;
use std::sync::Mutex;
use tempfile::tempdir;

fn auth_for(db: &Database) -> AuthService {
    AuthService::new(db.clone(), SecretVault::ephemeral())
        .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()))
}

async fn requester(db: &Database, username: &str, limit: u32) -> SeerrUserRecord {
    auth_for(db)
        .create_user(CreateUserInput {
            username: username.into(),
            email: None,
            display_name: None,
            password: None,
            role: UserRole::Requester,
            permissions: None,
            movie_quota_limit: Some(limit),
            movie_quota_days: Some(7),
            tv_quota_limit: Some(limit),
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
    serde_json::from_value(json!({"kind": "movie", "title": title, "tmdb_id": tmdb_id})).unwrap()
}

async fn user_rows(engine: &RequestsEngine, user: &SeerrUserRecord) -> Vec<MediaRequestRecord> {
    engine
        .list_requests_filtered(RequestListFilter {
            user_id: Some(user.id.clone()),
            ..Default::default()
        })
        .await
        .unwrap()
}

async fn label_rows(engine: &RequestsEngine, label: &str) -> Vec<MediaRequestRecord> {
    engine
        .list_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.user_id.is_none() && r.requested_by == label)
        .collect()
}

fn assert_policy(res: Result<MediaRequestRecord>, context: &str) {
    match res {
        Err(MonarrError::Policy(_)) => {}
        other => panic!(
            "{context}: expected a policy rejection, got {:?}",
            other.map(|r| r.id)
        ),
    }
}

#[tokio::test]
async fn final_quota_slot_race_admits_one_winner_and_replays_its_id() {
    let db = Database::open_in_memory().unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig {
            default_weekly_quota: 1,
            ..Default::default()
        },
        db.clone(),
        EventBus::default(),
    );
    let user = requester(&db, "racer", 2).await;
    engine
        .submit_user_request_keyed(&user, movie("Seed", 100), Some("seed"))
        .await
        .unwrap();

    // One slot remains. Three distinct targets with distinct keys race for it.
    let contenders = [
        ("race-a", movie("Race A", 101)),
        ("race-b", movie("Race B", 102)),
        ("race-c", movie("Race C", 103)),
    ];
    let (a, b, c) = tokio::join!(
        engine.submit_user_request_keyed(&user, contenders[0].1.clone(), Some(contenders[0].0)),
        engine.submit_user_request_keyed(&user, contenders[1].1.clone(), Some(contenders[1].0)),
        engine.submit_user_request_keyed(&user, contenders[2].1.clone(), Some(contenders[2].0)),
    );
    let results = [a, b, c];
    let winners: Vec<usize> = (0..results.len()).filter(|&i| results[i].is_ok()).collect();
    assert_eq!(
        winners.len(),
        1,
        "exactly one contender may take the final slot"
    );
    let w = winners[0];
    let winner_id = results[w].as_ref().unwrap().id.clone();
    for (i, res) in results.into_iter().enumerate() {
        if i != w {
            assert_policy(res, "losing contender");
        }
    }
    assert_eq!(user_rows(&engine, &user).await.len(), 2);

    // The winner's key replays to the same row even though the quota is now full.
    let replay = engine
        .submit_user_request_keyed(&user, contenders[w].1.clone(), Some(contenders[w].0))
        .await
        .unwrap();
    assert_eq!(replay.id, winner_id);
    // Losing keys reserved nothing and still find the quota exhausted.
    for (i, (key, input)) in contenders.iter().enumerate() {
        if i != w {
            assert_policy(
                engine
                    .submit_user_request_keyed(&user, input.clone(), Some(*key))
                    .await,
                "losing key replay",
            );
        }
    }
    assert_eq!(user_rows(&engine, &user).await.len(), 2);

    // Labeled submissions share the same reservation rule with a weekly quota of one.
    let labeled = [
        ("kiosk-a", movie("Kiosk A", 111)),
        ("kiosk-b", movie("Kiosk B", 112)),
    ];
    let (x, y) = tokio::join!(
        engine.submit_labeled_request_keyed("kiosk", labeled[0].1.clone(), Some(labeled[0].0)),
        engine.submit_labeled_request_keyed("kiosk", labeled[1].1.clone(), Some(labeled[1].0)),
    );
    let labeled_results = [x, y];
    let labeled_winners: Vec<usize> = (0..labeled_results.len())
        .filter(|&i| labeled_results[i].is_ok())
        .collect();
    assert_eq!(
        labeled_winners.len(),
        1,
        "exactly one labeled contender may win"
    );
    let lw = labeled_winners[0];
    let labeled_winner_id = labeled_results[lw].as_ref().unwrap().id.clone();
    for (i, res) in labeled_results.into_iter().enumerate() {
        if i != lw {
            assert_policy(res, "losing labeled contender");
        }
    }
    let labeled_replay = engine
        .submit_labeled_request_keyed("kiosk", labeled[lw].1.clone(), Some(labeled[lw].0))
        .await
        .unwrap();
    assert_eq!(labeled_replay.id, labeled_winner_id);
    assert_eq!(label_rows(&engine, "kiosk").await.len(), 1);
}

#[tokio::test]
async fn same_key_replays_same_id_after_reopen() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("reservations.db");
    let cfg = RequestsModuleConfig {
        default_weekly_quota: 1,
        ..Default::default()
    };
    let db = Database::open(&path).unwrap();
    let engine = RequestsEngine::new(cfg.clone(), db.clone(), EventBus::default());
    let user = requester(&db, "replayer", 1).await;

    let first_user = engine
        .submit_user_request_keyed(&user, movie("Replay", 200), Some("replay-user"))
        .await
        .unwrap();
    let first_label = engine
        .submit_labeled_request_keyed("kiosk", movie("Label Replay", 201), Some("replay-label"))
        .await
        .unwrap();
    assert_ne!(first_user.id, first_label.id);
    assert_eq!(
        engine
            .submit_user_request_keyed(&user, movie("Replay", 200), Some("replay-user"))
            .await
            .unwrap()
            .id,
        first_user.id
    );

    drop(engine);
    drop(db);
    let db = Database::open(&path).unwrap();
    let engine = RequestsEngine::new(cfg, db.clone(), EventBus::default());
    let user = auth_for(&db)
        .get_user_by_id(&user.id)
        .await
        .unwrap()
        .expect("user survives reopen");

    // Both quotas are full, so only a stored reservation can satisfy these calls.
    let replay_user = engine
        .submit_user_request_keyed(&user, movie("Replay", 200), Some("replay-user"))
        .await
        .unwrap();
    let replay_label = engine
        .submit_labeled_request_keyed("kiosk", movie("Label Replay", 201), Some("replay-label"))
        .await
        .unwrap();
    assert_eq!(replay_user.id, first_user.id);
    assert_eq!(replay_user.user_id.as_deref(), Some(user.id.as_str()));
    assert_eq!(replay_user.status, first_user.status);
    assert_eq!(replay_label.id, first_label.id);
    assert!(replay_label.user_id.is_none());
    assert_eq!(replay_label.status, first_label.status);
    assert_eq!(engine.list_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn same_key_with_different_input_conflicts_without_reserving() {
    let db = Database::open_in_memory().unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig {
            default_weekly_quota: 2,
            ..Default::default()
        },
        db.clone(),
        EventBus::default(),
    );
    let user = requester(&db, "conflicted", 2).await;

    let original = engine
        .submit_user_request_keyed(&user, movie("Original", 300), Some("k"))
        .await
        .unwrap();
    assert_policy(
        engine
            .submit_user_request_keyed(&user, movie("Different", 301), Some("k"))
            .await,
        "user key reused for another target",
    );
    assert_eq!(user_rows(&engine, &user).await.len(), 1);
    assert_eq!(
        engine
            .submit_user_request_keyed(&user, movie("Original", 300), Some("k"))
            .await
            .unwrap()
            .id,
        original.id
    );
    // The rejection came from the key alone and consumed no quota.
    let fresh = engine
        .submit_user_request_keyed(&user, movie("Different", 301), Some("k2"))
        .await
        .unwrap();
    assert_ne!(fresh.id, original.id);
    assert_eq!(user_rows(&engine, &user).await.len(), 2);

    let labeled = engine
        .submit_labeled_request_keyed("kiosk", movie("Label Original", 310), Some("lk"))
        .await
        .unwrap();
    assert_policy(
        engine
            .submit_labeled_request_keyed("kiosk", movie("Label Different", 311), Some("lk"))
            .await,
        "label key reused for another target",
    );
    assert_eq!(label_rows(&engine, "kiosk").await.len(), 1);
    assert_eq!(
        engine
            .submit_labeled_request_keyed("kiosk", movie("Label Original", 310), Some("lk"))
            .await
            .unwrap()
            .id,
        labeled.id
    );
    engine
        .submit_labeled_request_keyed("kiosk", movie("Label Different", 311), Some("lk2"))
        .await
        .unwrap();
    assert_eq!(label_rows(&engine, "kiosk").await.len(), 2);
}

#[tokio::test]
async fn user_and_identical_label_hold_independent_keys_and_quotas() {
    let db = Database::open_in_memory().unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig {
            default_weekly_quota: 1,
            ..Default::default()
        },
        db.clone(),
        EventBus::default(),
    );
    let alice = requester(&db, "alice", 1).await;

    let by_user = engine
        .submit_user_request_keyed(&alice, movie("Alice User Pick", 400), Some("shared"))
        .await
        .unwrap();
    // A token label equal to the username is a different principal. It must not
    // see the user's key or spend the user's quota, and the reverse holds too.
    let by_label = engine
        .submit_labeled_request_keyed("alice", movie("Alice Label Pick", 401), Some("shared"))
        .await
        .unwrap();
    assert_ne!(by_user.id, by_label.id);
    assert_eq!(by_user.user_id.as_deref(), Some(alice.id.as_str()));
    assert!(by_label.user_id.is_none());
    assert_eq!(by_label.requested_by, "alice");

    assert_eq!(
        engine
            .submit_user_request_keyed(&alice, movie("Alice User Pick", 400), Some("shared"))
            .await
            .unwrap()
            .id,
        by_user.id
    );
    assert_eq!(
        engine
            .submit_labeled_request_keyed("alice", movie("Alice Label Pick", 401), Some("shared"))
            .await
            .unwrap()
            .id,
        by_label.id
    );

    // Each principal still enforces its own single slot.
    assert_policy(
        engine
            .submit_user_request_keyed(&alice, movie("Alice User Extra", 402), Some("u-extra"))
            .await,
        "user over quota",
    );
    assert_policy(
        engine
            .submit_labeled_request_keyed("alice", movie("Alice Label Extra", 403), Some("l-extra"))
            .await,
        "label over quota",
    );
    assert_eq!(user_rows(&engine, &alice).await.len(), 1);
    assert_eq!(label_rows(&engine, "alice").await.len(), 1);
}

struct SavedRowProbe {
    db: Database,
    seen: Mutex<Vec<Option<MediaRequestRecord>>>,
}

#[async_trait]
impl RequestCatalogProvisioner for SavedRowProbe {
    async fn provision_request(&self, req: &MediaRequestRecord) -> Result<String> {
        let saved = get_full_media_request(&self.db, &req.id).await?;
        self.seen.lock().unwrap().push(saved);
        let id = format!("cat-{}", req.id);
        self.db
            .upsert_catalog_item(&CatalogItem {
                id: id.clone(),
                kind: req.kind,
                title: req.title.clone(),
                year: req.year,
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: PathBuf::from(&id),
                status: "wanted".into(),
                metadata_json: json!({}),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .await?;
        Ok(id)
    }
}

#[tokio::test]
async fn provisioner_sees_saved_row_on_auto_approve() {
    let db = Database::open_in_memory().unwrap();
    let probe = Arc::new(SavedRowProbe {
        db: db.clone(),
        seen: Mutex::new(Vec::new()),
    });
    let engine = RequestsEngine::new(
        RequestsModuleConfig {
            auto_approve_movies: true,
            ..Default::default()
        },
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(probe.clone());
    let user = requester(&db, "auto", 5).await;

    let by_user = engine
        .submit_user_request_keyed(&user, movie("Auto User", 500), Some("auto-user"))
        .await
        .unwrap();
    let by_label = engine
        .submit_labeled_request_keyed("kiosk", movie("Auto Label", 501), Some("auto-label"))
        .await
        .unwrap();

    let seen = probe.seen.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        2,
        "each auto-approved submission provisions once"
    );
    let saved_user = seen[0]
        .as_ref()
        .expect("user row saved before provisioning");
    assert_eq!(saved_user.id, by_user.id);
    assert_eq!(saved_user.user_id.as_deref(), Some(user.id.as_str()));
    assert_eq!(saved_user.status, "approved");
    assert_eq!(saved_user.approved_by.as_deref(), Some("auto"));
    let saved_label = seen[1]
        .as_ref()
        .expect("label row saved before provisioning");
    assert_eq!(saved_label.id, by_label.id);
    assert!(saved_label.user_id.is_none());
    assert_eq!(saved_label.status, "approved");
    assert_eq!(saved_label.approved_by.as_deref(), Some("auto"));

    for rec in [&by_user, &by_label] {
        assert_eq!(rec.status, "approved");
        let stored = engine.get_request(&rec.id).await.unwrap().unwrap();
        assert_eq!(stored.catalog_item_id, Some(format!("cat-{}", rec.id)));
    }

    // Replays return the stored decision without a second provisioning call.
    assert_eq!(
        engine
            .submit_user_request_keyed(&user, movie("Auto User", 500), Some("auto-user"))
            .await
            .unwrap()
            .id,
        by_user.id
    );
    assert_eq!(
        engine
            .submit_labeled_request_keyed("kiosk", movie("Auto Label", 501), Some("auto-label"))
            .await
            .unwrap()
            .id,
        by_label.id
    );
    assert_eq!(probe.seen.lock().unwrap().len(), 2);
}

struct CountingProvisioner {
    db: Database,
    calls: std::sync::atomic::AtomicUsize,
    fail: std::sync::atomic::AtomicBool,
    saw_approved_before_call: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl RequestCatalogProvisioner for CountingProvisioner {
    async fn provision_request(&self, req: &MediaRequestRecord) -> Result<String> {
        use std::sync::atomic::Ordering;
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(saved) = get_full_media_request(&self.db, &req.id).await? {
            if saved.status == "approved" {
                self.saw_approved_before_call.store(true, Ordering::SeqCst);
            }
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err(MonarrError::Internal("ambiguous upstream reply".into()));
        }
        let id = format!("cat-{}", req.id);
        self.db
            .upsert_catalog_item(&CatalogItem {
                id: id.clone(),
                kind: req.kind,
                title: req.title.clone(),
                year: req.year,
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: PathBuf::from(&id),
                status: "wanted".into(),
                metadata_json: json!({}),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .await?;
        Ok(id)
    }
}

#[tokio::test]
async fn concurrent_manual_approval_has_one_winner_and_stays_locked_after_reopen() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let dir = tempdir().unwrap();
    let path = dir.path().join("approve_race.db");
    let db = Database::open(&path).unwrap();
    let prov = Arc::new(CountingProvisioner {
        db: db.clone(),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        saw_approved_before_call: AtomicBool::new(false),
    });
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(prov.clone());
    let user = requester(&db, "racer-mod", 5).await;
    let pending = engine
        .submit_user_request_keyed(&user, movie("Race Approve", 600), Some("race-approve"))
        .await
        .unwrap();
    assert_eq!(pending.status, "pending");

    let opts = |actor: &str| ApproveRequestOptions {
        approved_by: Some(actor.into()),
        ..Default::default()
    };
    let (a, b, c) = tokio::join!(
        engine.approve_request_with_options(&pending.id, opts("mod-a")),
        engine.approve_request_with_options(&pending.id, opts("mod-b")),
        engine.approve_request_with_options(&pending.id, opts("mod-c")),
    );
    let results = [a, b, c];
    let winners: Vec<_> = results.iter().filter(|r| r.is_ok()).collect();
    assert_eq!(winners.len(), 1, "exactly one approval may win");
    assert_eq!(prov.calls.load(Ordering::SeqCst), 1);
    assert!(prov.saw_approved_before_call.load(Ordering::SeqCst));
    for res in results {
        if let Err(err) = res {
            assert!(matches!(err, MonarrError::Policy(_)));
        }
    }

    drop(prov);
    drop(engine);
    drop(db);
    let db = Database::open(&path).unwrap();
    let prov2 = Arc::new(CountingProvisioner {
        db: db.clone(),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        saw_approved_before_call: AtomicBool::new(false),
    });
    let engine2 = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(prov2.clone());
    assert_policy(
        engine2
            .approve_request_with_options(&pending.id, opts("mod-after-reopen"))
            .await,
        "re-approving after reopen",
    );
    assert_eq!(prov2.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ambiguous_provision_failure_prevents_second_grab_after_reopen() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let dir = tempdir().unwrap();
    let path = dir.path().join("approve_ambiguous.db");
    let db = Database::open(&path).unwrap();
    let prov = Arc::new(CountingProvisioner {
        db: db.clone(),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(true),
        saw_approved_before_call: AtomicBool::new(false),
    });
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(prov.clone());
    let pending = engine
        .submit_labeled_request_keyed("kiosk", movie("Ambiguous", 601), Some("ambig-1"))
        .await
        .unwrap();

    let first = engine.approve_request(&pending.id).await;
    assert!(matches!(first, Err(MonarrError::Internal(_))));
    assert_eq!(prov.calls.load(Ordering::SeqCst), 1);
    assert!(prov.saw_approved_before_call.load(Ordering::SeqCst));
    let stored = engine.get_request(&pending.id).await.unwrap().unwrap();
    assert_eq!(stored.status, "approved");

    drop(prov);
    drop(engine);
    drop(db);
    let db = Database::open(&path).unwrap();
    let prov2 = Arc::new(CountingProvisioner {
        db: db.clone(),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        saw_approved_before_call: AtomicBool::new(false),
    });
    let engine2 = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(prov2.clone());
    assert_policy(
        engine2.approve_request(&pending.id).await,
        "retry after ambiguous failure",
    );
    assert_eq!(prov2.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn manual_approve_preserves_synthetic_record_ownership() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let db = Database::open_in_memory().unwrap();
    let _alice = requester(&db, "alice", 5).await;
    db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO media_requests (id, kind, title, requested_by, status, created_at, updated_at, user_id, is_4k)
             VALUES ('synth-1', 'movie', 'Synthetic', 'alice', 'pending', '2026-01-01', '2026-01-01', NULL, 0)",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    let prov = Arc::new(CountingProvisioner {
        db: db.clone(),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        saw_approved_before_call: AtomicBool::new(false),
    });
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(prov.clone());

    let approved = engine.approve_request("synth-1").await.unwrap();
    assert_eq!(approved.status, "approved");
    assert!(approved.user_id.is_none());
    assert_eq!(approved.requested_by, "alice");
    assert_eq!(prov.calls.load(Ordering::SeqCst), 1);

    let (pkind, pval, pstate): (String, String, String) = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT principal_kind, principal, provision FROM request_reservations WHERE request_id = 'synth-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(
        (pkind.as_str(), pval.as_str(), pstate.as_str()),
        ("label", "alice", "done")
    );

    assert_policy(
        engine.approve_request("synth-1").await,
        "re-approving synthetic record",
    );
    assert_eq!(prov.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn concurrent_approve_and_decline_has_one_winner_and_no_stale_overwrite() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let db = Database::open_in_memory().unwrap();
    let prov = Arc::new(CountingProvisioner {
        db: db.clone(),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        saw_approved_before_call: AtomicBool::new(false),
    });
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(prov.clone());
    let user = requester(&db, "mod-racer", 5).await;
    let pending = engine
        .submit_user_request_keyed(&user, movie("Race Mod", 610), Some("race-mod-1"))
        .await
        .unwrap();

    let (approve_res, decline_res) = tokio::join!(
        engine.approve_request(&pending.id),
        engine.decline_request_with_reason(&pending.id, Some("mod"), Some("not wanted")),
    );
    assert_ne!(
        approve_res.is_ok(),
        decline_res.is_ok(),
        "exactly one of approve or decline may win"
    );
    let stored = engine.get_request(&pending.id).await.unwrap().unwrap();
    if approve_res.is_ok() {
        assert_policy(decline_res, "losing decline");
        assert_eq!(stored.status, "approved");
        assert!(stored.declined_reason.is_none());
        assert_eq!(prov.calls.load(Ordering::SeqCst), 1);
        assert_policy(
            engine.decline_request(&pending.id).await,
            "late decline after approval",
        );
    } else {
        assert_policy(approve_res, "losing approve");
        assert_eq!(stored.status, "declined");
        assert_eq!(stored.declined_reason.as_deref(), Some("not wanted"));
        assert_eq!(prov.calls.load(Ordering::SeqCst), 0);
        assert_policy(
            engine.approve_request(&pending.id).await,
            "late approve after decline",
        );
        assert_eq!(prov.calls.load(Ordering::SeqCst), 0);
    }

    let pending2 = engine
        .submit_user_request_keyed(&user, movie("Race Decline", 611), Some("race-mod-2"))
        .await
        .unwrap();
    let (d1, d2) = tokio::join!(
        engine.decline_request_with_reason(&pending2.id, Some("mod-a"), Some("reason-a")),
        engine.decline_request_with_reason(&pending2.id, Some("mod-b"), Some("reason-b")),
    );
    assert_ne!(
        d1.is_ok(),
        d2.is_ok(),
        "exactly one concurrent decline may win"
    );
    assert_policy(d1.and(d2), "losing concurrent decline");
}

#[tokio::test]
async fn decline_rejects_approved_provisioning_fulfilled_and_removed_rows() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let db = Database::open_in_memory().unwrap();
    let prov = Arc::new(CountingProvisioner {
        db: db.clone(),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        saw_approved_before_call: AtomicBool::new(false),
    });
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(prov.clone());
    let user = requester(&db, "decline-guards", 10).await;

    // Approved + provisioned ('done') cannot be declined.
    let approved = engine
        .submit_user_request_keyed(&user, movie("Approved Item", 620), Some("dec-approved"))
        .await
        .unwrap();
    engine.approve_request(&approved.id).await.unwrap();
    assert_policy(
        engine.decline_request(&approved.id).await,
        "decline approved request",
    );
    let stored_approved = engine.get_request(&approved.id).await.unwrap().unwrap();
    assert_eq!(stored_approved.status, "approved");
    assert_eq!(
        stored_approved.catalog_item_id.as_deref(),
        Some(format!("cat-{}", approved.id).as_str())
    );

    // Fulfilled ('available') cannot be declined.
    db.with_conn({
        let id = approved.id.clone();
        move |conn| {
            conn.execute(
                "UPDATE media_requests SET status = 'available', media_status = 'available' WHERE id = ?1",
                params![id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        }
    })
    .await
    .unwrap();
    assert_policy(
        engine.decline_request(&approved.id).await,
        "decline fulfilled request",
    );
    assert_eq!(
        engine
            .get_request(&approved.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "available"
    );

    // Pending row with in-flight ('pending') reservation cannot be declined.
    let inflight = engine
        .submit_user_request_keyed(&user, movie("Provisioning Item", 621), Some("dec-inflight"))
        .await
        .unwrap();
    db.with_conn({
        let id = inflight.id.clone();
        move |conn| {
            conn.execute(
                "UPDATE request_reservations SET provision = 'pending' WHERE request_id = ?1",
                params![id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        }
    })
    .await
    .unwrap();
    assert_policy(
        engine.decline_request(&inflight.id).await,
        "decline provisioning request",
    );

    // A stale exclusion response must not unblock this reservation.
    assert_policy(
        reservation::settle(
            &db,
            &inflight.id,
            Settlement::Blocked {
                note: None,
                expected_updated_at: inflight.updated_at.to_rfc3339(),
                expected_catalog_item_id: None,
            },
        )
        .await,
        "stale exclusion",
    );
    assert_policy(
        engine.decline_request(&inflight.id).await,
        "reservation still in flight",
    );

    // Pending row downgraded from 'blocked' exclusion CAN be declined.
    db.with_conn({
        let id = inflight.id.clone();
        move |conn| {
            conn.execute(
                "UPDATE request_reservations SET provision = 'blocked' WHERE request_id = ?1",
                params![id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        }
    })
    .await
    .unwrap();
    let declined_blocked = engine
        .decline_request_with_reason(&inflight.id, Some("mod"), Some("excluded"))
        .await
        .unwrap();
    assert_eq!(declined_blocked.status, "declined");
    assert_eq!(
        declined_blocked.declined_reason.as_deref(),
        Some("excluded")
    );

    // Removed row returns NotFound and is never re-inserted.
    let removed = engine
        .submit_user_request_keyed(&user, movie("Removed Item", 622), Some("dec-removed"))
        .await
        .unwrap();
    assert!(engine.delete_request(&removed.id).await.unwrap());
    assert!(matches!(
        engine.decline_request(&removed.id).await,
        Err(MonarrError::NotFound(_))
    ));
    assert!(engine.get_request(&removed.id).await.unwrap().is_none());
    assert_eq!(prov.calls.load(Ordering::SeqCst), 1);
}

struct PauseProvisioner {
    db: Database,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl RequestCatalogProvisioner for PauseProvisioner {
    async fn provision_request(&self, req: &MediaRequestRecord) -> Result<String> {
        self.entered.notify_one();
        self.release.notified().await;
        let id = format!("cat-linked-{}", req.id);
        self.db
            .upsert_catalog_item(&CatalogItem {
                id: id.clone(),
                kind: req.kind,
                title: req.title.clone(),
                year: req.year,
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: PathBuf::from(&id),
                status: "wanted".into(),
                metadata_json: json!({}),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .await?;
        Ok(id)
    }
}

#[tokio::test]
async fn settlement_linked_rejects_stale_revision_concurrent_decline_and_fulfilled_other_item() {
    let db = Database::open_in_memory().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let prov = Arc::new(PauseProvisioner {
        db: db.clone(),
        entered: entered.clone(),
        release: release.clone(),
    });
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(prov);
    let user = requester(&db, "settle-guards", 10).await;

    // 1. Concurrent decline during provisioning must not be clobbered by Settlement::Linked.
    let req_declined = engine
        .submit_user_request_keyed(&user, movie("Settle Decline", 700), Some("settle-dec"))
        .await
        .unwrap();
    let approve_fut = engine.approve_request(&req_declined.id);
    let raced_decline = async {
        entered.notified().await;
        db.with_conn({
            let id = req_declined.id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE media_requests
                     SET status = 'declined', media_status = 'declined',
                         declined_reason = 'concurrent decline', updated_at = ?2
                     WHERE id = ?1",
                    params![id, Utc::now().to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        release.notify_one();
    };
    let (approve_res, ()) = tokio::join!(approve_fut, raced_decline);
    assert_policy(approve_res, "settlement after concurrent decline");
    let stored = engine.get_request(&req_declined.id).await.unwrap().unwrap();
    assert_eq!(stored.status, "declined");
    assert_eq!(
        stored.declined_reason.as_deref(),
        Some("concurrent decline")
    );
    assert!(stored.catalog_item_id.is_none());

    // 2. Concurrent fulfillment with a different linked item must not be overwritten.
    let req_fulfilled = engine
        .submit_user_request_keyed(&user, movie("Settle Fulfilled", 701), Some("settle-ful"))
        .await
        .unwrap();
    let approve_fut = engine.approve_request(&req_fulfilled.id);
    let raced_fulfill = async {
        entered.notified().await;
        db.with_conn({
            let id = req_fulfilled.id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE media_requests
                     SET status = 'available', media_status = 'available',
                         catalog_item_id = 'other-cat', updated_at = ?2
                     WHERE id = ?1",
                    params![id, Utc::now().to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        release.notify_one();
    };
    let (approve_res, ()) = tokio::join!(approve_fut, raced_fulfill);
    assert_policy(approve_res, "settlement after concurrent fulfillment");
    let stored = engine
        .get_request(&req_fulfilled.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "available");
    assert_eq!(stored.catalog_item_id.as_deref(), Some("other-cat"));

    // 3. Stale revision (updated_at changed while still approved) must be rejected.
    let req_stale = engine
        .submit_user_request_keyed(&user, movie("Settle Stale", 702), Some("settle-stale"))
        .await
        .unwrap();
    let approve_fut = engine.approve_request(&req_stale.id);
    let raced_stale = async {
        entered.notified().await;
        db.with_conn({
            let id = req_stale.id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE media_requests SET updated_at = '2099-01-01T00:00:00Z' WHERE id = ?1",
                    params![id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        release.notify_one();
    };
    let (approve_res, ()) = tokio::join!(approve_fut, raced_stale);
    assert_policy(approve_res, "settlement with stale revision");
    let stored = engine.get_request(&req_stale.id).await.unwrap().unwrap();
    assert!(stored.catalog_item_id.is_none());

    // 4. Concurrent deletion during provisioning returns NotFound and does not re-insert.
    let req_deleted = engine
        .submit_user_request_keyed(&user, movie("Settle Deleted", 703), Some("settle-del"))
        .await
        .unwrap();
    let approve_fut = engine.approve_request(&req_deleted.id);
    let raced_delete = async {
        entered.notified().await;
        assert!(engine.delete_request(&req_deleted.id).await.unwrap());
        release.notify_one();
    };
    let (approve_res, ()) = tokio::join!(approve_fut, raced_delete);
    assert!(matches!(approve_res, Err(MonarrError::NotFound(_))));
    assert!(engine.get_request(&req_deleted.id).await.unwrap().is_none());
}

#[tokio::test]
async fn mark_request_failed_guards_pending_ambiguous_dispatch_decline_fulfilled_and_races() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let db = Database::open_in_memory().unwrap();
    let prov = Arc::new(CountingProvisioner {
        db: db.clone(),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(true),
        saw_approved_before_call: AtomicBool::new(false),
    });
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(prov.clone());
    let user = requester(&db, "fail-guards", 1).await;

    // 1. Pending ambiguous dispatch (provision = 'pending') cannot be marked failed.
    let ambig = engine
        .submit_user_request_keyed(&user, movie("Ambig Fail", 710), Some("ambig-fail"))
        .await
        .unwrap();
    assert!(matches!(
        engine.approve_request(&ambig.id).await,
        Err(MonarrError::Internal(_))
    ));
    assert_policy(
        engine
            .mark_request_failed(&ambig.id, Some("timed out"))
            .await,
        "mark failed during pending ambiguous dispatch",
    );
    let stored_ambig = engine.get_request(&ambig.id).await.unwrap().unwrap();
    assert_eq!(stored_ambig.status, "approved");
    assert!(stored_ambig.declined_reason.is_none());
    // Quota and slot remain held so a second grab cannot happen.
    assert_policy(
        engine
            .submit_user_request_keyed(&user, movie("Ambig Fail", 710), Some("ambig-fail-2"))
            .await,
        "duplicate grab after blocked mark_request_failed",
    );

    // 2. Concurrent mark_request_failed vs decline on a pending request has one winner.
    let user2 = requester(&db, "fail-racers", 10).await;
    let race_dec = engine
        .submit_user_request_keyed(&user2, movie("Race Fail Decline", 711), Some("race-fd"))
        .await
        .unwrap();
    let (fail_res, dec_res) = tokio::join!(
        engine.mark_request_failed(&race_dec.id, Some("failed-reason")),
        engine.decline_request_with_reason(&race_dec.id, Some("mod"), Some("declined-reason")),
    );
    assert_ne!(
        fail_res.is_ok(),
        dec_res.is_ok(),
        "exactly one of mark_request_failed or decline may win"
    );
    let stored_dec = engine.get_request(&race_dec.id).await.unwrap().unwrap();
    if fail_res.is_ok() {
        assert_policy(dec_res, "losing decline after mark_request_failed");
        assert_eq!(stored_dec.status, "failed");
        assert_eq!(stored_dec.declined_reason.as_deref(), Some("failed-reason"));
    } else {
        assert_policy(fail_res, "losing mark_request_failed after decline");
        assert_eq!(stored_dec.status, "declined");
        assert_eq!(
            stored_dec.declined_reason.as_deref(),
            Some("declined-reason")
        );
    }

    // 3. Concurrent mark_request_failed vs approve on a pending request has one winner.
    prov.fail.store(false, Ordering::SeqCst);
    prov.calls.store(0, Ordering::SeqCst);
    let race_app = engine
        .submit_user_request_keyed(&user2, movie("Race Fail Approve", 712), Some("race-fa"))
        .await
        .unwrap();
    let (fail_res, app_res) = tokio::join!(
        engine.mark_request_failed(&race_app.id, Some("failed-before-approve")),
        engine.approve_request(&race_app.id),
    );
    assert_ne!(
        fail_res.is_ok(),
        app_res.is_ok(),
        "exactly one of mark_request_failed or approve may win"
    );
    let stored_app = engine.get_request(&race_app.id).await.unwrap().unwrap();
    if fail_res.is_ok() {
        assert_policy(app_res, "losing approve after mark_request_failed");
        assert_eq!(stored_app.status, "failed");
        assert_eq!(prov.calls.load(Ordering::SeqCst), 0);
    } else {
        assert_policy(fail_res, "losing mark_request_failed after approve");
        assert_eq!(stored_app.status, "approved");
        assert_eq!(prov.calls.load(Ordering::SeqCst), 1);
        // Once settled ('done'), mark_request_failed is allowed and preserves 'done'.
        let failed_done = engine
            .mark_request_failed(&race_app.id, Some("import failed"))
            .await
            .unwrap();
        assert_eq!(failed_done.status, "failed");
        assert_eq!(
            failed_done.declined_reason.as_deref(),
            Some("import failed")
        );
    }

    // 4. Fulfilled ('available') and removed rows cannot be marked failed.
    let fulfilled = engine
        .submit_user_request_keyed(&user2, movie("Fulfilled Item", 713), Some("fail-fulfilled"))
        .await
        .unwrap();
    engine.approve_request(&fulfilled.id).await.unwrap();
    db.with_conn({
        let id = fulfilled.id.clone();
        move |conn| {
            conn.execute(
                "UPDATE media_requests SET status = 'available', media_status = 'available' WHERE id = ?1",
                params![id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        }
    })
    .await
    .unwrap();
    assert_policy(
        engine
            .mark_request_failed(&fulfilled.id, Some("late error"))
            .await,
        "mark failed on fulfilled request",
    );
    assert_eq!(
        engine
            .get_request(&fulfilled.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "available"
    );

    assert!(engine.delete_request(&fulfilled.id).await.unwrap());
    assert!(matches!(
        engine
            .mark_request_failed(&fulfilled.id, Some("gone"))
            .await,
        Err(MonarrError::NotFound(_))
    ));
    assert!(engine.get_request(&fulfilled.id).await.unwrap().is_none());
}

#[tokio::test]
async fn equal_display_names_with_distinct_identities_isolate_permissions_idempotency_and_quota() {
    let db = Database::open_in_memory().unwrap();
    let auth = auth_for(&db);
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    );

    let local_alex = auth
        .create_user(CreateUserInput {
            username: "alex".into(),
            email: None,
            display_name: Some("Alex".into()),
            password: None,
            role: UserRole::Requester,
            permissions: None,
            movie_quota_limit: Some(1),
            movie_quota_days: Some(7),
            tv_quota_limit: Some(1),
            tv_quota_days: Some(7),
            auto_approve_movies: false,
            auto_approve_tv: false,
            auto_approve_4k: false,
            allow_4k_requests: false,
            enabled: true,
        })
        .await
        .unwrap();
    let local_sess = auth
        .create_session(&local_alex.id, None, None)
        .await
        .unwrap();

    let (plex_a_created, _) = auth
        .authenticate_plex(
            PlexUserLinkInput {
                plex_user_id: "srv-a:101".into(),
                plex_username: "Alex".into(),
                email: None,
                thumb_url: None,
                plex_token: None,
            },
            true,
            UserRole::Requester,
            None,
            None,
        )
        .await
        .unwrap();
    auth.update_user(
        &plex_a_created.id,
        UpdateUserInput {
            allow_4k_requests: Some(true),
            movie_quota_limit: Some(Some(1)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let plex_a_sess = auth
        .create_session(&plex_a_created.id, None, None)
        .await
        .unwrap();

    let (_, plex_b_sess) = auth
        .authenticate_plex(
            PlexUserLinkInput {
                plex_user_id: "srv-b:101".into(),
                plex_username: "Alex".into(),
                email: None,
                thumb_url: None,
                plex_token: None,
            },
            true,
            UserRole::Viewer,
            None,
            None,
        )
        .await
        .unwrap();

    let (local_user, _) = auth
        .validate_session(local_sess.raw_token.expose_secret())
        .await
        .unwrap()
        .expect("local session valid");
    let (plex_a, _) = auth
        .validate_session(plex_a_sess.raw_token.expose_secret())
        .await
        .unwrap()
        .expect("plex A session valid");
    let (plex_b, _) = auth
        .validate_session(plex_b_sess.raw_token.expose_secret())
        .await
        .unwrap()
        .expect("plex B session valid");

    assert_eq!(local_user.display_name.as_deref(), Some("Alex"));
    assert_eq!(plex_a.display_name.as_deref(), Some("Alex"));
    assert_eq!(plex_b.display_name.as_deref(), Some("Alex"));
    assert_ne!(local_user.id, plex_a.id);
    assert_ne!(local_user.id, plex_b.id);
    assert_ne!(plex_a.id, plex_b.id);
    assert_eq!(local_user.auth_provider, "local");
    assert_eq!(plex_a.auth_provider, "plex");
    assert_eq!(plex_a.plex_user_id.as_deref(), Some("srv-a:101"));
    assert_eq!(plex_b.plex_user_id.as_deref(), Some("srv-b:101"));

    // Permissions are not shared across equal display names.
    assert_policy(
        engine
            .submit_user_request_keyed(&plex_b, movie("Viewer Blocked", 800), Some("viewer-k"))
            .await,
        "viewer identity cannot request",
    );
    let four_k_pick = SubmitRichRequestInput {
        is_4k: true,
        ..movie("4K Pick", 801)
    };
    assert_policy(
        engine
            .submit_user_request_keyed(&local_user, four_k_pick.clone(), Some("shared-key"))
            .await,
        "local identity without 4K permission",
    );
    let plex_a_req = engine
        .submit_user_request_keyed(&plex_a, four_k_pick.clone(), Some("shared-key"))
        .await
        .unwrap();

    // Idempotency keys and quotas are isolated per authenticated user ID.
    let local_req = engine
        .submit_user_request_keyed(&local_user, movie("Local Pick", 802), Some("shared-key"))
        .await
        .unwrap();
    assert_ne!(plex_a_req.id, local_req.id);
    assert_eq!(plex_a_req.user_id.as_deref(), Some(plex_a.id.as_str()));
    assert_eq!(local_req.user_id.as_deref(), Some(local_user.id.as_str()));

    assert_eq!(
        engine
            .submit_user_request_keyed(&plex_a, four_k_pick, Some("shared-key"))
            .await
            .unwrap()
            .id,
        plex_a_req.id
    );
    assert_eq!(
        engine
            .submit_user_request_keyed(&local_user, movie("Local Pick", 802), Some("shared-key"))
            .await
            .unwrap()
            .id,
        local_req.id
    );

    assert_policy(
        engine
            .submit_user_request_keyed(&plex_a, movie("Plex A Over Quota", 803), Some("pa-2"))
            .await,
        "plex A quota exhausted",
    );
    assert_policy(
        engine
            .submit_user_request_keyed(&local_user, movie("Local Over Quota", 804), Some("loc-2"))
            .await,
        "local quota exhausted",
    );
    assert_eq!(user_rows(&engine, &plex_a).await.len(), 1);
    assert_eq!(user_rows(&engine, &local_user).await.len(), 1);
    assert!(user_rows(&engine, &plex_b).await.is_empty());
}

#[tokio::test]
async fn disabled_principal_and_stale_updated_at_cannot_replay_or_reserve() {
    let db = Database::open_in_memory().unwrap();
    let auth = auth_for(&db);
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    );

    let user = requester(&db, "principal-guard", 3).await;
    let sess = auth.create_session(&user.id, None, None).await.unwrap();
    let (stale_user, _) = auth
        .validate_session(sess.raw_token.expose_secret())
        .await
        .unwrap()
        .expect("session valid");

    let first = engine
        .submit_user_request_keyed(&stale_user, movie("Guard Seed", 810), Some("k-guard"))
        .await
        .unwrap();

    // Advance user.updated_at in the database so `stale_user` carries a stale revision.
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let updated = auth
        .update_user(
            &user.id,
            UpdateUserInput {
                display_name: Some(Some("Renamed".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_ne!(updated.updated_at, stale_user.updated_at);

    assert_policy(
        engine
            .submit_user_request_keyed(&stale_user, movie("Guard Seed", 810), Some("k-guard"))
            .await,
        "stale updated_at replay",
    );
    assert_policy(
        engine
            .submit_user_request_keyed(&stale_user, movie("Stale New", 811), Some("k-stale-new"))
            .await,
        "stale updated_at reserve",
    );

    // Current revision (from validate_session) replays and reserves normally.
    let (fresh_user, _) = auth
        .validate_session(sess.raw_token.expose_secret())
        .await
        .unwrap()
        .expect("session still valid after profile update");
    assert_eq!(fresh_user.updated_at, updated.updated_at);
    assert_eq!(
        engine
            .submit_user_request_keyed(&fresh_user, movie("Guard Seed", 810), Some("k-guard"))
            .await
            .unwrap()
            .id,
        first.id
    );
    engine
        .submit_user_request_keyed(&fresh_user, movie("Fresh New", 812), Some("k-fresh-new"))
        .await
        .unwrap();
    assert_eq!(user_rows(&engine, &fresh_user).await.len(), 2);

    // Disabling the principal revokes sessions and blocks both replay and reserve,
    // even when a caller presents a stale enabled snapshot.
    let disabled = auth
        .update_user(
            &user.id,
            UpdateUserInput {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(auth
        .validate_session(sess.raw_token.expose_secret())
        .await
        .unwrap()
        .is_none());

    for principal in [&disabled, &fresh_user] {
        assert_policy(
            engine
                .submit_user_request_keyed(principal, movie("Guard Seed", 810), Some("k-guard"))
                .await,
            "disabled principal replay",
        );
        assert_policy(
            engine
                .submit_user_request_keyed(principal, movie("Disabled New", 813), Some("k-dis-new"))
                .await,
            "disabled principal reserve",
        );
    }
    assert_eq!(user_rows(&engine, &disabled).await.len(), 2);
}

async fn manager(db: &Database, username: &str) -> SeerrUserRecord {
    auth_for(db)
        .create_user(CreateUserInput {
            username: username.into(),
            email: None,
            display_name: None,
            password: None,
            role: UserRole::Manager,
            permissions: None,
            movie_quota_limit: None,
            movie_quota_days: None,
            tv_quota_limit: None,
            tv_quota_days: None,
            auto_approve_movies: false,
            auto_approve_tv: false,
            auto_approve_4k: false,
            allow_4k_requests: false,
            enabled: true,
        })
        .await
        .unwrap()
}

async fn latest_approval(
    db: &Database,
    request_id: &str,
) -> Option<(String, String, String, String)> {
    let id = request_id.to_owned();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT revision, actor_id, state, target_hash
             FROM request_approvals
             WHERE request_id = ?1
             ORDER BY rowid DESC
             LIMIT 1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn p08b_stale_revision_manager_override_revoke_and_reopen_claim() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("p08b_approval.db");
    let db = Database::open(&path).unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    );
    let req_user = requester(&db, "p08b-req", 5).await;
    let mgr1 = manager(&db, "p08b-mgr1").await;
    let mgr2 = manager(&db, "p08b-mgr2").await;

    let pending = engine
        .submit_user_request_keyed(&req_user, movie("P08B Film", 901), Some("p08b-1"))
        .await
        .unwrap();

    // Stale revision is denied before approval.
    let stale_res = reservation::approve(
        &db,
        &pending.id,
        ApproveRequestOptions {
            expected_revision: Some(pending.updated_at - ChronoDuration::seconds(5)),
            moderator_user_id: Some(mgr1.id.clone()),
            ..Default::default()
        },
        false,
    )
    .await;
    assert!(matches!(stale_res, Err(MonarrError::Policy(_))));
    assert_eq!(
        engine
            .get_request(&pending.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "pending"
    );
    assert!(latest_approval(&db, &pending.id).await.is_none());

    // Manager-bound ID overrides caller-supplied approved_by and records a ready approval.
    let approved = reservation::approve(
        &db,
        &pending.id,
        ApproveRequestOptions {
            expected_revision: Some(pending.updated_at),
            moderator_user_id: Some(mgr1.id.clone()),
            approved_by: Some("spoofed-actor".into()),
            quality_profile: Some("reviewed-hd".into()),
            root_path: Some("/new/root".into()),
            ..Default::default()
        },
        false,
    )
    .await
    .unwrap();
    assert_eq!(approved.record.status, "approved");
    assert_ne!(
        approved.record.approved_by.as_deref(),
        Some("spoofed-actor")
    );
    let (_, actor_id, state, target_hash) = latest_approval(&db, &pending.id).await.unwrap();
    assert_eq!(actor_id, mgr1.id);
    assert_eq!(state, "ready");
    assert!(!target_hash.is_empty());

    // Revoking manager permission in DB before claim returns Policy and reverts request to pending.
    let mgr1_id = mgr1.id.clone();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE users SET role = 'requester', notify_prefs_json = '{}' WHERE id = ?1",
            params![mgr1_id],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();
    let revoked_claim = reservation::claim_dispatch(&db, &approved.record, false).await;
    assert!(matches!(revoked_claim, Err(MonarrError::Policy(_))));
    assert_eq!(
        engine
            .get_request(&pending.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "pending"
    );
    assert_eq!(
        latest_approval(&db, &pending.id).await.unwrap().2,
        "revoked"
    );

    // Fresh approval after reopen can claim once after another reopen; repeated claim is denied.
    drop(engine);
    drop(db);
    let db = Database::open(&path).unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    );
    let reloaded = engine.get_request(&pending.id).await.unwrap().unwrap();
    assert_eq!(reloaded.status, "pending");
    assert_eq!(reloaded.quality_profile, pending.quality_profile);
    assert_eq!(reloaded.root_path, pending.root_path);
    let fresh = reservation::approve(
        &db,
        &reloaded.id,
        ApproveRequestOptions {
            expected_revision: Some(reloaded.updated_at),
            moderator_user_id: Some(mgr2.id.clone()),
            ..Default::default()
        },
        false,
    )
    .await
    .unwrap();
    assert_eq!(latest_approval(&db, &pending.id).await.unwrap().2, "ready");

    drop(engine);
    drop(db);
    let db = Database::open(&path).unwrap();
    reservation::claim_dispatch(&db, &fresh.record, false)
        .await
        .unwrap();
    assert_eq!(
        latest_approval(&db, &pending.id).await.unwrap().2,
        "dispatched"
    );
    assert!(matches!(
        reservation::claim_dispatch(&db, &fresh.record, false).await,
        Err(MonarrError::Policy(_))
    ));
}

#[tokio::test]
async fn p08b_claim_rejects_stale_options_or_target_and_settle_links_approval() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let db = Database::open_in_memory().unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    );
    let req_user = requester(&db, "p08b-opts-req", 5).await;
    let mgr = manager(&db, "p08b-opts-mgr").await;

    let pending = engine
        .submit_user_request_keyed(&req_user, movie("Target Film", 902), Some("p08b-2"))
        .await
        .unwrap();
    let approved = reservation::approve(
        &db,
        &pending.id,
        ApproveRequestOptions {
            expected_revision: Some(pending.updated_at),
            moderator_user_id: Some(mgr.id.clone()),
            quality_profile: Some("HD-1080p".into()),
            ..Default::default()
        },
        false,
    )
    .await
    .unwrap();

    let mut bad_opts = approved.record.clone();
    bad_opts.quality_profile = Some("Ultra-HD".into());
    assert!(matches!(
        reservation::claim_dispatch(&db, &bad_opts, false).await,
        Err(MonarrError::Policy(_))
    ));

    let mut bad_target = approved.record.clone();
    bad_target.tmdb_id = Some(999_999);
    assert!(matches!(
        reservation::claim_dispatch(&db, &bad_target, false).await,
        Err(MonarrError::Policy(_))
    ));

    assert!(matches!(
        reservation::claim_dispatch(&db, &approved.record, true).await,
        Err(MonarrError::Policy(_))
    ));
    assert_eq!(latest_approval(&db, &pending.id).await.unwrap().2, "ready");

    reservation::claim_dispatch(&db, &approved.record, false)
        .await
        .unwrap();
    assert_eq!(
        latest_approval(&db, &pending.id).await.unwrap().2,
        "dispatched"
    );

    // An exclusion must restore the pre-review settings before retry.
    let blocked = reservation::settle(
        &db,
        &pending.id,
        Settlement::Blocked {
            note: Some("test exclusion".into()),
            expected_updated_at: approved.record.updated_at.to_rfc3339(),
            expected_catalog_item_id: approved.record.catalog_item_id.clone(),
        },
    )
    .await
    .unwrap();
    assert_eq!(blocked.status, "pending");
    assert_eq!(blocked.quality_profile, pending.quality_profile);
    assert_eq!(blocked.root_path, pending.root_path);
    assert_eq!(
        latest_approval(&db, &pending.id).await.unwrap().2,
        "blocked"
    );
    assert_policy(
        engine.approve_request(&pending.id).await,
        "exclusion needs override",
    );

    // Full engine approval with provisioner settles the approval to linked.
    let prov = Arc::new(CountingProvisioner {
        db: db.clone(),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        saw_approved_before_call: AtomicBool::new(false),
    });
    let engine = engine.with_provisioner(prov.clone());
    let pending2 = engine
        .submit_user_request_keyed(&req_user, movie("Linked Film", 903), Some("p08b-3"))
        .await
        .unwrap();
    engine
        .approve_request_with_options(
            &pending2.id,
            ApproveRequestOptions {
                expected_revision: Some(pending2.updated_at),
                moderator_user_id: Some(mgr.id),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(prov.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        latest_approval(&db, &pending2.id).await.unwrap().2,
        "linked"
    );
}

#[tokio::test]
async fn p08b_crash_before_linked_recovers_via_reconcile_availability_with_one_charge() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let dir = tempdir().unwrap();
    let path = dir.path().join("p08b_crash_recover.db");
    let db = Database::open(&path).unwrap();
    let prov = Arc::new(CountingProvisioner {
        db: db.clone(),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        saw_approved_before_call: AtomicBool::new(false),
    });
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(prov.clone());

    let req_user = requester(&db, "p08b-crash-req", 5).await;
    let mgr = manager(&db, "p08b-crash-mgr").await;
    let pending = engine
        .submit_user_request_keyed(
            &req_user,
            movie("Crash Window Film", 904),
            Some("p08b-crash-1"),
        )
        .await
        .unwrap();

    // Fail only the final transition of request_approvals to 'linked' after provisioning.
    db.with_conn(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER fail_approval_linked
             BEFORE UPDATE OF state ON request_approvals
             WHEN NEW.state = 'linked'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated crash before linked');
             END;",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    let crashed = engine
        .approve_request_with_options(
            &pending.id,
            ApproveRequestOptions {
                expected_revision: Some(pending.updated_at),
                moderator_user_id: Some(mgr.id.clone()),
                ..Default::default()
            },
        )
        .await;
    assert!(
        crashed.is_err(),
        "trigger must simulate crash before linked"
    );
    assert_eq!(prov.calls.load(Ordering::SeqCst), 1);

    let expected_cid = format!("cat-{}", pending.id);
    let receipt_count: i64 = db
        .with_conn({
            let id = pending.id.clone();
            move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM request_provision_receipts WHERE request_id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            }
        })
        .await
        .unwrap();
    assert_eq!(
        receipt_count, 1,
        "durable provision receipt must survive crash"
    );

    drop(prov);
    drop(engine);
    drop(db);

    let db = Database::open(&path).unwrap();
    db.with_conn(|conn| {
        conn.execute_batch("DROP TRIGGER IF EXISTS fail_approval_linked;")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    let prov2 = Arc::new(CountingProvisioner {
        db: db.clone(),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        saw_approved_before_call: AtomicBool::new(false),
    });
    let engine2 = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(prov2.clone());

    engine2.reconcile_availability(None).await.unwrap();

    let approval_count: i64 = db
        .with_conn({
            let id = pending.id.clone();
            move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM request_approvals WHERE request_id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            }
        })
        .await
        .unwrap();
    assert_eq!(approval_count, 1);
    assert_eq!(latest_approval(&db, &pending.id).await.unwrap().2, "linked");

    let recovered = engine2.get_request(&pending.id).await.unwrap().unwrap();
    assert_eq!(recovered.id, pending.id);
    assert_eq!(
        recovered.catalog_item_id.as_deref(),
        Some(expected_cid.as_str())
    );
    assert_eq!(user_rows(&engine2, &req_user).await.len(), 1);
    let quota = engine2.get_user_quota_status(&req_user).await.unwrap();
    assert_eq!(quota.movie_used, 1);

    // Replay, second sweep, and re-approval must not provision a second time.
    let replayed = engine2
        .submit_user_request_keyed(
            &req_user,
            movie("Crash Window Film", 904),
            Some("p08b-crash-1"),
        )
        .await
        .unwrap();
    assert_eq!(replayed.id, pending.id);
    engine2.reconcile_availability(None).await.unwrap();
    assert_policy(
        engine2
            .approve_request_with_options(
                &pending.id,
                ApproveRequestOptions {
                    expected_revision: Some(recovered.updated_at),
                    moderator_user_id: Some(mgr.id),
                    ..Default::default()
                },
            )
            .await,
        "re-approve after receipt recovery",
    );
    assert_eq!(prov2.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn p08b_receipt_recovery_rejects_changed_target_and_recreated_catalog_item() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let dir = tempdir().unwrap();
    let path = dir.path().join("p08b_negative_controls.db");
    let db = Database::open(&path).unwrap();
    let prov = Arc::new(CountingProvisioner {
        db: db.clone(),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        saw_approved_before_call: AtomicBool::new(false),
    });
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(prov.clone());

    let req_user = requester(&db, "p08b-neg-req", 5).await;
    let mgr = manager(&db, "p08b-neg-mgr").await;

    db.with_conn(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER fail_approval_linked
             BEFORE UPDATE OF state ON request_approvals
             WHEN NEW.state = 'linked'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated crash before linked');
             END;",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    // Case 1: changed target while keeping the same revision.
    let req_target = engine
        .submit_user_request_keyed(&req_user, movie("Target Drift", 905), Some("p08b-neg-1"))
        .await
        .unwrap();
    assert!(engine
        .approve_request_with_options(
            &req_target.id,
            ApproveRequestOptions {
                expected_revision: Some(req_target.updated_at),
                moderator_user_id: Some(mgr.id.clone()),
                ..Default::default()
            },
        )
        .await
        .is_err());
    db.with_conn({
        let id = req_target.id.clone();
        move |conn| {
            conn.execute(
                "UPDATE media_requests SET tmdb_id = 999905 WHERE id = ?1",
                params![id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        }
    })
    .await
    .unwrap();

    // Case 2: deleted and recreated catalog row with the same ID but changed created_at.
    let req_catalog = engine
        .submit_user_request_keyed(
            &req_user,
            movie("Catalog Recreated", 906),
            Some("p08b-neg-2"),
        )
        .await
        .unwrap();
    assert!(engine
        .approve_request_with_options(
            &req_catalog.id,
            ApproveRequestOptions {
                expected_revision: Some(req_catalog.updated_at),
                moderator_user_id: Some(mgr.id),
                ..Default::default()
            },
        )
        .await
        .is_err());
    let recreated_id = format!("cat-{}", req_catalog.id);
    db.with_conn({
        let cid = recreated_id.clone();
        move |conn| {
            conn.execute("DELETE FROM catalog_items WHERE id = ?1", params![cid])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        }
    })
    .await
    .unwrap();
    let later = Utc::now() + ChronoDuration::seconds(30);
    db.upsert_catalog_item(&CatalogItem {
        id: recreated_id,
        kind: MediaKind::Movie,
        title: "Catalog Recreated".into(),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: PathBuf::from("./recreated"),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: later,
        updated_at: later,
    })
    .await
    .unwrap();

    drop(prov);
    drop(engine);
    drop(db);

    let db = Database::open(&path).unwrap();
    db.with_conn(|conn| {
        conn.execute_batch("DROP TRIGGER IF EXISTS fail_approval_linked;")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();
    let prov2 = Arc::new(CountingProvisioner {
        db: db.clone(),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        saw_approved_before_call: AtomicBool::new(false),
    });
    let engine2 = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    )
    .with_provisioner(prov2.clone());

    engine2.reconcile_availability(None).await.unwrap();

    for id in [&req_target.id, &req_catalog.id] {
        assert_eq!(
            latest_approval(&db, id).await.unwrap().2,
            "dispatched",
            "negative control {id} must not link"
        );
        let stored = engine2.get_request(id).await.unwrap().unwrap();
        assert!(stored.catalog_item_id.is_none());
    }
    assert_eq!(prov2.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn p08b_receipt_conflicts_reject_different_live_item_and_replaced_generation() {
    let db = Database::open_in_memory().unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    );
    let req_user = requester(&db, "p08b-conflict-req", 5).await;
    let mgr = manager(&db, "p08b-conflict-mgr").await;

    // Case 1: replaced catalog generation between receipt recording and recovery stays held.
    let pending_gen = engine
        .submit_user_request_keyed(&req_user, movie("Replaced Gen", 907), Some("p08b-conf-1"))
        .await
        .unwrap();
    let approved_gen = reservation::approve(
        &db,
        &pending_gen.id,
        ApproveRequestOptions {
            expected_revision: Some(pending_gen.updated_at),
            moderator_user_id: Some(mgr.id.clone()),
            ..Default::default()
        },
        false,
    )
    .await
    .unwrap();
    reservation::claim_dispatch(&db, &approved_gen.record, false)
        .await
        .unwrap();

    let gen_id = format!("cat-gen-{}", pending_gen.id);
    let t1 = Utc::now();
    db.upsert_catalog_item(&CatalogItem {
        id: gen_id.clone(),
        kind: MediaKind::Movie,
        title: "Replaced Gen".into(),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: PathBuf::from("./gen-1"),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: t1,
        updated_at: t1,
    })
    .await
    .unwrap();
    reservation::record_provision_receipt(&db, &approved_gen.record, &gen_id)
        .await
        .unwrap();

    db.with_conn({
        let cid = gen_id.clone();
        move |conn| {
            conn.execute("DELETE FROM catalog_items WHERE id = ?1", params![cid])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        }
    })
    .await
    .unwrap();
    let t2 = t1 + ChronoDuration::seconds(30);
    db.upsert_catalog_item(&CatalogItem {
        id: gen_id,
        kind: MediaKind::Movie,
        title: "Replaced Gen".into(),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: PathBuf::from("./gen-2"),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: t2,
        updated_at: t2,
    })
    .await
    .unwrap();

    assert_eq!(
        reservation::recover_provision_receipts(&db).await.unwrap(),
        0
    );
    assert_eq!(
        latest_approval(&db, &pending_gen.id).await.unwrap().2,
        "dispatched"
    );
    let held_req = engine.get_request(&pending_gen.id).await.unwrap().unwrap();
    assert_eq!(held_req.status, "approved");
    assert!(held_req.catalog_item_id.is_none());
    let held_prov: String = db
        .with_conn({
            let id = pending_gen.id.clone();
            move |conn| {
                conn.query_row(
                    "SELECT provision FROM request_reservations WHERE request_id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            }
        })
        .await
        .unwrap();
    assert_eq!(held_prov, "pending");

    // Case 2: receipt recorded for live item A rejects sync settle with different live item B.
    let pending_diff = engine
        .submit_user_request_keyed(&req_user, movie("Different Live", 908), Some("p08b-conf-2"))
        .await
        .unwrap();
    let approved_diff = reservation::approve(
        &db,
        &pending_diff.id,
        ApproveRequestOptions {
            expected_revision: Some(pending_diff.updated_at),
            moderator_user_id: Some(mgr.id),
            ..Default::default()
        },
        false,
    )
    .await
    .unwrap();
    reservation::claim_dispatch(&db, &approved_diff.record, false)
        .await
        .unwrap();

    let live_a = format!("cat-a-{}", pending_diff.id);
    let live_b = format!("cat-b-{}", pending_diff.id);
    for (cid, root) in [(&live_a, "./live-a"), (&live_b, "./live-b")] {
        db.upsert_catalog_item(&CatalogItem {
            id: cid.clone(),
            kind: MediaKind::Movie,
            title: "Different Live".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from(root),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: t1,
            updated_at: t1,
        })
        .await
        .unwrap();
    }

    reservation::record_provision_receipt(&db, &approved_diff.record, &live_a)
        .await
        .unwrap();
    // Exact duplicate receipt is idempotent; a conflicting live item is rejected as Policy.
    reservation::record_provision_receipt(&db, &approved_diff.record, &live_a)
        .await
        .unwrap();
    let conflict_receipt =
        reservation::record_provision_receipt(&db, &approved_diff.record, &live_b).await;
    assert!(
        matches!(conflict_receipt, Err(MonarrError::Policy(_))),
        "conflicting provision receipt should be rejected as Policy, got {conflict_receipt:?}"
    );
    assert_eq!(
        reservation::recover_provision_receipts(&db).await.unwrap(),
        1
    );

    let conflict = reservation::settle(
        &db,
        &pending_diff.id,
        Settlement::Linked {
            catalog_item_id: live_b,
            expected_updated_at: approved_diff.record.updated_at.to_rfc3339(),
            expected_catalog_item_id: approved_diff.record.catalog_item_id.clone(),
        },
    )
    .await;
    assert_policy(conflict, "sync settle with different live item");
    assert_eq!(
        latest_approval(&db, &pending_diff.id).await.unwrap().2,
        "linked"
    );
    let stored = engine.get_request(&pending_diff.id).await.unwrap().unwrap();
    assert_eq!(stored.catalog_item_id.as_deref(), Some(live_a.as_str()));
}

#[tokio::test]
async fn p08b_receipt_recovery_race_before_sync_settle_allows_identical_link_and_one_charge() {
    let db = Database::open_in_memory().unwrap();
    let engine = RequestsEngine::new(
        RequestsModuleConfig::default(),
        db.clone(),
        EventBus::default(),
    );
    let req_user = requester(&db, "p08b-race-req", 2).await;
    let mgr = manager(&db, "p08b-race-mgr").await;

    let pending = engine
        .submit_user_request_keyed(&req_user, movie("Race Link Film", 909), Some("p08b-race-1"))
        .await
        .unwrap();
    let approved = reservation::approve(
        &db,
        &pending.id,
        ApproveRequestOptions {
            expected_revision: Some(pending.updated_at),
            moderator_user_id: Some(mgr.id),
            ..Default::default()
        },
        false,
    )
    .await
    .unwrap();
    reservation::claim_dispatch(&db, &approved.record, false)
        .await
        .unwrap();

    let cid = format!("cat-race-{}", pending.id);
    let now = Utc::now();
    db.upsert_catalog_item(&CatalogItem {
        id: cid.clone(),
        kind: MediaKind::Movie,
        title: "Race Link Film".into(),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: PathBuf::from("./race-1"),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();

    reservation::record_provision_receipt(&db, &approved.record, &cid)
        .await
        .unwrap();

    // Recovery wins the race before sync settle runs.
    assert_eq!(
        reservation::recover_provision_receipts(&db).await.unwrap(),
        1
    );

    // Sync settle with the identical catalog item reuses the recovered link cleanly.
    let settled = reservation::settle(
        &db,
        &pending.id,
        Settlement::Linked {
            catalog_item_id: cid.clone(),
            expected_updated_at: approved.record.updated_at.to_rfc3339(),
            expected_catalog_item_id: approved.record.catalog_item_id.clone(),
        },
    )
    .await
    .unwrap();
    assert_eq!(settled.id, pending.id);
    assert_eq!(settled.status, "approved");
    assert_eq!(settled.catalog_item_id.as_deref(), Some(cid.as_str()));

    // A second recovery pass is a no-op, and only one quota slot was charged.
    assert_eq!(
        reservation::recover_provision_receipts(&db).await.unwrap(),
        0
    );
    assert_eq!(latest_approval(&db, &pending.id).await.unwrap().2, "linked");
    assert_eq!(user_rows(&engine, &req_user).await.len(), 1);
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
async fn p08b_4k_vs_hd_approval_isolation_and_override_scope_enforcement() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct SpyProv(Arc<AtomicUsize>);
    #[async_trait]
    impl RequestCatalogProvisioner for SpyProv {
        async fn provision_request(&self, req: &MediaRequestRecord) -> Result<String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(format!("cat-{}", req.id))
        }
    }

    let db = Database::open_in_memory().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let engine = RequestsEngine::new(Default::default(), db.clone(), EventBus::default())
        .with_provisioner(Arc::new(SpyProv(Arc::clone(&calls))));

    // Requester has HD auto-approve + 4K request permission, but NOT 4K auto-approve.
    let user = auth_for(&db)
        .create_user(CreateUserInput {
            username: "hd_auto_only".into(),
            email: None,
            display_name: None,
            password: None,
            role: UserRole::Requester,
            permissions: None,
            movie_quota_limit: Some(10),
            movie_quota_days: Some(7),
            tv_quota_limit: Some(10),
            tv_quota_days: Some(7),
            auto_approve_movies: true,
            auto_approve_tv: false,
            auto_approve_4k: false,
            allow_4k_requests: true,
            enabled: true,
        })
        .await
        .unwrap();

    // Non-privileged requester cannot override root_path.
    let mut bad_root = movie("Scope Movie", 9001);
    bad_root.root_path = Some("/movies/custom".into());
    assert_policy(
        engine.submit_user_request(&user, bad_root).await,
        "requester root_path override",
    );

    // Path traversal is rejected even for admins/managers.
    let admin = auth_for(&db)
        .create_user(CreateUserInput {
            username: "scope_admin".into(),
            email: None,
            display_name: None,
            password: None,
            role: UserRole::Admin,
            permissions: None,
            movie_quota_limit: None,
            movie_quota_days: None,
            tv_quota_limit: None,
            tv_quota_days: None,
            auto_approve_movies: true,
            auto_approve_tv: true,
            auto_approve_4k: true,
            allow_4k_requests: true,
            enabled: true,
        })
        .await
        .unwrap();
    let mut traversal = movie("Traversal Movie", 9002);
    traversal.root_path = Some("/movies/../../etc".into());
    assert!(matches!(
        engine.submit_user_request(&admin, traversal).await,
        Err(MonarrError::Parse(_))
    ));

    // Same TMDB movie requested in HD and 4K: HD auto-approves, 4K remains pending.
    let hd_req = engine
        .submit_user_request(&user, movie("Dual Quality Film", 9010))
        .await
        .unwrap();
    assert_eq!(hd_req.status, "approved");
    assert!(!hd_req.is_4k);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let mut uhd_in = movie("Dual Quality Film", 9010);
    uhd_in.is_4k = true;
    let uhd_req = engine.submit_user_request(&user, uhd_in).await.unwrap();
    assert_eq!(uhd_req.status, "pending");
    assert!(uhd_req.is_4k);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Declining the 4K request leaves the HD request untouched and approved.
    let declined_4k = engine
        .decline_request_with_reason(&uhd_req.id, Some(&admin.username), Some("no 4k"))
        .await
        .unwrap();
    assert_eq!(declined_4k.status, "declined");
    let hd_after = engine.get_request(&hd_req.id).await.unwrap().unwrap();
    assert_eq!(hd_after.status, "approved");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // User without allow_4k_requests is denied 4K even if HD succeeds.
    let hd_only_user = requester(&db, "hd_only_user", 5).await;
    let mut uhd_denied = movie("No 4K Movie", 9011);
    uhd_denied.is_4k = true;
    assert_policy(
        engine.submit_user_request(&hd_only_user, uhd_denied).await,
        "4K denied without permission",
    );
}

#[tokio::test]
async fn p08b_weekly_quota_enforced_across_restarts_and_declined_excluded() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("weekly_quota.db");

    let (user_id, r2_id) = {
        let db = Database::open(&db_path).unwrap();
        let engine = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
        let user = requester(&db, "quota_alice", 2).await;

        let r1 = engine
            .submit_user_request_keyed(&user, movie("Quota Film 1", 9101), Some("q-1"))
            .await
            .unwrap();
        let r2 = engine
            .submit_user_request_keyed(&user, movie("Quota Film 2", 9102), Some("q-2"))
            .await
            .unwrap();
        assert_eq!(r1.status, "pending");
        assert_eq!(r2.status, "pending");
        (user.id, r2.id)
    };

    // Restart 1: reopen DB from disk and verify 2/2 weekly quota still blocks 3rd submission.
    {
        let db = Database::open(&db_path).unwrap();
        let auth = auth_for(&db);
        let engine = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
        let user = auth.get_user_by_id(&user_id).await.unwrap().unwrap();

        let status = engine.get_user_quota_status(&user).await.unwrap();
        assert_eq!(status.movie_used, 2);
        assert_eq!(status.movie_limit, Some(2));
        assert_eq!(status.movie_remaining, Some(0));

        assert_policy(
            engine
                .submit_user_request_keyed(&user, movie("Quota Film 3", 9103), Some("q-3"))
                .await,
            "3rd movie blocked after restart",
        );

        // Declining one pending request frees a slot.
        engine.decline_request(&r2_id).await.unwrap();
    }

    // Restart 2: reopen DB again and verify exactly 1 slot is now available.
    {
        let db = Database::open(&db_path).unwrap();
        let auth = auth_for(&db);
        let engine = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
        let user = auth.get_user_by_id(&user_id).await.unwrap().unwrap();

        let r3 = engine
            .submit_user_request_keyed(&user, movie("Quota Film 3", 9103), Some("q-3"))
            .await
            .unwrap();
        assert_eq!(r3.status, "pending");

        assert_policy(
            engine
                .submit_user_request_keyed(&user, movie("Quota Film 4", 9104), Some("q-4"))
                .await,
            "4th movie blocked once freed slot is consumed",
        );
    }
}

#[tokio::test]
async fn p08b_pending_edit_cas_retry_failed_and_job_preserving_delete() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountingProv(Arc<AtomicUsize>);
    #[async_trait]
    impl RequestCatalogProvisioner for CountingProv {
        async fn provision_request(&self, req: &MediaRequestRecord) -> Result<String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(format!("cat-retry-{}", req.id))
        }
    }

    let db = Database::open_in_memory().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let engine = RequestsEngine::new(Default::default(), db.clone(), EventBus::default())
        .with_provisioner(Arc::new(CountingProv(Arc::clone(&calls))));
    let owner = requester(&db, "edit_owner", 5).await;
    let other = requester(&db, "edit_other", 5).await;

    let mut tv_in: SubmitRichRequestInput = serde_json::from_value(json!({
        "kind": "tv",
        "title": "Editable Show",
        "tmdb_id": 9201,
        "season_numbers": [1]
    }))
    .unwrap();
    tv_in.note = Some("initial".into());
    let pending = engine.submit_user_request(&owner, tv_in).await.unwrap();

    // Non-owner cannot edit pending request.
    assert_policy(
        engine
            .edit_request(
                &pending.id,
                EditRequestInput {
                    expected_revision: pending.updated_at,
                    editor_user_id: Some(other.id.clone()),
                    is_privileged_editor: false,
                    season_numbers: None,
                    is_4k: None,
                    quality_profile: None,
                    root_path: None,
                    note: Some(Some("hijack".into())),
                },
            )
            .await,
        "non-owner edit denied",
    );

    // Owner without allow_4k_requests cannot escalate pending request to 4K.
    assert_policy(
        engine
            .edit_request(
                &pending.id,
                EditRequestInput {
                    expected_revision: pending.updated_at,
                    editor_user_id: Some(owner.id.clone()),
                    is_privileged_editor: false,
                    season_numbers: None,
                    is_4k: Some(true),
                    quality_profile: None,
                    root_path: None,
                    note: None,
                },
            )
            .await,
        "owner 4k escalation denied",
    );

    // Valid owner edit updates seasons and advances updated_at monotonically.
    let edited = engine
        .edit_request(
            &pending.id,
            EditRequestInput {
                expected_revision: pending.updated_at,
                editor_user_id: Some(owner.id.clone()),
                is_privileged_editor: false,
                season_numbers: Some(Some(vec![1, 3])),
                is_4k: None,
                quality_profile: None,
                root_path: None,
                note: Some(Some("seasons 1 and 3".into())),
            },
        )
        .await
        .unwrap();
    assert_eq!(edited.season_numbers, Some(vec![1, 3]));
    assert_eq!(edited.note.as_deref(), Some("seasons 1 and 3"));
    assert!(edited.updated_at > pending.updated_at);

    // Stale expected_revision fails closed.
    assert_policy(
        engine
            .edit_request(
                &pending.id,
                EditRequestInput {
                    expected_revision: pending.updated_at,
                    editor_user_id: Some(owner.id.clone()),
                    is_privileged_editor: false,
                    season_numbers: None,
                    is_4k: None,
                    quality_profile: None,
                    root_path: None,
                    note: Some(Some("stale".into())),
                },
            )
            .await,
        "stale revision edit denied",
    );

    // Approve -> mark failed -> retry_request dispatches once.
    let approved = engine.approve_request(&edited.id).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let failed = engine
        .mark_request_failed(&approved.id, Some("indexer timeout"))
        .await
        .unwrap();
    assert_eq!(failed.status, "failed");

    let retried = engine
        .retry_request(
            &failed.id,
            ApproveRequestOptions {
                expected_revision: Some(failed.updated_at),
                approved_by: Some("mod".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(retried.status, "approved");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Retrying an approved (non-failed) request fails closed.
    assert_policy(
        engine
            .retry_request(&retried.id, ApproveRequestOptions::default())
            .await,
        "retry non-failed denied",
    );

    // Job-preserving deletion: req_a shares one torrent job with req_b and has one exclusive job.
    let req_a = engine
        .submit_user_request(&owner, movie("Shared Job A", 9202))
        .await
        .unwrap();
    let req_b = engine
        .submit_user_request(&owner, movie("Shared Job B", 9203))
        .await
        .unwrap();
    let app_a = engine.approve_request(&req_a.id).await.unwrap();
    let app_b = engine.approve_request(&req_b.id).await.unwrap();
    let rev_a = latest_approval(&db, &req_a.id).await.unwrap().0;
    let rev_b = latest_approval(&db, &req_b.id).await.unwrap().0;
    let now_s = Utc::now().to_rfc3339();
    let (id_a, id_b) = (app_a.id.clone(), app_b.id.clone());
    db.with_conn(move |conn| {
        conn.execute(
            "INSERT INTO request_provision_jobs
                (binding_id, request_id, revision, protocol, instance_id, info_hash, catalog_item_id, catalog_created_at, session_id, generation)
             VALUES
                ('bind-shared-a', ?1, ?2, 'torrent', 'qbit-1', 'hash-shared', 'cat-a', ?5, 's1', 'g1'),
                ('bind-excl-a',   ?1, ?2, 'torrent', 'qbit-1', 'hash-excl',   'cat-a', ?5, 's1', 'g1'),
                ('bind-shared-b', ?3, ?4, 'torrent', 'qbit-1', 'hash-shared', 'cat-b', ?5, 's2', 'g2')",
            params![id_a, rev_a, id_b, rev_b, now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    let outcome = engine.delete_request_safe(&req_a.id).await.unwrap();
    assert!(outcome.deleted);
    assert_eq!(
        outcome.preserved_shared_jobs,
        vec!["torrent:qbit-1:hash-shared"]
    );
    assert_eq!(outcome.releasable_jobs, vec!["torrent:qbit-1:hash-excl"]);

    // Sibling req_b's provision job remains intact after deleting req_a.
    let remaining_b_jobs: i64 = db
        .with_conn({
            let bid = req_b.id.clone();
            move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM request_provision_jobs WHERE request_id = ?1",
                    params![bid],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            }
        })
        .await
        .unwrap();
    assert_eq!(remaining_b_jobs, 1);
}
