#[cfg(any(feature = "tv", feature = "movies"))]
use super::{normalized_canary_ids, WantedOutcome, WantedTarget};
use crate::MediaManager;
#[cfg(any(feature = "tv", feature = "movies"))]
use chrono::Utc;
#[cfg(any(feature = "tv", feature = "movies"))]
use monarr_core::CatalogItem;
#[cfg(feature = "movies")]
use monarr_core::CatalogNodeKind;
use monarr_core::{MediaKind, Result};
#[cfg(any(feature = "tv", feature = "movies"))]
use monarr_db::video_repair_intents::VideoRepairIntent;
#[cfg(feature = "movies")]
use serde_json::Value;
use std::collections::HashSet;
use tokio_util::sync::CancellationToken;
#[cfg(any(feature = "tv", feature = "movies"))]
use tracing::warn;

#[cfg(any(feature = "tv", feature = "movies"))]
fn repair_kind_compiled(kind: MediaKind) -> bool {
    (kind == MediaKind::Tv && cfg!(feature = "tv"))
        || (kind == MediaKind::Movie && cfg!(feature = "movies"))
}

impl MediaManager {
    pub(crate) async fn recover_exhausted_video_repairs(
        &self,
        allowed: Option<&HashSet<MediaKind>>,
        cancel: &CancellationToken,
    ) -> Result<usize> {
        self.recover_exhausted_video_repairs_inner(
            allowed,
            cancel,
            #[cfg(test)]
            false,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn recover_exhausted_video_repairs_abort_after_stage1(
        &self,
        allowed: Option<&HashSet<MediaKind>>,
        cancel: &CancellationToken,
    ) -> Result<usize> {
        self.recover_exhausted_video_repairs_inner(allowed, cancel, true)
            .await
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    async fn validate_repair_target(
        &self,
        item: &CatalogItem,
        node_ids: &[String],
        release_title: Option<&str>,
    ) -> Result<Option<WantedTarget>> {
        match item.kind {
            #[cfg(feature = "tv")]
            MediaKind::Tv => {
                if node_ids.len() != 1 {
                    return Ok(None);
                }
                let node_id = node_ids[0].trim();
                if node_id.is_empty() {
                    return Ok(None);
                }
                if self
                    .revalidate_tv_wanted_target(&item.id, node_id, false)
                    .await?
                    .is_none()
                {
                    return Ok(None);
                }
                Ok(Some(WantedTarget {
                    catalog_item_id: item.id.clone(),
                    node_id: Some(node_id.to_string()),
                }))
            }
            #[cfg(feature = "movies")]
            MediaKind::Movie => {
                if !node_ids.is_empty() {
                    return Ok(None);
                }
                let allow_dual = item
                    .metadata_json
                    .get("allow_dual_version")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if allow_dual {
                    return Ok(None);
                }
                let nodes = self.db.list_catalog_nodes(&item.id).await?;
                if nodes
                    .iter()
                    .any(|n| n.node_kind == CatalogNodeKind::Edition)
                {
                    return Ok(None);
                }
                let Some((_, reserved)) =
                    self.revalidate_movie_wanted_target(&item.id, false).await?
                else {
                    return Ok(None);
                };
                let title_probe = release_title.unwrap_or(item.title.as_str());
                if reserved.blocks_movie(title_probe, &[], None) {
                    return Ok(None);
                }
                Ok(Some(WantedTarget {
                    catalog_item_id: item.id.clone(),
                    node_id: None,
                }))
            }
            _ => Ok(None),
        }
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    async fn validate_intent_target(
        &self,
        item: &CatalogItem,
        intent: &VideoRepairIntent,
    ) -> Result<Option<WantedTarget>> {
        let node_ids: Vec<String> = intent.node_id.iter().cloned().collect();
        self.validate_repair_target(item, &node_ids, None).await
    }

    async fn recover_exhausted_video_repairs_inner(
        &self,
        allowed: Option<&HashSet<MediaKind>>,
        cancel: &CancellationToken,
        #[cfg(test)] abort_after_stage1: bool,
    ) -> Result<usize> {
        if cancel.is_cancelled() {
            return Ok(0);
        }

        #[cfg(not(any(feature = "tv", feature = "movies")))]
        {
            let _ = allowed;
            #[cfg(test)]
            let _ = abort_after_stage1;
            return Ok(0);
        }

        #[cfg(any(feature = "tv", feature = "movies"))]
        {
            // Stage 1: Claim newly exhausted native Usenet jobs into durable `video_repair_intents`.
            let any_domain_ready = [MediaKind::Tv, MediaKind::Movie].into_iter().any(|kind| {
                repair_kind_compiled(kind)
                    && allowed.is_none_or(|set| set.contains(&kind))
                    && self.ensure_live_wanted_domain_allowed(kind).is_ok()
            });

            if any_domain_ready {
                let exhausted = self.db.list_exhausted_video_repairs().await?;
                for (generation, binding) in exhausted {
                    if cancel.is_cancelled() {
                        break;
                    }
                    if binding.blocklisted || binding.catalog_item_id.trim().is_empty() {
                        continue;
                    }

                    let Some(item) = self.db.get_catalog_item(&binding.catalog_item_id).await?
                    else {
                        continue;
                    };
                    if !repair_kind_compiled(item.kind)
                        || allowed.is_some_and(|set| !set.contains(&item.kind))
                    {
                        continue;
                    }

                    let Ok(domain_cfg) = self.ensure_live_wanted_domain_allowed(item.kind) else {
                        continue;
                    };
                    let canary_ids = normalized_canary_ids(&domain_cfg.canary_item_ids);
                    if !canary_ids.is_empty() && !canary_ids.contains(&item.id) {
                        continue;
                    }

                    if !self.failed_search_root_available(&item).await {
                        continue;
                    }

                    if self
                        .validate_repair_target(
                            &item,
                            &binding.node_ids,
                            Some(&binding.release_title),
                        )
                        .await?
                        .is_none()
                    {
                        continue;
                    }

                    if cancel.is_cancelled() {
                        break;
                    }

                    if self
                        .db
                        .claim_exhausted_video_repair(&generation, &binding, Utc::now())
                        .await?
                    {
                        #[cfg(test)]
                        if abort_after_stage1 {
                            return Ok(0);
                        }
                    }
                }
            }

            if cancel.is_cancelled() {
                return Ok(0);
            }

            // Stage 2: Reconcile due `video_repair_intents` under a P02 monotonic lease.
            let due_intents = self.db.due_video_repair_intents(false).await?;
            let mut grabbed = 0usize;

            for intent in due_intents {
                if cancel.is_cancelled() {
                    break;
                }

                // Step 1: Load item; close if catalog item vanished, skip without leasing if
                // this domain worker does not own the item's MediaKind.
                let Some(item) = self.db.get_catalog_item(&intent.catalog_item_id).await? else {
                    if let Some(leased) = self.db.claim_video_repair_intent(intent).await? {
                        let _ = self.db.complete_video_repair_intent(&leased).await?;
                    }
                    continue;
                };
                if !repair_kind_compiled(item.kind)
                    || allowed.is_some_and(|set| !set.contains(&item.kind))
                {
                    continue;
                }

                // Step 3: Acquire P02 monotonic lease before mutating or searching.
                let Some(leased) = self.db.claim_video_repair_intent(intent).await? else {
                    continue;
                };

                // Step 2: Check transient operational holds under lease (defer without closing).
                let transient_hold = match self.ensure_live_wanted_domain_allowed(item.kind) {
                    Err(_) => true,
                    Ok(domain_cfg) => {
                        let canary_ids = normalized_canary_ids(&domain_cfg.canary_item_ids);
                        (!canary_ids.is_empty() && !canary_ids.contains(&item.id))
                            || !self.failed_search_root_available(&item).await
                    }
                };
                if transient_hold {
                    let _ = self
                        .db
                        .defer_video_repair_intent(&leased, "domain_or_root_unavailable", 15_000)
                        .await?;
                    continue;
                }

                // A hold must survive until the release date is known. Lease expiry
                // reschedules the check without recording a failed provider attempt.
                match self
                    .ensure_search_released(&item.id, leased.node_id.as_deref(), None)
                    .await
                {
                    Err(monarr_core::MonarrError::Policy(_)) => continue,
                    Err(monarr_core::MonarrError::NotFound(_)) | Ok(()) => {}
                    Err(error) => return Err(error),
                }
                // Step 4: Re-validate permanent authority and negative controls under the lease.
                if !self
                    .db
                    .validate_claimed_repair_intent_origin(&leased)
                    .await?
                {
                    let _ = self.db.complete_video_repair_intent(&leased).await?;
                    continue;
                }
                let Some(target) = self.validate_intent_target(&item, &leased).await? else {
                    let _ = self.db.complete_video_repair_intent(&leased).await?;
                    continue;
                };

                // Step 5: Honor cancellation before live indexer/downloader dispatch.
                if cancel.is_cancelled() {
                    let _ = self
                        .db
                        .defer_video_repair_intent(&leased, "cancelled", 1_000)
                        .await;
                    break;
                }

                // Step 6: Execute bounded single-target replacement search.
                let guard = self.automation_guard(item.kind);
                match self
                    .execute_wanted_target(item.kind, false, guard, &target)
                    .await
                {
                    Ok(WantedOutcome::Grabbed) => {
                        let _ = self.db.complete_video_repair_intent(&leased).await?;
                        grabbed += 1;
                    }
                    Ok(WantedOutcome::NoMatch) => {
                        let _ = self
                            .db
                            .defer_video_repair_intent(&leased, "no_match", 30_000)
                            .await?;
                    }
                    Ok(WantedOutcome::Held) => {
                        let still_valid = self
                            .db
                            .validate_claimed_repair_intent_origin(&leased)
                            .await?
                            && self.validate_intent_target(&item, &leased).await?.is_some();
                        if !still_valid {
                            let _ = self.db.complete_video_repair_intent(&leased).await?;
                        } else {
                            let _ = self
                                .db
                                .defer_video_repair_intent(&leased, "held", 30_000)
                                .await?;
                        }
                    }
                    Ok(WantedOutcome::Preview) => {
                        let _ = self
                            .db
                            .defer_video_repair_intent(&leased, "preview", 15_000)
                            .await?;
                    }
                    Ok(WantedOutcome::Deferred) => {
                        let _ = self
                            .db
                            .defer_video_repair_intent(&leased, "deferred", 30_000)
                            .await?;
                    }
                    Err(err) => {
                        warn!(
                            binding = %leased.binding_id,
                            catalog_item_id = %item.id,
                            error = %err,
                            "exhausted video repair fallback grab failed"
                        );
                        let _ = self
                            .db
                            .defer_video_repair_intent(&leased, "search_error", 15_000)
                            .await;
                    }
                }
            }

            Ok(grabbed)
        }
    }
}

#[cfg(all(test, feature = "tv", feature = "movies"))]
mod crash_recovery_tests {
    use super::*;
    use async_trait::async_trait;
    use axum::{routing::get, Router};
    use chrono::Duration as ChronoDuration;
    use monarr_clients::TransferRouter;
    use monarr_core::config::{ExternalClientsConfig, IndexerConfig, IndexerKind, MediaConfig};
    use monarr_core::{
        AddTransferRequest, CatalogNode, DeletePolicy, EventBus, ImportMode, MonarrError,
        NodeStatus, TransferAction, TransferBackend, TransferBackendKind, TransferBinding,
        TransferBindingState, TransferFile, TransferInfo, TransferState,
    };
    use monarr_db::{Database, UsenetQueueLookup};
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use serde_json::json;
    use std::path::Path;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    struct CrashMockBackend {
        dispatched: AtomicUsize,
        transfers: Mutex<Vec<TransferInfo>>,
    }

    impl CrashMockBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                dispatched: AtomicUsize::new(0),
                transfers: Mutex::new(Vec::new()),
            })
        }

        fn push_transfer(&self, info: TransferInfo) {
            self.transfers.lock().unwrap().push(info);
        }
    }

    #[async_trait]
    impl TransferBackend for CrashMockBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }

        fn name(&self) -> &str {
            "mock-qb"
        }

        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.lock().unwrap().clone())
        }

        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .transfers
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .cloned())
        }

        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            let idx = self.dispatched.fetch_add(1, Ordering::SeqCst) + 1;
            let info_hash = match req.source {
                monarr_core::TransferSource::Magnet(ref m) => m
                    .split("btih:")
                    .nth(1)
                    .and_then(|s| s.split('&').next())
                    .unwrap_or("0123456789abcdef0123456789abcdef01234567")
                    .to_ascii_lowercase(),
                _ => format!("{idx:040x}"),
            };
            let info = TransferInfo {
                id: format!("tr-{idx}"),
                info_hash,
                name: "Mock.Transfer".into(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "mock-qb".into(),
                state: TransferState::Downloading,
                progress: 0.5,
                category: req.category,
                tags: req.tags,
                added_at: Utc::now(),
                ..Default::default()
            };
            self.transfers.lock().unwrap().push(info.clone());
            Ok(info)
        }

        async fn control_transfer(
            &self,
            _info_hash: &str,
            _action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            Ok(())
        }

        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    async fn open_manager_on_file(
        db_path: &Path,
        cfg: MediaConfig,
        indexer_url: Option<String>,
        backend: Arc<CrashMockBackend>,
    ) -> (MediaManager, Database) {
        let db = Database::open(db_path).unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::new(16);
        let idx_cfgs: Vec<IndexerConfig> = indexer_url
            .into_iter()
            .map(|url| IndexerConfig {
                id: "mock-torznab".into(),
                name: "Mock Torznab".into(),
                kind: IndexerKind::Torznab,
                url,
                enabled: true,
                categories: vec![2000, 5000],
                priority: 1,
                hunt_enabled: true,
                ..Default::default()
            })
            .collect();
        let indexers = IndexerHub::from_configs(&idx_cfgs, db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend).await;
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );
        mgr.set_plex_handled_externally(true);
        (mgr, db)
    }

    async fn start_mock_indexer_with_bad_route(
        xml_template: String,
    ) -> (
        String,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let indexer_calls = Arc::new(AtomicUsize::new(0));
        let bad_fetch_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = indexer_calls.clone();
        let bad_ref = bad_fetch_calls.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = xml_template.replace("{{BASE_URL}}", &format!("http://{addr}"));
        let app = Router::new()
            .route(
                "/api",
                get(move || {
                    calls_ref.fetch_add(1, Ordering::SeqCst);
                    let body = body.clone();
                    async move { body }
                }),
            )
            .route(
                "/nzb/bad.nzb",
                get(move || {
                    bad_ref.fetch_add(1, Ordering::SeqCst);
                    async { "bad-nzb" }
                }),
            );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (
            format!("http://{addr}/api"),
            indexer_calls,
            bad_fetch_calls,
            handle,
        )
    }

    async fn seed_exhausted_job_with_progress(
        db: &Database,
        item_id: &str,
        node_ids: Vec<String>,
        category: &str,
        (binding_id, info_hash, release_title): (&str, &str, &str),
        progress: f64,
    ) -> String {
        let now = Utc::now();
        let binding = TransferBinding {
            id: binding_id.to_string(),
            info_hash: info_hash.to_string(),
            catalog_item_id: item_id.to_string(),
            node_ids,
            indexer_id: Some("mock-torznab".into()),
            release_title: release_title.to_string(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        db.bind_usenet_intent("usenet", &binding).await.unwrap();

        let mut info = TransferInfo {
            id: info_hash.to_string(),
            info_hash: info_hash.to_string(),
            name: release_title.to_string(),
            backend: TransferBackendKind::Usenet,
            instance_id: "usenet".into(),
            state: TransferState::Queued,
            client_state: None,
            category: Some(category.to_string()),
            added_at: now,
            ..Default::default()
        };
        let initial_cp = json!({
            "info": info,
            "generation": 1,
            "queue_generation": 1,
            "doc": { "files": [] },
            "file_states": [],
            "completed_segments": [],
        });
        assert!(db
            .reserve_usenet_submission(&info, &initial_cp, Some(binding.id.clone()))
            .await
            .unwrap());
        let identities = db
            .native_queue_identities(UsenetQueueLookup::Hashes(vec![info_hash.to_string()]))
            .await
            .unwrap();
        assert_eq!(identities.len(), 1);

        info.state = TransferState::Error;
        info.client_state = Some("repair_exhausted".into());
        info.completed_at = None;
        info.files.clear();
        info.progress = progress;
        let final_cp = json!({
            "info": info,
            "generation": 1,
            "queue_generation": 1,
            "doc": { "files": [] },
            "file_states": [],
            "completed_segments": [],
        });
        db.save_usenet_job(&info, &final_cp).await.unwrap();
        info.added_at.to_rfc3339()
    }

    async fn failed_window_entry_count(
        db: &Database,
        item_id: &str,
        node_id: Option<&str>,
    ) -> usize {
        let key = serde_json::to_string(&("failed_search_window:v1", item_id, node_id)).unwrap();
        match db.get_kv(&key).await.unwrap() {
            Some(v) => v["entries"].as_array().map_or(0, Vec::len),
            None => 0,
        }
    }

    async fn intent_count(db: &Database) -> i64 {
        db.with_conn(|conn| {
            conn.query_row("SELECT count(*) FROM video_repair_intents", [], |r| {
                r.get(0)
            })
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap()
    }

    async fn seed_tv_fixture(db: &Database, tv_root: &Path, show_id: &str, ep_ids: &[(&str, i32)]) {
        let now = Utc::now();
        let show_root = tv_root.join(format!("Show-{show_id}"));
        std::fs::create_dir_all(&show_root).unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: show_id.into(),
            kind: MediaKind::Tv,
            title: "Show Alpha".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_root,
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        for &(ep_id, ep_num) in ep_ids {
            db.upsert_catalog_node(&CatalogNode {
                id: ep_id.into(),
                catalog_item_id: show_id.into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(ep_num),
                title: format!("Episode {ep_num}"),
                monitored: true,
                air_or_release_at: Some(now - ChronoDuration::days(1)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
    }

    async fn seed_movie_fixture(db: &Database, movie_root: &Path, movie_id: &str) {
        let now = Utc::now();
        let mv_dir = movie_root.join(format!("Arrival-{movie_id}"));
        std::fs::create_dir_all(&mv_dir).unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: movie_id.into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: mv_dir,
            status: "wanted".into(),
            metadata_json: json!({
                "imdb_id": "tt2543164",
                "digital_release": (now - ChronoDuration::days(30)).to_rfc3339(),
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn withdrawal_repair_grabs_only_a_better_torrent_and_preserves_the_seed() -> Result<()> {
        use monarr_core::{BindingMatchSource, TransferFileBinding};
        use monarr_db::{MediaFileDetailsRow, MediaFileEntry};
        use monarr_scoring::{ArrQuality, QualityModel};
        use std::os::unix::fs::MetadataExt;

        let tmp = tempdir()?;
        let cfg = MediaConfig {
            withdrawal_repair_enabled: true,
            tv_root: tmp.path().join("tv"),
            movie_root: tmp.path().join("movies"),
            tv_automation_enabled: true,
            movie_automation_enabled: true,
            tv_automation_dry_run: false,
            movie_automation_dry_run: false,
            ..Default::default()
        };
        let xml = r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
          <channel>
            <item><title>Show.Alpha.S01E01.1080p.WEB-DL-GOODGRP</title>
            <guid>tv</guid><link>magnet:?xt=urn:btih:2222222222222222222222222222222222222222</link>
            <size>1048576000</size><torznab:attr name="seeders" value="25" /></item>
            <item><title>Arrival.2016.720p.WEB-DL-OTHER</title>
            <guid>same</guid><link>magnet:?xt=urn:btih:3333333333333333333333333333333333333333</link>
            <size>2048576000</size><torznab:attr name="seeders" value="100" /></item>
            <item><title>Arrival.2016.1080p.WEB-DL-GOODGRP</title>
            <guid>movie</guid><link>magnet:?xt=urn:btih:4444444444444444444444444444444444444444</link>
            <size>4048576000</size><torznab:attr name="seeders" value="25" /></item>
          </channel></rss>"#;
        let (url, calls, _, server) = start_mock_indexer_with_bad_route(xml.into()).await;
        let backend = CrashMockBackend::new();
        let (mgr, db) = open_manager_on_file(
            &tmp.path().join("withdrawal.db"),
            cfg.clone(),
            Some(url),
            backend.clone(),
        )
        .await;
        seed_tv_fixture(&db, &cfg.tv_root, "show", &[("ep-1", 1)]).await;
        seed_movie_fixture(&db, &cfg.movie_root, "movie").await;
        for (item, node, title, old_hash, new_hash) in [
            (
                "show",
                Some("ep-1"),
                "Show.Alpha.S01E01.720p.WEB-DL-OLD",
                "aa".repeat(20),
                "22".repeat(20),
            ),
            (
                "movie",
                None,
                "Arrival.2016.720p.WEB-DL-OLD",
                "bb".repeat(20),
                "44".repeat(20),
            ),
        ] {
            let mut catalog = db.get_catalog_item(item).await?.unwrap();
            catalog.status = "available".into();
            db.upsert_catalog_item(&catalog).await?;
            if node.is_some() {
                let mut episode = db.list_catalog_nodes(item).await?.remove(0);
                episode.status = NodeStatus::Available;
                db.upsert_catalog_node(&episode).await?;
            }
            let now = Utc::now();
            let binding = TransferBinding {
                id: format!("seed-{item}"),
                info_hash: old_hash.clone(),
                catalog_item_id: item.into(),
                node_ids: node.map(str::to_owned).into_iter().collect(),
                indexer_id: Some("mock-torznab".into()),
                release_title: title.into(),
                grab_score: Some(100),
                grab_cf_score: 0,
                grab_explanation: json!({}),
                state: TransferBindingState::Snatched,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            };
            let attempt = db
                .reserve_torrent(TransferBackendKind::Qbittorrent, "mock-qb", None, &binding)
                .await?;
            let seed = TransferInfo {
                id: old_hash.clone(),
                info_hash: old_hash.clone(),
                name: title.into(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "mock-qb".into(),
                state: TransferState::Seeding,
                progress: 1.0,
                is_private: node.is_none(),
                tags: vec![attempt.marker()],
                added_at: now,
                ..Default::default()
            };
            db.accept_torrent(&attempt.job_id, &seed).await?;
            backend.push_transfer(seed);
            db.update_transfer_import_state(&binding, TransferBindingState::Seeding)
                .await?;
            if node.is_some() {
                // Older accepted reservations remain open after migration 0068.
                db.with_conn(|c| {
                    c.execute_batch(
                        "UPDATE release_reservations SET ended_at=NULL
                     WHERE attempt_job_id='seed-show' AND state='accepted'",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await?;
            }
            let name = format!("{title}.mkv");
            let library = catalog.root_path.join(&name);
            let download = tmp.path().join(&name);
            std::fs::write(&download, b"published")?;
            std::fs::hard_link(&download, &library)?;
            let stat = library.metadata()?;
            let file_id = db
                .insert_media_file(&MediaFileEntry {
                    id: format!("file-{item}"),
                    catalog_item_id: item.into(),
                    path: library.clone(),
                    size_bytes: stat.len(),
                    dev: stat.dev(),
                    ino: stat.ino(),
                    quality_label: "WEBDL-720p".into(),
                    score: 0,
                    source_info_hash: Some(old_hash.clone()),
                    imported_at: now,
                })
                .await?;
            db.upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: file_id.clone(),
                node_ids: binding.node_ids.clone(),
                quality_json: json!(QualityModel {
                    quality: ArrQuality::Webdl720p,
                    ..Default::default()
                }),
                custom_formats_json: json!([]),
                release_group: Some("OLD".into()),
                scene_name: Some(title.into()),
                edition: None,
                languages_json: json!(["english"]),
                original_file_path: Some(download.to_string_lossy().into_owned()),
                updated_at: now,
            })
            .await?;
            db.upsert_target_slots(
                Some(&binding.id),
                &[TransferFileBinding {
                    info_hash: old_hash.clone(),
                    file_index: 0,
                    relative_path: name,
                    size_bytes: stat.len(),
                    catalog_item_id: item.into(),
                    catalog_node_id: node.map(str::to_owned),
                    media_file_id: Some(file_id.clone()),
                    dev: Some(stat.dev()),
                    ino: Some(stat.ino()),
                    match_source: BindingMatchSource::MetainfoSlot,
                    confidence: 1.0,
                    imported_at: Some(now),
                    updated_at: now,
                }],
            )
            .await?;
            if node.is_none() {
                // The original private seed must still be protected until
                // the exact tracker obligation has been satisfied.
                assert!(
                    !db.queue_withdrawal_repair(
                        &binding.id,
                        &old_hash,
                        attempt.generation,
                        &file_id
                    )
                    .await?
                );
                db.with_conn(|c| {
                    c.execute_batch(
                        "INSERT INTO tracker_snatches(tracker_domain,info_hash,release_title,size_bytes,
                                                     snatched_at,hnr_active,satisfied)
                         SELECT 'fixture.invalid',b.info_hash,b.release_title,s.size_bytes,b.created_at,0,1
                         FROM transfer_bindings b JOIN transfer_file_bindings s ON s.binding_id=b.id
                         WHERE b.id='seed-movie'"
                    ).map_err(|e| MonarrError::Database(e.to_string()))
                }).await?;
            }
            assert!(
                db.queue_withdrawal_repair(&binding.id, &old_hash, attempt.generation, &file_id)
                    .await?
            );
            let intent = db.due_torrent_repairs(true, true).await?.remove(0);
            assert!(mgr.run_torrent_repair(&intent).await?, "{item}");
            assert!(!mgr.run_torrent_repair(&intent).await?);
            let bindings = db.list_transfer_bindings_for_item(item).await?;
            assert_eq!(bindings.len(), 2);
            assert!(bindings.iter().any(|b| b.info_hash == old_hash
                && b.state == TransferBindingState::Seeding
                && !b.blocklisted));
            assert!(bindings
                .iter()
                .any(|b| b.info_hash == new_hash && b.node_ids == binding.node_ids));
            assert_eq!(failed_window_entry_count(&db, item, node).await, 1);
            assert!(db.verified_media_file(&file_id).await?.is_some());
            assert_eq!(library.metadata()?.ino(), download.metadata()?.ino());
            assert_eq!(std::fs::read(&library)?, b"published");
        }
        assert!(calls.load(Ordering::SeqCst) > 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 2);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn w06_torrent_repair_survives_budget_commit_crash_for_tv_and_movie() -> Result<()> {
        let tmp = tempdir()?;
        let path = tmp.path().join("torrent-repair.db");
        let cfg = MediaConfig {
            tv_root: tmp.path().join("tv"),
            movie_root: tmp.path().join("movies"),
            tv_automation_enabled: true,
            movie_automation_enabled: true,
            tv_automation_dry_run: false,
            movie_automation_dry_run: false,
            ..Default::default()
        };
        let xml = r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
            <channel>
            <item><title>Show.Alpha.S01E01.1080p.WEB-DL-GOODGRP</title>
            <guid>tv</guid><link>magnet:?xt=urn:btih:2222222222222222222222222222222222222222</link>
            <size>1048576000</size><torznab:attr name="seeders" value="25" /></item>
            <item><title>Arrival.2016.1080p.WEB-DL-GOODGRP</title>
            <guid>movie</guid><link>magnet:?xt=urn:btih:4444444444444444444444444444444444444444</link>
            <size>4048576000</size><torznab:attr name="seeders" value="25" /></item>
            </channel></rss>"#;
        let (url, calls, _, server) = start_mock_indexer_with_bad_route(xml.into()).await;
        let backend = CrashMockBackend::new();
        let db = Database::open(&path)?;
        seed_tv_fixture(&db, &cfg.tv_root, "show", &[("ep-1", 1)]).await;
        seed_movie_fixture(&db, &cfg.movie_root, "movie").await;
        for (item, node, hash) in [
            ("show", Some("ep-1"), "aa".repeat(20)),
            ("movie", None, "bb".repeat(20)),
        ] {
            let (_, _, plan) = db
                .commit_catalog_failure(
                    None,
                    &hash,
                    item,
                    "failed",
                    "corrupt",
                    true,
                    vec![node.map(str::to_owned)],
                )
                .await?;
            assert_eq!(plan.admitted, 1);
            assert_eq!(failed_window_entry_count(&db, item, node).await, 1);
        }
        drop(db); // Interrupted after the block + budget commit, before the first search.
        let (mgr, db) =
            open_manager_on_file(&path, cfg.clone(), Some(url.clone()), backend.clone()).await;
        let cancel = CancellationToken::new();
        let mut paused = cfg.clone();
        paused.tv_automation_enabled = false;
        paused.movie_automation_dry_run = true;
        mgr.update_media_config(paused);
        assert_eq!(mgr.recover_torrent_repairs(None, &cancel).await?, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(db.due_torrent_repairs(true, true).await?.len(), 2);
        mgr.update_media_config(cfg.clone());
        for kind in [MediaKind::Tv, MediaKind::Movie] {
            let allowed = HashSet::from([kind]);
            assert_eq!(
                mgr.recover_torrent_repairs(Some(&allowed), &cancel).await?,
                1
            );
        }
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 2);
        let count = calls.load(Ordering::SeqCst);
        drop((mgr, db));
        let (mgr, db) = open_manager_on_file(&path, cfg, Some(url), backend.clone()).await;
        assert_eq!(mgr.recover_torrent_repairs(None, &cancel).await?, 0);
        assert_eq!(calls.load(Ordering::SeqCst), count);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 2);
        for (item, node) in [("show", Some("ep-1")), ("movie", None)] {
            assert_eq!(failed_window_entry_count(&db, item, node).await, 1);
            assert_eq!(db.list_transfer_bindings_for_item(item).await?.len(), 1);
        }
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn crash_between_stage1_claim_and_stage2_search_recovers_tv_and_movie_across_two_reopens()
    {
        let dir = tempdir().unwrap();

        // TV crash-window recovery with progress == 1.0 PAR2 failure.
        {
            let db_path = dir.path().join("tv-crash.db");
            let tv_root = dir.path().join("tv");
            let failed_title = "Show.Alpha.S01E01.1080p.WEB-DL-BADGRP";
            let alt_title = "Show.Alpha.S01E01.1080p.WEB-DL-GOODGRP";
            let alt_hash = "2222222222222222222222222222222222222222";
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{failed_title}</title>
      <guid>guid-tv-bad</guid>
      <link>{{{{BASE_URL}}}}/nzb/bad.nzb</link>
      <enclosure url="{{{{BASE_URL}}}}/nzb/bad.nzb" length="1048576000" type="application/x-nzb" />
    </item>
    <item>
      <title>{alt_title}</title>
      <guid>guid-tv-alt</guid>
      <link>magnet:?xt=urn:btih:{alt_hash}</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
            );
            let (url, indexer_calls, bad_fetch_calls, _server) =
                start_mock_indexer_with_bad_route(xml).await;
            let cfg = MediaConfig {
                tv_root: tv_root.clone(),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                ..Default::default()
            };
            let cancel = CancellationToken::new();

            let backend0 = CrashMockBackend::new();
            let (mgr, db) =
                open_manager_on_file(&db_path, cfg.clone(), Some(url.clone()), backend0.clone())
                    .await;
            seed_tv_fixture(&db, &tv_root, "show-crash-tv", &[("ep-1", 1)]).await;
            seed_exhausted_job_with_progress(
                &db,
                "show-crash-tv",
                vec!["ep-1".into()],
                "tv",
                (
                    "nzb-crash-tv-1",
                    "aaaa1111bbbb2222cccc3333dddd4444eeee5555",
                    failed_title,
                ),
                1.0,
            )
            .await;

            // Abort immediately after Stage 1 commit before Stage 2 search.
            let pre_crash = mgr
                .recover_exhausted_video_repairs_abort_after_stage1(None, &cancel)
                .await
                .unwrap();
            assert_eq!(pre_crash, 0);
            assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
            assert_eq!(bad_fetch_calls.load(Ordering::SeqCst), 0);
            assert_eq!(backend0.dispatched.load(Ordering::SeqCst), 0);
            assert_eq!(
                failed_window_entry_count(&db, "show-crash-tv", Some("ep-1")).await,
                1
            );
            assert_eq!(
                db.list_blocklist_entries(Some("show-crash-tv"))
                    .await
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                db.list_grab_history_for_item("show-crash-tv")
                    .await
                    .unwrap()
                    .iter()
                    .filter(|h| h.outcome == "failed"
                        && h.reason.as_deref() == Some("repair_exhausted"))
                    .count(),
                1
            );
            assert_eq!(intent_count(&db).await, 1);
            drop(mgr);
            drop(db);

            // Reopen #1: Stage 2 executes replacement search, skips blocklisted bad release,
            // grabs 1 alternative without double-charging the 24h window.
            let backend1 = CrashMockBackend::new();
            let (mgr1, db1) =
                open_manager_on_file(&db_path, cfg.clone(), Some(url.clone()), backend1.clone())
                    .await;
            let grabbed1 = mgr1
                .recover_exhausted_video_repairs(None, &cancel)
                .await
                .unwrap();
            assert_eq!(grabbed1, 1);
            assert_eq!(bad_fetch_calls.load(Ordering::SeqCst), 0);
            assert_eq!(backend1.dispatched.load(Ordering::SeqCst), 1);
            assert_eq!(
                failed_window_entry_count(&db1, "show-crash-tv", Some("ep-1")).await,
                1
            );
            assert_eq!(intent_count(&db1).await, 0);
            let bindings = db1
                .list_transfer_bindings_for_item("show-crash-tv")
                .await
                .unwrap();
            assert_eq!(
                bindings
                    .iter()
                    .filter(|b| !b.blocklisted && b.info_hash == alt_hash)
                    .count(),
                1
            );
            drop(mgr1);
            drop(db1);

            // Reopen #2: idempotent zero-replay pass.
            let calls_before_reopen2 = indexer_calls.load(Ordering::SeqCst);
            let backend2 = CrashMockBackend::new();
            let (mgr2, db2) =
                open_manager_on_file(&db_path, cfg, Some(url), backend2.clone()).await;
            let grabbed2 = mgr2
                .recover_exhausted_video_repairs(None, &cancel)
                .await
                .unwrap();
            assert_eq!(grabbed2, 0);
            assert_eq!(indexer_calls.load(Ordering::SeqCst), calls_before_reopen2);
            assert_eq!(backend2.dispatched.load(Ordering::SeqCst), 0);
            assert_eq!(intent_count(&db2).await, 0);
        }

        // Movie crash-window recovery with progress == 1.0 PAR2 failure.
        {
            let db_path = dir.path().join("movie-crash.db");
            let movie_root = dir.path().join("movies");
            let failed_title = "Arrival.2016.1080p.WEB-DL-BADGRP";
            let alt_title = "Arrival.2016.1080p.WEB-DL-GOODGRP";
            let alt_hash = "4444444444444444444444444444444444444444";
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{failed_title}</title>
      <guid>guid-mv-bad</guid>
      <link>{{{{BASE_URL}}}}/nzb/bad.nzb</link>
      <enclosure url="{{{{BASE_URL}}}}/nzb/bad.nzb" length="4048576000" type="application/x-nzb" />
    </item>
    <item>
      <title>{alt_title}</title>
      <guid>guid-mv-alt</guid>
      <link>magnet:?xt=urn:btih:{alt_hash}</link>
      <size>4048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
            );
            let (url, indexer_calls, bad_fetch_calls, _server) =
                start_mock_indexer_with_bad_route(xml).await;
            let cfg = MediaConfig {
                movie_root: movie_root.clone(),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                ..Default::default()
            };
            let cancel = CancellationToken::new();

            let backend0 = CrashMockBackend::new();
            let (mgr, db) =
                open_manager_on_file(&db_path, cfg.clone(), Some(url.clone()), backend0.clone())
                    .await;
            seed_movie_fixture(&db, &movie_root, "mv-crash-1").await;
            seed_exhausted_job_with_progress(
                &db,
                "mv-crash-1",
                vec![],
                "movies",
                (
                    "nzb-crash-mv-1",
                    "bbbb1111cccc2222dddd3333eeee4444ffff5555",
                    failed_title,
                ),
                1.0,
            )
            .await;

            let pre_crash = mgr
                .recover_exhausted_video_repairs_abort_after_stage1(None, &cancel)
                .await
                .unwrap();
            assert_eq!(pre_crash, 0);
            assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
            assert_eq!(bad_fetch_calls.load(Ordering::SeqCst), 0);
            assert_eq!(backend0.dispatched.load(Ordering::SeqCst), 0);
            assert_eq!(failed_window_entry_count(&db, "mv-crash-1", None).await, 1);
            assert_eq!(
                db.list_blocklist_entries(Some("mv-crash-1"))
                    .await
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                db.list_grab_history_for_item("mv-crash-1")
                    .await
                    .unwrap()
                    .iter()
                    .filter(|h| h.outcome == "failed"
                        && h.reason.as_deref() == Some("repair_exhausted"))
                    .count(),
                1
            );
            assert_eq!(intent_count(&db).await, 1);
            drop(mgr);
            drop(db);

            // Reopen #1.
            let backend1 = CrashMockBackend::new();
            let (mgr1, db1) =
                open_manager_on_file(&db_path, cfg.clone(), Some(url.clone()), backend1.clone())
                    .await;
            let grabbed1 = mgr1
                .recover_exhausted_video_repairs(None, &cancel)
                .await
                .unwrap();
            assert_eq!(grabbed1, 1);
            assert_eq!(bad_fetch_calls.load(Ordering::SeqCst), 0);
            assert_eq!(backend1.dispatched.load(Ordering::SeqCst), 1);
            assert_eq!(failed_window_entry_count(&db1, "mv-crash-1", None).await, 1);
            assert_eq!(intent_count(&db1).await, 0);
            drop(mgr1);
            drop(db1);

            // Reopen #2.
            let calls_before_reopen2 = indexer_calls.load(Ordering::SeqCst);
            let backend2 = CrashMockBackend::new();
            let (mgr2, db2) =
                open_manager_on_file(&db_path, cfg, Some(url), backend2.clone()).await;
            let grabbed2 = mgr2
                .recover_exhausted_video_repairs(None, &cancel)
                .await
                .unwrap();
            assert_eq!(grabbed2, 0);
            assert_eq!(indexer_calls.load(Ordering::SeqCst), calls_before_reopen2);
            assert_eq!(backend2.dispatched.load(Ordering::SeqCst), 0);
            assert_eq!(intent_count(&db2).await, 0);
        }
    }

    #[tokio::test]
    async fn crash_after_remote_accept_before_receipt_closes_intent_and_imports_once() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db_path = root.join("crash-receipt.db");
        let tv_root = root.join("tv");
        std::fs::create_dir_all(&tv_root).unwrap();
        let downloads_root = root.join("downloads");
        std::fs::create_dir_all(&downloads_root).unwrap();
        let failed_title = "Show.Alpha.S01E01.1080p.WEB-DL-BADGRP";
        let alt_title = "Show.Alpha.S01E01.1080p.WEB-DL-GOODGRP";
        let alt_hash = "6666666666666666666666666666666666666666";
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{alt_title}</title>
      <guid>guid-tv-alt</guid>
      <link>magnet:?xt=urn:btih:{alt_hash}</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
        );
        let (url, indexer_calls, _, _server) = start_mock_indexer_with_bad_route(xml).await;
        let cfg = MediaConfig {
            tv_root: tv_root.clone(),
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            auto_import_on_complete: true,
            ..Default::default()
        };
        let cancel = CancellationToken::new();

        // Seed claimed `video_repair_intents` + reserved `torrent_attempts` (`remote_id = NULL`)
        // whose `monarr-{job_id}` tag was already accepted on mock qBittorrent.
        let save_dir = downloads_root.join("Show.Alpha.S01E01");
        std::fs::create_dir_all(&save_dir).unwrap();
        let media_file = save_dir.join("Show.Alpha.S01E01.1080p.WEB-DL-GOODGRP.mkv");
        let payload = b"verified replacement episode bytes";
        std::fs::write(&media_file, payload).unwrap();

        let backend0 = CrashMockBackend::new();
        let (mgr0, db0) =
            open_manager_on_file(&db_path, cfg.clone(), Some(url.clone()), backend0).await;
        seed_tv_fixture(&db0, &tv_root, "show-rcpt", &[("ep-1", 1)]).await;
        seed_exhausted_job_with_progress(
            &db0,
            "show-rcpt",
            vec!["ep-1".into()],
            "tv",
            (
                "nzb-rcpt-1",
                "cccc1111dddd2222eeee3333ffff4444aaaa5555",
                failed_title,
            ),
            1.0,
        )
        .await;
        assert_eq!(
            mgr0.recover_exhausted_video_repairs_abort_after_stage1(None, &cancel)
                .await
                .unwrap(),
            0
        );
        assert_eq!(intent_count(&db0).await, 1);

        let now = Utc::now();
        let alt_binding = TransferBinding {
            id: "bt-alt-rcpt-1".into(),
            info_hash: alt_hash.into(),
            catalog_item_id: "show-rcpt".into(),
            node_ids: vec!["ep-1".into()],
            indexer_id: Some("mock-torznab".into()),
            release_title: alt_title.into(),
            grab_score: Some(120),
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let attempt = db0
            .reserve_torrent_target(
                TransferBackendKind::Qbittorrent,
                "mock-qb",
                Some("tv".into()),
                &alt_binding,
                false,
            )
            .await
            .unwrap();
        let accepted_info = TransferInfo {
            id: "qb-remote-1".into(),
            info_hash: alt_hash.into(),
            name: alt_title.into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "mock-qb".into(),
            state: TransferState::Seeding,
            category: Some("tv".into()),
            tags: vec![attempt.marker()],
            save_path: downloads_root.clone(),
            content_path: Some(media_file.clone()),
            total_bytes: payload.len() as u64,
            downloaded_bytes: payload.len() as u64,
            progress: 1.0,
            files: vec![TransferFile {
                index: 0,
                path: media_file.clone(),
                size_bytes: payload.len() as u64,
                verified_bytes: payload.len() as u64,
                progress: 1.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        drop(mgr0);
        drop(db0);

        // Reopen #1: repair sees the reserved attempt and closes `video_repair_intents` with 0
        // duplicate searches/adds; `recover_transfer_work` reconciles `accept_torrent` and imports 1 file.
        let backend1 = CrashMockBackend::new();
        backend1.push_transfer(accepted_info.clone());
        let (mgr1, db1) =
            open_manager_on_file(&db_path, cfg.clone(), Some(url.clone()), backend1.clone()).await;
        mgr1.set_storage_media_roots(vec![tv_root.clone()]);
        mgr1.set_storage_download_roots(vec![downloads_root.clone()]);

        assert_eq!(
            mgr1.recover_exhausted_video_repairs(None, &cancel)
                .await
                .unwrap(),
            0
        );
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend1.dispatched.load(Ordering::SeqCst), 0);
        assert_eq!(intent_count(&db1).await, 0);

        assert_eq!(mgr1.recover_transfer_work(None, true).await.unwrap(), 1);
        assert_eq!(
            db1.list_media_files(Some("show-rcpt".into()))
                .await
                .unwrap()
                .len(),
            1
        );
        let attempts1 = db1.torrent_attempts_for_hash(alt_hash).await.unwrap();
        assert_eq!(attempts1.len(), 1);
        assert_eq!(attempts1[0].remote_id.as_deref(), Some("qb-remote-1"));
        drop(mgr1);
        drop(db1);

        // Reopen #2: zero replays.
        let backend2 = CrashMockBackend::new();
        backend2.push_transfer(accepted_info);
        let (mgr2, db2) = open_manager_on_file(&db_path, cfg, Some(url), backend2.clone()).await;
        mgr2.set_storage_media_roots(vec![tv_root]);
        mgr2.set_storage_download_roots(vec![downloads_root]);
        assert_eq!(
            mgr2.recover_exhausted_video_repairs(None, &cancel)
                .await
                .unwrap(),
            0
        );
        assert_eq!(mgr2.recover_transfer_work(None, true).await.unwrap(), 0);
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend2.dispatched.load(Ordering::SeqCst), 0);
        assert_eq!(intent_count(&db2).await, 0);
        assert_eq!(
            db2.list_media_files(Some("show-rcpt".into()))
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn rolling_24h_cap_and_post_claim_negative_controls_across_restart() {
        let dir = tempdir().unwrap();
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let cancel = CancellationToken::new();

        // 1. Rolling 24h 2-attempt cap rejects 3rd failure within 24h.
        {
            let db_path = dir.path().join("cap24h.db");
            let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Show.Alpha.S01E01.1080p.WEB-DL-ALT</title>
      <guid>guid-cap-alt</guid>
      <link>magnet:?xt=urn:btih:7777777777777777777777777777777777777777</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
                .to_string();
            let (url, _, _, _server) = start_mock_indexer_with_bad_route(xml).await;
            let cfg = MediaConfig {
                tv_root: tv_root.clone(),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                ..Default::default()
            };
            let backend = CrashMockBackend::new();
            let (mgr, db) = open_manager_on_file(&db_path, cfg, Some(url), backend.clone()).await;
            seed_tv_fixture(&db, &tv_root, "show-cap", &[("ep-cap", 1)]).await;

            for i in 1..=3 {
                let hash = format!("100000000000000000000000000000000000000{i}");
                let binding_id = format!("nzb-cap-{i}");
                let title = format!("Show.Alpha.S01E01.1080p.BAD{i}");
                seed_exhausted_job_with_progress(
                    &db,
                    "show-cap",
                    vec!["ep-cap".into()],
                    "tv",
                    (&binding_id, &hash, &title),
                    1.0,
                )
                .await;
                if i <= 2 {
                    // Claim into intent and consume via Stage 2 (without leaving active alt binding).
                    assert_eq!(
                        mgr.recover_exhausted_video_repairs_abort_after_stage1(None, &cancel)
                            .await
                            .unwrap(),
                        0
                    );
                    assert_eq!(intent_count(&db).await, 1);
                    let due = db.due_video_repair_intents(false).await.unwrap();
                    let leased = db
                        .claim_video_repair_intent(due[0].clone())
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(db.complete_video_repair_intent(&leased).await.unwrap());
                } else {
                    // 3rd failure within 24h is rejected by Stage 1 cap.
                    assert_eq!(
                        mgr.recover_exhausted_video_repairs(None, &cancel)
                            .await
                            .unwrap(),
                        0
                    );
                    assert_eq!(intent_count(&db).await, 0);
                    assert!(!db
                        .is_release_blocklisted(Some(&hash), &title)
                        .await
                        .unwrap());
                }
            }
            assert_eq!(
                failed_window_entry_count(&db, "show-cap", Some("ep-cap")).await,
                2
            );
            assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
        }

        // 2. Missing root after claim defers without second charge and recovers once root returns.
        {
            let db_path = dir.path().join("root-remount.db");
            let remount_tv_root = dir.path().join("tv-remount");
            let failed_title = "Show.Alpha.S01E01.1080p.WEB-DL-BADROOT";
            let alt_title = "Show.Alpha.S01E01.1080p.WEB-DL-GOODROOT";
            let alt_hash = "8888888888888888888888888888888888888888";
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{alt_title}</title>
      <guid>guid-root-alt</guid>
      <link>magnet:?xt=urn:btih:{alt_hash}</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
            );
            let (url, indexer_calls, _, _server) = start_mock_indexer_with_bad_route(xml).await;
            let cfg = MediaConfig {
                tv_root: remount_tv_root.clone(),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                ..Default::default()
            };
            let backend0 = CrashMockBackend::new();
            let (mgr0, db0) =
                open_manager_on_file(&db_path, cfg.clone(), Some(url.clone()), backend0).await;
            seed_tv_fixture(&db0, &remount_tv_root, "show-remount", &[("ep-r1", 1)]).await;
            seed_exhausted_job_with_progress(
                &db0,
                "show-remount",
                vec!["ep-r1".into()],
                "tv",
                (
                    "nzb-remount-1",
                    "dddd1111eeee2222ffff3333aaaa4444bbbb5555",
                    failed_title,
                ),
                1.0,
            )
            .await;
            assert_eq!(
                mgr0.recover_exhausted_video_repairs_abort_after_stage1(None, &cancel)
                    .await
                    .unwrap(),
                0
            );
            assert_eq!(
                failed_window_entry_count(&db0, "show-remount", Some("ep-r1")).await,
                1
            );
            drop(mgr0);
            drop(db0);

            // Simulate root unmount across restart.
            std::fs::remove_dir_all(&remount_tv_root).unwrap();
            let backend1 = CrashMockBackend::new();
            let (mgr1, db1) =
                open_manager_on_file(&db_path, cfg.clone(), Some(url.clone()), backend1.clone())
                    .await;
            assert_eq!(
                mgr1.recover_exhausted_video_repairs(None, &cancel)
                    .await
                    .unwrap(),
                0
            );
            assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
            assert_eq!(backend1.dispatched.load(Ordering::SeqCst), 0);
            assert_eq!(intent_count(&db1).await, 1);
            assert_eq!(
                failed_window_entry_count(&db1, "show-remount", Some("ep-r1")).await,
                1
            );
            let deferred_due = db1.due_video_repair_intents(true).await.unwrap();
            assert_eq!(deferred_due.len(), 1);
            assert_eq!(deferred_due[0].failures, 1);
            drop(mgr1);
            drop(db1);

            // Remount root and advance past deferral window across restart -> recovers cleanly.
            std::fs::create_dir_all(remount_tv_root.join("Show-show-remount")).unwrap();
            let backend2 = CrashMockBackend::new();
            let (mgr2, db2) =
                open_manager_on_file(&db_path, cfg, Some(url), backend2.clone()).await;
            db2.with_conn(|conn| {
                conn.execute("UPDATE video_repair_intents SET due_ms = 0", [])
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
            assert_eq!(
                mgr2.recover_exhausted_video_repairs(None, &cancel)
                    .await
                    .unwrap(),
                1
            );
            assert_eq!(backend2.dispatched.load(Ordering::SeqCst), 1);
            assert_eq!(intent_count(&db2).await, 0);
            assert_eq!(
                failed_window_entry_count(&db2, "show-remount", Some("ep-r1")).await,
                1
            );
        }

        // 3. Post-claim negative-control mutations across restart produce 0 unauthorized grabs.
        {
            let db_path = dir.path().join("neg-controls.db");
            let neg_tv_root = tv_root.join("neg");
            let neg_mv_root = movie_root.join("neg");
            let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Show.Alpha.S01E01.1080p.WEB-DL-ALT</title>
      <guid>guid-neg-tv</guid>
      <link>magnet:?xt=urn:btih:9999999999999999999999999999999999999999</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
    <item>
      <title>Arrival.2016.1080p.WEB-DL-ALT</title>
      <guid>guid-neg-mv</guid>
      <link>magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa</link>
      <size>4048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
                .to_string();
            let (url, indexer_calls, _, _server) = start_mock_indexer_with_bad_route(xml).await;
            let cfg = MediaConfig {
                tv_root: neg_tv_root.clone(),
                movie_root: neg_mv_root.clone(),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                ..Default::default()
            };
            let backend0 = CrashMockBackend::new();
            let (mgr0, db0) =
                open_manager_on_file(&db_path, cfg.clone(), Some(url.clone()), backend0).await;

            // Seed TV episodes for negative controls + one ambiguous pack.
            seed_tv_fixture(
                &db0,
                &neg_tv_root,
                "show-neg-ctl",
                &[
                    ("neg-ep-unmon", 1),
                    ("neg-ep-req", 2),
                    ("neg-ep-hnr", 3),
                    ("neg-ep-stale", 4),
                    ("neg-ep-pack1", 5),
                    ("neg-ep-pack2", 6),
                ],
            )
            .await;
            seed_movie_fixture(&db0, &neg_mv_root, "mv-neg-dual").await;
            seed_movie_fixture(&db0, &neg_mv_root, "mv-neg-edition").await;
            seed_movie_fixture(&db0, &neg_mv_root, "mv-neg-competing").await;

            // Unclaimed multi-episode pack must never be claimed or grabbed.
            seed_exhausted_job_with_progress(
                &db0,
                "show-neg-ctl",
                vec!["neg-ep-pack1".into(), "neg-ep-pack2".into()],
                "tv",
                (
                    "nzb-neg-pack",
                    "1111000011110000111100001111000011110000",
                    "Show.Alpha.S01.1080p.PACK",
                ),
                1.0,
            )
            .await;

            let claimed_cases = [
                (
                    "show-neg-ctl",
                    vec!["neg-ep-unmon".into()],
                    "tv",
                    "nzb-neg-unmon",
                    "2222000022220000222200002222000022220000",
                    "Show.Alpha.S01E01.BAD",
                ),
                (
                    "show-neg-ctl",
                    vec!["neg-ep-req".into()],
                    "tv",
                    "nzb-neg-req",
                    "3333000033330000333300003333000033330000",
                    "Show.Alpha.S01E02.BAD",
                ),
                (
                    "show-neg-ctl",
                    vec!["neg-ep-hnr".into()],
                    "tv",
                    "nzb-neg-hnr",
                    "4444000044440000444400004444000044440000",
                    "Show.Alpha.S01E03.BAD",
                ),
                (
                    "show-neg-ctl",
                    vec!["neg-ep-stale".into()],
                    "tv",
                    "nzb-neg-stale",
                    "5555000055550000555500005555000055550000",
                    "Show.Alpha.S01E04.BAD",
                ),
                (
                    "mv-neg-dual",
                    vec![],
                    "movies",
                    "nzb-neg-dual",
                    "6666000066660000666600006666000066660000",
                    "Arrival.2016.1080p.BAD1",
                ),
                (
                    "mv-neg-edition",
                    vec![],
                    "movies",
                    "nzb-neg-edition",
                    "7777000077770000777700007777000077770000",
                    "Arrival.2016.1080p.BAD2",
                ),
                (
                    "mv-neg-competing",
                    vec![],
                    "movies",
                    "nzb-neg-competing",
                    "8888000088880000888800008888000088880000",
                    "Arrival.2016.1080p.BAD3",
                ),
            ];
            for (item_id, nodes, cat, bind_id, hash, title) in claimed_cases {
                let gen = seed_exhausted_job_with_progress(
                    &db0,
                    item_id,
                    nodes,
                    cat,
                    (bind_id, hash, title),
                    1.0,
                )
                .await;
                let listed = db0.list_exhausted_video_repairs().await.unwrap();
                let (_, b) = listed.iter().find(|(_, b)| b.id == bind_id).unwrap();
                assert!(db0
                    .claim_exhausted_video_repair(&gen, b, Utc::now())
                    .await
                    .unwrap());
            }
            assert_eq!(intent_count(&db0).await, 7);

            db0.upsert_catalog_node(&CatalogNode {
                id: "ed-node-1".into(),
                catalog_item_id: "mv-neg-edition".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Edition,
                index_number: None,
                secondary_index: None,
                title: "Directors Cut".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();

            // Apply post-claim negative-control mutations.
            let now_rfc = Utc::now().to_rfc3339();
            let target_hash = "0".repeat(64);
            db0.with_conn(move |conn| {
                // 1) Revoked monitoring.
                conn.execute(
                    "UPDATE catalog_nodes SET monitored = 0 WHERE id = 'neg-ep-unmon'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                // 2) Request-owned job.
                conn.execute(
                    "INSERT INTO request_reservations(request_id, principal_kind, principal, fingerprint, provision, created_at, updated_at)
                     VALUES('req-neg', 'label', 'test', 'fp-neg', 'pending', ?1, ?1)",
                    [&now_rfc],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO request_approvals(request_id, revision, actor_kind, actor_id, account_revision, target_hash, override_exclusion, state, prior_provision, updated_at)
                     VALUES('req-neg', 'rev-neg', 'service', 'svc', NULL, ?1, 0, 'dispatched', 'none', ?2)",
                    [&target_hash, &now_rfc],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO request_provision_jobs(binding_id, request_id, revision, protocol, instance_id, info_hash, catalog_item_id, catalog_created_at, session_id, generation)
                     VALUES('nzb-neg-req', 'req-neg', 'rev-neg', 'usenet', 'usenet', '3333000033330000333300003333000033330000', 'show-neg-ctl', ?1, 'sess-neg', 'gen-1')",
                    [&now_rfc],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                // 3) HnR-protected seed.
                conn.execute(
                    "UPDATE transfer_bindings SET hnr_protected = 1 WHERE id = 'nzb-neg-hnr'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                // 4) Dual-version movie flag.
                conn.execute(
                    "UPDATE catalog_items SET metadata_json = json_set(metadata_json, '$.allow_dual_version', json('true')) WHERE id = 'mv-neg-dual'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                // 5) Competing movie edition transfer binding.
                conn.execute(
                    "INSERT INTO transfer_bindings(id, info_hash, catalog_item_id, node_ids_json, release_title, grab_explanation_json, state, created_at, updated_at)
                     VALUES('bt-competing-ed', '9999000099990000999900009999000099990000', 'mv-neg-competing', '[]', 'Arrival.2016.Directors.Cut.1080p', '{}', 'downloading', ?1, ?1)",
                    [&now_rfc],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                Ok(())
            })
            .await
            .unwrap();
            // 7) Stale generation (removed usenet job).
            db0.remove_usenet_job("5555000055550000555500005555000055550000")
                .await
                .unwrap();

            drop(mgr0);
            drop(db0);

            // Reopen after mutations: 0 unauthorized grabs, 0 indexer calls, all invalid intents closed.
            let backend1 = CrashMockBackend::new();
            let (mgr1, db1) =
                open_manager_on_file(&db_path, cfg, Some(url), backend1.clone()).await;
            assert_eq!(
                mgr1.recover_exhausted_video_repairs(None, &cancel)
                    .await
                    .unwrap(),
                0
            );
            assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
            assert_eq!(backend1.dispatched.load(Ordering::SeqCst), 0);
            assert_eq!(intent_count(&db1).await, 0);
        }
    }
}
