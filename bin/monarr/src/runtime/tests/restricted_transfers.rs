use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

struct TempDirGuard(std::path::PathBuf);
impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).expect("create temp dir");
        Self(p)
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct MockRestrictedTransferBackend {
    transfers: Vec<TransferInfo>,
    get_calls: Arc<AtomicUsize>,
    inspect_calls: Arc<AtomicUsize>,
    mutate_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl TransferBackend for MockRestrictedTransferBackend {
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
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .transfers
            .iter()
            .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
            .cloned())
    }

    async fn inspect_transfer(&self, info_hash: &str) -> Result<monarr_core::TransferDetailView> {
        self.inspect_calls.fetch_add(1, Ordering::SeqCst);
        let info = self
            .transfers
            .iter()
            .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
            .cloned()
            .ok_or_else(|| MonarrError::NotFound(format!("transfer '{info_hash}' not found")))?;
        Ok(monarr_core::TransferDetailView {
            info,
            ..Default::default()
        })
    }

    async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
        unreachable!("test does not submit transfers")
    }

    async fn control_transfer(
        &self,
        _info_hash: &str,
        _action: TransferAction,
        _delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.mutate_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn remove_observed_transfer(
        &self,
        _observed: &TransferInfo,
        _delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.mutate_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn reannounce_transfer(&self, _info_hash: &str) -> Result<()> {
        self.mutate_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn tune_transfer(&self, _info_hash: &str, _patch: &TransferTuningPatch) -> Result<()> {
        self.mutate_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn set_location(&self, _info_hash: &str, _new_path: &std::path::Path) -> Result<()> {
        self.mutate_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn set_file_priority(
        &self,
        _info_hash: &str,
        _file_ids: &[usize],
        _priority: TransferFilePriority,
    ) -> Result<()> {
        self.mutate_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn edit_trackers(
        &self,
        _info_hash: &str,
        _add: &[String],
        _remove: &[String],
        _replace: Option<(&str, &str)>,
    ) -> Result<()> {
        self.mutate_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

fn make_transfer_info(hash: &str, name: &str) -> TransferInfo {
    TransferInfo {
        id: hash.to_string(),
        info_hash: hash.to_string(),
        name: name.to_string(),
        backend: TransferBackendKind::Qbittorrent,
        instance_id: "mock-qbit".to_string(),
        state: monarr_core::TransferState::Seeding,
        is_private: true,
        save_path: std::path::PathBuf::from("/downloads"),
        total_bytes: 1024,
        downloaded_bytes: 1024,
        progress: 1.0,
        ..Default::default()
    }
}

async fn seed_catalog_row(
    db: &Database,
    id: &str,
    kind: &str,
    title: &str,
    root: &std::path::Path,
) {
    let id = id.to_string();
    let kind = kind.to_string();
    let title = title.to_string();
    let root_s = root.to_string_lossy().into_owned();
    let now = chrono::Utc::now().to_rfc3339();
    db.with_conn(move |conn| {
        conn.execute(
            "INSERT INTO catalog_items (
                id, kind, title, year, external_id, monitored, quality_profile,
                root_path, status, metadata_json, created_at, updated_at
             ) VALUES (?1, ?2, ?3, 2025, NULL, 1, 'default', ?4, 'available', '{}', ?5, ?5)",
            monarr_db::rusqlite::params![id, kind, title, root_s, now],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .expect("seed catalog_items row");
}

#[tokio::test]
async fn the_wall_recognizes_unlinked_transfers_by_name_but_never_a_hidden_one() {
    let tmp = TempDirGuard::new("monarr-named-transfers");
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.0.clone();
    cfg.general.db_path = Some(tmp.0.join("monarr.db"));
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    for module in [
        ModuleId::BtExternal,
        ModuleId::MediaTv,
        ModuleId::MediaMovies,
    ] {
        cfg.modules.set_enabled(module, true);
    }
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    seed_catalog_row(&rt.db, "adult-1", "adult", "Hidden Harbor", &tmp.0).await;
    seed_catalog_row(&rt.db, "movie-1", "movie", "Glass Harbor", &tmp.0).await;
    seed_catalog_row(&rt.db, "tv-1", "tv", "Night Ferry", &tmp.0).await;
    let hash = |c: &str| c.repeat(40);
    let now = chrono::Utc::now();
    rt.db
        .upsert_transfer_binding(&monarr_core::TransferBinding {
            id: "tb-adult-1".to_string(),
            info_hash: hash("a"),
            catalog_item_id: "adult-1".to_string(),
            node_ids: Vec::new(),
            indexer_id: None,
            release_title: "Hidden.Harbor.2025".to_string(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: monarr_core::TransferBindingState::Imported,
            hnr_protected: true,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("seed restricted transfer binding");
    let unused = || Arc::new(AtomicUsize::new(0));
    rt.transfers
        .register_backend(Arc::new(MockRestrictedTransferBackend {
            transfers: vec![
                // Its name fits a visible film, yet it belongs to a hidden title.
                make_transfer_info(&hash("a"), "Glass.Harbor.2025.1080p.WEB-DL-GRP"),
                make_transfer_info(&hash("b"), "Hidden.Harbor.2025.1080p.WEB-DL-GRP"),
                make_transfer_info(&hash("c"), "Glass.Harbor.2025.720p.BluRay-GRP"),
                make_transfer_info(&hash("d"), "Night.Ferry.S01E02.720p.WEB-GRP"),
                make_transfer_info(&hash("e"), "Something.Else.2025.720p.WEB-GRP"),
            ],
            get_calls: unused(),
            inspect_calls: unused(),
            mutate_calls: unused(),
        }))
        .await;

    let wall = rt.transfer_library().await.unwrap();
    let named: std::collections::BTreeMap<_, _> = wall
        .links
        .iter()
        .map(|(hash, at)| (&hash[..1], wall.titles[*at].title.as_str()))
        .collect();
    assert_eq!(
        named,
        [("c", "Glass Harbor"), ("d", "Night Ferry")].into(),
        "neither a hidden title nor its transfer may show"
    );
    assert_eq!(wall.titles.len(), 2);
}

#[tokio::test]
async fn inspect_and_list_transfers_hide_restricted_bindings_indistinguishable_from_absent() {
    let tmp = TempDirGuard::new("monarr-restricted-transfers");
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.0.clone();
    cfg.general.db_path = Some(tmp.0.join("monarr.db"));
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.set_enabled(ModuleId::BtExternal, true);

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    let restricted_binding_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let restricted_file_binding_hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let visible_hash = "cccccccccccccccccccccccccccccccccccccccc";
    let absent_hash = "dddddddddddddddddddddddddddddddddddddddd";

    seed_catalog_row(&rt.db, "adult-1", "adult", "Restricted Adult", &tmp.0).await;
    seed_catalog_row(&rt.db, "xxx-2", "xxx", "Restricted XXX", &tmp.0).await;
    seed_catalog_row(&rt.db, "movie-1", "movie", "Visible Movie", &tmp.0).await;

    let now = chrono::Utc::now();
    rt.db
        .upsert_transfer_binding(&monarr_core::TransferBinding {
            id: "tb-adult-1".to_string(),
            info_hash: restricted_binding_hash.to_string(),
            catalog_item_id: "adult-1".to_string(),
            node_ids: Vec::new(),
            indexer_id: None,
            release_title: "Restricted.Release.2025".to_string(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: monarr_core::TransferBindingState::Imported,
            hnr_protected: true,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("seed restricted transfer binding");

    rt.db
        .upsert_transfer_file_bindings(&[monarr_core::TransferFileBinding {
            info_hash: restricted_file_binding_hash.to_string(),
            file_index: 0,
            relative_path: "file0.mkv".to_string(),
            size_bytes: 1024,
            catalog_item_id: "xxx-2".to_string(),
            catalog_node_id: None,
            media_file_id: None,
            dev: Some(1),
            ino: Some(9001),
            match_source: monarr_core::BindingMatchSource::GrabExact,
            confidence: 1.0,
            imported_at: None,
            updated_at: now,
        }])
        .await
        .expect("seed restricted file binding");

    rt.db
        .upsert_transfer_binding(&monarr_core::TransferBinding {
            id: "tb-movie-1".to_string(),
            info_hash: visible_hash.to_string(),
            catalog_item_id: "movie-1".to_string(),
            node_ids: Vec::new(),
            indexer_id: None,
            release_title: "Visible.Movie.2025".to_string(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: monarr_core::TransferBindingState::Imported,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("seed visible transfer binding");

    let get_calls = Arc::new(AtomicUsize::new(0));
    let inspect_calls = Arc::new(AtomicUsize::new(0));
    rt.transfers
        .register_backend(Arc::new(MockRestrictedTransferBackend {
            transfers: vec![
                make_transfer_info(restricted_binding_hash, "Restricted.Release.2025"),
                make_transfer_info(restricted_file_binding_hash, "Restricted.XXX.2025"),
                make_transfer_info(visible_hash, "Visible.Movie.2025"),
            ],
            get_calls: Arc::clone(&get_calls),
            inspect_calls: Arc::clone(&inspect_calls),
            mutate_calls: Arc::new(AtomicUsize::new(0)),
        }))
        .await;

    let absent_err = rt.inspect_transfer(absent_hash).await.unwrap_err();
    let absent_msg = match &absent_err {
        MonarrError::NotFound(m) => m.replace(absent_hash, "<HASH>"),
        other => panic!("expected NotFound for absent hash, got {other:?}"),
    };

    get_calls.store(0, Ordering::SeqCst);
    inspect_calls.store(0, Ordering::SeqCst);
    let restricted_err = rt
        .inspect_transfer(restricted_binding_hash)
        .await
        .unwrap_err();
    let restricted_msg = match &restricted_err {
        MonarrError::NotFound(m) => m.replace(restricted_binding_hash, "<HASH>"),
        other => panic!("expected NotFound for restricted transfer binding, got {other:?}"),
    };
    assert_eq!(restricted_msg, absent_msg);
    assert_eq!(get_calls.load(Ordering::SeqCst), 0);
    assert_eq!(inspect_calls.load(Ordering::SeqCst), 0);

    let upper_file_hash = restricted_file_binding_hash.to_ascii_uppercase();
    let file_restricted_err = rt.inspect_transfer(&upper_file_hash).await.unwrap_err();
    let file_restricted_msg = match &file_restricted_err {
        MonarrError::NotFound(m) => m.replace(&upper_file_hash, "<HASH>"),
        other => panic!("expected NotFound for restricted file binding, got {other:?}"),
    };
    assert_eq!(file_restricted_msg, absent_msg);
    assert_eq!(get_calls.load(Ordering::SeqCst), 0);
    assert_eq!(inspect_calls.load(Ordering::SeqCst), 0);

    let diag_absent = rt.diagnose_transfer(absent_hash).await.unwrap_err();
    let diag_restricted = rt
        .diagnose_transfer(restricted_binding_hash)
        .await
        .unwrap_err();
    match (&diag_absent, &diag_restricted) {
        (MonarrError::NotFound(a), MonarrError::NotFound(r)) => {
            assert_eq!(
                r.replace(restricted_binding_hash, "<HASH>"),
                a.replace(absent_hash, "<HASH>")
            );
        }
        other => panic!("expected NotFound from diagnose_transfer, got {other:?}"),
    }

    let visible = rt
        .inspect_transfer(visible_hash)
        .await
        .expect("visible sibling transfer should be inspectable");
    assert_eq!(visible["info"]["info_hash"], json!(visible_hash));

    let listed = rt
        .list_transfers()
        .await
        .expect("list_transfers should succeed");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].info_hash, visible_hash);

    rt.shutdown(std::time::Duration::from_secs(2)).await;
}

#[tokio::test]
async fn inspect_and_list_transfers_fail_closed_on_db_uncertainty() {
    let tmp = TempDirGuard::new("monarr-restricted-transfers-fail-closed");
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.0.clone();
    cfg.general.db_path = Some(tmp.0.join("monarr.db"));
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.set_enabled(ModuleId::BtExternal, true);

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    let visible_hash = "cccccccccccccccccccccccccccccccccccccccc";

    let get_calls = Arc::new(AtomicUsize::new(0));
    let inspect_calls = Arc::new(AtomicUsize::new(0));
    rt.transfers
        .register_backend(Arc::new(MockRestrictedTransferBackend {
            transfers: vec![make_transfer_info(visible_hash, "Visible.Movie.2025")],
            get_calls: Arc::clone(&get_calls),
            inspect_calls: Arc::clone(&inspect_calls),
            mutate_calls: Arc::new(AtomicUsize::new(0)),
        }))
        .await;

    rt.db
        .with_conn(|conn| {
            conn.execute_batch("DROP TABLE transfer_bindings;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .expect("drop transfer_bindings to simulate DB uncertainty");

    let inspect_err = rt.inspect_transfer(visible_hash).await.unwrap_err();
    assert!(
        matches!(inspect_err, MonarrError::Database(_)),
        "expected Database error on DB uncertainty, got {inspect_err:?}"
    );
    assert_eq!(get_calls.load(Ordering::SeqCst), 0);
    assert_eq!(inspect_calls.load(Ordering::SeqCst), 0);

    let list_err = rt.list_transfers().await.unwrap_err();
    assert!(
        matches!(list_err, MonarrError::Database(_)),
        "expected Database error on list_transfers DB uncertainty, got {list_err:?}"
    );

    rt.shutdown(std::time::Duration::from_secs(2)).await;
}

fn assert_not_found_indistinguishable(
    absent: MonarrError,
    restricted: MonarrError,
    absent_hash: &str,
    restricted_hash: &str,
) {
    match (absent, restricted) {
        (MonarrError::NotFound(a), MonarrError::NotFound(r)) => {
            assert_eq!(
                r.replace(restricted_hash, "<HASH>"),
                a.replace(absent_hash, "<HASH>")
            );
        }
        (a, r) => panic!("expected matching NotFound errors, got absent={a:?}, restricted={r:?}"),
    }
}

fn assert_policy_indistinguishable(absent: MonarrError, restricted: MonarrError) {
    match (absent, restricted) {
        (MonarrError::Policy(a), MonarrError::Policy(r)) => assert_eq!(r, a),
        (a, r) => panic!("expected matching Policy errors, got absent={a:?}, restricted={r:?}"),
    }
}

#[tokio::test]
async fn mutations_hide_restricted_bindings_indistinguishable_from_absent() {
    let tmp = TempDirGuard::new("monarr-restricted-mutations");
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.0.clone();
    cfg.general.db_path = Some(tmp.0.join("monarr.db"));
    cfg.general.lock_runtime_mutations = false;
    cfg.storage.download_roots = vec![tmp.0.clone()];
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.set_enabled(ModuleId::BtExternal, true);

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    let restricted_binding_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let restricted_file_binding_hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let visible_hash = "cccccccccccccccccccccccccccccccccccccccc";
    let absent_hash = "dddddddddddddddddddddddddddddddddddddddd";
    let unlinked_hash = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let attempt_restricted_hash = "1111111111111111111111111111111111111111";
    let attempt_visible_hash = "2222222222222222222222222222222222222222";

    seed_catalog_row(&rt.db, "adult-1", "adult", "Restricted Adult", &tmp.0).await;
    seed_catalog_row(&rt.db, "xxx-2", "xxx", "Restricted XXX", &tmp.0).await;
    seed_catalog_row(&rt.db, "movie-1", "movie", "Visible Movie", &tmp.0).await;
    seed_catalog_row(
        &rt.db,
        "adult-att-legacy",
        "movie",
        "Legacy Attempt Item",
        &tmp.0,
    )
    .await;

    let now = chrono::Utc::now();
    for (id, hash, item_id, title, hnr) in [
        (
            "tb-adult-1",
            restricted_binding_hash,
            "adult-1",
            "Restricted.Release.2025",
            true,
        ),
        (
            "tb-movie-1",
            visible_hash,
            "movie-1",
            "Visible.Movie.2025",
            false,
        ),
    ] {
        rt.db
            .upsert_transfer_binding(&monarr_core::TransferBinding {
                id: id.to_string(),
                info_hash: hash.to_string(),
                catalog_item_id: item_id.to_string(),
                node_ids: Vec::new(),
                indexer_id: None,
                release_title: title.to_string(),
                grab_score: None,
                grab_cf_score: 0,
                grab_explanation: json!({}),
                state: monarr_core::TransferBindingState::Imported,
                hnr_protected: hnr,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("seed transfer binding");
    }

    rt.db
        .upsert_transfer_file_bindings(&[monarr_core::TransferFileBinding {
            info_hash: restricted_file_binding_hash.to_string(),
            file_index: 0,
            relative_path: "file0.mkv".to_string(),
            size_bytes: 1024,
            catalog_item_id: "xxx-2".to_string(),
            catalog_node_id: None,
            media_file_id: None,
            dev: Some(1),
            ino: Some(9001),
            match_source: monarr_core::BindingMatchSource::GrabExact,
            confidence: 1.0,
            imported_at: None,
            updated_at: now,
        }])
        .await
        .expect("seed restricted file binding");

    let restricted_attempt = rt
        .db
        .reserve_manual_torrent(
            TransferBackendKind::Qbittorrent,
            "mock-qbit",
            None,
            attempt_restricted_hash,
        )
        .await
        .expect("reserve restricted attempt");
    let mut restricted_attempt_info =
        make_transfer_info(attempt_restricted_hash, "Restricted.Attempt.2025");
    restricted_attempt_info
        .tags
        .push(restricted_attempt.marker());
    rt.db
        .accept_torrent(&restricted_attempt.job_id, &restricted_attempt_info)
        .await
        .expect("accept restricted attempt");
    let restricted_attempt_ref = restricted_attempt.reference().expect("restricted ref");

    let visible_attempt = rt
        .db
        .reserve_manual_torrent(
            TransferBackendKind::Qbittorrent,
            "mock-qbit",
            None,
            attempt_visible_hash,
        )
        .await
        .expect("reserve visible attempt");
    let mut visible_attempt_info = make_transfer_info(attempt_visible_hash, "Visible.Attempt.2025");
    visible_attempt_info.tags.push(visible_attempt.marker());
    rt.db
        .accept_torrent(&visible_attempt.job_id, &visible_attempt_info)
        .await
        .expect("accept visible attempt");
    let visible_attempt_ref = visible_attempt.reference().expect("visible ref");

    for (id, hash, item_id, title, hnr) in [
        (
            "tb-adult-att",
            attempt_restricted_hash,
            "adult-att-legacy",
            "Restricted.Attempt.2025",
            true,
        ),
        (
            "tb-movie-att",
            attempt_visible_hash,
            "movie-1",
            "Visible.Attempt.2025",
            false,
        ),
    ] {
        rt.db
            .upsert_transfer_binding(&monarr_core::TransferBinding {
                id: id.to_string(),
                info_hash: hash.to_string(),
                catalog_item_id: item_id.to_string(),
                node_ids: Vec::new(),
                indexer_id: None,
                release_title: title.to_string(),
                grab_score: None,
                grab_cf_score: 0,
                grab_explanation: json!({}),
                state: monarr_core::TransferBindingState::Imported,
                hnr_protected: hnr,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("associate attempt transfer binding");
    }

    rt.db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'adult' WHERE id = 'adult-att-legacy'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .expect("restrict legacy attempt catalog item");

    let absent_attempt_ref = monarr_core::TransferAttemptRef {
        driver: TransferBackendKind::Qbittorrent,
        job_id: "manual-absent-job".to_string(),
        generation: 1,
        info_hash: absent_hash.to_string(),
        instance_id: "mock-qbit".to_string(),
    };

    let get_calls = Arc::new(AtomicUsize::new(0));
    let inspect_calls = Arc::new(AtomicUsize::new(0));
    let mutate_calls = Arc::new(AtomicUsize::new(0));
    rt.transfers
        .register_backend(Arc::new(MockRestrictedTransferBackend {
            transfers: vec![
                make_transfer_info(restricted_binding_hash, "Restricted.Release.2025"),
                make_transfer_info(restricted_file_binding_hash, "Restricted.XXX.2025"),
                make_transfer_info(visible_hash, "Visible.Movie.2025"),
                make_transfer_info(unlinked_hash, "Unlinked.Torrent.2025"),
                restricted_attempt_info,
                visible_attempt_info,
            ],
            get_calls: Arc::clone(&get_calls),
            inspect_calls: Arc::clone(&inspect_calls),
            mutate_calls: Arc::clone(&mutate_calls),
        }))
        .await;

    let upper_file_hash = restricted_file_binding_hash.to_ascii_uppercase();
    for (target_hash, label) in [
        (restricted_binding_hash, "binding"),
        (upper_file_hash.as_str(), "file_binding_upper"),
    ] {
        assert_not_found_indistinguishable(
            rt.control_transfer(
                absent_hash,
                TransferAction::Pause,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap_err(),
            rt.control_transfer(
                target_hash,
                TransferAction::Pause,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_policy_indistinguishable(
            rt.control_transfer(
                absent_hash,
                TransferAction::Remove,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap_err(),
            rt.control_transfer(
                target_hash,
                TransferAction::Remove,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap_err(),
        );
        assert_not_found_indistinguishable(
            rt.tune_transfer(absent_hash, json!({ "ratio_limit": 2.0 }))
                .await
                .unwrap_err(),
            rt.tune_transfer(target_hash, json!({ "ratio_limit": 2.0 }))
                .await
                .unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_not_found_indistinguishable(
            rt.bt_toggle_sequential(absent_hash).await.unwrap_err(),
            rt.bt_toggle_sequential(target_hash).await.unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_not_found_indistinguishable(
            rt.bt_toggle_first_last(absent_hash).await.unwrap_err(),
            rt.bt_toggle_first_last(target_hash).await.unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_not_found_indistinguishable(
            rt.bt_reannounce(absent_hash).await.unwrap_err(),
            rt.bt_reannounce(target_hash).await.unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_not_found_indistinguishable(
            rt.bt_set_share_limits(absent_hash, Some(2.0), None)
                .await
                .unwrap_err(),
            rt.bt_set_share_limits(target_hash, Some(2.0), None)
                .await
                .unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_not_found_indistinguishable(
            rt.bt_set_file_priority(absent_hash, vec![0], 6)
                .await
                .unwrap_err(),
            rt.bt_set_file_priority(target_hash, vec![0], 6)
                .await
                .unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_not_found_indistinguishable(
            rt.set_transfer_file_priority(absent_hash, vec![0], 6)
                .await
                .unwrap_err(),
            rt.set_transfer_file_priority(target_hash, vec![0], 6)
                .await
                .unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_not_found_indistinguishable(
            rt.edit_transfer_trackers(
                absent_hash,
                json!({ "add": ["https://tracker.example/announce"] }),
            )
            .await
            .unwrap_err(),
            rt.edit_transfer_trackers(
                target_hash,
                json!({ "add": ["https://tracker.example/announce"] }),
            )
            .await
            .unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_not_found_indistinguishable(
            rt.transfer_webseeds_mutate(
                absent_hash,
                json!({ "add": ["https://seed.example/file"] }),
            )
            .await
            .unwrap_err(),
            rt.transfer_webseeds_mutate(
                target_hash,
                json!({ "add": ["https://seed.example/file"] }),
            )
            .await
            .unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_not_found_indistinguishable(
            rt.bt_set_queue_priority(absent_hash, "topPrio")
                .await
                .unwrap_err(),
            rt.bt_set_queue_priority(target_hash, "topPrio")
                .await
                .unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_not_found_indistinguishable(
            rt.bt_rename_file(absent_hash, "old.mkv", "new.mkv")
                .await
                .unwrap_err(),
            rt.bt_rename_file(target_hash, "old.mkv", "new.mkv")
                .await
                .unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_not_found_indistinguishable(
            rt.bt_rename_folder(absent_hash, "old", "new")
                .await
                .unwrap_err(),
            rt.bt_rename_folder(target_hash, "old", "new")
                .await
                .unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_not_found_indistinguishable(
            rt.transfer_rename(absent_hash, "New Name")
                .await
                .unwrap_err(),
            rt.transfer_rename(target_hash, "New Name")
                .await
                .unwrap_err(),
            absent_hash,
            target_hash,
        );
        let root_str = tmp.0.to_str().expect("temp path utf8");
        assert_not_found_indistinguishable(
            rt.set_transfer_location(absent_hash, root_str)
                .await
                .unwrap_err(),
            rt.set_transfer_location(target_hash, root_str)
                .await
                .unwrap_err(),
            absent_hash,
            target_hash,
        );
        assert_eq!(get_calls.load(Ordering::SeqCst), 0, "{label}");
        assert_eq!(inspect_calls.load(Ordering::SeqCst), 0, "{label}");
        assert_eq!(mutate_calls.load(Ordering::SeqCst), 0, "{label}");
    }

    assert_policy_indistinguishable(
        rt.control_transfer_attempt(
            &absent_attempt_ref,
            TransferAction::Pause,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap_err(),
        rt.control_transfer_attempt(
            &restricted_attempt_ref,
            TransferAction::Pause,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap_err(),
    );
    assert_policy_indistinguishable(
        rt.control_transfer_attempt(
            &absent_attempt_ref,
            TransferAction::Remove,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap_err(),
        rt.control_transfer_attempt(
            &restricted_attempt_ref,
            TransferAction::Remove,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap_err(),
    );

    assert_policy_indistinguishable(
        rt.transfer_batch_control(json!({
            "hashes": [visible_hash, absent_hash],
            "action": monarr_core::QbitBatchTransferAction::Pause,
        }))
        .await
        .unwrap_err(),
        rt.transfer_batch_control(json!({
            "hashes": [visible_hash, restricted_binding_hash],
            "action": monarr_core::QbitBatchTransferAction::Pause,
        }))
        .await
        .unwrap_err(),
    );
    assert_not_found_indistinguishable(
        rt.transfer_batch_control(json!({
            "hashes": [visible_hash, absent_hash],
            "action": monarr_core::QbitBatchTransferAction::Remove {
                delete_policy: DeletePolicy::TorrentOnly,
            },
            "dry_run": false,
        }))
        .await
        .unwrap_err(),
        rt.transfer_batch_control(json!({
            "hashes": [visible_hash, restricted_binding_hash],
            "action": monarr_core::QbitBatchTransferAction::Remove {
                delete_policy: DeletePolicy::TorrentOnly,
            },
            "dry_run": false,
        }))
        .await
        .unwrap_err(),
        absent_hash,
        restricted_binding_hash,
    );
    assert_policy_indistinguishable(
        rt.transfer_set_comment(&[visible_hash.into(), absent_hash.into()], "note", None)
            .await
            .unwrap_err(),
        rt.transfer_set_comment(
            &[visible_hash.into(), restricted_binding_hash.into()],
            "note",
            None,
        )
        .await
        .unwrap_err(),
    );
    assert_policy_indistinguishable(
        rt.transfer_add_peers(
            &[visible_hash.into(), absent_hash.into()],
            &["127.0.0.1:6881".into()],
            None,
        )
        .await
        .unwrap_err(),
        rt.transfer_add_peers(
            &[visible_hash.into(), restricted_binding_hash.into()],
            &["127.0.0.1:6881".into()],
            None,
        )
        .await
        .unwrap_err(),
    );

    assert_eq!(get_calls.load(Ordering::SeqCst), 0);
    assert_eq!(inspect_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mutate_calls.load(Ordering::SeqCst), 0);

    rt.bt_toggle_sequential(visible_hash)
        .await
        .expect("visible transfer sequential toggle should succeed");
    rt.bt_toggle_first_last(visible_hash)
        .await
        .expect("visible transfer first/last toggle should succeed");
    rt.control_transfer(
        visible_hash,
        TransferAction::Pause,
        DeletePolicy::TorrentOnly,
    )
    .await
    .expect("visible transfer control should succeed");
    rt.control_transfer_attempt(
        &visible_attempt_ref,
        TransferAction::Pause,
        DeletePolicy::TorrentOnly,
    )
    .await
    .expect("visible transfer attempt control should succeed");
    rt.bt_toggle_sequential(unlinked_hash)
        .await
        .expect("unlinked transfer sequential toggle should not be denied");
    assert_eq!(mutate_calls.load(Ordering::SeqCst), 5);

    rt.shutdown(std::time::Duration::from_secs(2)).await;
}

#[tokio::test]
async fn mutations_fail_closed_on_db_uncertainty() {
    let tmp = TempDirGuard::new("monarr-restricted-mutations-fail-closed");
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.0.clone();
    cfg.general.db_path = Some(tmp.0.join("monarr.db"));
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.set_enabled(ModuleId::BtExternal, true);

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    let visible_hash = "cccccccccccccccccccccccccccccccccccccccc";

    let get_calls = Arc::new(AtomicUsize::new(0));
    let inspect_calls = Arc::new(AtomicUsize::new(0));
    let mutate_calls = Arc::new(AtomicUsize::new(0));
    rt.transfers
        .register_backend(Arc::new(MockRestrictedTransferBackend {
            transfers: vec![make_transfer_info(visible_hash, "Visible.Movie.2025")],
            get_calls: Arc::clone(&get_calls),
            inspect_calls: Arc::clone(&inspect_calls),
            mutate_calls: Arc::clone(&mutate_calls),
        }))
        .await;

    rt.db
        .with_conn(|conn| {
            conn.execute_batch("DROP TABLE transfer_bindings;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .expect("drop transfer_bindings to simulate DB uncertainty");

    for res in [
        rt.control_transfer(
            visible_hash,
            TransferAction::Pause,
            DeletePolicy::TorrentOnly,
        )
        .await
        .map(|_| ()),
        rt.bt_toggle_sequential(visible_hash).await.map(|_| ()),
        rt.bt_toggle_first_last(visible_hash).await.map(|_| ()),
        rt.transfer_webseeds_mutate(
            visible_hash,
            json!({ "add": ["https://seed.example/file"] }),
        )
        .await
        .map(|_| ()),
        rt.transfer_batch_control(json!({
            "hashes": [visible_hash],
            "action": monarr_core::QbitBatchTransferAction::Pause,
        }))
        .await
        .map(|_| ()),
    ] {
        let err = res.unwrap_err();
        assert!(
            matches!(err, MonarrError::Database(_)),
            "expected Database error on DB uncertainty, got {err:?}"
        );
    }

    assert_eq!(get_calls.load(Ordering::SeqCst), 0);
    assert_eq!(inspect_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mutate_calls.load(Ordering::SeqCst), 0);

    rt.shutdown(std::time::Duration::from_secs(2)).await;
}

#[tokio::test]
async fn reserve_manual_torrent_rejects_claimed_restricted_binding() {
    let tmp = TempDirGuard::new("monarr-restricted-reserve-guard");
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.0.clone();
    cfg.general.db_path = Some(tmp.0.join("monarr.db"));
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.set_enabled(ModuleId::BtExternal, true);

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    let claimed_hash = "3333333333333333333333333333333333333333";

    seed_catalog_row(&rt.db, "adult-guard-1", "adult", "Restricted Adult", &tmp.0).await;
    let now = chrono::Utc::now();
    rt.db
        .upsert_transfer_binding(&monarr_core::TransferBinding {
            id: "tb-adult-guard-1".to_string(),
            info_hash: claimed_hash.to_string(),
            catalog_item_id: "adult-guard-1".to_string(),
            node_ids: Vec::new(),
            indexer_id: None,
            release_title: "Restricted.Guard.2025".to_string(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: monarr_core::TransferBindingState::Imported,
            hnr_protected: true,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("seed claimed restricted binding");

    let err = rt
        .db
        .reserve_manual_torrent(
            TransferBackendKind::Qbittorrent,
            "mock-qbit",
            None,
            claimed_hash,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, MonarrError::Policy(_)),
        "expected Policy error for claimed restricted binding, got {err:?}"
    );

    rt.shutdown(std::time::Duration::from_secs(2)).await;
}

#[cfg(feature = "media-library")]
#[tokio::test]
async fn mutations_recheck_visibility_under_held_publication_lock() {
    let tmp = TempDirGuard::new("monarr-restricted-pub-lock-race");
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.0.clone();
    cfg.general.db_path = Some(tmp.0.join("monarr.db"));
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.set_enabled(ModuleId::BtExternal, true);

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    let visible_hash = "cccccccccccccccccccccccccccccccccccccccc";
    let absent_hash = "dddddddddddddddddddddddddddddddddddddddd";
    let attempt_hash = "4444444444444444444444444444444444444444";

    seed_catalog_row(&rt.db, "movie-race-1", "movie", "Visible Movie", &tmp.0).await;

    let now = chrono::Utc::now();
    rt.db
        .upsert_transfer_binding(&monarr_core::TransferBinding {
            id: "tb-movie-race-1".to_string(),
            info_hash: visible_hash.to_string(),
            catalog_item_id: "movie-race-1".to_string(),
            node_ids: Vec::new(),
            indexer_id: None,
            release_title: "Visible.Movie.2025".to_string(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: monarr_core::TransferBindingState::Imported,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("seed visible transfer binding");

    let attempt = rt
        .db
        .reserve_manual_torrent(
            TransferBackendKind::Qbittorrent,
            "mock-qbit",
            None,
            attempt_hash,
        )
        .await
        .expect("reserve attempt");
    let mut attempt_info = make_transfer_info(attempt_hash, "Visible.Attempt.2025");
    attempt_info.tags.push(attempt.marker());
    rt.db
        .accept_torrent(&attempt.job_id, &attempt_info)
        .await
        .expect("accept attempt");
    let attempt_ref = attempt.reference().expect("attempt ref");
    rt.db
        .upsert_transfer_binding(&monarr_core::TransferBinding {
            id: "tb-attempt-race-1".to_string(),
            info_hash: attempt_hash.to_string(),
            catalog_item_id: "movie-race-1".to_string(),
            node_ids: Vec::new(),
            indexer_id: None,
            release_title: "Visible.Attempt.2025".to_string(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: monarr_core::TransferBindingState::Imported,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("seed attempt transfer binding");

    let absent_attempt_ref = monarr_core::TransferAttemptRef {
        driver: TransferBackendKind::Qbittorrent,
        job_id: "manual-absent-race-job".to_string(),
        generation: 1,
        info_hash: absent_hash.to_string(),
        instance_id: "mock-qbit".to_string(),
    };

    let get_calls = Arc::new(AtomicUsize::new(0));
    let inspect_calls = Arc::new(AtomicUsize::new(0));
    let mutate_calls = Arc::new(AtomicUsize::new(0));
    rt.transfers
        .register_backend(Arc::new(MockRestrictedTransferBackend {
            transfers: vec![
                make_transfer_info(visible_hash, "Visible.Movie.2025"),
                attempt_info,
            ],
            get_calls: Arc::clone(&get_calls),
            inspect_calls: Arc::clone(&inspect_calls),
            mutate_calls: Arc::clone(&mutate_calls),
        }))
        .await;

    // 1. bt_toggle_sequential started while visible, restricted under held publication lock.
    {
        let publication = rt.media.lock_transfer_publication().await;
        let mut fut = Box::pin(rt.bt_toggle_sequential(visible_hash));
        tokio::select! {
            biased;
            res = &mut fut => panic!("bt_toggle_sequential should block on publication lock, got {res:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
        }
        rt.db
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE catalog_items SET kind = 'adult' WHERE id = 'movie-race-1'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("restrict catalog scope under lock");
        drop(publication);
        let err = fut.await.unwrap_err();
        let absent_err = rt.bt_toggle_sequential(absent_hash).await.unwrap_err();
        assert_not_found_indistinguishable(absent_err, err, absent_hash, visible_hash);
    }

    // Restore visible scope for next case.
    rt.db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'movie' WHERE id = 'movie-race-1'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .expect("restore catalog scope");

    // 2. tune_transfer started while visible, restricted under held publication lock.
    {
        let publication = rt.media.lock_transfer_publication().await;
        let mut fut = Box::pin(rt.tune_transfer(visible_hash, json!({ "ratio_limit": 2.0 })));
        tokio::select! {
            biased;
            res = &mut fut => panic!("tune_transfer should block on publication lock, got {res:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
        }
        rt.db
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE catalog_items SET kind = 'xxx' WHERE id = 'movie-race-1'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("restrict catalog scope under lock");
        drop(publication);
        let err = fut.await.unwrap_err();
        let absent_err = rt
            .tune_transfer(absent_hash, json!({ "ratio_limit": 2.0 }))
            .await
            .unwrap_err();
        assert_not_found_indistinguishable(absent_err, err, absent_hash, visible_hash);
    }

    // Restore visible scope for attempt case.
    rt.db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'movie' WHERE id = 'movie-race-1'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .expect("restore catalog scope");

    // 3. control_transfer_attempt (Pause) started while visible, restricted under held lock.
    {
        let publication = rt.media.lock_transfer_publication().await;
        let mut fut = Box::pin(rt.control_transfer_attempt(
            &attempt_ref,
            TransferAction::Pause,
            DeletePolicy::TorrentOnly,
        ));
        tokio::select! {
            biased;
            res = &mut fut => panic!("control_transfer_attempt should block on publication lock, got {res:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
        }
        rt.db
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE catalog_items SET kind = 'adult' WHERE id = 'movie-race-1'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("restrict catalog scope under lock");
        drop(publication);
        let err = fut.await.unwrap_err();
        let absent_err = rt
            .control_transfer_attempt(
                &absent_attempt_ref,
                TransferAction::Pause,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap_err();
        assert_policy_indistinguishable(absent_err, err);
    }

    assert_eq!(get_calls.load(Ordering::SeqCst), 0);
    assert_eq!(inspect_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mutate_calls.load(Ordering::SeqCst), 0);

    rt.shutdown(std::time::Duration::from_secs(2)).await;
}

#[tokio::test]
async fn batch_remove_preserves_hnr_while_hiding_restricted_from_absent() {
    let tmp = TempDirGuard::new("monarr-restricted-batch-remove-hnr");
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.0.clone();
    cfg.general.db_path = Some(tmp.0.join("monarr.db"));
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.set_enabled(ModuleId::BtExternal, true);

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    let restricted_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let visible_hnr_hash = "cccccccccccccccccccccccccccccccccccccccc";
    let absent_hash = "dddddddddddddddddddddddddddddddddddddddd";

    seed_catalog_row(&rt.db, "adult-batch-1", "adult", "Restricted Adult", &tmp.0).await;
    seed_catalog_row(&rt.db, "movie-batch-1", "movie", "Visible Movie", &tmp.0).await;

    let now = chrono::Utc::now();
    for (id, hash, item_id, title, hnr) in [
        (
            "tb-adult-batch-1",
            restricted_hash,
            "adult-batch-1",
            "Restricted.Release.2025",
            true,
        ),
        (
            "tb-movie-batch-1",
            visible_hnr_hash,
            "movie-batch-1",
            "Visible.Movie.2025",
            false,
        ),
    ] {
        rt.db
            .upsert_transfer_binding(&monarr_core::TransferBinding {
                id: id.to_string(),
                info_hash: hash.to_string(),
                catalog_item_id: item_id.to_string(),
                node_ids: Vec::new(),
                indexer_id: None,
                release_title: title.to_string(),
                grab_score: None,
                grab_cf_score: 0,
                grab_explanation: json!({}),
                state: monarr_core::TransferBindingState::Imported,
                hnr_protected: hnr,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("seed transfer binding");
    }

    let get_calls = Arc::new(AtomicUsize::new(0));
    let inspect_calls = Arc::new(AtomicUsize::new(0));
    let mutate_calls = Arc::new(AtomicUsize::new(0));
    rt.transfers
        .register_backend(Arc::new(MockRestrictedTransferBackend {
            transfers: vec![
                make_transfer_info(restricted_hash, "Restricted.Release.2025"),
                make_transfer_info(visible_hnr_hash, "Visible.Movie.2025"),
            ],
            get_calls: Arc::clone(&get_calls),
            inspect_calls: Arc::clone(&inspect_calls),
            mutate_calls: Arc::clone(&mutate_calls),
        }))
        .await;

    for dry_run in [false, true] {
        for (absent_hashes, restricted_hashes) in [
            (
                [visible_hnr_hash, absent_hash],
                [visible_hnr_hash, restricted_hash],
            ),
            (
                [absent_hash, visible_hnr_hash],
                [restricted_hash, visible_hnr_hash],
            ),
        ] {
            assert_not_found_indistinguishable(
                rt.transfer_batch_control(json!({
                    "hashes": absent_hashes,
                    "action": monarr_core::QbitBatchTransferAction::Remove {
                        delete_policy: DeletePolicy::TorrentOnly,
                    },
                    "dry_run": dry_run,
                }))
                .await
                .unwrap_err(),
                rt.transfer_batch_control(json!({
                    "hashes": restricted_hashes,
                    "action": monarr_core::QbitBatchTransferAction::Remove {
                        delete_policy: DeletePolicy::TorrentOnly,
                    },
                    "dry_run": dry_run,
                }))
                .await
                .unwrap_err(),
                absent_hash,
                restricted_hash,
            );
        }
    }

    let unreviewed_err = rt
        .transfer_batch_control(json!({
            "hashes": [visible_hnr_hash],
            "action": monarr_core::QbitBatchTransferAction::Remove {
                delete_policy: DeletePolicy::TorrentOnly,
            },
            "dry_run": false,
        }))
        .await
        .unwrap_err();
    assert!(
        matches!(&unreviewed_err, MonarrError::Policy(msg) if msg.contains("review_digest")),
        "expected missing review_digest Policy error for unreviewed apply, got {unreviewed_err:?}"
    );

    let hnr_err = match rt
        .transfer_batch_control(json!({
            "hashes": [visible_hnr_hash],
            "action": monarr_core::QbitBatchTransferAction::Remove {
                delete_policy: DeletePolicy::TorrentOnly,
            },
            "dry_run": true,
            "principal": "local-default",
        }))
        .await
    {
        Ok(preview) => rt
            .transfer_batch_control(json!({
                "hashes": [visible_hnr_hash],
                "action": monarr_core::QbitBatchTransferAction::Remove {
                    delete_policy: DeletePolicy::TorrentOnly,
                },
                "dry_run": false,
                "principal": "local-default",
                "review_digest": preview["review_digest"],
                "policy_digest": preview["policy_digest"],
            }))
            .await
            .unwrap_err(),
        Err(err) => err,
    };
    assert!(
        matches!(&hnr_err, MonarrError::Policy(msg) if msg.contains("HnR obligation active")),
        "expected HnR Policy error for visible transfer, got {hnr_err:?}"
    );

    assert_eq!(get_calls.load(Ordering::SeqCst), 0);
    assert_eq!(inspect_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mutate_calls.load(Ordering::SeqCst), 0);

    rt.shutdown(std::time::Duration::from_secs(2)).await;
}

async fn spawn_mock_qbit_log_server(
    log_calls: Arc<AtomicUsize>,
    pause: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock qbit log listener");
    let addr = listener.local_addr().expect("mock qbit log addr");
    let handle = tokio::spawn(async move {
        let pause = Arc::new(std::sync::Mutex::new(pause));
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let log_calls = Arc::clone(&log_calls);
            let pause = Arc::clone(&pause);
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut chunk = [0u8; 1024];
                loop {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 16 * 1024 {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&buf);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("");

                let (status, content_type, body) = if path.starts_with("/api/v2/auth/login") {
                    ("200 OK", "text/plain", "Ok.".to_string())
                } else if path.starts_with("/api/v2/log/peers") {
                    log_calls.fetch_add(1, Ordering::SeqCst);
                    let req_pause = pause.lock().expect("pause lock").take();
                    if let Some((entered, release)) = req_pause {
                        let released = release.notified();
                        entered.notify_one();
                        released.await;
                    }
                    (
                        "200 OK",
                        "application/json",
                        json!([{
                            "id": 1,
                            "ip": "198.51.100.10",
                            "timestamp": 1700000001,
                            "blocked": false,
                            "reason": ""
                        }])
                        .to_string(),
                    )
                } else if path.starts_with("/api/v2/log/main") {
                    log_calls.fetch_add(1, Ordering::SeqCst);
                    let req_pause = pause.lock().expect("pause lock").take();
                    if let Some((entered, release)) = req_pause {
                        let released = release.notified();
                        entered.notify_one();
                        released.await;
                    }
                    (
                        "200 OK",
                        "application/json",
                        json!([{
                            "id": 1,
                            "message": "Added torrent Visible.Movie.2025",
                            "timestamp": 1700000001,
                            "type": 1
                        }])
                        .to_string(),
                    )
                } else {
                    ("404 Not Found", "text/plain", String::new())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, handle)
}

#[tokio::test]
async fn qbit_instance_logs_suppress_when_restricted_and_preserve_authorized() {
    let tmp = TempDirGuard::new("monarr-restricted-qbit-logs");
    let log_calls = Arc::new(AtomicUsize::new(0));
    let (addr, server_handle) = spawn_mock_qbit_log_server(Arc::clone(&log_calls), None).await;

    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.0.clone();
    cfg.general.db_path = Some(tmp.0.join("monarr.db"));
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.set_enabled(ModuleId::BtExternal, true);
    cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
        id: Some("mock-qbit".to_string()),
        url: format!("http://{addr}"),
        api_key: Some(SecretString::new(
            "qbt_testapikey000000000000000000".to_string(),
        )),
        ..Default::default()
    });

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    let visible_hash = "cccccccccccccccccccccccccccccccccccccccc";
    let restricted_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    seed_catalog_row(&rt.db, "movie-logs-1", "movie", "Visible Movie", &tmp.0).await;
    let now = chrono::Utc::now();
    rt.db
        .upsert_transfer_binding(&monarr_core::TransferBinding {
            id: "tb-movie-logs-1".to_string(),
            info_hash: visible_hash.to_string(),
            catalog_item_id: "movie-logs-1".to_string(),
            node_ids: Vec::new(),
            indexer_id: None,
            release_title: "Visible.Movie.2025".to_string(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: monarr_core::TransferBindingState::Imported,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("seed visible transfer binding");

    // Authorized logs without any restricted bindings preserve both main and peers entries.
    let main_ok = rt
        .cp_qbit_instance_logs("mock-qbit", "main", None, 50)
        .await
        .expect("authorized main logs");
    assert_eq!(main_ok["instance_id"], json!("mock-qbit"));
    assert_eq!(main_ok["kind"], json!("main"));
    assert_eq!(main_ok["count"], json!(1));
    assert_eq!(
        main_ok["entries"][0]["message"],
        json!("Added torrent Visible.Movie.2025")
    );

    let peers_ok = rt
        .cp_qbit_instance_logs("mock-qbit", "peers", None, 50)
        .await
        .expect("authorized peers logs");
    assert_eq!(peers_ok["instance_id"], json!("mock-qbit"));
    assert_eq!(peers_ok["kind"], json!("peers"));
    assert_eq!(peers_ok["count"], json!(1));
    assert_eq!(peers_ok["entries"][0]["ip"], json!("198.51.100.10"));
    assert_eq!(log_calls.load(Ordering::SeqCst), 2);

    // Seeding a restricted binding suppresses both kinds with the empty absence shape.
    seed_catalog_row(&rt.db, "adult-logs-1", "adult", "Restricted Adult", &tmp.0).await;
    rt.db
        .upsert_transfer_binding(&monarr_core::TransferBinding {
            id: "tb-adult-logs-1".to_string(),
            info_hash: restricted_hash.to_string(),
            catalog_item_id: "adult-logs-1".to_string(),
            node_ids: Vec::new(),
            indexer_id: None,
            release_title: "Restricted.Release.2025".to_string(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: monarr_core::TransferBindingState::Imported,
            hnr_protected: true,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("seed restricted transfer binding");

    log_calls.store(0, Ordering::SeqCst);
    for kind in ["main", "peers"] {
        let suppressed = rt
            .cp_qbit_instance_logs("mock-qbit", kind, None, 50)
            .await
            .expect("suppressed logs should succeed with empty entries");
        assert_eq!(
            suppressed,
            json!({
                "instance_id": "mock-qbit",
                "kind": kind,
                "count": 0,
                "entries": [],
            })
        );
    }
    assert_eq!(log_calls.load(Ordering::SeqCst), 0);

    server_handle.abort();
    rt.shutdown(std::time::Duration::from_secs(2)).await;
}

#[tokio::test]
async fn qbit_instance_logs_fail_closed_on_db_uncertainty_and_inflight_restriction() {
    let tmp = TempDirGuard::new("monarr-restricted-qbit-logs-fail-closed");
    let log_calls = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (addr, server_handle) = spawn_mock_qbit_log_server(
        Arc::clone(&log_calls),
        Some((Arc::clone(&entered), Arc::clone(&release))),
    )
    .await;

    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.0.clone();
    cfg.general.db_path = Some(tmp.0.join("monarr.db"));
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.set_enabled(ModuleId::BtExternal, true);
    cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
        id: Some("mock-qbit".to_string()),
        url: format!("http://{addr}"),
        api_key: Some(SecretString::new(
            "qbt_testapikey000000000000000000".to_string(),
        )),
        ..Default::default()
    });

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    // 1. Restricted binding added while backend log read is in flight must still suppress output.
    {
        let mut fut = Box::pin(rt.cp_qbit_instance_logs("mock-qbit", "main", None, 50));
        tokio::select! {
            biased;
            res = &mut fut => panic!("qbit_instance_logs should await mock response, got {res:?}"),
            _ = entered.notified() => {}
        }

        seed_catalog_row(&rt.db, "xxx-logs-inflight", "xxx", "Restricted XXX", &tmp.0).await;
        rt.db
            .upsert_transfer_file_bindings(&[monarr_core::TransferFileBinding {
                info_hash: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
                file_index: 0,
                relative_path: "file0.mkv".to_string(),
                size_bytes: 1024,
                catalog_item_id: "xxx-logs-inflight".to_string(),
                catalog_node_id: None,
                media_file_id: None,
                dev: Some(1),
                ino: Some(9002),
                match_source: monarr_core::BindingMatchSource::GrabExact,
                confidence: 1.0,
                imported_at: None,
                updated_at: chrono::Utc::now(),
            }])
            .await
            .expect("seed inflight restricted file binding");
        release.notify_one();

        let suppressed = fut.await.expect("inflight restricted logs should suppress");
        assert_eq!(
            suppressed,
            json!({
                "instance_id": "mock-qbit",
                "kind": "main",
                "count": 0,
                "entries": [],
            })
        );
        assert_eq!(log_calls.load(Ordering::SeqCst), 1);
    }

    // 2. DB failure fails closed for both main and peers without calling the backend.
    rt.db
        .with_conn(|conn| {
            conn.execute_batch("DROP TABLE transfer_bindings;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .expect("drop transfer_bindings to simulate DB uncertainty");

    log_calls.store(0, Ordering::SeqCst);
    for kind in ["main", "peers"] {
        let err = rt
            .cp_qbit_instance_logs("mock-qbit", kind, None, 50)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MonarrError::Database(_)),
            "expected Database error on {kind} DB uncertainty, got {err:?}"
        );
    }
    assert_eq!(log_calls.load(Ordering::SeqCst), 0);

    server_handle.abort();
    rt.shutdown(std::time::Duration::from_secs(2)).await;
}

#[tokio::test]
async fn qbit_instance_peers_logs_fail_closed_on_inflight_restriction() {
    let tmp = TempDirGuard::new("monarr-restricted-qbit-peers-logs-inflight");
    let log_calls = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (addr, server_handle) = spawn_mock_qbit_log_server(
        Arc::clone(&log_calls),
        Some((Arc::clone(&entered), Arc::clone(&release))),
    )
    .await;

    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.0.clone();
    cfg.general.db_path = Some(tmp.0.join("monarr.db"));
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.set_enabled(ModuleId::BtExternal, true);
    cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
        id: Some("mock-qbit".to_string()),
        url: format!("http://{addr}"),
        api_key: Some(SecretString::new(
            "qbt_testapikey000000000000000000".to_string(),
        )),
        ..Default::default()
    });

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    let mut fut = Box::pin(rt.cp_qbit_instance_logs("mock-qbit", "peers", None, 50));
    tokio::select! {
        biased;
        res = &mut fut => panic!("qbit_instance_logs peers should await mock response, got {res:?}"),
        _ = entered.notified() => {}
    }

    seed_catalog_row(
        &rt.db,
        "adult-peers-inflight",
        "adult",
        "Restricted Adult",
        &tmp.0,
    )
    .await;
    rt.db
        .upsert_transfer_file_bindings(&[monarr_core::TransferFileBinding {
            info_hash: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            file_index: 0,
            relative_path: "file0.mkv".to_string(),
            size_bytes: 1024,
            catalog_item_id: "adult-peers-inflight".to_string(),
            catalog_node_id: None,
            media_file_id: None,
            dev: Some(1),
            ino: Some(9003),
            match_source: monarr_core::BindingMatchSource::GrabExact,
            confidence: 1.0,
            imported_at: None,
            updated_at: chrono::Utc::now(),
        }])
        .await
        .expect("seed inflight restricted file binding for peers");
    release.notify_one();

    let suppressed = fut
        .await
        .expect("inflight restricted peers logs should suppress");
    assert_eq!(
        suppressed,
        json!({
            "instance_id": "mock-qbit",
            "kind": "peers",
            "count": 0,
            "entries": [],
        })
    );
    assert_eq!(log_calls.load(Ordering::SeqCst), 1);

    server_handle.abort();
    rt.shutdown(std::time::Duration::from_secs(2)).await;
}
