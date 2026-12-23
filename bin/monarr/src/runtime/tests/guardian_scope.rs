use super::{healthy_seed_detail, test_monarr_config, TempDirGuard};
use crate::runtime::*;
use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use monarr_core::{
    AddTransferRequest, CatalogItem, DeletePolicy, MediaKind, MonarrError, Result, TransferAction,
    TransferBackend, TransferBackendKind, TransferFile, TransferInfo, TransferState,
};
use monarr_db::rusqlite::params;
use monarr_guardian::GuardianAuditReport;
use monarr_kernel::ControlPlane;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

struct MockGuardianBackend {
    transfers: Vec<TransferInfo>,
    control_calls: AtomicUsize,
}

impl MockGuardianBackend {
    fn new(transfers: Vec<TransferInfo>) -> Self {
        Self {
            transfers,
            control_calls: AtomicUsize::new(0),
        }
    }

    fn control_calls(&self) -> usize {
        self.control_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl TransferBackend for MockGuardianBackend {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Qbittorrent
    }

    fn name(&self) -> &str {
        "mock-qbit"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(self.transfers.clone())
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        Ok(self
            .transfers
            .iter()
            .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
            .cloned())
    }

    async fn inspect_transfer(&self, hash: &str) -> Result<monarr_core::TransferDetailView> {
        healthy_seed_detail(self, hash).await
    }

    async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
        Err(MonarrError::Internal("unused in mock".into()))
    }

    async fn control_transfer(
        &self,
        _info_hash: &str,
        _action: TransferAction,
        _delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.control_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

fn make_transfer(
    hash: &str,
    name: &str,
    seed_hours: u64,
    ratio: f64,
    missing_files: usize,
    dir: &std::path::Path,
) -> TransferInfo {
    let files = (0..missing_files)
        .map(|idx| TransferFile {
            index: idx,
            path: dir.join(format!("missing-{hash}-{idx}.mkv")),
            size_bytes: 1_000,
            verified_bytes: 1_000,
            progress: 1.0,
            ..Default::default()
        })
        .collect();
    TransferInfo {
        id: hash.to_string(),
        info_hash: hash.to_string(),
        name: name.to_string(),
        backend: TransferBackendKind::Qbittorrent,
        instance_id: "mock-qbit".into(),
        state: TransferState::Seeding,
        is_private: true,
        tracker_domain: Some("passthepopcorn.me".into()),
        tracker_status: None,
        category: Some("movies".into()),
        tags: vec![],
        save_path: dir.to_path_buf(),
        total_bytes: 1_000_000,
        downloaded_bytes: 1_000_000,
        uploaded_bytes: (1_000_000.0 * ratio) as u64,
        download_rate_bps: 0,
        upload_rate_bps: 0,
        progress: 1.0,
        ratio,
        seed_time_secs: seed_hours * 3600,
        added_at: Utc::now() - ChronoDuration::hours(seed_hours as i64),
        completed_at: Some(Utc::now()),
        files,
        last_activity_at: None,
        ratio_limit: None,
        seeding_time_limit_mins: None,
        inactive_seeding_time_limit_mins: None,
        client_state: None,
        ..TransferInfo::default()
    }
}

async fn insert_catalog_and_binding(
    rt: &MonarrRuntime,
    dir: &std::path::Path,
    item_id: &str,
    kind: MediaKind,
    binding_id: &str,
    info_hash: &str,
) {
    let now = Utc::now();
    let initial_kind = if kind.is_restricted() {
        MediaKind::Movie
    } else {
        kind
    };
    rt.db
        .upsert_catalog_item(&CatalogItem {
            id: item_id.to_string(),
            kind: initial_kind,
            title: format!("Title {item_id}"),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: dir.join(item_id),
            status: "available".to_string(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    let ih = info_hash.to_string();
    let iid = item_id.to_string();
    let bid = binding_id.to_string();
    let now_s = now.to_rfc3339();
    let restricted_kind = kind.is_restricted().then(|| kind.as_str().to_string());
    rt.db
        .with_conn(move |conn| {
            if let Some(kind_str) = restricted_kind {
                // Simulate preexisting restricted catalog data without weakening public upsert policy.
                conn.execute(
                    "UPDATE catalog_items SET kind = ?1 WHERE id = ?2",
                    params![kind_str, iid],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            conn.execute(
                "INSERT INTO transfer_bindings (
                    id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                    release_title, grab_score, grab_cf_score, grab_explanation_json, state,
                    hnr_protected, blocklisted, blocklist_reason, created_at, updated_at, attempt_id
                 ) VALUES (?1, ?2, ?3, '[]', 'idx', 'rel', 0, 0, '{}', 'imported', 0, 0, NULL, ?4, ?4, '')",
                params![bid, ih, iid, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn guardian_audit_filters_restricted_entries_and_recomputes_counts_hidden_vs_absent() {
    let tmp_hidden = TempDirGuard::new("monarr-guardian-scope-hidden");
    let mut cfg_hidden = test_monarr_config(&tmp_hidden.0);
    cfg_hidden.modules.guardian = true;
    cfg_hidden.modules.bt_external = true;
    cfg_hidden.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    let rt_hidden = MonarrRuntime::build(cfg_hidden).await.unwrap();

    let tmp_absent = TempDirGuard::new("monarr-guardian-scope-absent");
    let mut cfg_absent = test_monarr_config(&tmp_absent.0);
    cfg_absent.modules.guardian = true;
    cfg_absent.modules.bt_external = true;
    cfg_absent.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    let rt_absent = MonarrRuntime::build(cfg_absent).await.unwrap();

    let vis_eligible = "1111111111111111111111111111111111111111";
    let vis_hnr = "2222222222222222222222222222222222222222";
    let hid_adult_hnr = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let hid_adult_eligible = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let visible_transfers_hidden_rt = vec![
        make_transfer(
            vis_eligible,
            "Visible.Movie.2024",
            96,
            1.5,
            1,
            &tmp_hidden.0,
        ),
        make_transfer(vis_hnr, "Visible.HnR.2024", 12, 0.2, 0, &tmp_hidden.0),
    ];
    let mut all_transfers_hidden_rt = visible_transfers_hidden_rt.clone();
    all_transfers_hidden_rt.push(make_transfer(
        hid_adult_hnr,
        "Restricted.HnR.2024",
        12,
        0.1,
        2,
        &tmp_hidden.0,
    ));
    all_transfers_hidden_rt.push(make_transfer(
        hid_adult_eligible,
        "Restricted.Eligible.2024",
        96,
        2.0,
        3,
        &tmp_hidden.0,
    ));

    let mock_hidden = Arc::new(MockGuardianBackend::new(all_transfers_hidden_rt));
    rt_hidden
        .transfers
        .register_backend(mock_hidden.clone())
        .await;
    rt_absent
        .transfers
        .register_backend(Arc::new(MockGuardianBackend::new(vec![
            make_transfer(
                vis_eligible,
                "Visible.Movie.2024",
                96,
                1.5,
                1,
                &tmp_absent.0,
            ),
            make_transfer(vis_hnr, "Visible.HnR.2024", 12, 0.2, 0, &tmp_absent.0),
        ])))
        .await;

    insert_catalog_and_binding(
        &rt_hidden,
        &tmp_hidden.0,
        "item-vis",
        MediaKind::Movie,
        "bind-vis",
        vis_eligible,
    )
    .await;
    insert_catalog_and_binding(
        &rt_hidden,
        &tmp_hidden.0,
        "item-adult-1",
        MediaKind::Adult,
        "bind-adult-1",
        &hid_adult_hnr.to_ascii_uppercase(),
    )
    .await;
    insert_catalog_and_binding(
        &rt_hidden,
        &tmp_hidden.0,
        "item-adult-2",
        MediaKind::Adult,
        "bind-adult-2",
        hid_adult_eligible,
    )
    .await;
    insert_catalog_and_binding(
        &rt_absent,
        &tmp_absent.0,
        "item-vis",
        MediaKind::Movie,
        "bind-vis",
        vis_eligible,
    )
    .await;

    let rep_hidden_fresh: GuardianAuditReport =
        serde_json::from_value(ControlPlane::guardian_audit(&*rt_hidden).await.unwrap()).unwrap();
    let rep_absent_fresh: GuardianAuditReport =
        serde_json::from_value(ControlPlane::guardian_audit(&*rt_absent).await.unwrap()).unwrap();

    // Cached path (`last_report()`) must also be filtered and recomputed.
    let rep_hidden_cached: GuardianAuditReport =
        serde_json::from_value(ControlPlane::guardian_audit(&*rt_hidden).await.unwrap()).unwrap();

    for rep in [&rep_hidden_fresh, &rep_hidden_cached] {
        assert_eq!(rep.total_transfers, 2);
        assert_eq!(rep.entries.len(), 2);
        assert_eq!(
            rep.eligible_prune_count,
            rep_absent_fresh.eligible_prune_count
        );
        assert_eq!(
            rep.protected_hnr_count,
            rep_absent_fresh.protected_hnr_count
        );
        assert_eq!(rep.missing_file_count, rep_absent_fresh.missing_file_count);
        assert_eq!(rep.protected_tag_count, 0);
        assert_eq!(rep.protected_hardlink_count, 0);
        assert_eq!(rep.protected_bonus_count, 0);
        assert_eq!(rep.pending_reannounce_count, 0);
        assert_eq!(rep.unregistered_count, 0);
        assert_eq!(rep.active_downloading_count, 0);
        let hashes: Vec<&str> = rep.entries.iter().map(|e| e.info_hash.as_str()).collect();
        let absent_hashes: Vec<&str> = rep_absent_fresh
            .entries
            .iter()
            .map(|e| e.info_hash.as_str())
            .collect();
        assert_eq!(hashes, vec![vis_eligible, vis_hnr]);
        assert_eq!(hashes, absent_hashes);
        assert!(rep
            .entries
            .iter()
            .all(|e| e.info_hash != hid_adult_hnr && e.info_hash != hid_adult_eligible));
    }

    // Operational Guardian engine also filters restricted entries and matches absent-only visible counts.
    let engine_rep = rt_hidden.guardian.last_report().await.unwrap();
    let absent_engine_rep = rt_absent.guardian.last_report().await.unwrap();
    assert_eq!(engine_rep.total_transfers, 2);
    assert_eq!(
        engine_rep.total_transfers,
        absent_engine_rep.total_transfers
    );
    assert_eq!(engine_rep.entries.len(), 2);
    assert_eq!(engine_rep.protected_hnr_count, 1);
    assert_eq!(
        engine_rep.protected_hnr_count,
        absent_engine_rep.protected_hnr_count
    );
    assert_eq!(engine_rep.eligible_prune_count, 1);
    assert_eq!(
        engine_rep.eligible_prune_count,
        absent_engine_rep.eligible_prune_count
    );
    assert_eq!(
        engine_rep.missing_file_count,
        absent_engine_rep.missing_file_count
    );
    let engine_hashes: Vec<&str> = engine_rep
        .entries
        .iter()
        .map(|e| e.info_hash.as_str())
        .collect();
    let absent_engine_hashes: Vec<&str> = absent_engine_rep
        .entries
        .iter()
        .map(|e| e.info_hash.as_str())
        .collect();
    assert_eq!(engine_hashes, vec![vis_eligible, vis_hnr]);
    assert_eq!(engine_hashes, absent_engine_hashes);
    assert!(engine_rep
        .entries
        .iter()
        .all(|e| e.info_hash != hid_adult_hnr && e.info_hash != hid_adult_eligible));

    let prune_preview = rt_hidden.guardian.prune(Some(true), None).await.unwrap();
    let absent_prune_preview = rt_absent.guardian.prune(Some(true), None).await.unwrap();
    assert!(prune_preview.dry_run);
    assert_eq!(prune_preview.evaluated, 2);
    assert_eq!(prune_preview.evaluated, absent_prune_preview.evaluated);
    assert_eq!(prune_preview.pruned, vec![vis_eligible.to_string()]);
    assert_eq!(prune_preview.pruned, absent_prune_preview.pruned);
    assert_eq!(prune_preview.skipped.len(), 1);
    assert!(prune_preview.skipped[0].starts_with(&format!("{vis_hnr}: ")));
    assert_eq!(prune_preview.skipped, absent_prune_preview.skipped);
    assert_eq!(prune_preview.items.len(), 1);
    assert_eq!(prune_preview.items[0].info_hash, vis_eligible);
    assert_eq!(prune_preview.items[0].action, "would_prune");
    assert_eq!(prune_preview.items.len(), absent_prune_preview.items.len());
    assert_eq!(
        prune_preview
            .items
            .iter()
            .map(|item| item.info_hash.as_str())
            .collect::<Vec<_>>(),
        absent_prune_preview
            .items
            .iter()
            .map(|item| item.info_hash.as_str())
            .collect::<Vec<_>>()
    );
    assert!(prune_preview
        .pruned
        .iter()
        .all(|h| h != hid_adult_hnr && h != hid_adult_eligible));
    assert!(prune_preview
        .items
        .iter()
        .all(|item| item.info_hash != hid_adult_hnr && item.info_hash != hid_adult_eligible));
    assert!(prune_preview
        .skipped
        .iter()
        .all(|h| h != hid_adult_hnr && h != hid_adult_eligible));

    // Backing client still retains all 4 seeded transfers with zero mutations.
    let backing_transfers = mock_hidden.list_transfers().await.unwrap();
    assert_eq!(backing_transfers.len(), 4);
    assert!(backing_transfers
        .iter()
        .any(|t| t.info_hash == vis_eligible));
    assert!(backing_transfers.iter().any(|t| t.info_hash == vis_hnr));
    assert!(backing_transfers
        .iter()
        .any(|t| t.info_hash == hid_adult_hnr));
    assert!(backing_transfers
        .iter()
        .any(|t| t.info_hash == hid_adult_eligible));
    assert_eq!(mock_hidden.control_calls(), 0);

    rt_hidden.shutdown(Duration::from_secs(3)).await;
    rt_absent.shutdown(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn guardian_history_excludes_restricted_hashes_and_fails_closed_on_binding_lookup_error() {
    let tmp = TempDirGuard::new("monarr-guardian-history-scope");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.modules.guardian = true;
    cfg.modules.bt_external = true;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    let rt = MonarrRuntime::build(cfg).await.unwrap();

    let vis_hash = "3333333333333333333333333333333333333333";
    let hid_hash = "cccccccccccccccccccccccccccccccccccccccc";

    insert_catalog_and_binding(
        &rt,
        &tmp.0,
        "item-vis",
        MediaKind::Movie,
        "bind-vis",
        vis_hash,
    )
    .await;
    insert_catalog_and_binding(
        &rt,
        &tmp.0,
        "item-adult",
        MediaKind::Adult,
        "bind-adult",
        hid_hash,
    )
    .await;

    rt.db
        .record_guardian_audit_batch(
            vec![
                (
                    vis_hash.to_string(),
                    "EligibleForPrune".to_string(),
                    "would_prune".to_string(),
                    true,
                    "visible".to_string(),
                ),
                (
                    hid_hash.to_string(),
                    "ProtectedHnR".to_string(),
                    "keep".to_string(),
                    true,
                    "restricted".to_string(),
                ),
            ],
            30,
        )
        .await
        .unwrap();

    let hist = ControlPlane::guardian_history(&*rt, 50).await.unwrap();
    let entries = hist["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["info_hash"], vis_hash);

    // Populate engine cache before breaking binding lookup to verify fail-closed on cached path too.
    rt.transfers
        .register_backend(Arc::new(MockGuardianBackend::new(vec![make_transfer(
            vis_hash,
            "Visible.2024",
            96,
            1.5,
            0,
            &tmp.0,
        )])))
        .await;
    let _ = ControlPlane::guardian_audit(&*rt).await.unwrap();

    rt.db
        .with_conn(|conn| {
            conn.execute("DROP TABLE transfer_bindings", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

    assert!(ControlPlane::guardian_audit(&*rt).await.is_err());
    assert!(ControlPlane::guardian_history(&*rt, 50).await.is_err());

    rt.shutdown(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn guardian_engine_filters_restricted_eligible_when_only_visible_is_hnr_protected() {
    let tmp = TempDirGuard::new("monarr-guardian-scope-hnr-only");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.modules.guardian = true;
    cfg.modules.bt_external = true;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    let rt = MonarrRuntime::build(cfg).await.unwrap();

    let vis_hnr = "4444444444444444444444444444444444444444";
    let hid_adult_eligible = "dddddddddddddddddddddddddddddddddddddddd";

    let mock_backend = Arc::new(MockGuardianBackend::new(vec![
        make_transfer(vis_hnr, "Visible.HnR.2024", 12, 0.2, 0, &tmp.0),
        make_transfer(
            hid_adult_eligible,
            "Restricted.Eligible.2024",
            96,
            2.0,
            3,
            &tmp.0,
        ),
    ]));
    rt.transfers.register_backend(mock_backend.clone()).await;

    insert_catalog_and_binding(
        &rt,
        &tmp.0,
        "item-vis-hnr",
        MediaKind::Movie,
        "bind-vis-hnr",
        vis_hnr,
    )
    .await;
    insert_catalog_and_binding(
        &rt,
        &tmp.0,
        "item-adult-eligible",
        MediaKind::Adult,
        "bind-adult-eligible",
        hid_adult_eligible,
    )
    .await;

    let cp_rep: GuardianAuditReport =
        serde_json::from_value(ControlPlane::guardian_audit(&*rt).await.unwrap()).unwrap();
    assert_eq!(cp_rep.total_transfers, 1);
    assert_eq!(cp_rep.protected_hnr_count, 1);
    assert_eq!(cp_rep.eligible_prune_count, 0);

    let engine_rep = rt.guardian.last_report().await.unwrap();
    assert_eq!(engine_rep.total_transfers, 1);
    assert_eq!(engine_rep.entries.len(), 1);
    assert_eq!(engine_rep.entries[0].info_hash, vis_hnr);
    assert_eq!(engine_rep.protected_hnr_count, 1);
    assert_eq!(engine_rep.eligible_prune_count, 0);

    let prune_preview = rt.guardian.prune(Some(true), None).await.unwrap();
    assert!(prune_preview.dry_run);
    assert_eq!(prune_preview.evaluated, 1);
    assert!(prune_preview.pruned.is_empty());
    assert!(prune_preview
        .items
        .iter()
        .all(|item| item.info_hash != hid_adult_eligible));
    assert!(prune_preview
        .skipped
        .iter()
        .all(|h| h != hid_adult_eligible));

    assert_eq!(mock_backend.list_transfers().await.unwrap().len(), 2);
    assert_eq!(mock_backend.control_calls(), 0);

    rt.shutdown(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn new_adult_catalog_item_upsert_is_denied_by_policy() {
    let tmp = TempDirGuard::new("monarr-guardian-adult-upsert-denied");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.modules.guardian = true;
    cfg.modules.bt_external = true;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    let rt = MonarrRuntime::build(cfg).await.unwrap();

    let now = Utc::now();
    let err = rt
        .db
        .upsert_catalog_item(&CatalogItem {
            id: "item-adult-denied".to_string(),
            kind: MediaKind::Adult,
            title: "Restricted Item".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.join("item-adult-denied"),
            status: "available".to_string(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(&err, MonarrError::Policy(msg) if msg.contains("catalog scope unavailable")),
        "unexpected error: {err:?}"
    );

    rt.shutdown(Duration::from_secs(3)).await;
}
