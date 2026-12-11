#[allow(unused_imports)]
use super::*;

#[async_trait]
impl ControlPlane for MonarrRuntime {
    async fn status_json(&self) -> Result<Value> {
        self.cp_status_json().await
    }

    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        self.registry.list().await
    }

    async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
        self.registry.require_enabled(id)
    }

    async fn require_any_module_enabled(&self, ids: &[ModuleId]) -> Result<()> {
        self.registry.require_any_enabled(ids)
    }

    async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
        self.ensure_mutations_allowed("toggle_module").await?;
        self.apply_module_toggle(id, enabled).await
    }

    async fn get_redacted_config(&self) -> Result<Value> {
        self.config.read().await.to_redacted_json()
    }

    async fn patch_config(&self, patch: Value) -> Result<Value> {
        self.cp_patch_config(patch).await
    }

    #[cfg(feature = "indexers")]
    async fn list_indexers(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        Ok(self.indexers.status_report().await)
    }

    #[cfg(feature = "indexers")]
    async fn sync_indexers(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let rep = self.indexers.sync_from_arr().await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "indexers")]
    async fn test_indexer(&self, id: &str) -> Result<String> {
        self.gate(ModuleId::Indexers)?;
        self.indexers.test_indexer(id).await
    }

    #[cfg(feature = "indexers")]
    async fn search_indexers(&self, query: SearchQuery) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let rep = self.indexers.search(&query).await;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "indexers")]
    async fn indexer_presets(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let presets = monarr_indexers::presets::all_presets();
        let mut seen_groups = std::collections::HashSet::new();
        let mut groups: Vec<Value> = Vec::new();
        for p in &presets {
            if seen_groups.insert(p.group) {
                groups.push(json!({
                    "id": p.group,
                    "label": p.group_label,
                }));
            }
        }
        Ok(json!({
            "presets": presets,
            "groups": groups,
        }))
    }

    #[cfg(feature = "indexers")]
    async fn upsert_native_indexer(&self, req: Value) -> Result<Value> {
        self.cp_upsert_native_indexer(req).await
    }

    #[cfg(feature = "indexers")]
    async fn delete_native_indexer(&self, id: &str) -> Result<Value> {
        self.cp_delete_native_indexer(id).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.transfers.list_transfers().await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("add_transfer").await?;
        let res = self.transfers.add_transfer(req).await?;
        self.globe_inputs_cache.invalidate();
        Ok(res)
    }

    #[cfg(feature = "bt-external")]
    async fn add_transfer_with_options(
        &self,
        req: AddTransferRequest,
        opts: monarr_core::QbitAddOptions,
    ) -> Result<TransferInfo> {
        self.cp_add_transfer_with_options(req, opts).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.cp_control_transfer(info_hash, action, delete_policy)
            .await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn inspect_transfer(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        let detail = self.transfers.inspect_transfer(info_hash).await?;
        #[allow(unused_mut)]
        let mut val =
            serde_json::to_value(&detail).map_err(|e| MonarrError::Internal(e.to_string()))?;
        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        if let Some(obj) = val.as_object_mut() {
            if let Ok(prov) = self.media.provenance_for_transfer(info_hash, &detail).await {
                obj.insert("provenance".to_string(), prov);
            }
        }
        Ok(val)
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn tune_transfer(&self, info_hash: &str, patch: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("tune_transfer").await?;
        let parsed: TransferTuningPatch = serde_json::from_value(patch)
            .map_err(|e| MonarrError::Parse(format!("invalid transfer tune patch: {e}")))?;
        self.transfers.tune_transfer(info_hash, &parsed).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn set_transfer_location(&self, info_hash: &str, path: &str) -> Result<Value> {
        self.cp_set_transfer_location(info_hash, path).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn set_transfer_file_priority(
        &self,
        info_hash: &str,
        file_ids: Vec<usize>,
        priority: u8,
    ) -> Result<Value> {
        self.cp_set_transfer_file_priority(info_hash, file_ids, priority)
            .await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn edit_transfer_trackers(&self, info_hash: &str, req: Value) -> Result<Value> {
        self.cp_edit_transfer_trackers(info_hash, req).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn ban_transfer_peers(&self, peers: Vec<String>) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("ban_transfer_peers").await?;
        self.transfers.ban_peers(&peers).await?;
        Ok(json!({ "ok": true, "banned_count": peers.len() }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn transfer_global_limits(&self, update: Option<Value>) -> Result<Value> {
        self.transfer_global_limits_for_instance(None, update).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn transfer_global_limits_for_instance(
        &self,
        instance_id: Option<&str>,
        update: Option<Value>,
    ) -> Result<Value> {
        self.cp_transfer_global_limits_for_instance(instance_id, update)
            .await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn transfer_routing_status(&self) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        let (default_backend, tracker_routes) = self.transfers.routing_snapshot();
        let registered = self.transfers.registered_kinds().await;
        let versions = self.transfers.client_versions().await;
        Ok(json!({
            "default_backend": default_backend,
            "tracker_routes": tracker_routes,
            "registered_backends": registered,
            "clients": versions,
        }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn diagnose_transfer(&self, info_hash: &str) -> Result<Value> {
        self.cp_diagnose_transfer(info_hash).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn update_transfer_route(&self, req: Value) -> Result<Value> {
        self.cp_update_transfer_route(req).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn migrate_transfers(&self, req: Value) -> Result<Value> {
        self.cp_migrate_transfers(req).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn list_library(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        self.gate_media_kind(kind)?;
        let mut items = self.media.list_items(kind).await?;
        if kind.is_none() {
            items.retain(|it| {
                self.registry
                    .is_enabled_sync(Self::media_kind_module(it.kind))
            });
        }
        Ok(items)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn add_library_item(&self, mut req: Value) -> Result<CatalogItem> {
        self.gate_any(&[
            ModuleId::MediaTv,
            ModuleId::MediaMovies,
            ModuleId::MediaFeeds,
        ])?;
        if let Some(obj) = req.as_object_mut() {
            if let Some(k) = obj.get("kind").and_then(Value::as_str) {
                if k.trim().eq_ignore_ascii_case("youtube") {
                    obj.insert("kind".to_string(), json!("channel_feed"));
                }
            }
        }
        let bucket_id = req
            .get("bucket_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let bucket_row = match bucket_id.as_deref() {
            Some(bid) => Some(
                self.db
                    .get_library_bucket(bid)
                    .await?
                    .ok_or_else(|| MonarrError::NotFound(format!("bucket '{bid}' not found")))?,
            ),
            None => None,
        };
        let mut parsed: AddCatalogRequest = serde_json::from_value(req.clone())
            .map_err(|e| MonarrError::Parse(format!("invalid library item payload: {e}")))?;
        if parsed.root_path.is_none() {
            if let Some(ref rp) = bucket_row
                .as_ref()
                .and_then(|b| b.default_root_path.clone())
            {
                parsed.root_path = Some(std::path::PathBuf::from(rp));
            }
        }
        if parsed.quality_profile.is_none() {
            if let Some(ref qp) = bucket_row
                .as_ref()
                .and_then(|b| b.default_quality_profile.clone())
            {
                parsed.quality_profile = Some(qp.clone());
            }
        }
        self.gate(Self::media_kind_module(parsed.kind))?;
        let hints: AddItemMetadataHints = serde_json::from_value(req).unwrap_or_default();
        self.ensure_mutations_allowed_for_kind(parsed.kind, "add_library_item")
            .await?;
        let item = self.media.add_item_with_hints(parsed, hints).await?;
        if let Some(ref bid) = bucket_id {
            self.db.set_catalog_item_bucket(&item.id, Some(bid)).await?;
        }
        Ok(item)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn discover_library(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let parsed: DiscoverLibraryRequest = if req.is_null() {
            DiscoverLibraryRequest::default()
        } else {
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid library discover payload: {e}")))?
        };
        let rep = self.media.discover_and_catalog(parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn storage_stats(&self) -> Result<Value> {
        let (media_roots, download_roots) = {
            let cfg = self.config.read().await;
            (
                cfg.storage.media_roots.clone(),
                cfg.storage.download_roots.clone(),
            )
        };
        let effective_roots = self.configured_scan_roots().await;
        let stats = self.db.inode_stats().await?;
        Ok(json!({
            "stats": stats,
            "media_roots": media_roots,
            "download_roots": download_roots,
            "effective_roots": effective_roots,
        }))
    }

    async fn storage_scan(&self, req: Value) -> Result<Value> {
        self.cp_storage_scan(req).await
    }

    async fn discover_local_arr(&self) -> Result<Value> {
        self.cp_discover_local_arr().await
    }

    async fn port_local_arr(&self, req: Value) -> Result<Value> {
        self.cp_port_local_arr(req).await
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_scan(&self, torrent_bytes: Vec<u8>, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        if !dry_run {
            self.ensure_mutations_allowed("crossseed_scan").await?;
        }
        let rep = self
            .crossseed
            .try_match_and_inject(&torrent_bytes, dry_run)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_btn_hashes(&self, req: Value) -> Result<Value> {
        self.cp_crossseed_btn_hashes(req).await
    }

    #[cfg(feature = "guardian")]
    async fn guardian_audit(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if let Some(cached) = self.guardian.last_report().await {
            if (chrono::Utc::now() - cached.generated_at).num_seconds() < 120 {
                return serde_json::to_value(cached)
                    .map_err(|e| MonarrError::Internal(e.to_string()));
            }
        }
        let rep = self.guardian.audit().await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_prune(
        &self,
        dry_run: Option<bool>,
        policy: Option<DeletePolicy>,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.guardian_prune_selected(dry_run, policy, None).await
    }

    #[cfg(feature = "guardian")]
    async fn guardian_prune_selected(
        &self,
        dry_run: Option<bool>,
        policy: Option<DeletePolicy>,
        info_hashes: Option<Vec<String>>,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let cfg_dry_run = self.config.read().await.guardian.dry_run;
        let effective_dry_run = dry_run.unwrap_or(cfg_dry_run);
        if !effective_dry_run {
            self.ensure_mutations_allowed("guardian_prune").await?;
        }
        let rep = self
            .guardian
            .prune_selected(dry_run, policy, info_hashes.as_deref())
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_history(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let entries = self.guardian.recent_audit_log(limit).await?;
        Ok(serde_json::json!({ "entries": entries }))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_btn_sync(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let rep = self.guardian.sync_btn_account_state().await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_btn_account(&self) -> Result<Value> {
        self.cp_guardian_btn_account().await
    }

    #[cfg(feature = "indexers")]
    async fn guardian_btn_intel(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let client = self.btn_rpc.read().await.clone().ok_or_else(|| {
            MonarrError::Config(
                "BTN JSON-RPC client is not configured (set secret `btn.api_key`)".into(),
            )
        })?;
        let snap = client.fetch_intel_snapshot().await;
        serde_json::to_value(snap).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "mediaserver")]
    async fn mediaserver_status(&self) -> Result<Value> {
        self.gate(ModuleId::MediaServer)?;
        let st = self.mediaserver.status().await?;
        serde_json::to_value(st).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn ecosystem_overview(&self) -> Result<Value> {
        self.cp_ecosystem_overview().await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn library_item_provenance(&self, item_id: &str) -> Result<Value> {
        self.cp_library_item_provenance(item_id).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn bind_transfer_files(&self, info_hash: &str, req: Value) -> Result<Value> {
        self.cp_bind_transfer_files(info_hash, req).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn set_library_node_priority(
        &self,
        item_id: &str,
        node_id: &str,
        priority: u8,
    ) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "set_library_node_priority")
            .await?;
        let prio = TransferFilePriority::from_u8(priority).ok_or_else(|| {
            MonarrError::Config(format!(
                "invalid file priority {priority}; expected 0 (skip), 1 (normal), 6 (high), or 7 (maximal)"
            ))
        })?;
        self.media
            .set_node_file_priority(item_id, node_id, prio)
            .await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn library_item_search(&self, item_id: &str, profile: Option<&str>) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let ranked = self
            .media
            .search_and_rank_with_profile(item_id, profile)
            .await?;
        serde_json::to_value(ranked).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn library_item_grab(&self, item_id: &str, req: Value) -> Result<Value> {
        self.cp_library_item_grab(item_id, req).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn library_item_nodes(&self, item_id: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let nodes = self.media.list_nodes(item_id).await?;
        serde_json::to_value(nodes).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn add_library_node(&self, item_id: &str, req: Value) -> Result<Value> {
        self.cp_add_library_node(item_id, req).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn add_external_id(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "add_external_id")
            .await?;
        let scheme = req
            .get("scheme")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'scheme'".into()))?;
        let value = req
            .get("value")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'value'".into()))?;
        let ext = monarr_core::ExternalIdRef {
            catalog_item_id: item_id.to_string(),
            scheme: monarr_core::ExternalIdScheme::parse(scheme),
            value: value.to_string(),
        };
        self.media.add_external_id(ext.clone()).await?;
        serde_json::to_value(ext).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn blocklist_transfer(&self, info_hash: &str, reason: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let bindings = self
            .db
            .find_transfer_bindings_by_hash(info_hash)
            .await
            .unwrap_or_default();
        if bindings.is_empty() {
            self.ensure_mutations_allowed("blocklist_transfer").await?;
        } else {
            for b in &bindings {
                self.ensure_item_mutations_allowed(&b.catalog_item_id, "blocklist_transfer")
                    .await?;
            }
        }
        let updated = self.media.blocklist_transfer(info_hash, reason).await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "updated_bindings": updated, "reason": reason }),
        )
    }

    #[cfg(feature = "guardian")]
    async fn evaluate_queue_hygiene(&self, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if !dry_run {
            self.ensure_mutations_allowed("evaluate_queue_hygiene")
                .await?;
        }
        let sum = self.cleanuperr_runner.run_once(Some(dry_run)).await?;
        serde_json::to_value(sum).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    async fn scan_subtitles(&self, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        if !dry_run {
            self.ensure_mutations_allowed("scan_subtitles").await?;
        }
        let rep = self.bazarr.scan_library(dry_run).await?;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "transcode")]
    async fn plan_transcode(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Transcode)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("plan_transcode").await?;
        }
        #[cfg(feature = "plex")]
        if dry_run == Some(false) {
            if let Some(reason) = self.plex.should_defer_maintenance() {
                return Ok(json!({
                    "deferred": true,
                    "reason": reason,
                    "dry_run": false,
                    "total_files": 0,
                    "jobs": [],
                }));
            }
        }
        let rep = self.tdarr.plan_library_transcodes(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "transcode")]
    async fn execute_transcode_job(&self, req: Value) -> Result<Value> {
        self.cp_execute_transcode_job(req).await
    }

    #[cfg(feature = "integrity")]
    async fn run_integrity_check(&self) -> Result<Value> {
        self.gate(ModuleId::Integrity)?;
        self.run_integrity_check_with_options(None, None).await
    }

    #[cfg(feature = "integrity")]
    async fn run_integrity_check_with_options(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
    ) -> Result<Value> {
        self.cp_run_integrity_check_with_options(limit, time_budget_ms)
            .await
    }

    #[cfg(feature = "integrity")]
    async fn run_integrity_check_detailed(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
        use_ffprobe: bool,
        include_sha256: bool,
    ) -> Result<Value> {
        self.cp_run_integrity_check_detailed(limit, time_budget_ms, use_ffprobe, include_sha256)
            .await
    }

    #[cfg(feature = "collections")]
    async fn evaluate_collections(&self) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let cols = self.kometa.evaluate_collections(None).await?;
        serde_json::to_value(cols).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "collections")]
    async fn sync_collections_to_plex(&self, req: Value) -> Result<Value> {
        self.cp_sync_collections_to_plex(req).await
    }

    #[cfg(feature = "policy-sync")]
    async fn list_policy_bundles(&self) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        let list = self.recyclarr.list_bundles_with_drift().await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "policy-sync")]
    async fn sync_policy_bundle(&self, bundle_id: &str, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("sync_policy_bundle").await?;
        }
        let configs = self.recyclarr.list_policy_configs_with_state().await?;
        if let Some((cfg_row, _)) = configs
            .into_iter()
            .find(|(c, _)| c.id == bundle_id || c.name.eq_ignore_ascii_case(bundle_id.trim()))
        {
            let res = self
                .recyclarr
                .sync_policy_config(&cfg_row.id, dry_run, false, None)
                .await?;
            return serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()));
        }
        let res = self.recyclarr.sync_bundle(bundle_id, dry_run).await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn list_requests(&self) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let list = self.seerr.list_requests().await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn submit_request(&self, req: Value) -> Result<Value> {
        self.cp_submit_request(req).await
    }

    #[cfg(feature = "requests")]
    async fn approve_request(&self, request_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("approve_request").await?;
        let rec = self.seerr.approve_request(request_id).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn decline_request(&self, request_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("decline_request").await?;
        let trimmed = request_id.trim();
        let rec = if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| MonarrError::Parse(format!("invalid decline payload: {e}")))?;
            let id = v
                .get("id")
                .or_else(|| v.get("request_id"))
                .and_then(Value::as_str)
                .ok_or_else(|| MonarrError::Parse("missing 'id' in decline payload".into()))?;
            let actor = v.get("actor").and_then(Value::as_str);
            let reason = v.get("reason").and_then(Value::as_str);
            self.seerr
                .decline_request_with_reason(id, actor, reason)
                .await?
        } else {
            self.seerr.decline_request(trimmed).await?
        };
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn delete_request(&self, request_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("delete_request").await?;
        let deleted = self.seerr.delete_request(request_id).await?;
        Ok(json!({ "deleted": deleted }))
    }

    #[cfg(feature = "retention")]
    async fn evaluate_retention(
        &self,
        min_unwatched_days: Option<u32>,
        dry_run: Option<bool>,
    ) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("evaluate_retention").await?;
        }
        let rep = self
            .maintainerr
            .evaluate_retention(min_unwatched_days, dry_run)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "retention")]
    async fn retention_rules_list(&self) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        let rules = self.maintainerr.list_rules().await?;
        serde_json::to_value(rules).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "retention")]
    async fn retention_rule_upsert(&self, rule: Value) -> Result<Value> {
        self.cp_retention_rule_upsert(rule).await
    }

    #[cfg(feature = "retention")]
    async fn retention_rule_delete(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        self.ensure_mutations_allowed("retention_rule_delete")
            .await?;
        let deleted = self.maintainerr.delete_rule(id).await?;
        Ok(json!({ "deleted": deleted }))
    }

    #[cfg(feature = "retention")]
    async fn retention_queue_list(&self, status: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        let rows = self.maintainerr.list_queue(status).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "retention")]
    async fn retention_queue_execute(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Retention)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("retention_queue_execute")
                .await?;
        }
        self.maintainerr.execute_due_queue(dry_run).await
    }

    async fn record_watch_event(&self, req: Value) -> Result<Value> {
        self.cp_record_watch_event(req).await
    }

    async fn telemetry_summary(&self) -> Result<Value> {
        self.cp_telemetry_summary().await
    }

    #[cfg(feature = "notifications")]
    async fn notification_history(&self) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let h = self.notifiarr.history().await?;
        serde_json::to_value(h).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "notifications")]
    async fn send_test_notification(&self, req: Value) -> Result<Value> {
        self.cp_send_test_notification(req).await
    }

    #[cfg(feature = "requests")]
    async fn list_invites(&self) -> Result<Value> {
        let list = self.auth_service.list_invites().await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn create_invite(&self, req: Value) -> Result<Value> {
        self.cp_create_invite(req).await
    }

    #[cfg(feature = "requests")]
    async fn redeem_invite(&self, code: &str) -> Result<Value> {
        self.ensure_mutations_allowed("redeem_invite").await?;
        let inv = self.consume_invite_code_via_auth_service(code).await?;
        serde_json::to_value(inv).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn redeem_invite_with_user(
        &self,
        code: &str,
        username: Option<&str>,
        email: Option<&str>,
    ) -> Result<Value> {
        self.cp_redeem_invite_with_user(code, username, email).await
    }

    #[cfg(feature = "live-tv")]
    async fn list_live_channels(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.list_live_channels().await
    }

    #[cfg(feature = "live-tv")]
    async fn upsert_live_channel(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("upsert_live_channel").await?;
        self.livetv.upsert_live_channel(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_import_m3u(&self, m3u: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_import_m3u").await?;
        self.livetv.livetv_import_m3u(m3u).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_m3u(&self) -> Result<String> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_m3u().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_xmltv(&self) -> Result<String> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_xmltv().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_status(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_status().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_sources(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_sources().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_source(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_source")
            .await?;
        self.livetv.livetv_upsert_source(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_source(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_source")
            .await?;
        self.livetv.livetv_delete_source(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_sync_source(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_sync_source").await?;
        self.livetv.livetv_sync_source(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_stream_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_stream_profiles().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_stream_profile(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_stream_profile")
            .await?;
        self.livetv.livetv_upsert_stream_profile(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_stream_profile(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_stream_profile")
            .await?;
        self.livetv.livetv_delete_stream_profile(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_groups(&self, include_adult: bool, include_hidden: bool) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv
            .livetv_list_groups(include_adult, include_hidden)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_group(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_group").await?;
        self.livetv.livetv_upsert_group(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_group(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_group").await?;
        self.livetv.livetv_delete_group(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_channels_page(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_channels_page(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_get_channel(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_get_channel(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_channel(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_channel")
            .await?;
        self.livetv.livetv_upsert_channel(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_channel(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_channel")
            .await?;
        self.livetv.livetv_delete_channel(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_get_channel_streams(&self, channel_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_get_channel_streams(channel_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_set_channel_streams(&self, channel_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_set_channel_streams")
            .await?;
        self.livetv
            .livetv_set_channel_streams(channel_id, req)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_streams_page(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_streams_page(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_channel_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_channel_profiles().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_channel_profile(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_channel_profile")
            .await?;
        self.livetv.livetv_upsert_channel_profile(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_channel_profile(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_channel_profile")
            .await?;
        self.livetv.livetv_delete_channel_profile(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_set_channel_profile_items(
        &self,
        profile_id: &str,
        req: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_set_channel_profile_items")
            .await?;
        self.livetv
            .livetv_set_channel_profile_items(profile_id, req)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_rules(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_rules().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_rule(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_rule").await?;
        self.livetv.livetv_upsert_rule(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_rule(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_rule").await?;
        self.livetv.livetv_delete_rule(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_rules_preview(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_rules_preview(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_rules_apply(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_rules_apply").await?;
        self.livetv.livetv_rules_apply(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_epg_sources(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_epg_sources().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_epg_source(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_epg_source")
            .await?;
        self.livetv.livetv_upsert_epg_source(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_epg_source(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_epg_source")
            .await?;
        self.livetv.livetv_delete_epg_source(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_sync_epg_source(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_sync_epg_source")
            .await?;
        self.livetv.livetv_sync_epg_source(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_epg_guide(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_epg_guide(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_epg_now(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_epg_now(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_epg_automatch_preview(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_epg_automatch_preview(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_epg_automatch_apply(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_epg_automatch_apply")
            .await?;
        self.livetv.livetv_epg_automatch_apply(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_clients(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_clients().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_upsert_client(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_upsert_client")
            .await?;
        self.livetv.livetv_upsert_client(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_rotate_client(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_rotate_client")
            .await?;
        self.livetv.livetv_rotate_client(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_revoke_client(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_revoke_client")
            .await?;
        self.livetv.livetv_revoke_client(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_delete_client(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_delete_client")
            .await?;
        self.livetv.livetv_delete_client(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_endpoints_preview(
        &self,
        client_id: Option<&str>,
        base_url: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv
            .livetv_endpoints_preview(client_id, base_url)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_list_sessions(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_list_sessions().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_session_kick(&self, session_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_session_kick").await?;
        self.livetv.livetv_session_kick(session_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_session_failover(&self, channel_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_session_failover")
            .await?;
        self.livetv.livetv_session_failover(channel_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_session_reconnect(&self, channel_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_session_reconnect")
            .await?;
        self.livetv.livetv_session_reconnect(channel_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_telemetry_snapshot(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_telemetry_snapshot().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_telemetry_subscribe(&self) -> Result<tokio::sync::broadcast::Receiver<Value>> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_telemetry_subscribe().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_mappings(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_vod_mappings(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_sync(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_vod_sync").await?;
        self.livetv.livetv_vod_sync(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_probe_source(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_probe_source(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_onboard_source(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_onboard_source")
            .await?;
        self.livetv.livetv_onboard_source(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_mint_watch_ticket(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_mint_watch_ticket(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_list_recordings(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_dvr_list_recordings(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_schedule_recording(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_dvr_schedule_recording")
            .await?;
        self.livetv.livetv_dvr_schedule_recording(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_stop_recording(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_dvr_stop_recording")
            .await?;
        self.livetv.livetv_dvr_stop_recording(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_delete_recording(&self, id: &str, delete_file: bool) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_dvr_delete_recording")
            .await?;
        self.livetv
            .livetv_dvr_delete_recording(id, delete_file)
            .await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_list_rules(&self) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_dvr_list_rules().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_upsert_rule(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_dvr_upsert_rule")
            .await?;
        self.livetv.livetv_dvr_upsert_rule(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_dvr_delete_rule(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_dvr_delete_rule")
            .await?;
        self.livetv.livetv_dvr_delete_rule(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_categories(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_vod_categories(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_series_info(&self, vod_id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_vod_series_info(vod_id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_queue_download(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_vod_queue_download")
            .await?;
        self.livetv.livetv_vod_queue_download(req).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_list_downloads(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.livetv.livetv_vod_list_downloads(query).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_cancel_download(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_vod_cancel_download")
            .await?;
        self.livetv.livetv_vod_cancel_download(id).await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_vod_delete_download(&self, id: &str, delete_file: bool) -> Result<Value> {
        self.gate(ModuleId::LiveTv)?;
        self.ensure_mutations_allowed("livetv_vod_delete_download")
            .await?;
        self.livetv
            .livetv_vod_delete_download(id, delete_file)
            .await
    }

    // -------------------------------------------------------------------------
    // Sonarr v4 & Radarr v5 fidelity surface
    // -------------------------------------------------------------------------

    #[cfg(feature = "media-tv")]
    async fn tv_series_detail(&self, item_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        let mut detail = self.media.series_detail(item_id).await?;
        if let Ok(enrich) = self.library_artwork_enrichment().await {
            if let Some(entry) = enrich.get("items").and_then(|m| m.get(item_id)) {
                apply_detail_artwork(&mut detail, "series_meta", entry);
            }
        }
        Ok(detail)
    }

    #[cfg(feature = "media-tv")]
    async fn tv_apply_monitoring(&self, item_id: &str, monitor_type: &str) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("tv_apply_monitoring")
            .await?;
        self.media
            .apply_series_monitoring(item_id, monitor_type)
            .await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn library_node_monitor(
        &self,
        item_id: &str,
        node_id: &str,
        monitored: bool,
    ) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "library_node_monitor")
            .await?;
        let node = self
            .media
            .set_node_monitored(item_id, node_id, monitored)
            .await?;
        serde_json::to_value(node).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_detail(&self, item_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let mut detail = self.media.movie_detail(item_id).await?;
        if let Ok(enrich) = self.library_artwork_enrichment().await {
            if let Some(entry) = enrich.get("items").and_then(|m| m.get(item_id)) {
                apply_detail_artwork(&mut detail, "movie_meta", entry);
            }
        }
        Ok(detail)
    }

    #[cfg(feature = "media-movies")]
    async fn movie_update(
        &self,
        item_id: &str,
        monitored: Option<bool>,
        quality_profile_id: Option<i64>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_update").await?;
        let mut detail = self
            .media
            .movie_update(item_id, monitored, quality_profile_id)
            .await?;
        if let Ok(enrich) = self.library_artwork_enrichment().await {
            if let Some(entry) = enrich.get("items").and_then(|m| m.get(item_id)) {
                apply_detail_artwork(&mut detail, "movie_meta", entry);
            }
        }
        Ok(detail)
    }

    #[cfg(feature = "media-movies")]
    async fn movie_collections_list(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let rows = self.db.list_movie_collections().await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn interactive_search(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let parsed: monarr_media::sonarr_radarr::InteractiveSearchRequest = if req.is_null() {
            Default::default()
        } else {
            serde_json::from_value(req).map_err(|e| {
                MonarrError::Parse(format!("invalid interactive_search payload: {e}"))
            })?
        };
        let include_youtube = parsed.include_youtube.unwrap_or(false);
        let custom_query = parsed.query.clone();
        let node_id = parsed.node_id.clone();
        let mut report = self.media.interactive_search(item_id, parsed).await?;
        #[cfg(feature = "media-feeds")]
        if report.results.is_empty() || include_youtube {
            let mut yt_q = custom_query
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| report.item.title.clone());
            if custom_query.is_none() {
                if let Some(ref nid) = node_id {
                    if let Ok(nodes) = self.db.list_catalog_nodes(item_id).await {
                        if let Some(node) = nodes.into_iter().find(|n| &n.id == nid) {
                            if !node.title.trim().is_empty()
                                && !node.title.eq_ignore_ascii_case(&report.item.title)
                            {
                                yt_q = format!("{} {}", report.item.title, node.title);
                            }
                        }
                    }
                }
            }
            report.youtube_candidates = self.fetch_interactive_youtube_fallback(&yt_q).await;
        }
        serde_json::to_value(report).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn wanted_missing(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.cp_wanted_missing(kind).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn wanted_cutoff(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let mut val = self.media.list_wanted_cutoff(kind).await?;
        deduplicate_wanted_payload(&mut val);
        Ok(val)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn wanted_unreleased(
        &self,
        kind: Option<monarr_core::MediaKind>,
        stage: Option<&str>,
    ) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let mut val = self.media.list_wanted_unreleased(kind, stage).await?;
        deduplicate_wanted_payload(&mut val);
        Ok(val)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn activity_queue(&self) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.media.list_activity_queue().await
    }

    async fn activity_history(&self, item_id: Option<&str>, limit: usize) -> Result<Value> {
        if let Some(id) = item_id {
            self.gate_catalog_item(id).await?;
        } else {
            self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        }
        let rows = self
            .db
            .list_recent_grab_history(item_id, limit.clamp(1, 500))
            .await?;
        let mut val =
            serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if val.as_array().is_some_and(|a| !a.is_empty()) {
            let report = self.indexer_status_report_for_enrichment().await;
            let map = build_indexer_display_map(&report);
            enrich_indexer_rows(&mut val, &map, "indexer_id");
        }
        Ok(val)
    }

    async fn blocklist_list(&self, item_id: Option<&str>) -> Result<Value> {
        if let Some(id) = item_id {
            self.gate_catalog_item(id).await?;
        } else {
            self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        }
        let rows = self.db.list_blocklist_entries(item_id).await?;
        let mut val =
            serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if val.as_array().is_some_and(|a| !a.is_empty()) {
            let report = self.indexer_status_report_for_enrichment().await;
            let map = build_indexer_display_map(&report);
            enrich_indexer_rows(&mut val, &map, "indexer");
        }
        Ok(val)
    }

    async fn blocklist_remove(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let entry = self.db.get_blocklist_entry(id).await.unwrap_or_default();
        if let Some(item_id) = entry.and_then(|e| e.catalog_item_id) {
            self.ensure_item_mutations_allowed(&item_id, "blocklist_remove")
                .await?;
        } else {
            self.ensure_mutations_allowed("blocklist_remove").await?;
        }
        let deleted = self.db.delete_blocklist_entry(id).await?;
        Ok(serde_json::json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn calendar_events(
        &self,
        start: Option<&str>,
        end: Option<&str>,
        include_unmonitored: bool,
        horizon_overlay: Option<&str>,
    ) -> Result<Value> {
        self.cp_calendar_events(start, end, include_unmonitored, horizon_overlay)
            .await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn rename_preview(&self, item_id: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.media.preview_rename(item_id).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn rename_apply(&self, item_id: &str, dry_run: bool) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        if !dry_run {
            self.ensure_item_mutations_allowed(item_id, "rename_apply")
                .await?;
        }
        self.media.apply_rename(item_id, dry_run).await
    }

    async fn quality_profiles_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.db.list_quality_profiles(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn quality_profile_upsert(&self, req: Value) -> Result<Value> {
        self.cp_quality_profile_upsert(req).await
    }

    async fn custom_formats_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.db.list_custom_formats(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn custom_format_upsert(&self, req: Value) -> Result<Value> {
        self.cp_custom_format_upsert(req).await
    }

    async fn delay_profiles_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.db.list_delay_profiles(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn release_profiles_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.db.list_release_profiles(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn naming_config_get(&self, kind: monarr_core::MediaKind) -> Result<Value> {
        self.gate(Self::media_kind_module(kind))?;
        if let Some(cfg) = self.db.get_naming_config(kind).await? {
            return Ok(cfg);
        }
        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        {
            return match kind {
                monarr_core::MediaKind::Tv => {
                    serde_json::to_value(self.media.load_sonarr_naming().await)
                        .map_err(|e| MonarrError::Internal(e.to_string()))
                }
                monarr_core::MediaKind::Movie => {
                    serde_json::to_value(self.media.load_radarr_naming().await)
                        .map_err(|e| MonarrError::Internal(e.to_string()))
                }
                _ => Ok(serde_json::json!({})),
            };
        }
        #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
        Ok(serde_json::json!({}))
    }

    async fn naming_config_set(&self, kind: monarr_core::MediaKind, req: Value) -> Result<Value> {
        self.gate(Self::media_kind_module(kind))?;
        self.ensure_mutations_allowed_for_kind(kind, "naming_config_set")
            .await?;
        let normalized = match kind {
            monarr_core::MediaKind::Tv => {
                let cfg = monarr_scoring::SonarrNamingConfig::from_canonical_or_arr_json(&req)
                    .map_err(MonarrError::Parse)?;
                serde_json::to_value(&cfg).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            monarr_core::MediaKind::Movie => {
                let cfg = monarr_scoring::RadarrNamingConfig::from_canonical_or_arr_json(&req)
                    .map_err(MonarrError::Parse)?;
                serde_json::to_value(&cfg).map_err(|e| MonarrError::Internal(e.to_string()))?
            }
            _ => req,
        };
        self.db.upsert_naming_config(kind, &normalized).await?;
        Ok(normalized)
    }

    #[cfg(feature = "horizon")]
    async fn horizon_status(&self) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        let st = self.horizon.status().await?;
        serde_json::to_value(st).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_next(&self, query: Value) -> Result<Value> {
        self.cp_horizon_next(query).await
    }

    #[cfg(feature = "horizon")]
    async fn horizon_conflicts(&self, status: Option<&str>, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        let items = self.horizon.list_conflicts(status, limit).await?;
        Ok(json!({ "count": items.len(), "items": items }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_sync(&self, sources: Option<Vec<String>>) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        let rep = self.horizon.sync_all(sources).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_curate(
        &self,
        dry_run: bool,
        limit: Option<usize>,
        backend_override: Option<String>,
    ) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        if !dry_run {
            self.ensure_mutations_allowed("horizon_curate").await?;
        }
        let rep = self
            .horizon
            .curate_open_conflicts(dry_run, limit, backend_override)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_resolve_conflict(&self, conflict_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        self.ensure_mutations_allowed("horizon_resolve_conflict")
            .await?;
        let parsed: ResolveConflictInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid resolve payload: {e}")))?;
        let updated = self
            .horizon
            .resolve_conflict_human(conflict_id, parsed)
            .await?;
        serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_audit(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        let rows = self.horizon.audit_log(limit).await?;
        Ok(json!({ "count": rows.len(), "items": rows }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_recent(&self, query: Value) -> Result<Value> {
        self.cp_horizon_recent(query).await
    }

    #[cfg(feature = "horizon")]
    async fn horizon_premieres(&self, query: Value) -> Result<Value> {
        self.cp_horizon_premieres(query).await
    }

    #[cfg(feature = "horizon")]
    async fn horizon_track_title(&self, title_id: &str) -> Result<Value> {
        self.cp_horizon_track_title(title_id).await
    }

    #[cfg(feature = "horizon")]
    async fn horizon_set_title_state(&self, title_id: &str, state: &str) -> Result<Value> {
        self.gate(ModuleId::Horizon)?;
        self.ensure_mutations_allowed("horizon_set_title_state")
            .await?;
        self.horizon
            .set_title_curation_state(title_id, state)
            .await?;
        Ok(json!({ "ok": true, "title_id": title_id, "curation_state": state }))
    }

    #[cfg(feature = "media-tv")]
    async fn tv_rss_sync(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        let effective_dry = match dry_run {
            Some(v) => v,
            None => self.config.read().await.media.tv_automation_dry_run,
        };
        if !effective_dry {
            self.ensure_tv_mutations_allowed("tv_rss_sync").await?;
        }
        let rep = self.media.run_tv_rss_sync_cycle(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-tv")]
    async fn tv_refresh_metadata(&self, item_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("tv_refresh_metadata")
            .await?;
        self.media.refresh_tv_series_metadata(item_id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_lookup(&self, term: &str) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_lookup(term).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_list(&self, tvdb_id: Option<u64>) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_series_list(tvdb_id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_get(&self, id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_series_get(id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_add(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_series_add")
            .await?;
        self.media.sonarr_compat_series_add(body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_update(&self, id: u64, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_series_update")
            .await?;
        self.media.sonarr_compat_series_update(id, body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_series_delete(
        &self,
        id: u64,
        delete_files: bool,
        add_import_exclusion: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_series_delete")
            .await?;
        self.media
            .sonarr_compat_series_delete(id, delete_files, add_import_exclusion)
            .await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episodes(
        &self,
        series_id: Option<u64>,
        episode_ids: Option<Vec<u64>>,
        episode_file_id: Option<u64>,
        include_episode_file: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        let rows = self
            .media
            .sonarr_compat_episodes(
                series_id,
                episode_ids,
                episode_file_id,
                include_episode_file,
            )
            .await?;
        Ok(Value::Array(rows))
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episodes_stream(
        &self,
        series_id: Option<u64>,
        episode_ids: Option<Vec<u64>>,
        episode_file_id: Option<u64>,
        include_episode_file: bool,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>>>> {
        self.gate(ModuleId::MediaTv)?;
        self.media
            .sonarr_compat_episodes_stream(
                series_id,
                episode_ids,
                episode_file_id,
                include_episode_file,
            )
            .await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episode_update(&self, id: u64, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_episode_update")
            .await?;
        self.media.sonarr_compat_episode_update(id, body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episode_files(
        &self,
        series_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        let rows = self
            .media
            .sonarr_compat_episode_files(series_id, file_ids)
            .await?;
        Ok(Value::Array(rows))
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episode_files_stream(
        &self,
        series_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>>>> {
        self.gate(ModuleId::MediaTv)?;
        self.media
            .sonarr_compat_episode_files_stream(series_id, file_ids)
            .await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_episode_file_delete(&self, file_id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_episode_file_delete")
            .await?;
        self.media.sonarr_compat_episode_file_delete(file_id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_root_folders(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_root_folders().await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_quality_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_quality_profiles().await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_tags(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_tags().await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_tag_create(&self, label: &str) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_tag_create")
            .await?;
        self.media.sonarr_compat_tag_create(label).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_tags(&self, domain: &str) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        self.media.arr_compat_tags(domain).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_tag_create(&self, domain: &str, label: &str) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        let kind = arr_domain_kind(domain);
        self.ensure_mutations_allowed_for_kind(kind, "arr_compat_tag_create")
            .await?;
        self.media.arr_compat_tag_create(domain, label).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_tag_update(&self, domain: &str, id: u64, label: &str) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        let kind = arr_domain_kind(domain);
        self.ensure_mutations_allowed_for_kind(kind, "arr_compat_tag_update")
            .await?;
        self.media.arr_compat_tag_update(domain, id, label).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_tag_delete(&self, domain: &str, id: u64) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        let kind = arr_domain_kind(domain);
        self.ensure_mutations_allowed_for_kind(kind, "arr_compat_tag_delete")
            .await?;
        self.media.arr_compat_tag_delete(domain, id).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_command(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_command")
            .await?;
        self.media.sonarr_compat_execute_command(&body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_release_push(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("sonarr_compat_release_push")
            .await?;
        self.media.sonarr_compat_release_push(body).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_queue(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_queue().await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_history(&self, page_size: usize) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_history(page_size).await
    }

    #[cfg(feature = "media-tv")]
    async fn sonarr_compat_wanted(&self, cutoff: bool, page_size: usize) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.sonarr_compat_wanted(cutoff, page_size).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_rss_sync(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let effective_dry = match dry_run {
            Some(v) => v,
            None => self.config.read().await.media.movie_automation_dry_run,
        };
        if !effective_dry {
            self.ensure_movie_mutations_allowed("movie_rss_sync")
                .await?;
        }
        let rep = self.media.run_movie_rss_sync_cycle(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_refresh_metadata(&self, item_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_refresh_metadata")
            .await?;
        self.media.refresh_movie_metadata(item_id).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_collection_update(&self, id: &str, monitored: bool) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_collection_update")
            .await?;
        self.media.update_movie_collection(id, monitored).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_collection_delete(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_collection_delete")
            .await?;
        self.media.delete_movie_collection(id).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_exclusions_list(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let rows = self.media.list_movie_exclusions().await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let tmdb_val = parse_exclusion_tmdb_id(&row.external_id);
            let mut val =
                serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("tmdb_id".to_string(), tmdb_val);
            }
            out.push(val);
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_exclusion_add(&self, body: Value) -> Result<Value> {
        self.cp_movie_exclusion_add(body).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_exclusion_delete(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_exclusion_delete")
            .await?;
        let deleted = self.media.delete_movie_exclusion(id).await?;
        Ok(json!({ "deleted": deleted }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn quality_definitions_list(&self, kind: Option<MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let target_kind = kind.unwrap_or(MediaKind::Movie);
        self.media.arr_compat_quality_definitions(target_kind).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn quality_definition_upsert(&self, body: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind = body
            .get("kind")
            .and_then(Value::as_str)
            .and_then(MediaKind::parse)
            .unwrap_or(MediaKind::Movie);
        self.ensure_mutations_allowed_for_kind(kind, "quality_definition_upsert")
            .await?;
        let row = self
            .media
            .arr_compat_quality_definition_upsert(kind, body)
            .await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn manual_import_preview(&self, folder: &str, kind: Option<MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        self.media
            .manual_import_preview(std::path::Path::new(folder), kind)
            .await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn manual_import_execute(&self, body: Value) -> Result<Value> {
        self.cp_manual_import_execute(body).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_commands_list(&self, domain: &str) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        self.media.arr_compat_commands_list(domain).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_command_get(&self, domain: &str, id: u64) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        self.media.arr_compat_command_get(domain, id).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_command_execute(&self, domain: &str, body: Value) -> Result<Value> {
        self.gate_arr_domain(domain)?;
        let kind = if domain == "radarr" {
            MediaKind::Movie
        } else {
            MediaKind::Tv
        };
        self.ensure_mutations_allowed_for_kind(kind, "arr_compat_command_execute")
            .await?;
        self.media.arr_compat_command_execute(domain, body).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_quality_definitions(&self, kind: MediaKind) -> Result<Value> {
        self.gate(Self::media_kind_module(kind))?;
        self.media.arr_compat_quality_definitions(kind).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn arr_compat_custom_formats(&self, kind: MediaKind) -> Result<Value> {
        self.gate(Self::media_kind_module(kind))?;
        self.media.arr_compat_custom_formats(kind).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_lookup(
        &self,
        term: &str,
        tmdb_id: Option<u64>,
        imdb_id: Option<&str>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media
            .radarr_compat_lookup(term, tmdb_id, imdb_id)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_list(&self, tmdb_id: Option<u64>) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_movie_list(tmdb_id).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_get(&self, id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_movie_get(id).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_add(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_movie_add")
            .await?;
        self.media.radarr_compat_movie_add(body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_update(&self, id: u64, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_movie_update")
            .await?;
        self.media.radarr_compat_movie_update(id, body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_delete(
        &self,
        id: u64,
        delete_files: bool,
        add_import_exclusion: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_movie_delete")
            .await?;
        self.media
            .radarr_compat_movie_delete(id, delete_files, add_import_exclusion)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_files(
        &self,
        movie_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media
            .radarr_compat_movie_files(movie_id, file_ids)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_movie_file_delete(&self, file_id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_movie_file_delete")
            .await?;
        self.media.radarr_compat_movie_file_delete(file_id).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_collections(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_collections().await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_collection_update(&self, id: u64, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_collection_update")
            .await?;
        self.media.radarr_compat_collection_update(id, body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_exclusions_list(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_exclusions_list().await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_exclusion_add(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_exclusion_add")
            .await?;
        self.media.radarr_compat_exclusion_add(body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_exclusion_delete(&self, id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_exclusion_delete")
            .await?;
        self.media.radarr_compat_exclusion_delete(id).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_root_folders(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.arr_compat_root_folders(MediaKind::Movie).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_quality_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media
            .arr_compat_quality_profiles(MediaKind::Movie)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_release_push(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("radarr_compat_release_push")
            .await?;
        self.media.radarr_compat_release_push(body).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_queue(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_queue().await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_history(&self, page_size: usize) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media
            .arr_compat_history(MediaKind::Movie, page_size)
            .await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_wanted(&self, cutoff: bool, page_size: usize) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.radarr_compat_wanted(cutoff, page_size).await
    }

    #[cfg(feature = "media-movies")]
    async fn radarr_compat_calendar(
        &self,
        start: Option<String>,
        end: Option<String>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        let parse_opt = |s: Option<String>| {
            s.as_deref().and_then(|raw| {
                chrono::DateTime::parse_from_rfc3339(raw)
                    .ok()
                    .map(|d| d.with_timezone(&chrono::Utc))
            })
        };
        self.media
            .radarr_compat_calendar(parse_opt(start), parse_opt(end))
            .await
    }

    async fn email_status(&self) -> Result<Value> {
        let cfg = self.config.read().await;
        Ok(crate::email::redacted_email_status(&cfg.email))
    }

    async fn email_configure(&self, body: Value) -> Result<Value> {
        self.ensure_mutations_allowed("email_configure").await?;
        let next = {
            let guard = self.config.read().await;
            crate::email::merge_email_config(&guard.email, &body)?
        };
        crate::email::save_email_config_to_db_with_vault(&self.db, &self.vault, &next).await?;
        let status = crate::email::redacted_email_status(&next);
        self.config.write().await.email = next;
        Ok(status)
    }

    async fn email_provision_muddlemail(&self, body: Value) -> Result<Value> {
        self.ensure_mutations_allowed("email_provision_muddlemail")
            .await?;
        let prev = self.config.read().await.email.clone();
        let report = crate::email::provision_with_muddlemail(&prev, &body).await?;
        crate::email::save_email_config_to_db_with_vault(&self.db, &self.vault, &report.config)
            .await?;
        self.config.write().await.email = report.config;
        Ok(report.details)
    }

    async fn email_test(&self) -> Result<Value> {
        let email_cfg = self.config.read().await.email.clone();
        crate::email::test_email_connection(&email_cfg).await
    }

    async fn email_send(&self, body: Value) -> Result<Value> {
        self.cp_email_send(body).await
    }

    #[cfg(feature = "racer")]
    async fn racer_status(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let mut st = self.racer.status_snapshot();
        let module_enabled = self.config.read().await.modules.is_enabled(ModuleId::Racer);
        if let Some(obj) = st.as_object_mut() {
            obj.insert("module_enabled".to_string(), json!(module_enabled));
        }
        Ok(st)
    }

    #[cfg(feature = "racer")]
    async fn list_racer_filters(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let rows = self.db.list_racer_filters().await?;
        let active = self.racer.current_filters();
        Ok(json!({ "filters": rows, "active_filters": active }))
    }

    #[cfg(feature = "racer")]
    async fn upsert_racer_filter(&self, body: Value) -> Result<Value> {
        self.cp_upsert_racer_filter(body).await
    }

    #[cfg(feature = "racer")]
    async fn delete_racer_filter(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("delete_racer_filter").await?;
        let deleted = self.db.delete_racer_filter(id).await?;
        let all_rows = self.db.list_racer_filters().await?;
        let active: Vec<monarr_core::config::RacerFilterConfig> = all_rows
            .iter()
            .filter_map(|r| {
                serde_json::from_value::<monarr_core::config::RacerFilterConfig>(
                    r.filter_json.clone(),
                )
                .ok()
                .map(|mut fc| {
                    fc.name = r.name.clone();
                    fc.enabled = r.enabled;
                    fc
                })
            })
            .collect();
        self.racer.set_filters(active);
        Ok(json!({ "deleted": deleted }))
    }

    #[cfg(feature = "media-tv")]
    async fn tv_release_metrics(&self) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.media.tv_release_metrics().await
    }

    async fn onboarding_status(&self) -> Result<Value> {
        self.cp_onboarding_status().await
    }

    async fn onboarding_configure_irc_bridge(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("onboarding_configure_irc_bridge")
            .await?;
        let next = {
            let guard = self.config.read().await;
            crate::email::merge_irc_bridge_config(&guard.racer.irc_bridge, &body)?
        };
        crate::email::save_irc_bridge_config_to_db_with_vault(&self.db, &self.vault, &next).await?;
        let status = crate::email::redacted_irc_bridge_status(&next);
        self.config.write().await.racer.irc_bridge = next.clone();
        let test = match crate::email::test_irc_bridge_connection(&next).await {
            Ok(v) => v,
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        };
        Ok(json!({
            "ok": true,
            "config": status,
            "test": test,
        }))
    }

    async fn onboarding_provision_irc_bridge(&self, body: Value) -> Result<Value> {
        self.cp_onboarding_provision_irc_bridge(body).await
    }

    async fn onboarding_test_summary(&self) -> Result<Value> {
        self.cp_onboarding_test_summary().await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_status(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let mut st = self.youtube.status().await?;
        let module_enabled = self
            .config
            .read()
            .await
            .modules
            .is_enabled(ModuleId::MediaFeeds);
        if let Some(obj) = st.as_object_mut() {
            obj.insert("module_enabled".to_string(), json!(module_enabled));
        }
        Ok(st)
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_config_save(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_config_save")
            .await?;
        let parsed: monarr_arr::domains::youtube::OAuthConfigSaveReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid oauth config payload: {e}")))?;
        self.youtube.save_oauth_config(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_device_start(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_device_start")
            .await?;
        self.youtube.start_device_auth().await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_device_poll(&self, device_code: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_device_poll")
            .await?;
        self.youtube.poll_device_auth(device_code).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_web_start(&self, redirect_uri: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_web_start")
            .await?;
        self.youtube.start_web_oauth(redirect_uri).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_web_callback(&self, code: &str, state: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_web_callback")
            .await?;
        self.youtube.complete_web_oauth(code, state).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_oauth_disconnect(&self, account_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_oauth_disconnect")
            .await?;
        self.youtube.disconnect_oauth(account_id).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_sync_subscriptions(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_sync_subscriptions")
            .await?;
        self.youtube.sync_oauth_subscriptions().await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_import_takeout(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_import_takeout")
            .await?;
        let parsed: monarr_arr::domains::youtube::TakeoutImportReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid takeout import payload: {e}")))?;
        self.youtube.import_takeout_subscriptions(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_sync_cookies_subscriptions(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(
            MediaKind::ChannelFeed,
            "youtube_sync_cookies_subscriptions",
        )
        .await?;
        let parsed: monarr_arr::domains::youtube::CookiesSyncReq = if req.is_null() {
            Default::default()
        } else {
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid cookies sync payload: {e}")))?
        };
        self.youtube.sync_subscriptions_from_cookies(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channels_list(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let q = query.get("q").and_then(Value::as_str);
        let download_enabled = query.get("download_enabled").and_then(Value::as_bool);
        let source = query.get("source").and_then(Value::as_str);
        let bucket_id = query
            .get("bucket_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let limit = query
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(200);
        let offset = query
            .get("offset")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(0);
        let mut res = self
            .youtube
            .list_channels(q, download_enabled, source, limit, offset)
            .await?;
        if let Some(bf) = bucket_id {
            if let Some(arr) = res.get_mut("items").and_then(Value::as_array_mut) {
                arr.retain(|it| it.get("bucket_id").and_then(Value::as_str) == Some(bf));
                let len = arr.len();
                if let Some(obj) = res.as_object_mut() {
                    obj.insert("count".to_string(), json!(len));
                    obj.insert("total".to_string(), json!(len));
                }
            }
        }
        Ok(res)
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channel_add(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channel_add").await?;
        let parsed: monarr_arr::domains::youtube::AddChannelReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid add channel payload: {e}")))?;
        self.youtube.add_channel(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channel_update(&self, channel_id: &str, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channel_update")
            .await?;
        let patch: monarr_db::youtube::YouTubeChannelPatch = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid channel patch payload: {e}")))?;
        let updated = self.youtube.update_channel(channel_id, patch).await?;
        serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channels_bulk_select(&self, req: Value) -> Result<Value> {
        self.cp_youtube_channels_bulk_select(req).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channel_poll(
        &self,
        channel_id: Option<&str>,
        backfill_limit: Option<usize>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channel_poll")
            .await?;
        match channel_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(cid) => self.youtube.poll_channel(cid, backfill_limit).await,
            None => self.youtube.poll_enabled_channels().await,
        }
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_channel_delete(&self, channel_id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_channel_delete")
            .await?;
        self.youtube.delete_channel(channel_id).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_videos_list(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let channel_id = query.get("channel_id").and_then(Value::as_str);
        let status = query.get("status").and_then(Value::as_str);
        let q = query.get("q").and_then(Value::as_str);
        let limit = query
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(100);
        let offset = query
            .get("offset")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(0);
        self.youtube
            .list_videos(channel_id, status, q, limit, offset)
            .await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_video_grab(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_video_grab").await?;
        let parsed: monarr_arr::domains::youtube::GrabVideoReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid grab payload: {e}")))?;
        self.youtube.grab_video_or_url(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_video_action(&self, video_id: &str, action: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_video_action")
            .await?;
        self.youtube.video_action(video_id, action).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_process_queue(&self, max_items: Option<usize>) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed("youtube_process_queue")
            .await?;
        self.youtube
            .process_queue_batch(max_items.unwrap_or(8))
            .await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_search_wanted(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let query = req
            .get("query")
            .or_else(|| req.get("q"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing search 'query'".into()))?;
        let limit = req
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(8)
            .clamp(1, 10);
        let candidates = self.youtube.search_youtube_candidates(query, limit).await?;
        Ok(json!({ "candidates": candidates }))
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_grab_wanted(&self, req: Value) -> Result<Value> {
        self.cp_youtube_grab_wanted(req).await
    }

    async fn secrets_list(&self) -> Result<Value> {
        self.cp_secrets_list().await
    }

    async fn secrets_set(&self, key: &str, req: Value) -> Result<Value> {
        self.cp_secrets_set(key, req).await
    }

    async fn secrets_delete(&self, key: &str) -> Result<Value> {
        self.cp_secrets_delete(key).await
    }

    async fn secrets_test(&self, key: &str) -> Result<Value> {
        let key = validate_secret_key(key)?;
        let verify_result = self.verify_vault_secret_live(&key).await?;
        let ok = verify_result
            .get("ok")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(json!({
            "key": key,
            "ok": ok,
            "message": verify_result.get("message").cloned().unwrap_or(Value::Null),
            "error": verify_result.get("error").cloned().unwrap_or(Value::Null),
            "verify_result": verify_result,
        }))
    }

    async fn secrets_visibility_set(&self, req: Value) -> Result<Value> {
        self.cp_secrets_visibility_set(req).await
    }

    async fn secrets_extract_passkey(&self, req: Value) -> Result<Value> {
        self.cp_secrets_extract_passkey(req).await
    }

    async fn globe_snapshot(
        &self,
        info_hash: Option<&str>,
        backend: Option<&str>,
    ) -> Result<Value> {
        self.cp_globe_snapshot(info_hash, backend).await
    }

    async fn globe_status(&self) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        trigger_wan_home_if_needed(&self.globe, &cfg);
        let home = self.globe.home_anchor(&cfg);
        let atlas = self.globe.atlas_status();
        Ok(json!({
            "enabled": cfg.globe.enabled,
            "tick_ms": cfg.globe.clamped_tick_ms(),
            "history_enabled": cfg.globe.history_enabled,
            "home": home,
            "atlas": atlas,
        }))
    }

    async fn globe_history(
        &self,
        mode: &str,
        range: &str,
        info_hash: Option<&str>,
        backend: Option<&str>,
    ) -> Result<Value> {
        self.cp_globe_history(mode, range, info_hash, backend).await
    }

    async fn globe_ban_peer(&self, peer_token: &str) -> Result<Value> {
        self.cp_globe_ban_peer(peer_token).await
    }

    async fn globe_set_home(&self, lat: f64, lon: f64, label: String) -> Result<Value> {
        self.cp_globe_set_home(lat, lon, label).await
    }

    async fn globe_reset_home(&self) -> Result<Value> {
        self.db
            .set_kv("globe:home", &serde_json::Value::Null)
            .await?;
        let auto_detect = {
            let mut cfg = self.config.write().await;
            cfg.globe.home_lat = None;
            cfg.globe.home_lon = None;
            cfg.globe.home_label = "Local Node".to_string();
            cfg.globe.auto_detect_wan_home
        };
        self.globe.clear_auto_home();
        if auto_detect {
            let _ = self.globe.detect_wan_home(true, true).await;
        }
        let cfg = self.config.read().await.clone();
        serde_json::to_value(self.globe.home_anchor(&cfg))
            .map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn globe_download_atlas(&self) -> Result<Value> {
        self.globe_download_atlas_kind("city").await
    }

    async fn globe_download_atlas_kind(&self, kind: &str) -> Result<Value> {
        let status = self
            .globe
            .download_free_atlas(kind, &self.config, &self.db)
            .await?;
        serde_json::to_value(status).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn cutover_readiness(&self) -> Result<Value> {
        self.cp_cutover_readiness().await
    }

    async fn globe_geocode(&self, query: &str) -> Result<Value> {
        let results = self.globe.geocode_location(query).await?;
        Ok(json!({ "results": results }))
    }

    #[cfg(feature = "plex")]
    async fn plex_status(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let snap = self.plex.status_snapshot().await;
        serde_json::to_value(snap).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_sessions(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let snap = self.plex.status_snapshot().await;
        Ok(json!({
            "count": snap.active_sessions.len(),
            "transcode_count": snap.active_sessions.iter().filter(|s| s.is_transcode).count(),
            "defer_maintenance": self.plex.should_defer_maintenance(),
            "sessions": snap.active_sessions,
        }))
    }

    #[cfg(feature = "plex")]
    async fn plex_drift(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let rep = self.plex.drift_report().await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_sync(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let rep = self.plex.sync_now().await?;
        self.artwork_enrichment_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_scan(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let dry_run = req.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        if !dry_run {
            self.ensure_mutations_allowed("plex_scan").await?;
        }
        let section_key = req
            .get("section_key")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let path = req
            .get("path")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let entry = self.plex.scan_path_now(section_key, path, dry_run).await?;
        serde_json::to_value(entry).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_test(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let url = req.get("url").and_then(Value::as_str);
        let token = req.get("token").and_then(Value::as_str);
        let mappings = req.get("path_mappings").and_then(|v| {
            serde_json::from_value::<Vec<monarr_core::PlexPathMapping>>(v.clone()).ok()
        });
        self.plex
            .test_connection_and_mappings(url, token, mappings)
            .await
    }

    #[cfg(feature = "plex")]
    async fn plex_auth_pin_create(&self) -> Result<Value> {
        self.gate(ModuleId::Plex)?;
        let auth = PlexAuthClient::new(None)?;
        let pin = auth.create_pin(self.plex.client_id()).await?;
        serde_json::to_value(pin).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "plex")]
    async fn plex_auth_pin_check(
        &self,
        pin_id: u64,
        apply: bool,
        server_url: Option<String>,
    ) -> Result<Value> {
        self.cp_plex_auth_pin_check(pin_id, apply, server_url).await
    }

    #[cfg(feature = "plex")]
    async fn plex_artwork_signed(
        &self,
        item_id: &str,
        exp: i64,
        sig: &str,
    ) -> Result<(Vec<u8>, String)> {
        self.gate(ModuleId::Plex)?;
        if !self.plex.artwork_cache().verify_sig(item_id, exp, sig) {
            return Err(MonarrError::Policy(
                "invalid or expired artwork signature".into(),
            ));
        }
        self.plex.get_signed_artwork_bytes(item_id).await
    }

    #[cfg(feature = "plex")]
    async fn plex_library_enrichment(&self) -> Result<Value> {
        self.cp_plex_library_enrichment().await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn metadata_status(&self) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.media.metadata_status().await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn metadata_lookup(&self, kind: &str, query: &str, year: Option<i32>) -> Result<Value> {
        let mk = match kind.trim().to_ascii_lowercase().as_str() {
            "movie" | "movies" => MediaKind::Movie,
            _ => MediaKind::Tv,
        };
        self.gate(Self::media_kind_module(mk))?;
        self.media.metadata_lookup(mk, query, year).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn discover_detail(&self, kind: &str, id: &str) -> Result<Value> {
        self.cp_discover_detail(kind, id).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn metadata_refresh(&self, req: Value) -> Result<Value> {
        self.cp_metadata_refresh(req).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn artwork_candidates(&self, item_id: &str, kind: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.media.artwork_candidates(item_id, kind).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn artwork_pin(&self, item_id: &str, req: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_mutations_allowed("artwork_pin").await?;
        let kind = req.get("kind").and_then(Value::as_str).unwrap_or("poster");
        let season = req
            .get("season")
            .and_then(Value::as_i64)
            .map(|n| n as i32)
            .unwrap_or(-1);
        let unpin = req.get("unpin").and_then(Value::as_bool).unwrap_or(false);
        let source = req
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("custom");
        let source_ref = req.get("source_ref").and_then(Value::as_str).unwrap_or("");
        let res = self
            .media
            .artwork_pin(item_id, kind, source, source_ref, season, unpin)
            .await?;
        self.artwork_enrichment_cache.invalidate();
        Ok(res)
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn artwork_signed(
        &self,
        item_id: &str,
        kind: &str,
        season: i32,
        source: Option<&str>,
        exp: i64,
        sig: &str,
    ) -> Result<(Vec<u8>, String)> {
        self.cp_artwork_signed(item_id, kind, season, source, exp, sig)
            .await
    }

    async fn library_artwork_enrichment(&self) -> Result<Value> {
        if let Some(cached) = self.artwork_enrichment_cache.get_fresh() {
            return Ok(cached);
        }
        let _flight = self.artwork_enrichment_cache.build_lock.lock().await;
        if let Some(cached) = self.artwork_enrichment_cache.get_fresh() {
            return Ok(cached);
        }
        let expected_gen = self.artwork_enrichment_cache.current_gen();
        let val = self.build_library_artwork_enrichment().await?;
        self.artwork_enrichment_cache
            .store_if_gen(expected_gen, val.clone());
        Ok(val)
    }

    async fn transition_status(&self) -> Result<Value> {
        self.transition_status_impl().await
    }

    async fn transition_discover(&self, req: Value) -> Result<Value> {
        self.transition_discover_impl(req).await
    }

    async fn transition_submit_secrets(&self, req: Value) -> Result<Value> {
        self.transition_submit_secrets_impl(req).await
    }

    async fn transition_shadow_sync(&self, req: Value) -> Result<Value> {
        self.transition_shadow_sync_impl(req).await
    }

    async fn transition_parity(&self) -> Result<Value> {
        self.transition_parity_impl().await
    }

    async fn transition_cutover(&self, req: Value) -> Result<Value> {
        self.transition_cutover_impl(req).await
    }

    async fn transition_rollback(&self, req: Value) -> Result<Value> {
        self.transition_rollback_impl(req).await
    }

    async fn transition_artifacts(&self) -> Result<Value> {
        self.transition_artifacts_impl().await
    }

    // -------------------------------------------------------------------------
    // Parity 01–02: Library, Sonarr v4 & Radarr v5 Operations
    // -------------------------------------------------------------------------

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn list_catalog_wall_items(&self, kind: MediaKind) -> Result<Value> {
        self.gate(Self::media_kind_module(kind))?;
        let items = self.media.list_catalog_wall_items(kind).await?;
        Ok(json!({ "kind": kind.as_str(), "count": items.len(), "items": items }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn catalog_delete_preview(&self, id: &str) -> Result<Value> {
        self.gate_catalog_item(id).await?;
        let prev = self.media.catalog_delete_preview(id).await?;
        serde_json::to_value(prev).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn delete_catalog_item(&self, id: &str, opts: Value) -> Result<Value> {
        self.gate_catalog_item(id).await?;
        self.ensure_item_mutations_allowed(id, "delete_catalog_item")
            .await?;
        let parsed: monarr_media::tv_automation::CatalogDeleteOptions =
            serde_json::from_value(opts).unwrap_or_default();
        let rep = self
            .media
            .delete_catalog_item_with_files(id, parsed)
            .await?;
        #[cfg(feature = "media-subtitles")]
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn bulk_delete_catalog_items(&self, req: Value) -> Result<Value> {
        self.cp_bulk_delete_catalog_items(req).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn delete_media_file(&self, item_id: &str, file_id: &str, opts: Value) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        self.ensure_item_mutations_allowed(item_id, "delete_media_file")
            .await?;
        let parsed: monarr_media::tv_automation::FileDeleteOptions =
            serde_json::from_value(opts).unwrap_or_default();
        let rep = self
            .media
            .delete_media_file_and_reset_status(item_id, file_id, parsed)
            .await?;
        #[cfg(feature = "media-subtitles")]
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn probe_media_file(&self, item_id: &str, file_id: &str) -> Result<Value> {
        self.gate_catalog_item(item_id).await?;
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        let files = self.db.list_media_files(Some(item.id.clone())).await?;
        let mf = files
            .into_iter()
            .find(|f| f.id == file_id)
            .ok_or_else(|| MonarrError::NotFound(format!("media file '{file_id}' not found")))?;
        let summary = self
            .media
            .probe_and_cache_mediainfo(&mf.id, &item.id, item.kind, &mf.path, Some(&self.admission))
            .await?;
        #[cfg(feature = "media-subtitles")]
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(summary).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-tv")]
    async fn update_tv_series(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("update_tv_series").await?;
        let parsed: monarr_media::tv_automation::TvSeriesEditPatch = serde_json::from_value(patch)
            .map_err(|e| MonarrError::Parse(format!("invalid tv series patch: {e}")))?;
        let item = self.media.update_tv_series(id, parsed).await?;
        serde_json::to_value(item).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-tv")]
    async fn bulk_edit_tv_series(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("bulk_edit_tv_series")
            .await?;
        let parsed: monarr_media::tv_automation::TvBulkEditRequest = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid tv bulk edit payload: {e}")))?;
        let rep = self.media.bulk_edit_tv_series(parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-tv")]
    async fn set_tv_season_monitored(
        &self,
        id: &str,
        season: i32,
        monitored: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("set_tv_season_monitored")
            .await?;
        self.media
            .set_tv_season_monitored(id, season, monitored)
            .await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn list_import_lists(&self, kind: Option<MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let lists = self.media.list_import_lists(kind).await?;
        Ok(json!({ "count": lists.len(), "items": lists }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn upsert_import_list(&self, req: Value) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = MediaKind::parse(kind_str).unwrap_or(MediaKind::Tv);
        self.ensure_mutations_allowed_for_kind(kind, "upsert_import_list")
            .await?;
        let parsed: monarr_media::tv_automation::ImportListUpsertRequest =
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid import list payload: {e}")))?;
        let saved = self.media.upsert_import_list(parsed).await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn delete_import_list(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("delete_import_list").await?;
        let deleted = self.media.delete_import_list(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn sync_import_list(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("sync_import_list").await?;
        let rep = self.media.sync_import_list(id, None).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn list_import_exclusions(&self, kind: Option<MediaKind>) -> Result<Value> {
        self.gate_media_kind(kind)?;
        let rows = self.media.list_import_exclusions(kind).await?;
        Ok(json!({ "count": rows.len(), "items": rows }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn add_import_exclusion(&self, req: Value) -> Result<Value> {
        self.cp_add_import_exclusion(req).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn delete_import_exclusion(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("delete_import_exclusion")
            .await?;
        let deleted = self.media.delete_import_exclusion(id).await?;
        Ok(json!({ "deleted": deleted > 0, "count": deleted, "id": id }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn upsert_delay_profile(&self, req: Value) -> Result<Value> {
        self.cp_upsert_delay_profile(req).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn delete_delay_profile(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("delete_delay_profile")
            .await?;
        let n = self.media.delete_delay_profile_record(id).await?;
        Ok(json!({ "deleted": n > 0, "id": id }))
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn upsert_release_profile(&self, req: Value) -> Result<Value> {
        self.cp_upsert_release_profile(req).await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn delete_release_profile(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("delete_release_profile")
            .await?;
        let n = self.media.delete_release_profile_record(id).await?;
        Ok(json!({ "deleted": n > 0, "id": id }))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_update_patch(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("movie_update_patch")
            .await?;
        let parsed: monarr_media::domain_automation::MovieUpdatePatch =
            serde_json::from_value(patch)
                .map_err(|e| MonarrError::Parse(format!("invalid movie update patch: {e}")))?;
        self.media.movie_update_patch(id, parsed).await
    }

    #[cfg(feature = "media-movies")]
    async fn get_movie_collection_detail(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.get_movie_collection_detail(id).await
    }

    #[cfg(feature = "media-movies")]
    async fn update_movie_collection(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("update_movie_collection")
            .await?;
        let parsed: monarr_media::domain_automation::MovieCollectionPatch =
            serde_json::from_value(patch)
                .map_err(|e| MonarrError::Parse(format!("invalid movie collection patch: {e}")))?;
        self.media.update_movie_collection_full(id, parsed).await
    }

    #[cfg(feature = "media-movies")]
    async fn sync_movie_collections(
        &self,
        collection_id: Option<&str>,
        force: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.ensure_movie_mutations_allowed("sync_movie_collections")
            .await?;
        let rep = self
            .media
            .sync_movie_collections(collection_id, force)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_discover_recommendations(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMovies)?;
        self.media.movie_discover_recommendations().await
    }

    // -------------------------------------------------------------------------
    // Parity 03: Prowlarr Indexer Hub, Telemetry & Torznab Proxy
    // -------------------------------------------------------------------------

    #[cfg(feature = "indexers")]
    async fn patch_runtime_indexer(&self, id: &str, patch: Value) -> Result<Value> {
        self.cp_patch_runtime_indexer(id, patch).await
    }

    #[cfg(feature = "indexers")]
    async fn reset_indexer_circuit(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("reset_indexer_circuit")
            .await?;
        let reset = self.indexers.reset_circuit(id).await?;
        Ok(json!({ "id": id, "reset": reset }))
    }

    #[cfg(feature = "indexers")]
    async fn indexer_telemetry_summary(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let sum = self.indexers.telemetry_summary().await;
        serde_json::to_value(sum).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "indexers")]
    async fn torznab_proxy_request(
        &self,
        indexer_id: Option<&str>,
        query_params: std::collections::BTreeMap<String, String>,
    ) -> Result<Value> {
        self.cp_torznab_proxy_request(indexer_id, query_params)
            .await
    }

    #[cfg(feature = "indexers")]
    async fn torznab_download_request(
        &self,
        indexer_id: &str,
        token: &str,
    ) -> Result<(Vec<u8>, String, String)> {
        self.cp_torznab_download_request(indexer_id, token).await
    }

    // -------------------------------------------------------------------------
    // Parity 04: Recyclarr Scoring, Naming Preview & YAML Policy Sync
    // -------------------------------------------------------------------------

    async fn delete_quality_profile(&self, id: &str, reassign_to: Option<&str>) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("delete_quality_profile")
            .await?;
        let res = monarr_scoring::delete_quality_profile_tx(&self.db, id, reassign_to).await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn delete_custom_format(&self, id: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::MediaTv, ModuleId::MediaMovies])?;
        self.ensure_mutations_allowed("delete_custom_format")
            .await?;
        let res = monarr_scoring::delete_custom_format_tx(&self.db, id).await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn preview_naming(&self, kind: MediaKind, patch: Value) -> Result<Value> {
        self.cp_preview_naming(kind, patch).await
    }

    #[cfg(feature = "policy-sync")]
    async fn list_policy_configs(&self) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        let rows = self.recyclarr.list_policy_configs_with_state().await?;
        let items: Vec<Value> = rows
            .into_iter()
            .map(|(config, state)| json!({ "config": config, "state": state }))
            .collect();
        Ok(json!({ "count": items.len(), "configs": items }))
    }

    #[cfg(feature = "policy-sync")]
    async fn upsert_policy_config(&self, req: Value) -> Result<Value> {
        self.cp_upsert_policy_config(req).await
    }

    #[cfg(feature = "policy-sync")]
    async fn delete_policy_config(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        self.ensure_mutations_allowed("delete_policy_config")
            .await?;
        let deleted = self.recyclarr.delete_policy_config(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "policy-sync")]
    async fn import_recyclarr_yaml(&self, yaml: &str, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::PolicySync)?;
        if !dry_run {
            self.ensure_mutations_allowed("import_recyclarr_yaml")
                .await?;
        }
        let res = self.recyclarr.import_recyclarr_yaml(yaml, dry_run).await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    // -------------------------------------------------------------------------
    // Parity 05: Autobrr Racer Networks, Filters, Actions & Announces
    // -------------------------------------------------------------------------

    #[cfg(feature = "racer")]
    async fn racer_definitions(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let defs = monarr_racer::shared_definitions().list_summaries();
        Ok(json!({ "count": defs.len(), "definitions": defs }))
    }

    #[cfg(feature = "racer")]
    async fn racer_list_networks(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let nets = self.racer_store.list_networks().await?;
        Ok(json!({ "count": nets.len(), "networks": nets }))
    }

    #[cfg(feature = "racer")]
    async fn racer_upsert_network(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_upsert_network")
            .await?;
        let parsed: monarr_racer::RacerNetworkUpsert = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid racer network payload: {e}")))?;
        let saved = self.racer_store.upsert_network(parsed).await?;
        if self.config.read().await.modules.is_enabled(ModuleId::Racer) {
            let _ = self.reconcile_racer_networks().await?;
        }
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "racer")]
    async fn racer_delete_network(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_delete_network")
            .await?;
        let deleted = self.racer_store.delete_network(id).await?;
        if self.config.read().await.modules.is_enabled(ModuleId::Racer) {
            let _ = self.reconcile_racer_networks().await;
        }
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "racer")]
    async fn racer_reconnect_network(&self, id: &str, ack_kill_switch: bool) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_reconnect_network")
            .await?;
        self.racer_supervisor
            .reconnect_network(id, ack_kill_switch)
            .await
            .map_err(MonarrError::Policy)?;
        Ok(json!({ "reconnected": true, "id": id }))
    }

    #[cfg(feature = "racer")]
    async fn racer_list_filters(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let rows = self.racer_store.list_filters().await?;
        Ok(json!({ "count": rows.len(), "filters": rows }))
    }

    #[cfg(feature = "racer")]
    async fn racer_upsert_filter(&self, req: Value) -> Result<Value> {
        self.cp_racer_upsert_filter(req).await
    }

    #[cfg(feature = "racer")]
    async fn racer_delete_filter(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_delete_filter").await?;
        let deleted = self.racer_store.delete_filter(id).await?;
        self.racer.reload_from_store().await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "racer")]
    async fn racer_test_filter(&self, req: Value) -> Result<Value> {
        self.cp_racer_test_filter(req).await
    }

    #[cfg(feature = "racer")]
    async fn racer_list_actions(&self) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let actions = self.racer_store.list_actions(None).await?;
        Ok(json!({ "count": actions.len(), "actions": actions }))
    }

    #[cfg(feature = "racer")]
    async fn racer_upsert_action(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_upsert_action").await?;
        let parsed: monarr_racer::RacerActionUpsert = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid racer action payload: {e}")))?;
        let saved = self.racer_store.upsert_action(parsed).await?;
        self.racer.reload_from_store().await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "racer")]
    async fn racer_delete_action(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_delete_action").await?;
        let deleted = self.racer_store.delete_action(id).await?;
        self.racer.reload_from_store().await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "racer")]
    async fn racer_query_announces(&self, query: Value) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        let q: monarr_racer::RacerAnnounceQuery = serde_json::from_value(query).unwrap_or_default();
        let rows = self.racer_store.query_announces(&q).await?;
        let stats = self.racer_store.announce_stats().await?;
        Ok(json!({ "count": rows.len(), "stats": stats, "announces": rows }))
    }

    #[cfg(feature = "racer")]
    async fn racer_replay_announce(&self, id: &str) -> Result<Value> {
        self.cp_racer_replay_announce(id).await
    }

    #[cfg(feature = "racer")]
    async fn racer_set_listen_only(&self, listen_only: bool) -> Result<Value> {
        self.gate(ModuleId::Racer)?;
        self.ensure_mutations_allowed("racer_set_listen_only")
            .await?;
        self.racer_store.set_listen_only(listen_only).await?;
        self.racer.set_listen_only(listen_only);
        Ok(json!({ "listen_only": listen_only }))
    }

    // -------------------------------------------------------------------------
    // Parity 06: ytdl-sub Presets, Cookies, Importer & RSS Feeds
    // -------------------------------------------------------------------------

    #[cfg(feature = "media-feeds")]
    async fn youtube_list_presets(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.youtube.list_presets_with_resolved().await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_upsert_preset(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_upsert_preset")
            .await?;
        let input: monarr_db::youtube::YouTubePresetInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid youtube preset payload: {e}")))?;
        self.youtube.upsert_preset(input).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_delete_preset(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_delete_preset")
            .await?;
        self.youtube.delete_preset(id).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_preview_preset(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let preset_id = req.get("preset_id").and_then(Value::as_str);
        let sample_channel = req.get("sample_channel").and_then(Value::as_str);
        let sample_title = req.get("sample_title").and_then(Value::as_str);
        let sample_uid = req.get("sample_uid").and_then(Value::as_str);
        self.youtube
            .preview_preset_and_args(preset_id, sample_channel, sample_title, sample_uid)
            .await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_import_ytdl_sub(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let parsed: monarr_arr::domains::youtube::ytdl_sub_import::YtdlSubImportRequest =
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid ytdl-sub import payload: {e}")))?;
        if !parsed.dry_run {
            self.ensure_mutations_allowed_for_kind(
                MediaKind::ChannelFeed,
                "youtube_import_ytdl_sub",
            )
            .await?;
        }
        let rep = self.youtube.import_ytdl_sub(parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_save_cookies(&self, raw: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_save_cookies")
            .await?;
        self.youtube.save_cookies_txt(raw).await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_clear_cookies(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "youtube_clear_cookies")
            .await?;
        self.youtube.clear_cookies_txt().await
    }

    #[cfg(feature = "media-feeds")]
    async fn youtube_progress(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        let snaps = self.youtube.active_progress_snapshot();
        Ok(json!({ "count": snaps.len(), "active": snaps }))
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_list_feeds(&self) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.rss_feeds.list_feeds(None, 200, 0).await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_add_feed(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_add_feed")
            .await?;
        let parsed: monarr_arr::domains::feeds::AddRssFeedReq = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid rss feed payload: {e}")))?;
        self.rss_feeds.add_feed(parsed).await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_update_feed(&self, id: &str, patch: Value) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_update_feed")
            .await?;
        let parsed: monarr_db::youtube::RssFeedPatch = serde_json::from_value(patch)
            .map_err(|e| MonarrError::Parse(format!("invalid rss feed patch: {e}")))?;
        let updated = self.rss_feeds.update_feed(id, parsed).await?;
        serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_delete_feed(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_delete_feed")
            .await?;
        self.rss_feeds.delete_feed(id).await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_poll_feed(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.rss_feeds.poll_feed(id, false).await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_list_items(&self, feed_id: &str, status: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.rss_feeds
            .list_items(Some(feed_id), status, 200, 0)
            .await
    }

    #[cfg(feature = "media-feeds")]
    async fn rss_item_action(&self, id: &str, action: &str) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::ChannelFeed, "rss_item_action")
            .await?;
        self.rss_feeds.item_action(id, action).await
    }

    // -------------------------------------------------------------------------
    // Parity 07: Cross-Seed Matcher, Search/Webhook/Announce & Season Pack
    // -------------------------------------------------------------------------

    #[cfg(feature = "crossseed")]
    async fn crossseed_status(&self) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let rt = self.crossseed.runtime_status().await;
        let counts = monarr_crossseed::get_crossseed_summary_counts(&self.db).await?;
        let cursor = monarr_crossseed::get_search_cursor_stats(&self.db).await?;
        Ok(json!({
            "runtime": rt,
            "counts": counts,
            "search_cursor": cursor,
        }))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_matches(&self, filter: Value) -> Result<Value> {
        self.cp_crossseed_matches(filter).await
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_search_scan(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let parsed: monarr_crossseed::CrossSeedSearchRequest =
            serde_json::from_value(req).unwrap_or_default();
        if parsed.dry_run == Some(false) {
            self.ensure_mutations_allowed("crossseed_search_scan")
                .await?;
        }
        let rep = monarr_crossseed::run_proactive_search(
            &self.crossseed,
            parsed,
            self.root_cancel.child_token(),
        )
        .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_webhook(&self, payload: Value) -> Result<Value> {
        self.cp_crossseed_webhook(payload).await
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_announce(&self, payload: Value) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let parsed: monarr_crossseed::CrossSeedAnnouncePayload = serde_json::from_value(payload)
            .map_err(|e| MonarrError::Parse(format!("invalid crossseed announce payload: {e}")))?;
        if parsed.dry_run == Some(false) {
            self.ensure_mutations_allowed("crossseed_announce").await?;
        }
        let rep = monarr_crossseed::dispatch_announce(&self.crossseed, parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_plan_season_pack(&self, req: Value) -> Result<Value> {
        self.cp_crossseed_plan_season_pack(req).await
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_diagnose_links(&self) -> Result<Value> {
        self.gate(ModuleId::CrossSeed)?;
        let roots = self.configured_scan_roots().await;
        let diag = self.crossseed.diagnose_link_safety(&roots).await;
        serde_json::to_value(diag).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    // -------------------------------------------------------------------------
    // Parity 08: Guardian Automation, Orphans & Cleanuperr
    // -------------------------------------------------------------------------

    #[cfg(feature = "guardian")]
    async fn guardian_rules_list(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let rules = self.guardian.reload_rules_from_db().await?;
        serde_json::to_value(rules).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_upsert_rule(&self, kind: &str, req: Value) -> Result<Value> {
        self.cp_guardian_upsert_rule(kind, req).await
    }

    #[cfg(feature = "guardian")]
    async fn guardian_delete_rule(&self, kind: &str, id: &str) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.ensure_mutations_allowed("guardian_delete_rule")
            .await?;
        let store = self.guardian.store();
        let n = match kind.trim().to_ascii_lowercase().as_str() {
            "tracker" | "tracker_rule" => store.delete_tracker_rule(id).await?,
            "share_limit" | "share_limit_rule" => store.delete_share_limit_rule(id).await?,
            "automation" | "automation_rule" => store.delete_automation_rule(id).await?,
            other => {
                return Err(MonarrError::Parse(format!(
                    "unknown guardian rule kind '{other}'"
                )));
            }
        };
        let _ = self.guardian.reload_rules_from_db().await?;
        Ok(json!({ "deleted": n > 0, "kind": kind, "id": id }))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_run_automation(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("guardian_run_automation")
                .await?;
        }
        let rep = self.guardian.run_automation(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_list_orphans(
        &self,
        state: Option<String>,
        limit: usize,
        offset: usize,
    ) -> Result<Value> {
        self.cp_guardian_list_orphans(state, limit, offset).await
    }

    #[cfg(feature = "guardian")]
    async fn guardian_scan_orphans(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let roots = self.configured_scan_roots().await;
        let rep = self.guardian.scan_orphans_full(&roots).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_stage_orphans(
        &self,
        ids: Option<Vec<String>>,
        dry_run: Option<bool>,
    ) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("guardian_stage_orphans")
                .await?;
        }
        let rep = self.guardian.stage_orphans(ids.as_deref(), dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_restore_orphan(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.ensure_mutations_allowed("guardian_restore_orphan")
            .await?;
        let rec = self.guardian.restore_orphan(id).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_purge_orphans(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("guardian_purge_orphans")
                .await?;
        }
        let rep = self.guardian.purge_expired_orphans(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn cleanuperr_execute(&self, dry_run: Option<bool>) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("cleanuperr_execute").await?;
        }
        let sum = self.cleanuperr_runner.run_once(dry_run).await?;
        serde_json::to_value(sum).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn cleanuperr_history(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        let rows = self
            .guardian
            .store()
            .list_cleanuperr_audit_log(limit.clamp(1, 500), 0)
            .await?;
        let recent = self.cleanuperr_runner.recent_summaries().await;
        Ok(json!({ "count": rows.len(), "items": rows, "recent_runs": recent }))
    }

    // -------------------------------------------------------------------------
    // Parity 09: Bazarr Subtitles & PostProcess Worker Pool
    // -------------------------------------------------------------------------

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_list_profiles(&self) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        let profiles =
            monarr_postprocess::providers::list_subtitle_language_profiles(&self.db).await?;
        Ok(json!({ "count": profiles.len(), "profiles": profiles }))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_upsert_profile(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        self.ensure_mutations_allowed("subtitles_upsert_profile")
            .await?;
        let mut profile: monarr_postprocess::SubtitleLanguageProfile = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid subtitle profile payload: {e}")))?;
        if profile.id.trim().is_empty() {
            profile.id = uuid::Uuid::new_v4().to_string();
        }
        profile.updated_at = chrono::Utc::now();
        monarr_postprocess::providers::upsert_subtitle_language_profile(&self.db, &profile).await?;
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(profile).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_delete_profile(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        self.ensure_mutations_allowed("subtitles_delete_profile")
            .await?;
        let deleted =
            monarr_postprocess::providers::delete_subtitle_language_profile(&self.db, id).await?;
        self.wanted_subtitles_cache.invalidate();
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_set_item_profile(&self, item_id: &str, profile_id: &str) -> Result<Value> {
        self.cp_subtitles_set_item_profile(item_id, profile_id)
            .await
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_item_tracks(&self, item_id: &str) -> Result<Value> {
        self.cp_subtitles_item_tracks(item_id).await
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_search_item(&self, item_id: &str, file_id: Option<&str>) -> Result<Value> {
        self.cp_subtitles_search_item(item_id, file_id).await
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_download(&self, req: Value) -> Result<Value> {
        self.cp_subtitles_download(req).await
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_sync(&self, req: Value) -> Result<Value> {
        self.cp_subtitles_sync(req).await
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_blacklist(&self, item_id: Option<&str>) -> Result<Value> {
        self.cp_subtitles_blacklist(item_id).await
    }

    #[cfg(feature = "media-subtitles")]
    async fn subtitles_history(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::MediaSubtitles)?;
        let rows =
            monarr_postprocess::providers::list_subtitle_history(&self.db, None, limit, 0).await?;
        Ok(json!({ "count": rows.len(), "items": rows }))
    }

    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections"
    ))]
    async fn postprocess_list_jobs(&self, status: Option<&str>, limit: usize) -> Result<Value> {
        self.gate_any(monarr_core::POSTPROCESS_CAPABLE_MODULES)?;
        let jobs = monarr_postprocess::list_postprocess_jobs_filtered(
            &self.db,
            None,
            status,
            None,
            limit.clamp(1, 500),
            0,
        )
        .await?;
        Ok(json!({ "count": jobs.len(), "jobs": jobs }))
    }

    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections"
    ))]
    async fn postprocess_enqueue_job(&self, req: Value) -> Result<Value> {
        self.cp_postprocess_enqueue_job(req).await
    }

    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections"
    ))]
    async fn postprocess_retry_job(&self, id: &str) -> Result<Value> {
        self.gate_any(monarr_core::POSTPROCESS_CAPABLE_MODULES)?;
        self.ensure_mutations_allowed("postprocess_retry_job")
            .await?;
        let job = monarr_postprocess::retry_postprocess_job_manual(&self.db, id).await?;
        self.postprocess_worker.notify_wakeup();
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections"
    ))]
    async fn postprocess_cancel_job(&self, id: &str) -> Result<Value> {
        self.gate_any(monarr_core::POSTPROCESS_CAPABLE_MODULES)?;
        self.ensure_mutations_allowed("postprocess_cancel_job")
            .await?;
        let job = monarr_postprocess::cancel_postprocess_job(&self.db, id).await?;
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    // -------------------------------------------------------------------------
    // Parity 10: Seerr Auth, Users, Invites, Quotas, Issues & Notifications
    // -------------------------------------------------------------------------

    #[cfg(feature = "requests")]
    async fn seerr_auth_check(&self) -> Result<Value> {
        let user_count = self.auth_service.count_users().await?;
        let admin_count = self.auth_service.count_admins().await?;
        Ok(json!({
            "users_total": user_count,
            "admins_total": admin_count,
            "setup_required": user_count == 0,
        }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_authenticate_local(&self, username: &str, password: &str) -> Result<Value> {
        if username == "__plex_pin__" {
            return self.seerr_authenticate_plex_pin(password).await;
        }
        let (user, sess) = self
            .auth_service
            .authenticate_local(username, password, None, None)
            .await?;
        Ok(json!({
            "session_id": sess.session_id,
            "token": sess.raw_token.expose_secret(),
            "expires_at": sess.expires_at,
            "user": user,
        }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
        match self.auth_service.validate_session(token).await? {
            Some((user, session)) => Ok(json!({
                "valid": true,
                "user": user,
                "session": session,
            })),
            None => Ok(json!({ "valid": false })),
        }
    }

    #[cfg(feature = "requests")]
    async fn seerr_logout_session(&self, token: &str) -> Result<Value> {
        let revoked = self.auth_service.revoke_session_by_token(token).await?;
        Ok(json!({ "revoked": revoked }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_list_users(&self) -> Result<Value> {
        let users = self.auth_service.list_users().await?;
        Ok(json!({ "count": users.len(), "users": users }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_create_user(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_create_user").await?;
        if req.get("__action").and_then(Value::as_str) == Some("import_plex_friends") {
            return self.seerr_import_plex_friends(&req).await;
        }
        let input: monarr_arr::ops::seerr::auth::CreateUserInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid create user payload: {e}")))?;
        let user = self.auth_service.create_user(input).await?;
        serde_json::to_value(user).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_update_user(&self, id: &str, patch: Value) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_update_user").await?;
        let input: monarr_arr::ops::seerr::auth::UpdateUserInput = serde_json::from_value(patch)
            .map_err(|e| MonarrError::Parse(format!("invalid update user payload: {e}")))?;
        let user = self.auth_service.update_user(id, input).await?;
        serde_json::to_value(user).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_delete_user(&self, id: &str) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_delete_user").await?;
        let deleted = self.auth_service.delete_user(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_create_invite(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_create_invite").await?;
        let input: monarr_arr::ops::seerr::auth::CreateInviteInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid create invite payload: {e}")))?;
        let inv = self.auth_service.create_invite(input).await?;
        serde_json::to_value(inv).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_list_invites(&self) -> Result<Value> {
        let invites = self.auth_service.list_invites().await?;
        Ok(json!({ "count": invites.len(), "invites": invites }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_delete_invite(&self, id: &str) -> Result<Value> {
        self.ensure_mutations_allowed("seerr_delete_invite").await?;
        let deleted = self.auth_service.delete_invite(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_redeem_invite(&self, req: Value) -> Result<Value> {
        self.cp_seerr_redeem_invite(req).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_user_quota(&self, user_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let user = self
            .auth_service
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))?;
        let quota = self.seerr.get_user_quota_status(&user).await?;
        serde_json::to_value(quota).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_submit_rich_request(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_submit_rich_request")
            .await?;
        let user_id = req
            .get("user_id")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'user_id'".into()))?;
        let user = self
            .auth_service
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))?;
        let input: monarr_arr::ops::seerr::SubmitRichRequestInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid rich request payload: {e}")))?;
        let rec = self.seerr.submit_user_request(&user, input).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_approve_request_rich(&self, id: &str, opts: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_approve_request_rich")
            .await?;
        let parsed: monarr_arr::ops::seerr::ApproveRequestOptions =
            serde_json::from_value(opts).unwrap_or_default();
        let rec = self.seerr.approve_request_with_options(id, parsed).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_list_issues(&self, filter: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let parsed: monarr_arr::ops::seerr::issues::IssueListFilter =
            serde_json::from_value(filter).unwrap_or_default();
        let rows = self.seerr.issues().list_issues(parsed).await?;
        Ok(json!({ "count": rows.len(), "issues": rows }))
    }

    #[cfg(feature = "requests")]
    async fn seerr_report_issue(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_report_issue").await?;
        let input: monarr_arr::ops::seerr::issues::ReportIssueInput =
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid issue payload: {e}")))?;
        let rec = self.seerr.report_issue(input).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn seerr_add_issue_comment(&self, issue_id: &str, req: Value) -> Result<Value> {
        self.cp_seerr_add_issue_comment(issue_id, req).await
    }

    #[cfg(feature = "requests")]
    async fn seerr_resolve_issue(&self, issue_id: &str, resolved_by: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_resolve_issue").await?;
        let rec = self
            .seerr
            .issues()
            .resolve_issue(issue_id, None, resolved_by, None)
            .await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "notifications")]
    async fn notification_list_channels(&self) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let channels = self.notifiarr.list_db_channels().await?;
        Ok(json!({ "count": channels.len(), "channels": channels }))
    }

    #[cfg(feature = "notifications")]
    async fn notification_upsert_channel(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        self.ensure_mutations_allowed("notification_upsert_channel")
            .await?;
        let input: monarr_arr::ops::notifiarr::UpsertNotificationChannelInput =
            serde_json::from_value(req).map_err(|e| {
                MonarrError::Parse(format!("invalid notification channel payload: {e}"))
            })?;
        let rec = self.notifiarr.upsert_db_channel(input).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "notifications")]
    async fn notification_delete_channel(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        self.ensure_mutations_allowed("notification_delete_channel")
            .await?;
        let deleted = self.notifiarr.delete_db_channel(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "notifications")]
    async fn notification_test_channel(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let rec = self.notifiarr.test_db_channel(id).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "notifications")]
    async fn notification_list_deliveries(&self, limit: usize) -> Result<Value> {
        self.gate(ModuleId::Notifications)?;
        let rows = self
            .notifiarr
            .list_deliveries(None, limit.clamp(1, 500))
            .await?;
        Ok(json!({ "count": rows.len(), "deliveries": rows }))
    }

    // -------------------------------------------------------------------------
    // Deep qBittorrent Control, Fleet Observability & Transfer Operations
    // -------------------------------------------------------------------------

    #[cfg(feature = "bt-external")]
    async fn bt_piece_states(&self, info_hash: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qb = self
            .transfers
            .find_qbit_backend_for_transfer(info_hash)
            .await?;
        let states = qb.piece_states_impl(info_hash).await?;
        Ok(json!({
            "info_hash": info_hash,
            "instance_id": qb.instance_id(),
            "states": states,
            "pieces": states,
        }))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_list_categories(&self, instance_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let cats = self
            .transfers
            .list_categories_for_instance(instance_id)
            .await?;
        Ok(json!({ "count": cats.len(), "categories": cats }))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_upsert_category(
        &self,
        instance_id: Option<&str>,
        name: &str,
        save_path: &str,
        download_path: Option<&str>,
    ) -> Result<Value> {
        let opts = monarr_core::QbitCategoryOptions {
            save_path: save_path.to_string(),
            download_path: download_path.map(ToOwned::to_owned),
            download_path_enabled: download_path.map(|s| !s.trim().is_empty()),
            ..Default::default()
        };
        self.bt_upsert_category_with_options(instance_id, name, opts)
            .await
    }

    #[cfg(feature = "bt-external")]
    async fn bt_upsert_category_with_options(
        &self,
        instance_id: Option<&str>,
        name: &str,
        opts: monarr_core::QbitCategoryOptions,
    ) -> Result<Value> {
        self.cp_bt_upsert_category_with_options(instance_id, name, opts)
            .await
    }

    #[cfg(feature = "bt-external")]
    async fn bt_remove_categories(
        &self,
        instance_id: Option<&str>,
        names: Vec<String>,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_remove_categories")
            .await?;
        let count = names.len();
        self.transfers
            .remove_categories_for_instance(instance_id, &names)
            .await?;
        Ok(json!({ "ok": true, "removed": count, "names": names }))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_list_tags(&self, instance_id: Option<&str>) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let tags = self.transfers.list_tags_for_instance(instance_id).await?;
        Ok(json!({ "count": tags.len(), "tags": tags }))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_create_tags(&self, instance_id: Option<&str>, tags: Vec<String>) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_create_tags").await?;
        self.transfers
            .create_tags_for_instance(instance_id, &tags)
            .await?;
        Ok(json!({ "ok": true, "tags": tags }))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_delete_tags(&self, instance_id: Option<&str>, tags: Vec<String>) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_delete_tags").await?;
        let count = tags.len();
        self.transfers
            .delete_tags_for_instance(instance_id, &tags)
            .await?;
        Ok(json!({ "ok": true, "deleted": count, "tags": tags }))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_set_queue_priority(&self, info_hash: &str, op: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_set_queue_priority")
            .await?;
        let qb = self
            .transfers
            .find_qbit_backend_for_transfer(info_hash)
            .await?;
        qb.set_queue_priority(info_hash, op).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash, "op": op }))
    }

    #[cfg(feature = "bt-external")]
    async fn bt_rename_file(
        &self,
        info_hash: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_rename_file").await?;
        let qb = self
            .transfers
            .find_qbit_backend_for_transfer(info_hash)
            .await?;
        qb.rename_file_impl(info_hash, old_path, new_path).await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "old_path": old_path, "new_path": new_path }),
        )
    }

    #[cfg(feature = "bt-external")]
    async fn bt_rename_folder(
        &self,
        info_hash: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("bt_rename_folder").await?;
        let qb = self
            .transfers
            .find_qbit_backend_for_transfer(info_hash)
            .await?;
        qb.rename_folder_impl(info_hash, old_path, new_path).await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "old_path": old_path, "new_path": new_path }),
        )
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_reannounce(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.transfers.reannounce_transfer(info_hash).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.transfers.export_torrent(info_hash).await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_set_share_limits(
        &self,
        info_hash: &str,
        ratio_limit: Option<f64>,
        seed_time_mins: Option<i64>,
    ) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("bt_set_share_limits").await?;
        let patch = TransferTuningPatch {
            ratio_limit,
            seeding_time_limit_mins: seed_time_mins,
            ..Default::default()
        };
        self.transfers.tune_transfer(info_hash, &patch).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_set_file_priority(
        &self,
        info_hash: &str,
        file_indices: Vec<usize>,
        prio: u8,
    ) -> Result<Value> {
        self.cp_bt_set_file_priority(info_hash, file_indices, prio)
            .await
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_toggle_sequential(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("bt_toggle_sequential")
            .await?;
        let detail = self.transfers.inspect_transfer(info_hash).await?;
        let next = !detail.sequential_download;
        let patch = TransferTuningPatch {
            sequential_download: Some(next),
            ..Default::default()
        };
        self.transfers.tune_transfer(info_hash, &patch).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash, "sequential_download": next }))
    }

    #[cfg(any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn bt_toggle_first_last(&self, info_hash: &str) -> Result<Value> {
        self.gate_any(&[ModuleId::BtExternal, ModuleId::Usenet])?;
        self.ensure_mutations_allowed("bt_toggle_first_last")
            .await?;
        let detail = self.transfers.inspect_transfer(info_hash).await?;
        let next = !detail.first_last_piece_prio;
        let patch = TransferTuningPatch {
            first_last_piece_prio: Some(next),
            ..Default::default()
        };
        self.transfers.tune_transfer(info_hash, &patch).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash, "first_last_piece_prio": next }))
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_rename(&self, info_hash: &str, new_name: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("transfer_rename").await?;
        let qb = self
            .transfers
            .find_qbit_backend_for_transfer(info_hash)
            .await?;
        qb.rename_transfer_impl(info_hash, new_name).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash, "name": new_name }))
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_webseeds(&self, info_hash: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qb = self
            .transfers
            .find_qbit_backend_for_transfer(info_hash)
            .await?;
        let webseeds = qb.webseeds_impl(info_hash).await?;
        Ok(json!({ "info_hash": info_hash, "count": webseeds.len(), "webseeds": webseeds }))
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_batch_control(&self, req: Value) -> Result<Value> {
        self.cp_transfer_batch_control(req).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instances_list(&self) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let instances = self.transfers.qbit_instances_snapshot().await;
        Ok(json!({
            "count": instances.len(),
            "instances": instances,
        }))
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_preferences_get(&self, instance_id: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        let prefs = qb.get_safe_preferences().await?;
        serde_json::to_value(prefs).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_preferences_patch(
        &self,
        instance_id: &str,
        patch: Value,
    ) -> Result<Value> {
        self.cp_qbit_instance_preferences_patch(instance_id, patch)
            .await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_logs(
        &self,
        instance_id: &str,
        kind: &str,
        last_known_id: Option<i64>,
        limit: usize,
    ) -> Result<Value> {
        self.cp_qbit_instance_logs(instance_id, kind, last_known_id, limit)
            .await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_verify_paths(&self, instance_id: &str) -> Result<Value> {
        self.cp_qbit_instance_verify_paths(instance_id).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_diagnose(&self, instance_id: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        let diag = qb.diagnose_instance().await?;
        serde_json::to_value(diag).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_network_interfaces(&self, instance_id: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        let interfaces = qb.network_interfaces().await?;
        Ok(json!({
            "instance_id": qb.instance_id(),
            "count": interfaces.len(),
            "interfaces": interfaces,
        }))
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_instance_test(&self, req: Value) -> Result<Value> {
        self.cp_qbit_instance_test(req).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_session_control(&self, instance_id: &str, action: &str) -> Result<Value> {
        self.cp_qbit_session_control(instance_id, action).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_speed_limits_v2(
        &self,
        instance_id: &str,
        update: Option<Value>,
    ) -> Result<Value> {
        self.cp_qbit_speed_limits_v2(instance_id, update).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_free_space_at_path(&self, instance_id: &str, path: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qb = self.transfers.qbit_backend(Some(instance_id)).await?;
        let trimmed = path.trim();
        let free_bytes = qb.get_free_space_at_path(trimmed).await?;
        Ok(json!({
            "instance_id": qb.instance_id(),
            "path": trimmed,
            "free_bytes": free_bytes,
        }))
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_rotate_api_key(&self, instance_id: &str) -> Result<Value> {
        self.cp_qbit_rotate_api_key(instance_id).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_fleet_ip_audit(&self) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let audit = self.transfers.audit_fleet_egress_ips().await;
        serde_json::to_value(audit).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_db_health(&self, instance_id: &str) -> Result<Value> {
        self.cp_qbit_db_health(instance_id).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_db_backup(&self, instance_id: &str, req: Value) -> Result<Value> {
        self.cp_qbit_db_backup(instance_id, req).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_db_compact(&self, instance_id: &str, req: Value) -> Result<Value> {
        self.cp_qbit_db_compact(instance_id, req).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_managed_status(&self, instance_id: &str) -> Result<Value> {
        self.cp_qbit_managed_status(instance_id).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_managed_action(&self, instance_id: &str, req: Value) -> Result<Value> {
        self.cp_qbit_managed_action(instance_id, req).await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_hook_ingest(
        &self,
        instance_id: &str,
        timestamp: &str,
        signature: &str,
        raw_body: &[u8],
    ) -> Result<Value> {
        self.cp_qbit_hook_ingest(instance_id, timestamp, signature, raw_body)
            .await
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_tuner_status(&self, instance_id: &str) -> Result<Value> {
        self.gate(ModuleId::BtExternal)?;
        let qbit_cfg = self.find_qbit_config(instance_id).await?;
        let canonical_id = qbit_cfg.effective_instance_id();
        let key = canonical_id.to_ascii_lowercase();
        let status = {
            let mut guard = self.qbit_tuners.lock().await;
            let tuner = guard
                .entry(key)
                .or_insert_with(|| Self::default_qbit_tuner_for_cfg(&qbit_cfg));
            tuner.status()
        };
        let mut val =
            serde_json::to_value(status).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("instance_id".into(), Value::String(canonical_id));
        }
        Ok(val)
    }

    #[cfg(feature = "bt-external")]
    async fn qbit_tuner_control(&self, instance_id: &str, req: Value) -> Result<Value> {
        self.cp_qbit_tuner_control(instance_id, req).await
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_set_comment(
        &self,
        hashes: &[String],
        comment: &str,
        instance_id: Option<&str>,
    ) -> Result<Value> {
        self.cp_transfer_set_comment(hashes, comment, instance_id)
            .await
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_piece_availability(&self, info_hash: &str) -> Result<Value> {
        self.cp_transfer_piece_availability(info_hash).await
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_webseeds_mutate(&self, info_hash: &str, req: Value) -> Result<Value> {
        self.cp_transfer_webseeds_mutate(info_hash, req).await
    }

    #[cfg(feature = "bt-external")]
    async fn transfer_add_peers(
        &self,
        hashes: &[String],
        peers: &[String],
        instance_id: Option<&str>,
    ) -> Result<Value> {
        self.cp_transfer_add_peers(hashes, peers, instance_id).await
    }

    #[cfg(feature = "bt-external")]
    async fn torrent_create(&self, req: Value) -> Result<Value> {
        self.cp_torrent_create(req).await
    }

    // -------------------------------------------------------------------------
    // Parity 12: Kometa Collections, YAML Rules & Poster Overlays
    // -------------------------------------------------------------------------

    #[cfg(feature = "collections")]
    async fn kometa_list_rules(&self) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let rules =
            monarr_arr::postops::kometa::db::list_kometa_rules(&self.db, None, false).await?;
        Ok(json!({ "count": rules.len(), "rules": rules }))
    }

    #[cfg(feature = "collections")]
    async fn kometa_upsert_rule(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        self.ensure_mutations_allowed("kometa_upsert_rule").await?;
        let mut rule: monarr_arr::postops::kometa::db::KometaRuleRow = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid kometa rule payload: {e}")))?;
        if rule.id.trim().is_empty() {
            rule.id = uuid::Uuid::new_v4().to_string();
        }
        rule.updated_at = chrono::Utc::now();
        monarr_arr::postops::kometa::db::upsert_kometa_rule(&self.db, &rule).await?;
        serde_json::to_value(rule).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "collections")]
    async fn kometa_delete_rule(&self, id: &str) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        self.ensure_mutations_allowed("kometa_delete_rule").await?;
        let deleted = monarr_arr::postops::kometa::db::delete_kometa_rule(&self.db, id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(feature = "collections")]
    async fn kometa_import_yaml(&self, yaml: &str, dry_run: bool) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        if !dry_run {
            self.ensure_mutations_allowed("kometa_import_yaml").await?;
        }
        let parsed = monarr_arr::postops::kometa::rules::parse_kometa_yaml(yaml)?;
        let mut imported_rules = 0usize;
        if !dry_run {
            for r in &parsed.rules {
                monarr_arr::postops::kometa::db::upsert_kometa_rule(&self.db, r).await?;
                imported_rules += 1;
            }
        }
        Ok(json!({
            "dry_run": dry_run,
            "imported_rules": imported_rules,
            "parsed": parsed,
        }))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_dry_run(&self, rule_ids: Option<Vec<String>>) -> Result<Value> {
        self.cp_kometa_dry_run(rule_ids).await
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_sync_plex(&self, req: Value) -> Result<Value> {
        self.cp_kometa_sync_plex(req).await
    }

    #[cfg(feature = "collections")]
    async fn kometa_overlay_status(&self) -> Result<Value> {
        self.gate(ModuleId::Collections)?;
        let states =
            monarr_arr::postops::kometa::db::list_kometa_overlay_states(&self.db, None).await?;
        let applied_count = states.iter().filter(|s| s.applied_hash.is_some()).count();
        let originals_bytes = self.kometa.compositor().originals_store().total_bytes();
        Ok(json!({
            "total": states.len(),
            "applied_count": applied_count,
            "originals_bytes": originals_bytes,
            "states": states,
        }))
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_overlay_preview(&self, item_id: &str, req: Value) -> Result<Value> {
        self.cp_kometa_overlay_preview(item_id, req).await
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_overlay_apply(&self, req: Value) -> Result<Value> {
        self.cp_kometa_overlay_apply(req).await
    }

    #[cfg(all(feature = "collections", feature = "plex"))]
    async fn kometa_overlay_reset(&self, item_id: Option<&str>) -> Result<Value> {
        self.cp_kometa_overlay_reset(item_id).await
    }

    async fn mcp_audit_list(&self, limit: usize) -> Result<Value> {
        let rows = self.db.list_mcp_audit(limit.clamp(1, 200)).await?;
        Ok(json!({ "items": rows }))
    }

    async fn list_buckets(&self) -> Result<Value> {
        self.cp_list_buckets().await
    }

    async fn create_bucket(&self, req: Value) -> Result<Value> {
        self.cp_create_bucket(req).await
    }

    async fn update_bucket(&self, id: &str, req: Value) -> Result<Value> {
        self.cp_update_bucket(id, req).await
    }

    async fn delete_bucket(&self, id: &str) -> Result<Value> {
        self.cp_delete_bucket(id).await
    }

    async fn catalog_item_buckets(&self) -> Result<std::collections::HashMap<String, String>> {
        self.db.list_catalog_item_buckets().await
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    async fn update_library_item(&self, id: &str, req: Value) -> Result<Value> {
        self.cp_update_library_item(id, req).await
    }

    async fn unified_search(&self, query: &str, sources: Option<&str>) -> Result<Value> {
        self.cp_unified_search(query, sources).await
    }

    async fn unified_search_add(&self, req: Value) -> Result<Value> {
        self.cp_unified_search_add(req).await
    }
}
