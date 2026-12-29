#[allow(unused_imports)]
use super::*;

impl MonarrRuntime {
    #[inline]
    pub(super) fn gate(&self, id: ModuleId) -> Result<()> {
        self.registry.require_enabled(id)
    }

    #[inline]
    pub(super) fn gate_any(&self, ids: &[ModuleId]) -> Result<()> {
        self.registry.require_any_enabled(ids)
    }

    pub(super) fn gate_media_kind(&self, kind: Option<MediaKind>) -> Result<()> {
        match kind {
            Some(k) => self.gate(k.catalog_module()?),
            None => self.gate_any(&[
                ModuleId::MediaTv,
                ModuleId::MediaMovies,
                ModuleId::MediaFeeds,
                ModuleId::MediaMusic,
                ModuleId::MediaBooks,
                ModuleId::MediaIllustrated,
            ]),
        }
    }

    pub(super) async fn gate_catalog_item(&self, item_id: &str) -> Result<()> {
        match self.db.get_catalog_item(item_id).await? {
            Some(item) => self.gate(item.kind.catalog_module()?),
            None => self.gate_media_kind(None),
        }
    }

    #[allow(dead_code)]
    pub(super) fn gate_arr_domain(&self, domain: &str) -> Result<()> {
        let lower = domain.trim().to_ascii_lowercase();
        match lower.as_str() {
            "radarr" | "movie" | "movies" => self.gate(ModuleId::MediaMovies),
            "sonarr" | "tv" | "series" => self.gate(ModuleId::MediaTv),
            _ => self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies]),
        }
    }

    pub async fn register_core_task(
        &self,
        name: &'static str,
        handle: tokio::task::JoinHandle<()>,
    ) {
        let mut guard = self.core_tasks.lock().await;
        guard.retain(|(_, h)| !h.is_finished());
        guard.push((name, handle));
    }

    /// Stop the runtime but leave storage available to callers such as CLI commands.
    pub async fn shutdown(&self, budget: std::time::Duration) -> ShutdownSummary {
        self.shutdown_inner(budget, false).await
    }

    /// Final daemon stop. Both database writers must finish and close, even if
    /// another task still holds a clone of the runtime.
    pub async fn shutdown_for_exit(&self, budget: std::time::Duration) -> ShutdownSummary {
        self.shutdown_inner(budget, true).await
    }

    async fn shutdown_inner(
        &self,
        budget: std::time::Duration,
        close_databases: bool,
    ) -> ShutdownSummary {
        let started = std::time::Instant::now();
        let total_budget = budget
            .min(std::time::Duration::from_secs(16))
            .max(std::time::Duration::from_secs(1));
        let overall_deadline = tokio::time::Instant::now() + total_budget;

        let modules_budget = total_budget.mul_f64(11.0 / 16.0);
        let core_budget = total_budget.mul_f64(3.0 / 16.0);
        // The last eighth belongs to the two SQLite writers, even if a
        // defensive Swarm checkpoint or a core task runs out of time.
        let drain_deadline = overall_deadline - total_budget.mul_f64(2.0 / 16.0);

        // LOW-SYS-1: Stop postprocess job intake at the start of Phase 1 so active
        // jobs drain concurrently with module shutdown (~13.1s total window at 15s)
        // instead of starting their 10s drain inside Phase 2's 2.8s tail.
        #[cfg(any(
            feature = "mediaserver",
            feature = "media-subtitles",
            feature = "media-feeds",
            feature = "collections",
            feature = "transcode",
            feature = "integrity"
        ))]
        self.postprocess_worker.stop_intake();

        // Phase 1: Stop all registered modules cleanly.
        self.registry.shutdown_all(modules_budget).await;

        // Defensive bounded 8s drain + WAL truncate for Swarm (idempotent if already closed by Module::run).
        #[cfg(feature = "swarm")]
        {
            // Keep the core task budget too. Swarm imposes a 200 ms minimum
            // internally, so enforce the actual cutoff around its future.
            let swarm_deadline = drain_deadline - core_budget;
            let swarm_rem = swarm_deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(std::time::Duration::from_secs(
                    monarr_swarm::DEFAULT_SWARM_SHUTDOWN_DRAIN_SECS,
                ));
            if tokio::time::timeout_at(swarm_deadline, self.swarm.shutdown_graceful(swarm_rem))
                .await
                .is_err()
            {
                warn!("Swarm checkpoint exceeded the module shutdown deadline");
            }
        }

        // Phase 2: Cancel and drain all non-module core background tasks before WAL truncation.
        self.core_cancel.cancel();
        let tasks = {
            let mut guard = self.core_tasks.lock().await;
            std::mem::take(&mut *guard)
        };
        let core_deadline = (tokio::time::Instant::now() + core_budget).min(drain_deadline);
        let mut core_tasks_drained = 0usize;
        let mut core_tasks_aborted = 0usize;
        for (name, mut handle) in tasks {
            match tokio::time::timeout_at(core_deadline, &mut handle).await {
                Ok(Ok(())) => core_tasks_drained += 1,
                Ok(Err(error)) => {
                    warn!(task = name, %error, "core background task ended unexpectedly");
                    core_tasks_aborted += 1;
                }
                Err(_) => {
                    warn!(
                        task = name,
                        "core background task exceeded the shutdown deadline"
                    );
                    handle.abort();
                    core_tasks_aborted += 1;
                }
            }
        }

        // These writers use separate files and queues. Give both the remaining
        // time, including when one of them stalls. Never extend the deadline for
        // each late task or wait for the last runtime handle to be dropped.
        let telemetry = async {
            if close_databases {
                self.telemetry_db.close_for_shutdown().await
            } else {
                self.telemetry_db.flush().await
            }
        };
        let primary = async {
            if close_databases {
                self.db.close_for_shutdown().await
            } else {
                self.db.checkpoint_truncate().await
            }
        };
        let (telemetry, primary) = tokio::join!(
            tokio::time::timeout_at(overall_deadline, telemetry),
            tokio::time::timeout_at(overall_deadline, primary),
        );
        let telemetry_flushed = match telemetry {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                warn!(%error, "telemetry database did not finish saving on shutdown");
                false
            }
            Err(_) => {
                warn!("telemetry database shutdown timed out");
                false
            }
        };
        let wal_checkpoint = match primary {
            Ok(Ok(result @ (busy, log, checkpointed))) => {
                if busy != 0 || checkpointed < log {
                    warn!(
                        busy,
                        log, checkpointed, "SQLite checkpoint incomplete on shutdown"
                    );
                }
                Some(result)
            }
            Ok(Err(error)) => {
                warn!(%error, "main database did not finish saving on shutdown");
                None
            }
            Err(_) => {
                warn!("main database shutdown timed out");
                None
            }
        };

        ShutdownSummary {
            core_tasks_drained,
            core_tasks_aborted,
            telemetry_flushed,
            wal_checkpoint,
            elapsed: started.elapsed(),
        }
    }

    pub(crate) async fn apply_module_toggle(
        &self,
        id: ModuleId,
        enabled: bool,
    ) -> Result<ModuleDescriptor> {
        let desc = self.registry.set_enabled(id, enabled).await?;
        {
            let mut cfg = self.config.write().await;
            cfg.modules.set_enabled(id, enabled);
        }
        #[cfg(all(feature = "plex", any(feature = "media-tv", feature = "media-movies")))]
        if id == ModuleId::Plex {
            self.media.set_plex_handled_externally(enabled);
        }
        #[cfg(feature = "usenet")]
        if id == ModuleId::Usenet {
            if enabled {
                self.usenet.register(&self.transfers).await;
            } else {
                self.transfers
                    .unregister_backend_kind(monarr_core::TransferBackendKind::Usenet)
                    .await;
            }
        }
        #[cfg(feature = "bt-external")]
        if id == ModuleId::BtExternal {
            let cfg = self.config.read().await.clone();
            self.reconcile_external_transfer_backends(&cfg).await?;
        }
        #[cfg(feature = "swarm")]
        if id == ModuleId::Swarm {
            if enabled {
                let backend = self.swarm.ensure_opened().await?;
                #[cfg(any(
                    feature = "bt-external",
                    feature = "usenet",
                    feature = "crossseed",
                    feature = "guardian",
                    feature = "media-library"
                ))]
                self.transfers.register_swarm_backend(backend).await?;
                #[cfg(not(any(
                    feature = "bt-external",
                    feature = "usenet",
                    feature = "crossseed",
                    feature = "guardian",
                    feature = "media-library"
                )))]
                let _ = backend;
            } else {
                #[cfg(any(
                    feature = "bt-external",
                    feature = "usenet",
                    feature = "crossseed",
                    feature = "guardian",
                    feature = "media-library"
                ))]
                self.transfers
                    .unregister_backend_kind(monarr_core::TransferBackendKind::MonarrSwarm)
                    .await;
                self.swarm
                    .shutdown_graceful(std::time::Duration::from_secs(
                        monarr_swarm::DEFAULT_SWARM_SHUTDOWN_DRAIN_SECS,
                    ))
                    .await;
            }
        }
        #[cfg(all(feature = "media-feeds", feature = "mediaserver"))]
        if id == ModuleId::MediaFeeds && !enabled {
            self.mediaserver.revalidate_active_feed_sessions().await;
        }
        Ok(desc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(feature = "media-music", feature = "media-books"))]
    fn assert_hidden_not_found_matches_missing(
        hidden_err: &MonarrError,
        hidden_id: &str,
        missing_err: &MonarrError,
        missing_id: &str,
    ) {
        match (hidden_err, missing_err) {
            (MonarrError::NotFound(hidden_msg), MonarrError::NotFound(missing_msg)) => {
                let normalized_hidden = hidden_msg.replace(hidden_id, "<id>");
                let normalized_missing = missing_msg.replace(missing_id, "<id>");
                assert_eq!(
                    normalized_hidden, normalized_missing,
                    "hidden item NotFound payload must match missing item payload without leaking row existence"
                );
                assert_eq!(
                    hidden_err.to_string().replace(hidden_id, "<id>"),
                    missing_err.to_string().replace(missing_id, "<id>"),
                    "hidden item Display output must match missing item Display output"
                );
                assert_eq!(
                    hidden_msg,
                    &format!("catalog item '{hidden_id}' not found"),
                    "unexpected NotFound payload format"
                );
                let lower = normalized_hidden.to_ascii_lowercase();
                assert!(
                    !lower.contains("adult")
                        && !lower.contains("restricted")
                        && !lower.contains("policy"),
                    "sanitized NotFound payload must not leak restricted scope: {hidden_msg}"
                );
            }
            _ => panic!(
                "expected both errors to be MonarrError::NotFound, got hidden={hidden_err:?}, missing={missing_err:?}"
            ),
        }
    }

    #[cfg(any(feature = "media-music", feature = "media-books"))]
    async fn seed_legacy_restricted_item(
        db: &Database,
        root_path: std::path::PathBuf,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        let restricted = CatalogItem {
            id: "adult:hidden".to_string(),
            kind: MediaKind::Adult,
            title: "Hidden Restricted".to_string(),
            year: None,
            external_id: None,
            monitored: false,
            quality_profile: "default".to_string(),
            root_path,
            status: "missing".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let err = db
            .upsert_catalog_item(&restricted)
            .await
            .expect_err("upsert_catalog_item must block restricted kind");
        assert!(matches!(err, MonarrError::Policy(_)));

        let id = restricted.id;
        let kind = restricted.kind.as_str().to_string();
        let title = restricted.title;
        let year = restricted.year.map(i64::from);
        let external_id = restricted.external_id;
        let monitored = i64::from(restricted.monitored);
        let quality_profile = restricted.quality_profile;
        let root_path = restricted.root_path.to_string_lossy().into_owned();
        let status = restricted.status;
        let metadata_json = serde_json::to_string(&restricted.metadata_json)
            .expect("serialize restricted metadata_json");
        let created_at = restricted.created_at.to_rfc3339();
        let updated_at = restricted.updated_at.to_rfc3339();
        db.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "INSERT INTO catalog_items (
                        id, kind, title, year, external_id, monitored,
                        quality_profile, root_path, status, metadata_json,
                        created_at, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            stmt.execute(monarr_db::rusqlite::params![
                id,
                kind,
                title,
                year,
                external_id,
                monitored,
                quality_profile,
                root_path,
                status,
                metadata_json,
                created_at,
                updated_at,
            ])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .expect("seed legacy restricted item");
    }

    #[test]
    fn media_kind_module_routes_music_to_media_music() {
        assert_eq!(
            MediaKind::Music.catalog_module().ok(),
            Some(ModuleId::MediaMusic)
        );
        assert_eq!(
            MediaKind::Book.catalog_module().ok(),
            Some(ModuleId::MediaBooks)
        );
        assert_eq!(
            MediaKind::Audiobook.catalog_module().ok(),
            Some(ModuleId::MediaBooks)
        );
        assert_eq!(
            MediaKind::Comic.catalog_module().ok(),
            Some(ModuleId::MediaIllustrated)
        );
        assert_eq!(
            MediaKind::Manga.catalog_module().ok(),
            Some(ModuleId::MediaIllustrated)
        );
        assert!(matches!(
            MediaKind::Adult.catalog_module(),
            Err(MonarrError::Policy(_))
        ));
    }

    #[cfg(all(
        feature = "media-music",
        any(feature = "media-tv", feature = "media-movies")
    ))]
    #[tokio::test]
    async fn music_only_catalog_gates_allow_music_and_fail_closed_for_disabled_and_restricted_domains(
    ) {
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

        let tmp = TempDirGuard::new("monarr-music-only-catalog");
        let music_root = tmp.0.join("music");
        std::fs::create_dir_all(&music_root).expect("create music root");

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.music_catalog = true;
        cfg.modules.media_tv = false;
        cfg.modules.media_movies = false;
        cfg.modules.media_feeds = false;
        cfg.storage.media_roots = vec![music_root.clone()];
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let now = chrono::Utc::now();
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "tv:disabled".to_string(),
                kind: MediaKind::Tv,
                title: "Disabled TV".to_string(),
                year: Some(2022),
                external_id: Some("tvdb:1".to_string()),
                monitored: true,
                quality_profile: "default".to_string(),
                root_path: tmp.0.join("tv"),
                status: "missing".to_string(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("seed disabled tv item");
        seed_legacy_restricted_item(&rt.db, tmp.0.join("adult"), now).await;

        // Music-only add succeeds, while TV, movie, and restricted kinds fail closed.
        let music_item = rt
            .add_library_item(json!({
                "kind": "music",
                "title": "Radiohead",
                "root_path": music_root,
            }))
            .await
            .expect("add music item");
        assert_eq!(music_item.kind, MediaKind::Music);

        let tv_add = rt
            .add_library_item(json!({ "kind": "tv", "title": "Severance" }))
            .await
            .expect_err("tv add must fail closed when media-tv disabled");
        assert!(matches!(
            tv_add,
            MonarrError::ModuleDisabled(ModuleId::MediaTv)
        ));

        let movie_add = rt
            .add_library_item(json!({ "kind": "movie", "title": "Inception" }))
            .await
            .expect_err("movie add must fail closed when media-movies disabled");
        assert!(matches!(
            movie_add,
            MonarrError::ModuleDisabled(ModuleId::MediaMovies)
        ));

        let adult_add = rt
            .add_library_item(json!({ "kind": "adult", "title": "Hidden" }))
            .await
            .expect_err("restricted kind must fail closed");
        assert!(matches!(adult_add, MonarrError::Policy(_)));

        // list_library(None) and list_library(Some(Music)) succeed, keeping TV/restricted hidden.
        let all = rt
            .list_library(None)
            .await
            .expect("list_library(None) must succeed with music_catalog enabled");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, music_item.id);

        let music_only = rt
            .list_library(Some(MediaKind::Music))
            .await
            .expect("list_library(Music) must succeed");
        assert_eq!(music_only.len(), 1);
        assert_eq!(music_only[0].id, music_item.id);

        let tv_list = rt
            .list_library(Some(MediaKind::Tv))
            .await
            .expect_err("list_library(Tv) must fail closed");
        assert!(matches!(
            tv_list,
            MonarrError::ModuleDisabled(ModuleId::MediaTv)
        ));

        let adult_list = rt
            .list_library(Some(MediaKind::Adult))
            .await
            .expect_err("list_library(Adult) must fail closed");
        assert!(matches!(adult_list, MonarrError::Policy(_)));

        // Node add, update, and exact lookups work for Music and fail closed for disabled TV.
        let node = rt
            .add_library_node(
                &music_item.id,
                json!({ "node_kind": "album", "title": "OK Computer" }),
            )
            .await
            .expect("add_library_node for music item");
        assert_eq!(node["title"], "OK Computer");

        let tv_node = rt
            .add_library_node(
                "tv:disabled",
                json!({ "node_kind": "episode", "title": "Ep 1" }),
            )
            .await
            .expect_err("add_library_node for disabled tv item must fail closed");
        assert!(matches!(
            tv_node,
            MonarrError::ModuleDisabled(ModuleId::MediaTv)
        ));

        let mut events_rx = rt.events.subscribe();
        let adult_node = rt
            .add_library_node(
                "adult:hidden",
                json!({ "node_kind": "scene", "title": "Hidden" }),
            )
            .await
            .expect_err("add_library_node for legacy restricted item must return NotFound");
        let missing_node = rt
            .add_library_node(
                "missing:id",
                json!({ "node_kind": "scene", "title": "Hidden" }),
            )
            .await
            .expect_err("add_library_node for missing item must return NotFound");
        assert_hidden_not_found_matches_missing(
            &adult_node,
            "adult:hidden",
            &missing_node,
            "missing:id",
        );
        assert!(
            rt.db
                .list_catalog_nodes("adult:hidden")
                .await
                .expect("list_catalog_nodes for hidden item")
                .is_empty(),
            "denied hidden node write must not mutate catalog_nodes"
        );
        assert!(
            events_rx.try_recv().is_err(),
            "denied hidden node write must not emit events"
        );

        let updated = rt
            .update_library_item(&music_item.id, json!({ "monitored": false }))
            .await
            .expect("update_library_item for music item");
        assert_eq!(updated["monitored"], false);

        let tv_update = rt
            .update_library_item("tv:disabled", json!({ "monitored": false }))
            .await
            .expect_err("update_library_item for disabled tv item must fail closed");
        assert!(matches!(
            tv_update,
            MonarrError::ModuleDisabled(ModuleId::MediaTv)
        ));

        let adult_update = rt
            .update_library_item("adult:hidden", json!({ "monitored": false }))
            .await
            .expect_err("update_library_item for legacy restricted item must return NotFound");
        let missing_update = rt
            .update_library_item("missing:id", json!({ "monitored": false }))
            .await
            .expect_err("update_library_item for missing item must return NotFound");
        assert_hidden_not_found_matches_missing(
            &adult_update,
            "adult:hidden",
            &missing_update,
            "missing:id",
        );

        rt.library_item_nodes(&music_item.id)
            .await
            .expect("library_item_nodes for music item");
        let adult_nodes = rt
            .library_item_nodes("adult:hidden")
            .await
            .expect("library_item_nodes for hidden item should match missing item");
        let missing_nodes = rt
            .library_item_nodes("missing:id")
            .await
            .expect("library_item_nodes for missing item should return empty list");
        assert_eq!(adult_nodes, json!([]));
        assert_eq!(adult_nodes, missing_nodes);

        let mut events_rx = rt.events.subscribe();
        let adult_node = rt
            .add_library_node(
                "adult:hidden",
                json!({ "node_kind": "chapter", "title": "Hidden" }),
            )
            .await
            .expect_err("add_library_node for legacy restricted item must return NotFound");
        let missing_node = rt
            .add_library_node(
                "missing:id",
                json!({ "node_kind": "chapter", "title": "Hidden" }),
            )
            .await
            .expect_err("add_library_node for missing item must return NotFound");
        assert_hidden_not_found_matches_missing(
            &adult_node,
            "adult:hidden",
            &missing_node,
            "missing:id",
        );
        assert!(
            rt.db
                .list_catalog_nodes("adult:hidden")
                .await
                .expect("list_catalog_nodes for hidden item")
                .is_empty(),
            "denied hidden node write must not mutate catalog_nodes"
        );
        assert!(
            events_rx.try_recv().is_err(),
            "denied hidden node write must not emit events"
        );

        rt.library_item_provenance(&music_item.id)
            .await
            .expect("library_item_provenance for music item");

        let tv_lookup = rt
            .library_item_provenance("tv:disabled")
            .await
            .expect_err("exact lookup for disabled tv item must fail closed");
        assert!(matches!(
            tv_lookup,
            MonarrError::ModuleDisabled(ModuleId::MediaTv)
        ));

        let adult_lookup = rt
            .library_item_provenance("adult:hidden")
            .await
            .expect_err("exact lookup for legacy restricted item must return NotFound");
        let missing_lookup = rt
            .library_item_provenance("missing:id")
            .await
            .expect_err("missing item lookup should return NotFound");
        assert_hidden_not_found_matches_missing(
            &adult_lookup,
            "adult:hidden",
            &missing_lookup,
            "missing:id",
        );

        // Mutation lock must still block music mutations.
        rt.config.write().await.general.lock_runtime_mutations = true;
        let locked_add = rt
            .add_library_item(json!({ "kind": "music", "title": "Portishead" }))
            .await
            .expect_err("mutation lock must block music add");
        assert!(matches!(locked_add, MonarrError::Policy(_)));

        let locked_node = rt
            .add_library_node(
                &music_item.id,
                json!({ "node_kind": "album", "title": "Dummy" }),
            )
            .await
            .expect_err("mutation lock must block music node add");
        assert!(matches!(locked_node, MonarrError::Policy(_)));

        let locked_update = rt
            .update_library_item(&music_item.id, json!({ "monitored": true }))
            .await
            .expect_err("mutation lock must block music update");
        assert!(matches!(locked_update, MonarrError::Policy(_)));

        rt.shutdown(std::time::Duration::from_secs(3)).await;
    }

    #[cfg(feature = "media-books")]
    #[tokio::test]
    async fn reading_catalog_books_only_gates_allow_book_and_audiobook_and_fail_closed_for_illustrated_and_adult(
    ) {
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

        let tmp = TempDirGuard::new("monarr-reading-books-only");
        let books_root = tmp.0.join("books");
        std::fs::create_dir_all(&books_root).expect("create books root");

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.book_catalog = true;
        cfg.modules.illustrated_catalog = false;
        cfg.modules.music_catalog = false;
        cfg.modules.media_tv = false;
        cfg.modules.media_movies = false;
        cfg.modules.media_feeds = false;
        cfg.storage.media_roots = vec![books_root.clone()];
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let now = chrono::Utc::now();
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "illustrated:disabled".to_string(),
                kind: MediaKind::Comic,
                title: "Disabled Comic".to_string(),
                year: Some(2020),
                external_id: None,
                monitored: false,
                quality_profile: "default".to_string(),
                root_path: tmp.0.join("comics"),
                status: "missing".to_string(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("seed disabled comic");
        seed_legacy_restricted_item(&rt.db, tmp.0.join("adult"), now).await;

        let book_item = rt
            .add_library_item(json!({
                "kind": "book",
                "title": "Dune",
                "root_path": books_root,
            }))
            .await
            .expect("add book item");
        assert_eq!(book_item.kind, MediaKind::Book);

        let audiobook_item = rt
            .add_library_item(json!({
                "kind": "audiobook",
                "title": "Project Hail Mary",
                "root_path": books_root,
            }))
            .await
            .expect("add audiobook item");
        assert_eq!(audiobook_item.kind, MediaKind::Audiobook);

        let comic_add = rt
            .add_library_item(json!({ "kind": "comic", "title": "Saga" }))
            .await
            .expect_err("comic add must fail closed when media-illustrated is inactive");
        assert!(matches!(
            comic_add,
            MonarrError::ModuleDisabled(ModuleId::MediaIllustrated)
                | MonarrError::ModuleNotCompiled(ModuleId::MediaIllustrated)
        ));

        let adult_add = rt
            .add_library_item(json!({ "kind": "adult", "title": "Hidden" }))
            .await
            .expect_err("restricted kind must fail closed");
        assert!(matches!(adult_add, MonarrError::Policy(_)));

        let all = rt
            .list_library(None)
            .await
            .expect("list_library(None) must succeed with book_catalog enabled");
        assert_eq!(all.len(), 2);
        assert!(all
            .iter()
            .all(|item| item.id != "adult:hidden" && item.id != "illustrated:disabled"));

        let comic_list = rt
            .list_library(Some(MediaKind::Comic))
            .await
            .expect_err("list_library(Comic) must fail closed");
        assert!(matches!(
            comic_list,
            MonarrError::ModuleDisabled(ModuleId::MediaIllustrated)
                | MonarrError::ModuleNotCompiled(ModuleId::MediaIllustrated)
        ));

        let adult_list = rt
            .list_library(Some(MediaKind::Adult))
            .await
            .expect_err("list_library(Adult) must fail closed");
        assert!(matches!(adult_list, MonarrError::Policy(_)));

        let comic_prov = rt
            .library_item_provenance("illustrated:disabled")
            .await
            .expect_err("provenance for disabled illustrated item must fail closed");
        assert!(matches!(
            comic_prov,
            MonarrError::ModuleDisabled(ModuleId::MediaIllustrated)
                | MonarrError::ModuleNotCompiled(ModuleId::MediaIllustrated)
        ));

        let adult_prov = rt
            .library_item_provenance("adult:hidden")
            .await
            .expect_err("provenance for legacy restricted item must return NotFound");
        let missing_prov = rt
            .library_item_provenance("missing:id")
            .await
            .expect_err("provenance for missing item must return NotFound");
        assert_hidden_not_found_matches_missing(
            &adult_prov,
            "adult:hidden",
            &missing_prov,
            "missing:id",
        );

        let comic_update = rt
            .update_library_item("illustrated:disabled", json!({ "monitored": true }))
            .await
            .expect_err("update for disabled illustrated item must fail closed");
        assert!(matches!(
            comic_update,
            MonarrError::ModuleDisabled(ModuleId::MediaIllustrated)
                | MonarrError::ModuleNotCompiled(ModuleId::MediaIllustrated)
        ));

        let adult_update = rt
            .update_library_item("adult:hidden", json!({ "monitored": true }))
            .await
            .expect_err("update for legacy restricted item must return NotFound");
        let missing_update = rt
            .update_library_item("missing:id", json!({ "monitored": true }))
            .await
            .expect_err("update for missing item must return NotFound");
        assert_hidden_not_found_matches_missing(
            &adult_update,
            "adult:hidden",
            &missing_update,
            "missing:id",
        );

        rt.library_item_provenance(&book_item.id)
            .await
            .expect("library_item_provenance for book item");
        rt.library_item_nodes(&book_item.id)
            .await
            .expect("library_item_nodes for book item");
        let adult_nodes = rt
            .library_item_nodes("adult:hidden")
            .await
            .expect("library_item_nodes for hidden item should match missing item");
        let missing_nodes = rt
            .library_item_nodes("missing:id")
            .await
            .expect("library_item_nodes for missing item should return empty list");
        assert_eq!(adult_nodes, json!([]));
        assert_eq!(adult_nodes, missing_nodes);

        let mut events_rx = rt.events.subscribe();
        let adult_node = rt
            .add_library_node(
                "adult:hidden",
                json!({ "node_kind": "chapter", "title": "Hidden" }),
            )
            .await
            .expect_err("add_library_node for legacy restricted item must return NotFound");
        let missing_node = rt
            .add_library_node(
                "missing:id",
                json!({ "node_kind": "chapter", "title": "Hidden" }),
            )
            .await
            .expect_err("add_library_node for missing item must return NotFound");
        assert_hidden_not_found_matches_missing(
            &adult_node,
            "adult:hidden",
            &missing_node,
            "missing:id",
        );
        assert!(
            rt.db
                .list_catalog_nodes("adult:hidden")
                .await
                .expect("list_catalog_nodes for hidden item")
                .is_empty(),
            "denied hidden node write must not mutate catalog_nodes"
        );
        assert!(
            events_rx.try_recv().is_err(),
            "denied hidden node write must not emit events"
        );

        let preview = rt
            .manual_import_preview(&books_root.to_string_lossy(), Some(MediaKind::Book))
            .await;
        assert!(preview.is_ok(), "manual_import_preview(Book) must succeed");

        let comic_preview = rt
            .manual_import_preview(&books_root.to_string_lossy(), Some(MediaKind::Comic))
            .await
            .expect_err("manual_import_preview(Comic) must fail closed");
        assert!(matches!(
            comic_preview,
            MonarrError::ModuleDisabled(ModuleId::MediaIllustrated)
                | MonarrError::ModuleNotCompiled(ModuleId::MediaIllustrated)
        ));

        rt.shutdown(std::time::Duration::from_secs(3)).await;
    }

    #[cfg(feature = "media-illustrated")]
    #[tokio::test]
    async fn reading_catalog_illustrated_only_gates_allow_comic_and_manga_and_fail_closed_for_books(
    ) {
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

        let tmp = TempDirGuard::new("monarr-reading-illustrated-only");
        let comics_root = tmp.0.join("comics");
        std::fs::create_dir_all(&comics_root).expect("create comics root");

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.illustrated_catalog = true;
        cfg.modules.book_catalog = false;
        cfg.modules.music_catalog = false;
        cfg.modules.media_tv = false;
        cfg.modules.media_movies = false;
        cfg.modules.media_feeds = false;
        cfg.storage.media_roots = vec![comics_root.clone()];
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let now = chrono::Utc::now();
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "book:disabled".to_string(),
                kind: MediaKind::Book,
                title: "Disabled Book".to_string(),
                year: Some(2021),
                external_id: None,
                monitored: false,
                quality_profile: "default".to_string(),
                root_path: tmp.0.join("books"),
                status: "missing".to_string(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("seed disabled book");

        let comic_item = rt
            .add_library_item(json!({
                "kind": "comic",
                "title": "Saga",
                "root_path": comics_root,
            }))
            .await
            .expect("add comic item");
        assert_eq!(comic_item.kind, MediaKind::Comic);

        let manga_item = rt
            .add_library_item(json!({
                "kind": "manga",
                "title": "Berserk",
                "root_path": comics_root,
            }))
            .await
            .expect("add manga item");
        assert_eq!(manga_item.kind, MediaKind::Manga);

        let book_add = rt
            .add_library_item(json!({ "kind": "book", "title": "Dune" }))
            .await
            .expect_err("book add must fail closed when media-books is inactive");
        assert!(matches!(
            book_add,
            MonarrError::ModuleDisabled(ModuleId::MediaBooks)
                | MonarrError::ModuleNotCompiled(ModuleId::MediaBooks)
        ));

        let all = rt
            .list_library(None)
            .await
            .expect("list_library(None) must succeed with illustrated_catalog enabled");
        assert_eq!(all.len(), 2);

        let book_prov = rt
            .library_item_provenance("book:disabled")
            .await
            .expect_err("provenance for disabled book item must fail closed");
        assert!(matches!(
            book_prov,
            MonarrError::ModuleDisabled(ModuleId::MediaBooks)
                | MonarrError::ModuleNotCompiled(ModuleId::MediaBooks)
        ));

        rt.shutdown(std::time::Duration::from_secs(3)).await;
    }

    #[cfg(feature = "media-books")]
    #[tokio::test]
    async fn reading_catalog_manual_import_mixed_batch_fails_closed_before_mutation() {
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

        let tmp = TempDirGuard::new("monarr-reading-manual-import");
        let books_root = tmp.0.join("books");
        let downloads_root = tmp.0.join("downloads");
        std::fs::create_dir_all(&books_root).expect("create books root");
        std::fs::create_dir_all(&downloads_root).expect("create downloads root");

        let epub_path = downloads_root.join("Dune.epub");
        let comic_path = downloads_root.join("Saga.cbz");
        std::fs::write(&epub_path, b"PK\x03\x04dummy-epub").expect("write dummy epub");
        std::fs::write(&comic_path, b"PK\x03\x04dummy-cbz").expect("write dummy cbz");

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.book_catalog = true;
        cfg.modules.illustrated_catalog = false;
        cfg.modules.music_catalog = false;
        cfg.modules.media_tv = false;
        cfg.modules.media_movies = false;
        cfg.modules.media_feeds = false;
        cfg.storage.media_roots = vec![books_root.clone()];
        cfg.storage.download_roots = vec![downloads_root.clone()];
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let book_item = rt
            .add_library_item(json!({
                "kind": "book",
                "title": "Dune",
                "root_path": books_root,
            }))
            .await
            .expect("add book item");

        let now = chrono::Utc::now();
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "illustrated:disabled".to_string(),
                kind: MediaKind::Comic,
                title: "Disabled Comic".to_string(),
                year: Some(2020),
                external_id: None,
                monitored: false,
                quality_profile: "default".to_string(),
                root_path: tmp.0.join("comics"),
                status: "missing".to_string(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("seed disabled comic");

        let missing_batch = rt
            .manual_import_execute(json!({
                "items": [
                    {
                        "path": epub_path.to_string_lossy(),
                        "catalog_item_id": book_item.id,
                    },
                    {
                        "path": comic_path.to_string_lossy(),
                        "catalog_item_id": "missing:catalog:id",
                    }
                ]
            }))
            .await
            .expect_err("missing catalog_item_id in mixed batch must fail closed");
        assert!(matches!(missing_batch, MonarrError::NotFound(_)));
        assert!(
            rt.db
                .list_media_files(Some(book_item.id.clone()))
                .await
                .expect("list media files")
                .is_empty(),
            "first item in failed mixed batch must not be mutated"
        );

        let wrong_domain_batch = rt
            .manual_import_execute(json!({
                "items": [
                    {
                        "path": epub_path.to_string_lossy(),
                        "catalog_item_id": book_item.id,
                    },
                    {
                        "path": comic_path.to_string_lossy(),
                        "catalog_item_id": "illustrated:disabled",
                    }
                ]
            }))
            .await
            .expect_err("disabled reader module in mixed batch must fail closed");
        assert!(matches!(
            wrong_domain_batch,
            MonarrError::ModuleDisabled(ModuleId::MediaIllustrated)
                | MonarrError::ModuleNotCompiled(ModuleId::MediaIllustrated)
        ));
        assert!(
            rt.db
                .list_media_files(Some(book_item.id.clone()))
                .await
                .expect("list media files")
                .is_empty(),
            "first item in unauthorized mixed batch must not be mutated"
        );

        rt.shutdown(std::time::Duration::from_secs(3)).await;
    }

    #[cfg(feature = "media-music")]
    #[tokio::test]
    async fn gate_catalog_item_fails_closed_on_storage_error() {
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

        let tmp = TempDirGuard::new("monarr-gate-storage-err");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.music_catalog = true;
        cfg.modules.media_tv = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        rt.db
            .with_conn(|conn| {
                conn.execute("DROP TABLE catalog_items", [])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("drop catalog_items to simulate storage failure");

        let err = rt
            .gate_catalog_item("tv:disabled")
            .await
            .expect_err("storage error in gate_catalog_item must fail closed");
        assert!(
            matches!(err, MonarrError::Database(_)),
            "expected Database error, got {err:?}"
        );

        rt.shutdown(std::time::Duration::from_secs(3)).await;
    }

    #[cfg(all(unix, feature = "media-feeds", feature = "mediaserver"))]
    #[tokio::test]
    async fn apply_module_toggle_disabling_media_feeds_revokes_active_feed_hls_sessions() {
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

        let tmp = TempDirGuard::new("monarr-toggle-media-feeds-hls");
        let feeds_root = tmp.0.join("feeds");
        std::fs::create_dir_all(&feeds_root).expect("create feeds root");
        let feed_file_path = feeds_root.join("feed-video.mp4");
        std::fs::write(&feed_file_path, b"dummy-feed-video").expect("write dummy feed video");
        let feed_meta = std::fs::metadata(&feed_file_path).expect("feed file metadata");
        let (feed_dev, feed_ino, feed_size_bytes) = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                (feed_meta.dev(), feed_meta.ino(), feed_meta.len())
            }
            #[cfg(not(unix))]
            {
                (0, 0, feed_meta.len())
            }
        };

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.modules.web = false;
        cfg.modules.media_feeds = true;
        cfg.modules.mediaserver = true;
        cfg.arr.feeds.root_path = feeds_root.clone();
        cfg.arr.feeds.allowed_output_roots = vec![feeds_root.clone()];
        cfg.mediaserver.ffmpeg_bin = "sleep".to_string();

        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        assert!(rt.registry.is_enabled_sync(ModuleId::MediaFeeds));

        let now = chrono::Utc::now();
        let feed_item = monarr_core::CatalogItem {
            id: "feed:item-1".to_string(),
            kind: MediaKind::ChannelFeed,
            title: "Feed Episode".to_string(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: feeds_root,
            status: "available".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let feed_file = monarr_db::MediaFileEntry {
            id: "mf:feed-1".to_string(),
            catalog_item_id: feed_item.id.clone(),
            path: feed_file_path,
            size_bytes: feed_size_bytes,
            dev: feed_dev,
            ino: feed_ino,
            quality_label: "1080p".to_string(),
            score: 0,
            source_info_hash: None,
            imported_at: now,
        };
        rt.db
            .register_verified_media(&[feed_item], vec![feed_file])
            .await
            .expect("seed verified channel feed media");

        rt.mediaserver
            .hls_manager()
            .start_or_reuse_for_user("alice", "mf:feed-1", |_| vec!["60".to_string()])
            .await
            .expect("start active feed HLS session");
        assert_eq!(rt.mediaserver.hls_manager().active_count().await, 1);
        assert!(rt.mediaserver.retention_stream_hold());

        let desc = rt
            .apply_module_toggle(ModuleId::MediaFeeds, false)
            .await
            .expect("disable MediaFeeds via apply_module_toggle");
        assert!(!desc.enabled);
        assert!(!rt.registry.is_enabled_sync(ModuleId::MediaFeeds));
        assert!(!rt
            .config
            .read()
            .await
            .modules
            .is_enabled(ModuleId::MediaFeeds));
        assert_eq!(
            rt.mediaserver.hls_manager().active_count().await,
            0,
            "disabling MediaFeeds directly must revoke active ChannelFeed HLS sessions"
        );
        assert!(!rt.mediaserver.retention_stream_hold());

        rt.mediaserver.hls_manager().shutdown_all().await;
        rt.shutdown(std::time::Duration::from_secs(3)).await;
    }
}
