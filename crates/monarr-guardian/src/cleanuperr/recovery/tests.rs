use super::*;
use monarr_core::{
    config::{GuardianConfig, TrackerGuardianRule},
    TransferBackend, TransferBinding, TransferFile, TransferTrackerInfo,
};

fn pack() -> TransferDetailView {
    let added = Utc::now() - ChronoDuration::days(3);
    TransferDetailView {
        info: TransferInfo {
            id: "a".repeat(40),
            info_hash: "a".repeat(40),
            instance_id: "qbit".into(),
            name: "Example.S03.720p.WEB.H264-GROUP".into(),
            category: Some("tv-sonarr".into()),
            tags: vec!["btn-rpc".into()],
            save_path: "/downloads".into(),
            content_path: Some("/downloads/pack".into()),
            client_state: Some("stalledDL".into()),
            state: TransferState::Downloading,
            tracker_domain: Some("landof.tv".into()),
            is_private: true,
            added_at: added,
            last_activity_at: Some(added),
            has_metadata: Some(true),
            amount_left: Some(4_147_525_591),
            total_bytes: 4_147_525_591,
            num_complete: Some(1),
            num_seeds: Some(0),
            availability: Some(0.0),
            files: (0..9)
                .map(|index| TransferFile {
                    index,
                    path: format!("/downloads/pack/{index}.mkv").into(),
                    size_bytes: if index == 0 { 467_525_591 } else { 460_000_000 },
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        },
        pieces_have: Some(0),
        trackers: vec![TransferTrackerInfo {
            url: "https://announce.landof.tv/announce".into(),
            status: "working".into(),
            num_seeds: Some(1),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn partial(detail: &mut TransferDetailView, have: u64) {
    let t = &mut detail.info;
    let piece_size = 2_097_152;
    let bytes = piece_size * have;
    detail.piece_size = Some(piece_size);
    detail.pieces_num = Some(t.total_bytes.div_ceil(piece_size));
    detail.pieces_have = Some(have);
    t.pieces_have = Some(have);
    t.downloaded_bytes = bytes;
    t.amount_left = Some(t.total_bytes - bytes);
    t.progress = bytes as f64 / t.total_bytes as f64;
    let file = &mut t.files[0];
    file.verified_bytes = bytes;
    file.progress = bytes as f64 / file.size_bytes as f64;
}

#[test]
fn partial_download_requires_consistent_whole_pack_and_private_clearance() {
    let allowed = |detail: &TransferDetailView| {
        healthy_source(
            detail,
            &GuardianConfig::default(),
            &Default::default(),
            Utc::now(),
        )
    };
    let mut detail = pack();
    partial(&mut detail, 98);
    assert!(allowed(&detail));
    let mut changed = detail.clone();
    changed.info.files[8].priority = TransferFilePriority::DoNotDownload;
    assert!(!allowed(&changed));
    let mut changed = detail.clone();
    changed.info.downloaded_bytes -= 1;
    assert!(!allowed(&changed));
    let mut changed = detail.clone();
    changed.info.tracker_domain = Some("passthepopcorn.me".into());
    changed.trackers[0].url = "https://passthepopcorn.me/announce".into();
    assert!(!allowed(&changed));
    changed.info.ratio = 1.0;
    assert!(!allowed(&changed));
    changed.info.uploaded_bytes = changed.info.downloaded_bytes;
    assert!(allowed(&changed));
    // Rounded progress can be below 10% while the counter billed to the
    // tracker has crossed the line, even with legitimate wasted bytes.
    let mut changed = detail.clone();
    changed.info.downloaded_bytes = changed.info.total_bytes.div_ceil(10);
    changed.total_wasted = Some(changed.info.downloaded_bytes - detail.info.downloaded_bytes);
    assert!(!allowed(&changed));
    partial(&mut detail, 198);
    assert!(detail.info.progress >= 0.10);
    assert!(!allowed(&detail));
    detail.info.progress = 0.099999;
    assert!(!allowed(&detail));
}

#[test]
fn require_healthy_tracker_and_satisfied_obligations_even_for_an_empty_source() {
    let allowed = |detail: &TransferDetailView| {
        healthy_source(
            detail,
            &GuardianConfig::default(),
            &Default::default(),
            Utc::now(),
        )
    };
    let source = pack();
    assert!(allowed(&source));
    let mut mislabeled = source.clone();
    mislabeled.info.is_private = false;
    assert!(!allowed(&mislabeled));
    for domain in ["passthepopcorn.me", "unknown.example", "landof.tv.example"] {
        let mut changed = source.clone();
        changed.info.tracker_domain = Some(domain.to_owned());
        changed.trackers[0].url = format!("https://{domain}/announce");
        assert!(!allowed(&changed));
    }
    let mut changed = source.clone();
    changed.trackers[0].msg = "unregistered torrent".into();
    assert!(!allowed(&changed));
    changed.trackers.clear();
    assert!(!allowed(&changed));
    let mut changed = source;
    changed.info.files[0].verified_bytes = 1;
    assert!(!allowed(&changed));
}

#[test]
fn recovery_requires_enforced_rules_for_the_destination_category() {
    use crate::share_limits::recovery_tracker_allowed;
    let mut cfg = GuardianConfig::default();
    cfg.tracker_rules.push(TrackerGuardianRule {
        tracker_domain: "private.test".into(),
        min_seed_hours: 0.0,
        min_ratio: 1.5,
        max_seed_days: None,
        bonus_point_keep: true,
        delete_policy: None,
        categories: vec!["tv-sonarr".into()],
    });
    let rules = Default::default();
    let permits = |host, category| recovery_tracker_allowed(host, category, &cfg, &rules);
    assert!(permits("tracker.landof.tv", "tv-sonarr"));
    assert!(!permits("landof.tv.example", "tv-sonarr"));
    assert!(permits("announce.private.test", "tv-sonarr"));
    assert!(!permits("announce.private.test", "radarr"));
    let mut source = pack();
    partial(&mut source, 98);
    source.info.tracker_domain = Some("private.test".into());
    source.trackers[0].url = "https://private.test/announce".into();
    assert!(!healthy_source(&source, &cfg, &rules, Utc::now()));
    source.info.ratio = 1.5;
    source.info.uploaded_bytes = source.info.downloaded_bytes * 3 / 2;
    assert!(healthy_source(&source, &cfg, &rules, Utc::now()));
    cfg.enforce_hnr = false;
    assert!(!recovery_tracker_allowed(
        "broadcasthe.net",
        "tv-sonarr",
        &cfg,
        &rules
    ));
}

struct Client(RwLock<TransferDetailView>, AtomicBool);

#[async_trait::async_trait]
impl TransferBackend for Client {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Qbittorrent
    }
    fn name(&self) -> &str {
        "qbit"
    }
    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        // The fleet listing has one synthetic content_path and summary
        // flags. Only inspection has the actual pack manifest and routes.
        let mut row = self.0.read().unwrap().info.clone();
        row.files = vec![TransferFile {
            path: row.content_path.clone().unwrap(),
            size_bytes: row.total_bytes,
            ..Default::default()
        }];
        row.has_tracker_error = Some(false);
        row.has_tracker_warning = Some(false);
        row.has_other_announce_error = Some(false);
        // Older listings supply piece counts only via the details endpoint.
        row.pieces_have = None;
        Ok(vec![
            row;
            if self.1.load(Ordering::Relaxed) { 2 } else { 1 }
        ])
    }
    async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
        Ok(Some(self.0.read().unwrap().info.clone()))
    }
    async fn inspect_transfer(&self, _: &str) -> Result<TransferDetailView> {
        Ok(self.0.read().unwrap().clone())
    }
    async fn add_transfer(&self, _: monarr_core::AddTransferRequest) -> Result<TransferInfo> {
        panic!("detector must not add a transfer")
    }
    async fn control_transfer(
        &self,
        _: &str,
        _: monarr_core::TransferAction,
        _: DeletePolicy,
    ) -> Result<()> {
        panic!("detector must not change a transfer")
    }
    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn observes_owned_btn_pack_without_cleanup_or_release() -> Result<()> {
    let db = Database::open_in_memory()?;
    db.with_conn(|conn| {
        conn.execute_batch(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
        VALUES ('tv','tv','Example','/tv','now','now')",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await?;
    let mut source = pack();
    let t = &mut source.info;
    let binding = TransferBinding {
        id: "11111111-2222-3333-4444-555555555555".into(),
        info_hash: t.info_hash.clone(),
        catalog_item_id: "tv".into(),
        node_ids: (0..9).map(|i| format!("episode-{i}")).collect(),
        indexer_id: Some("btn-rpc".into()),
        release_title: t.name.clone(),
        grab_score: Some(5000),
        grab_cf_score: 5000,
        grab_explanation: serde_json::json!({}),
        state: TransferBindingState::Snatched,
        hnr_protected: true,
        blocklisted: false,
        blocklist_reason: None,
        created_at: t.added_at,
        updated_at: t.added_at,
    };
    let attempt = db
        .reserve_torrent(t.backend, &t.instance_id, t.category.clone(), &binding)
        .await?;
    t.tags.push(attempt.marker());
    db.accept_torrent(&attempt.job_id, t).await?;
    db.upsert_transfer(t).await?;
    let router = TransferRouter::new(Default::default());
    let backend = Arc::new(Client(RwLock::new(source), AtomicBool::new(false)));
    router.register_backend(backend.clone()).await;
    let events = EventBus::default();
    let mut rx = events.subscribe();
    let make_runner = || {
        let guardian = GuardianEngine::new(
            GuardianConfig {
                auto_replace_unregistered: true,
                tracker_rules: vec![TrackerGuardianRule {
                    tracker_domain: "broadcasthe.net".into(),
                    min_seed_hours: 120.0,
                    min_ratio: 999.0,
                    max_seed_days: None,
                    bonus_point_keep: true,
                    delete_policy: None,
                    categories: vec![],
                }],
                ..Default::default()
            },
            vec![],
            db.clone(),
            router.clone(),
            events.clone(),
        );
        CleanuperrRunner::new(
            guardian,
            db.clone(),
            router.clone(),
            events.clone(),
            CleanuperrConfig::default(),
            MutationPolicy::default(),
        )
    };
    // Move the persisted sample to the prior scheduler interval, including
    // across runner reconstruction. A repeated call alone earns no strikes.
    let advance = || async {
        let mut saved = db.get_kv(SAMPLE_KEY).await?.unwrap();
        saved["observed_at"] = serde_json::json!(Utc::now() - ChronoDuration::minutes(15));
        db.set_kv(SAMPLE_KEY, &saved).await
    };
    assert!(make_runner().recovery_candidates().await?.is_empty());
    let runner = make_runner();
    assert!(runner.recovery_candidates().await?.is_empty());
    advance().await?;
    assert!(runner.recovery_candidates().await?.is_empty());
    advance().await?;
    let results = runner.recovery_candidates().await?;
    assert_eq!(results.len(), 1);
    let expected = &results[0];
    assert_eq!(expected.files.len(), 9);
    runner
        .guardian
        .set_active_reader_check(Some(Arc::new(|_| true)));
    assert!(!runner.recheck_recovery_source(expected).await?);
    advance().await?;
    assert!(runner.recovery_candidates().await?.is_empty());
    runner.guardian.set_active_reader_check(None);
    // The same unchanged job is still eligible once playback ends.
    let saved = db.get_kv(SAMPLE_KEY).await?;
    assert!(runner.recheck_recovery_source(expected).await?);
    assert_eq!(saved, db.get_kv(SAMPLE_KEY).await?);
    backend.1.store(true, Ordering::Relaxed);
    assert!(!runner.recheck_recovery_source(expected).await?);
    backend.1.store(false, Ordering::Relaxed);
    for state in ["pausedDL", "queuedDL", "downloading"] {
        backend.0.write().unwrap().info.client_state = Some(state.into());
        assert!(!runner.recheck_recovery_source(expected).await?);
    }
    backend.0.write().unwrap().info = expected.clone();
    backend.0.write().unwrap().info.tags.push("keep".into());
    assert!(!runner.recheck_recovery_source(expected).await?);
    backend.0.write().unwrap().info = expected.clone();
    backend.0.write().unwrap().info.last_activity_at =
        Some(Utc::now() - ChronoDuration::minutes(59));
    assert!(!runner.recheck_recovery_source(expected).await?);
    backend.0.write().unwrap().info = expected.clone();
    backend.0.write().unwrap().info.tags.clear();
    assert!(!runner.recheck_recovery_source(expected).await?);
    backend.0.write().unwrap().info = expected.clone();
    runner.update_policy_config(CleanuperrPolicyConfig {
        stalled_ignore_private_trackers: true,
        ..Default::default()
    });
    assert!(!runner.recheck_recovery_source(expected).await?);
    runner.update_policy_config(Default::default());
    backend.0.write().unwrap().info.downloaded_bytes = 1;
    assert!(!runner.recheck_recovery_source(expected).await?);
    advance().await?;
    assert!(runner.recovery_candidates().await?.is_empty());
    backend.0.write().unwrap().info = expected.clone();
    advance().await?;
    assert!(runner.recovery_candidates().await?.is_empty());
    assert!(!runner.recheck_recovery_source(expected).await?);
    // An exempt partial pack must itself be stationary. The first two
    // samples must not carry over to a new piece, even with stale activity.
    partial(&mut backend.0.write().unwrap(), 98);
    for _ in 0..2 {
        advance().await?;
        assert!(runner.recovery_candidates().await?.is_empty());
    }
    partial(&mut backend.0.write().unwrap(), 99);
    for _ in 0..2 {
        advance().await?;
        assert!(runner.recovery_candidates().await?.is_empty());
    }
    advance().await?;
    let results = runner.recovery_candidates().await?;
    assert_eq!(results.len(), 1);
    let stationary = &results[0];
    assert!(stationary.progress > 0.0 && stationary.progress < 0.10);
    assert!(runner.recheck_recovery_source(stationary).await?);
    backend.0.write().unwrap().info.last_activity_at =
        Some(stationary.added_at + ChronoDuration::seconds(1));
    assert!(!runner.recheck_recovery_source(stationary).await?);
    backend.0.write().unwrap().info.last_activity_at = stationary.last_activity_at;
    backend.0.write().unwrap().pieces_have = Some(100);
    assert!(!runner.recheck_recovery_source(stationary).await?);
    partial(&mut backend.0.write().unwrap(), 100);
    assert!(!runner.recheck_recovery_source(stationary).await?);

    assert!(runner
        .store
        .load_cleanuperr_strikes()
        .await?
        .entries
        .is_empty());
    assert!(db.list_all_blocklist_entries().await?.is_empty());
    assert_eq!(
        db.find_transfer_bindings_by_hash(&binding.info_hash)
            .await?[0]
            .state,
        TransferBindingState::Snatched
    );
    assert!(rx.try_recv().is_err());
    Ok(())
}
