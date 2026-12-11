use async_trait::async_trait;
use monarr_core::{
    AddTransferRequest, CatalogItem, DeletePolicy, MediaKind, ModuleDescriptor, ModuleId,
    MonarrError, QbitAddOptions, QbitCategoryOptions, Result, SearchQuery, SecretString,
    TransferAction, TransferInfo,
};
use serde_json::Value;
use std::collections::BTreeMap;

fn single_json_chunk_receiver(
    val: &Value,
    label: &str,
) -> Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>>>> {
    let bytes = serde_json::to_vec(val)
        .map_err(|e| MonarrError::Internal(format!("{label} serialize failed: {e}")))?;
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let _ = tx.try_send(Ok(bytes));
    Ok(rx)
}

/// Decoupled control-plane interface consumed by `monarr-web` and `monarr-mcp`
/// and implemented by `bin/monarr` according to compiled Cargo features + runtime toggles.
#[async_trait]
pub trait ControlPlane: Send + Sync {
    async fn status_json(&self) -> Result<Value>;
    async fn list_modules(&self) -> Vec<ModuleDescriptor>;
    async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor>;

    async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
        Err(MonarrError::ModuleNotCompiled(id))
    }
    async fn require_any_module_enabled(&self, ids: &[ModuleId]) -> Result<()> {
        match ids.first() {
            Some(&first) => Err(MonarrError::ModuleNotCompiled(first)),
            None => Ok(()),
        }
    }

    async fn get_redacted_config(&self) -> Result<Value>;
    async fn patch_config(&self, patch: Value) -> Result<Value>;
    async fn live_mcp_config(&self) -> Option<monarr_core::config::McpConfig> {
        None
    }

    async fn list_indexers(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn sync_indexers(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn test_indexer(&self, _id: &str) -> Result<String> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn search_indexers(&self, _query: SearchQuery) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn indexer_presets(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn upsert_native_indexer(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn delete_native_indexer(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn add_transfer_with_options(
        &self,
        req: AddTransferRequest,
        _opts: QbitAddOptions,
    ) -> Result<TransferInfo> {
        self.add_transfer(req).await
    }
    async fn control_transfer(
        &self,
        _info_hash: &str,
        _action: TransferAction,
        _delete_policy: DeletePolicy,
    ) -> Result<()> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }

    async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn add_library_item(&self, _req: Value) -> Result<CatalogItem> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn discover_library(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn storage_stats(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("storage".into()))
    }
    async fn storage_scan(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("storage".into()))
    }

    async fn discover_local_arr(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("arr_discover".into()))
    }
    async fn port_local_arr(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("arr_port".into()))
    }

    async fn crossseed_scan(&self, _torrent_bytes: Vec<u8>, _dry_run: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::CrossSeed))
    }

    async fn guardian_audit(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_prune(
        &self,
        _dry_run: Option<bool>,
        _policy: Option<DeletePolicy>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_prune_selected(
        &self,
        dry_run: Option<bool>,
        policy: Option<DeletePolicy>,
        _info_hashes: Option<Vec<String>>,
    ) -> Result<Value> {
        self.guardian_prune(dry_run, policy).await
    }
    async fn guardian_history(&self, _limit: usize) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }

    async fn mediaserver_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaServer))
    }

    // ---- Full *arr Ecosystem Operations ----

    async fn ecosystem_overview(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("ecosystem".into()))
    }
    async fn library_item_provenance(&self, _item_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn library_item_search(&self, _item_id: &str, _profile: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn library_item_grab(&self, _item_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn library_item_nodes(&self, _item_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn add_library_node(&self, _item_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn add_external_id(&self, _item_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn blocklist_transfer(&self, _info_hash: &str, _reason: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn run_hunt_cycle(&self, _execute_searches: bool) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("hunter".into()))
    }
    async fn evaluate_queue_hygiene(&self, _dry_run: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn scan_subtitles(&self, _dry_run: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn plan_transcode(&self, _dry_run: Option<bool>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Transcode))
    }
    async fn execute_transcode_job(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Transcode))
    }
    async fn run_integrity_check(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Integrity))
    }
    async fn run_integrity_check_with_options(
        &self,
        _limit: Option<usize>,
        _time_budget_ms: Option<u64>,
    ) -> Result<Value> {
        self.run_integrity_check().await
    }
    async fn run_integrity_check_detailed(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
        _use_ffprobe: bool,
        _include_sha256: bool,
    ) -> Result<Value> {
        self.run_integrity_check_with_options(limit, time_budget_ms)
            .await
    }
    async fn evaluate_collections(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Collections))
    }
    async fn sync_collections_to_plex(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Collections))
    }
    async fn list_policy_bundles(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::PolicySync))
    }
    async fn sync_policy_bundle(&self, _bundle_id: &str, _dry_run: Option<bool>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::PolicySync))
    }
    async fn list_requests(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn submit_request(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn approve_request(&self, _request_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn decline_request(&self, _request_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn delete_request(&self, _request_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn evaluate_retention(
        &self,
        _min_unwatched_days: Option<u32>,
        _dry_run: Option<bool>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Retention))
    }
    async fn retention_rules_list(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Retention))
    }
    async fn retention_rule_upsert(&self, _rule: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Retention))
    }
    async fn retention_rule_delete(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Retention))
    }
    async fn retention_queue_list(&self, _status: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Retention))
    }
    async fn retention_queue_execute(&self, _dry_run: Option<bool>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Retention))
    }
    async fn record_watch_event(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("telemetry".into()))
    }
    async fn telemetry_summary(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("telemetry".into()))
    }
    async fn notification_history(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Notifications))
    }
    async fn send_test_notification(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Notifications))
    }
    async fn list_invites(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn create_invite(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn redeem_invite(&self, _code: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn redeem_invite_with_user(
        &self,
        code: &str,
        _username: Option<&str>,
        _email: Option<&str>,
    ) -> Result<Value> {
        self.redeem_invite(code).await
    }
    async fn list_live_channels(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn upsert_live_channel(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_import_m3u(&self, _m3u: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_m3u(&self) -> Result<String> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_xmltv(&self) -> Result<String> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }

    // -------------------------------------------------------------------------
    // Sonarr v4 & Radarr v5 fidelity surface
    // -------------------------------------------------------------------------

    async fn tv_series_detail(&self, _item_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn tv_apply_monitoring(&self, _item_id: &str, _monitor_type: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn library_node_monitor(
        &self,
        _item_id: &str,
        _node_id: &str,
        _monitored: bool,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn movie_detail(&self, _item_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn movie_update(
        &self,
        _item_id: &str,
        _monitored: Option<bool>,
        _quality_profile_id: Option<i64>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn movie_collections_list(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn interactive_search(&self, _item_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn wanted_missing(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn wanted_unreleased(
        &self,
        _kind: Option<MediaKind>,
        _stage: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn wanted_cutoff(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn activity_queue(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn activity_history(&self, _item_id: Option<&str>, _limit: usize) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn blocklist_list(&self, _item_id: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn blocklist_remove(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn calendar_events(
        &self,
        _start: Option<&str>,
        _end: Option<&str>,
        _include_unmonitored: bool,
        _horizon_overlay: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn rename_preview(&self, _item_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn rename_apply(&self, _item_id: &str, _dry_run: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn quality_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn quality_profile_upsert(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn custom_formats_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn custom_format_upsert(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn delay_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn release_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn naming_config_get(&self, kind: MediaKind) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(match kind {
            MediaKind::Movie => ModuleId::MediaMovies,
            _ => ModuleId::MediaTv,
        }))
    }
    async fn naming_config_set(&self, kind: MediaKind, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(match kind {
            MediaKind::Movie => ModuleId::MediaMovies,
            _ => ModuleId::MediaTv,
        }))
    }

    // -------------------------------------------------------------------------
    // Horizon Multi-Source TV & Movie Schedule Radar + Bounded Curator
    // -------------------------------------------------------------------------

    async fn horizon_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Horizon))
    }
    async fn horizon_recent(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Horizon))
    }
    async fn horizon_premieres(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Horizon))
    }
    async fn horizon_next(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Horizon))
    }
    async fn horizon_conflicts(&self, _status: Option<&str>, _limit: usize) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Horizon))
    }
    async fn horizon_sync(&self, _sources: Option<Vec<String>>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Horizon))
    }
    async fn horizon_curate(
        &self,
        _dry_run: bool,
        _limit: Option<usize>,
        _backend_override: Option<String>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Horizon))
    }
    async fn horizon_resolve_conflict(&self, _conflict_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Horizon))
    }
    async fn horizon_track_title(&self, _title_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Horizon))
    }
    async fn horizon_set_title_state(&self, _title_id: &str, _state: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Horizon))
    }
    async fn horizon_audit(&self, _limit: usize) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Horizon))
    }

    // -------------------------------------------------------------------------
    // Deep BitTorrent Control, Per-Tracker Routing & Lossless Migration
    // -------------------------------------------------------------------------

    async fn inspect_transfer(&self, _info_hash: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn tune_transfer(&self, _info_hash: &str, _patch: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn set_transfer_location(&self, _info_hash: &str, _path: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn set_transfer_file_priority(
        &self,
        _info_hash: &str,
        _file_ids: Vec<usize>,
        _priority: u8,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bind_transfer_files(&self, _info_hash: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn set_library_node_priority(
        &self,
        _item_id: &str,
        _node_id: &str,
        _priority: u8,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn edit_transfer_trackers(&self, _info_hash: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn ban_transfer_peers(&self, _peers: Vec<String>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn transfer_global_limits(&self, _update: Option<Value>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn transfer_global_limits_for_instance(
        &self,
        _instance_id: Option<&str>,
        update: Option<Value>,
    ) -> Result<Value> {
        self.transfer_global_limits(update).await
    }
    async fn transfer_routing_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn update_transfer_route(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn migrate_transfers(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn diagnose_transfer(&self, _info_hash: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }

    // -------------------------------------------------------------------------
    // Native TV Automation & Temporary Sonarr v3 Compatibility Surface
    // -------------------------------------------------------------------------

    async fn tv_rss_sync(&self, _dry_run: Option<bool>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn tv_refresh_metadata(&self, _item_id: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_lookup(&self, _term: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_series_list(&self, _tvdb_id: Option<u64>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_series_get(&self, _id: u64) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_series_add(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_series_update(&self, _id: u64, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_series_delete(
        &self,
        _id: u64,
        _delete_files: bool,
        _add_import_exclusion: bool,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_episodes(
        &self,
        _series_id: Option<u64>,
        _episode_ids: Option<Vec<u64>>,
        _episode_file_id: Option<u64>,
        _include_episode_file: bool,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_episodes_stream(
        &self,
        series_id: Option<u64>,
        episode_ids: Option<Vec<u64>>,
        episode_file_id: Option<u64>,
        include_episode_file: bool,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>>>> {
        let val = self
            .sonarr_compat_episodes(
                series_id,
                episode_ids,
                episode_file_id,
                include_episode_file,
            )
            .await?;
        single_json_chunk_receiver(&val, "sonarr episodes")
    }
    async fn sonarr_compat_episode_update(&self, _id: u64, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_episode_files(
        &self,
        _series_id: Option<u64>,
        _file_ids: Option<Vec<u64>>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_episode_files_stream(
        &self,
        series_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>>>> {
        let val = self
            .sonarr_compat_episode_files(series_id, file_ids)
            .await?;
        single_json_chunk_receiver(&val, "sonarr episode files")
    }
    async fn sonarr_compat_episode_file_delete(&self, _file_id: u64) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_root_folders(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_quality_profiles(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_tags(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_tag_create(&self, _label: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn arr_compat_tags(&self, domain: &str) -> Result<Value> {
        let _ = domain;
        self.sonarr_compat_tags().await
    }
    async fn arr_compat_tag_create(&self, domain: &str, label: &str) -> Result<Value> {
        let _ = domain;
        self.sonarr_compat_tag_create(label).await
    }
    async fn arr_compat_tag_update(&self, domain: &str, _id: u64, _label: &str) -> Result<Value> {
        let _ = domain;
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn arr_compat_tag_delete(&self, domain: &str, _id: u64) -> Result<Value> {
        let _ = domain;
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_command(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_release_push(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_queue(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_history(&self, _page_size: usize) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sonarr_compat_wanted(&self, _cutoff: bool, _page_size: usize) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }

    // -------------------------------------------------------------------------
    // Native Movie Automation, Shared *arr Endpoints & Radarr v3 Compat
    // -------------------------------------------------------------------------

    async fn movie_rss_sync(&self, _dry_run: Option<bool>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn movie_refresh_metadata(&self, _item_id: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn movie_collection_update(&self, _id: &str, _monitored: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn movie_collection_delete(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn movie_exclusions_list(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn movie_exclusion_add(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn movie_exclusion_delete(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn quality_definitions_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn quality_definition_upsert(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn manual_import_preview(
        &self,
        _folder: &str,
        _kind: Option<MediaKind>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn manual_import_execute(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }

    async fn arr_compat_commands_list(&self, _domain: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn arr_compat_command_get(&self, _domain: &str, _id: u64) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn arr_compat_command_execute(&self, _domain: &str, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn arr_compat_quality_definitions(&self, _kind: MediaKind) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn arr_compat_custom_formats(&self, _kind: MediaKind) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }

    async fn radarr_compat_lookup(
        &self,
        _term: &str,
        _tmdb_id: Option<u64>,
        _imdb_id: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_movie_list(&self, _tmdb_id: Option<u64>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_movie_get(&self, _id: u64) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_movie_add(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_movie_update(&self, _id: u64, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_movie_delete(
        &self,
        _id: u64,
        _delete_files: bool,
        _add_import_exclusion: bool,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_movie_files(
        &self,
        _movie_id: Option<u64>,
        _file_ids: Option<Vec<u64>>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_movie_file_delete(&self, _file_id: u64) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_collections(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_collection_update(&self, _id: u64, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_exclusions_list(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_exclusion_add(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_exclusion_delete(&self, _id: u64) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_root_folders(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_quality_profiles(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_release_push(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_queue(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_history(&self, _page_size: usize) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_wanted(&self, _cutoff: bool, _page_size: usize) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_calendar(
        &self,
        _start: Option<String>,
        _end: Option<String>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }

    // -------------------------------------------------------------------------
    // Native Email (MuddleMail Self-Provisioning + IMAP/POP3/SMTP Notifications)
    // -------------------------------------------------------------------------

    async fn email_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("email".into()))
    }
    async fn email_configure(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("email".into()))
    }
    async fn email_provision_muddlemail(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("email".into()))
    }
    async fn email_test(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("email".into()))
    }
    async fn email_send(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("email".into()))
    }
    async fn racer_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn list_racer_filters(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn upsert_racer_filter(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn delete_racer_filter(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn tv_release_metrics(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn onboarding_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("onboarding".into()))
    }
    async fn onboarding_configure_irc_bridge(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn onboarding_provision_irc_bridge(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn onboarding_test_summary(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("onboarding".into()))
    }

    // -------------------------------------------------------------------------
    // YouTube OAuth Selectable Subscriptions & First-Class yt-dlp Feeds
    // -------------------------------------------------------------------------

    async fn youtube_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_oauth_config_save(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_oauth_device_start(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_oauth_device_poll(&self, _device_code: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_oauth_web_start(&self, _redirect_uri: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_oauth_web_callback(&self, _code: &str, _state: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_oauth_disconnect(&self, _account_id: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_sync_subscriptions(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_import_takeout(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_sync_cookies_subscriptions(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_channels_list(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_channel_add(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_channel_update(&self, _channel_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_channels_bulk_select(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_channel_poll(
        &self,
        _channel_id: Option<&str>,
        _backfill_limit: Option<usize>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_channel_delete(&self, _channel_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_videos_list(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_video_grab(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_video_action(&self, _video_id: &str, _action: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_process_queue(&self, _max_items: Option<usize>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_search_wanted(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_grab_wanted(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn secrets_list(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("secrets".into()))
    }
    async fn secrets_set(&self, _key: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("secrets".into()))
    }
    async fn secrets_delete(&self, _key: &str) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("secrets".into()))
    }
    async fn secrets_test(&self, _key: &str) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("secrets".into()))
    }
    async fn secrets_visibility_set(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("secrets".into()))
    }
    async fn secrets_extract_passkey(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("secrets".into()))
    }
    async fn guardian_btn_sync(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_btn_account(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_btn_intel(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn crossseed_btn_hashes(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::CrossSeed))
    }
    async fn globe_snapshot(
        &self,
        _info_hash: Option<&str>,
        _backend: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("globe".into()))
    }
    async fn globe_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("globe".into()))
    }
    async fn globe_history(
        &self,
        _mode: &str,
        _range: &str,
        _info_hash: Option<&str>,
        _backend: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("globe".into()))
    }
    async fn globe_ban_peer(&self, _peer_token: &str) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("globe".into()))
    }
    async fn globe_set_home(&self, _lat: f64, _lon: f64, _label: String) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("globe".into()))
    }
    async fn globe_reset_home(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("globe".into()))
    }
    async fn globe_download_atlas(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("globe".into()))
    }
    async fn globe_download_atlas_kind(&self, kind: &str) -> Result<Value> {
        if kind.trim().eq_ignore_ascii_case("city") {
            self.globe_download_atlas().await
        } else {
            Err(MonarrError::ModuleUnavailable("globe".into()))
        }
    }
    async fn globe_geocode(&self, _query: &str) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("globe".into()))
    }
    async fn cutover_readiness(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("system".into()))
    }

    // -------------------------------------------------------------------------
    // First-Class Plex Integration
    // -------------------------------------------------------------------------

    async fn plex_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_sessions(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_drift(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_sync(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_scan(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_test(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_auth_pin_create(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_auth_pin_check(
        &self,
        _pin_id: u64,
        _apply: bool,
        _server_url: Option<String>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_artwork_signed(
        &self,
        _item_id: &str,
        _exp: i64,
        _sig: &str,
    ) -> Result<(Vec<u8>, String)> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_library_enrichment(&self) -> Result<Value> {
        Ok(serde_json::json!({ "artwork_mode": "off", "items": {} }))
    }

    // -------------------------------------------------------------------------
    // Native Monarr Metadata & Unified Artwork
    // -------------------------------------------------------------------------

    async fn metadata_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn metadata_lookup(
        &self,
        _kind: &str,
        _query: &str,
        _year: Option<i32>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn discover_detail(&self, kind: &str, id: &str) -> Result<Value> {
        self.metadata_lookup(kind, id, None).await
    }
    async fn metadata_refresh(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn artwork_candidates(&self, _item_id: &str, _kind: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn artwork_pin(&self, _item_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn artwork_signed(
        &self,
        item_id: &str,
        kind: &str,
        season: i32,
        _source: Option<&str>,
        exp: i64,
        sig: &str,
    ) -> Result<(Vec<u8>, String)> {
        if kind.eq_ignore_ascii_case("poster") && season < 0 {
            return self.plex_artwork_signed(item_id, exp, sig).await;
        }
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn library_artwork_enrichment(&self) -> Result<Value> {
        self.plex_library_enrichment().await
    }

    // -------------------------------------------------------------------------
    // Zero-Config *arr Transition Service
    // -------------------------------------------------------------------------

    async fn transition_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("transition".into()))
    }
    async fn transition_discover(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("transition".into()))
    }
    async fn transition_submit_secrets(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("transition".into()))
    }
    async fn transition_shadow_sync(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("transition".into()))
    }
    async fn transition_parity(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("transition".into()))
    }
    async fn transition_cutover(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("transition".into()))
    }
    async fn transition_rollback(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("transition".into()))
    }
    async fn transition_artifacts(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("transition".into()))
    }

    // -------------------------------------------------------------------------
    // Parity 01–02: Library, Sonarr v4 & Radarr v5 Operations
    // -------------------------------------------------------------------------

    async fn list_catalog_wall_items(&self, kind: MediaKind) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(match kind {
            MediaKind::Movie => ModuleId::MediaMovies,
            _ => ModuleId::MediaTv,
        }))
    }
    async fn catalog_delete_preview(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn delete_catalog_item(&self, _id: &str, _opts: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn bulk_delete_catalog_items(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn delete_media_file(
        &self,
        _item_id: &str,
        _file_id: &str,
        _opts: Value,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn probe_media_file(&self, _item_id: &str, _file_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn update_tv_series(&self, _id: &str, _patch: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn bulk_edit_tv_series(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn set_tv_season_monitored(
        &self,
        _id: &str,
        _season: i32,
        _monitored: bool,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn list_import_lists(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn upsert_import_list(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn delete_import_list(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn sync_import_list(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn list_import_exclusions(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn add_import_exclusion(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn delete_import_exclusion(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn upsert_delay_profile(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn delete_delay_profile(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn upsert_release_profile(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn delete_release_profile(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn movie_update_patch(&self, _id: &str, _patch: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn get_movie_collection_detail(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn update_movie_collection(&self, _id: &str, _patch: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn sync_movie_collections(
        &self,
        _collection_id: Option<&str>,
        _force: bool,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn movie_discover_recommendations(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }

    // -------------------------------------------------------------------------
    // Parity 03: Prowlarr Indexer Hub, Telemetry & Torznab Proxy
    // -------------------------------------------------------------------------

    async fn patch_runtime_indexer(&self, _id: &str, _patch: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn reset_indexer_circuit(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn indexer_telemetry_summary(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn torznab_proxy_request(
        &self,
        _indexer_id: Option<&str>,
        _query_params: BTreeMap<String, String>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn torznab_download_request(
        &self,
        _indexer_id: &str,
        _token: &str,
    ) -> Result<(Vec<u8>, String, String)> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }

    // -------------------------------------------------------------------------
    // Parity 04: Recyclarr Scoring, Naming Preview & YAML Policy Sync
    // -------------------------------------------------------------------------

    async fn delete_quality_profile(&self, _id: &str, _reassign_to: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::PolicySync))
    }
    async fn delete_custom_format(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::PolicySync))
    }
    async fn preview_naming(&self, _kind: MediaKind, _patch: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn list_policy_configs(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::PolicySync))
    }
    async fn upsert_policy_config(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::PolicySync))
    }
    async fn delete_policy_config(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::PolicySync))
    }
    async fn import_recyclarr_yaml(&self, _yaml: &str, _dry_run: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::PolicySync))
    }

    // -------------------------------------------------------------------------
    // Parity 05: Autobrr Racer Networks, Filters, Actions & Announces
    // -------------------------------------------------------------------------

    async fn racer_definitions(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn racer_list_networks(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn racer_upsert_network(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn racer_delete_network(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn racer_reconnect_network(&self, _id: &str, _ack_kill_switch: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn racer_list_filters(&self) -> Result<Value> {
        self.list_racer_filters().await
    }
    async fn racer_upsert_filter(&self, _req: Value) -> Result<Value> {
        self.upsert_racer_filter(_req).await
    }
    async fn racer_delete_filter(&self, _id: &str) -> Result<Value> {
        self.delete_racer_filter(_id).await
    }
    async fn racer_test_filter(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn racer_list_actions(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn racer_upsert_action(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn racer_delete_action(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn racer_query_announces(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn racer_replay_announce(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }
    async fn racer_set_listen_only(&self, _listen_only: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Racer))
    }

    // -------------------------------------------------------------------------
    // Parity 06: ytdl-sub Presets, Cookies, Importer & RSS Feeds
    // -------------------------------------------------------------------------

    async fn youtube_list_presets(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_upsert_preset(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_delete_preset(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_preview_preset(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_import_ytdl_sub(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_save_cookies(&self, _raw: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_clear_cookies(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_progress(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn rss_list_feeds(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn rss_add_feed(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn rss_update_feed(&self, _id: &str, _patch: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn rss_delete_feed(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn rss_poll_feed(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn rss_list_items(&self, _feed_id: &str, _status: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn rss_item_action(&self, _id: &str, _action: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }

    // -------------------------------------------------------------------------
    // Parity 07: Cross-Seed Matcher, Search/Webhook/Announce & Season Pack
    // -------------------------------------------------------------------------

    async fn crossseed_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::CrossSeed))
    }
    async fn crossseed_matches(&self, _filter: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::CrossSeed))
    }
    async fn crossseed_search_scan(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::CrossSeed))
    }
    async fn crossseed_webhook(&self, _payload: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::CrossSeed))
    }
    async fn crossseed_announce(&self, _payload: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::CrossSeed))
    }
    async fn crossseed_plan_season_pack(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::CrossSeed))
    }
    async fn crossseed_diagnose_links(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::CrossSeed))
    }

    // -------------------------------------------------------------------------
    // Parity 08: Guardian Automation, Orphans & Cleanuperr
    // -------------------------------------------------------------------------

    async fn guardian_rules_list(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_upsert_rule(&self, _kind: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_delete_rule(&self, _kind: &str, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_run_automation(&self, _dry_run: Option<bool>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_list_orphans(
        &self,
        _state: Option<String>,
        _limit: usize,
        _offset: usize,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_scan_orphans(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_stage_orphans(
        &self,
        _ids: Option<Vec<String>>,
        _dry_run: Option<bool>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_restore_orphan(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_purge_orphans(&self, _dry_run: Option<bool>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn cleanuperr_execute(&self, _dry_run: Option<bool>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn cleanuperr_history(&self, _limit: usize) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }

    // -------------------------------------------------------------------------
    // Parity 09: Bazarr Subtitles & PostProcess Worker Pool
    // -------------------------------------------------------------------------

    async fn subtitles_list_profiles(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn subtitles_upsert_profile(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn subtitles_delete_profile(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn subtitles_set_item_profile(&self, _item_id: &str, _profile_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn subtitles_item_tracks(&self, _item_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn subtitles_search_item(&self, _item_id: &str, _file_id: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn subtitles_download(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn subtitles_sync(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn subtitles_blacklist(&self, _item_id: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn subtitles_history(&self, _limit: usize) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn postprocess_list_jobs(&self, _status: Option<&str>, _limit: usize) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn postprocess_enqueue_job(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn postprocess_retry_job(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }
    async fn postprocess_cancel_job(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaSubtitles))
    }

    // -------------------------------------------------------------------------
    // Parity 10: Seerr Auth, Users, Invites, Quotas, Issues & Notifications
    // -------------------------------------------------------------------------

    async fn seerr_auth_check(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_authenticate_local(&self, _username: &str, _password: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_validate_session(&self, _token: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_logout_session(&self, _token: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_list_users(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_create_user(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_update_user(&self, _id: &str, _patch: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_delete_user(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_create_invite(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_list_invites(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_delete_invite(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_redeem_invite(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_user_quota(&self, _user_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_submit_rich_request(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_approve_request_rich(&self, _id: &str, _opts: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_list_issues(&self, _filter: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_report_issue(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_add_issue_comment(&self, _issue_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_resolve_issue(&self, _issue_id: &str, _resolved_by: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn notification_list_channels(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Notifications))
    }
    async fn notification_upsert_channel(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Notifications))
    }
    async fn notification_delete_channel(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Notifications))
    }
    async fn notification_test_channel(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Notifications))
    }
    async fn notification_list_deliveries(&self, _limit: usize) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Notifications))
    }

    // -------------------------------------------------------------------------
    // Deep qBittorrent Control, Fleet Observability & Transfer Operations
    // -------------------------------------------------------------------------

    async fn bt_piece_states(&self, _info_hash: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_list_categories(&self, _instance_id: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_upsert_category(
        &self,
        _instance_id: Option<&str>,
        _name: &str,
        _save_path: &str,
        _download_path: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_upsert_category_with_options(
        &self,
        instance_id: Option<&str>,
        name: &str,
        opts: QbitCategoryOptions,
    ) -> Result<Value> {
        self.bt_upsert_category(
            instance_id,
            name,
            &opts.save_path,
            opts.download_path.as_deref(),
        )
        .await
    }
    async fn bt_remove_categories(
        &self,
        _instance_id: Option<&str>,
        _names: Vec<String>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_list_tags(&self, _instance_id: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_create_tags(
        &self,
        _instance_id: Option<&str>,
        _tags: Vec<String>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_delete_tags(
        &self,
        _instance_id: Option<&str>,
        _tags: Vec<String>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_set_queue_priority(&self, _info_hash: &str, _op: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_rename_file(
        &self,
        _info_hash: &str,
        _old_path: &str,
        _new_path: &str,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_rename_folder(
        &self,
        _info_hash: &str,
        _old_path: &str,
        _new_path: &str,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_reannounce(&self, _info_hash: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_export_torrent(&self, _info_hash: &str) -> Result<Vec<u8>> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_set_share_limits(
        &self,
        _info_hash: &str,
        _ratio_limit: Option<f64>,
        _seed_time_mins: Option<i64>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_set_file_priority(
        &self,
        _info_hash: &str,
        _file_indices: Vec<usize>,
        _prio: u8,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_toggle_sequential(&self, _info_hash: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn bt_toggle_first_last(&self, _info_hash: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn transfer_rename(&self, _info_hash: &str, _new_name: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn transfer_webseeds(&self, _info_hash: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn transfer_batch_control(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_instances_list(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_instance_preferences_get(&self, _instance_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_instance_preferences_patch(
        &self,
        _instance_id: &str,
        _patch: Value,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_instance_logs(
        &self,
        _instance_id: &str,
        _kind: &str,
        _last_known_id: Option<i64>,
        _limit: usize,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_instance_verify_paths(&self, _instance_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_instance_diagnose(&self, _instance_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_instance_network_interfaces(&self, _instance_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_instance_test(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_session_control(&self, _instance_id: &str, _action: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_speed_limits_v2(
        &self,
        _instance_id: &str,
        _update: Option<Value>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_free_space_at_path(&self, _instance_id: &str, _path: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_rotate_api_key(&self, _instance_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_fleet_ip_audit(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_db_health(&self, _instance_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_db_backup(&self, _instance_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_db_compact(&self, _instance_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_managed_status(&self, _instance_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_managed_action(&self, _instance_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_hook_ingest(
        &self,
        _instance_id: &str,
        _timestamp: &str,
        _signature: &str,
        _raw_body: &[u8],
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_tuner_status(&self, _instance_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn qbit_tuner_control(&self, _instance_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn transfer_set_comment(
        &self,
        _hashes: &[String],
        _comment: &str,
        _instance_id: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn transfer_piece_availability(&self, _info_hash: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn transfer_webseeds_mutate(&self, _info_hash: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn transfer_add_peers(
        &self,
        _hashes: &[String],
        _peers: &[String],
        _instance_id: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn torrent_create(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }

    // -------------------------------------------------------------------------
    // Parity 12: Kometa Collections, YAML Rules & Poster Overlays
    // -------------------------------------------------------------------------

    async fn kometa_list_rules(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Collections))
    }
    async fn kometa_upsert_rule(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Collections))
    }
    async fn kometa_delete_rule(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Collections))
    }
    async fn kometa_import_yaml(&self, _yaml: &str, _dry_run: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Collections))
    }
    async fn kometa_dry_run(&self, _rule_ids: Option<Vec<String>>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Collections))
    }
    async fn kometa_sync_plex(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Collections))
    }
    async fn kometa_overlay_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Collections))
    }
    async fn kometa_overlay_preview(&self, _item_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Collections))
    }
    async fn kometa_overlay_apply(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Collections))
    }
    async fn kometa_overlay_reset(&self, _item_id: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Collections))
    }

    // -------------------------------------------------------------------------
    // Parity 13: Dispatcharr Live IPTV, Streaming EPG, Failover & VOD Bridge
    // -------------------------------------------------------------------------

    async fn livetv_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_list_sources(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_upsert_source(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_delete_source(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_sync_source(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_list_stream_profiles(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_upsert_stream_profile(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_delete_stream_profile(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_list_groups(
        &self,
        _include_adult: bool,
        _include_hidden: bool,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_upsert_group(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_delete_group(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_list_channels_page(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_get_channel(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_upsert_channel(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_delete_channel(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_get_channel_streams(&self, _channel_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_set_channel_streams(&self, _channel_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_list_streams_page(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_list_channel_profiles(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_upsert_channel_profile(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_delete_channel_profile(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_set_channel_profile_items(
        &self,
        _profile_id: &str,
        _req: Value,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_list_rules(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_upsert_rule(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_delete_rule(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_rules_preview(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_rules_apply(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_list_epg_sources(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_upsert_epg_source(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_delete_epg_source(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_sync_epg_source(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_epg_guide(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_epg_now(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_epg_automatch_preview(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_epg_automatch_apply(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_list_clients(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_upsert_client(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_rotate_client(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_revoke_client(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_delete_client(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_endpoints_preview(
        &self,
        _client_id: Option<&str>,
        _base_url: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_list_sessions(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_session_kick(&self, _session_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_session_failover(&self, _channel_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_session_reconnect(&self, _channel_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_telemetry_snapshot(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_telemetry_subscribe(&self) -> Result<tokio::sync::broadcast::Receiver<Value>> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_vod_mappings(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_vod_sync(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_probe_source(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_onboard_source(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_mint_watch_ticket(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_dvr_list_recordings(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_dvr_schedule_recording(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_dvr_stop_recording(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_dvr_delete_recording(&self, _id: &str, _delete_file: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_dvr_list_rules(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_dvr_upsert_rule(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_dvr_delete_rule(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_vod_categories(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_vod_series_info(&self, _vod_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_vod_queue_download(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_vod_list_downloads(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_vod_cancel_download(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_vod_delete_download(&self, _id: &str, _delete_file: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }

    async fn mcp_audit_list(&self, _limit: usize) -> Result<Value> {
        Ok(serde_json::json!({ "items": [] }))
    }

    // -------------------------------------------------------------------------
    // Library Buckets & Unified Multi-Source Search / Add
    // -------------------------------------------------------------------------

    async fn list_buckets(&self) -> Result<Value> {
        Ok(serde_json::json!({ "buckets": [] }))
    }
    async fn create_bucket(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::Internal("buckets not implemented".into()))
    }
    async fn update_bucket(&self, _id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::Internal("buckets not implemented".into()))
    }
    async fn delete_bucket(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::Internal("buckets not implemented".into()))
    }
    async fn catalog_item_buckets(&self) -> Result<std::collections::HashMap<String, String>> {
        Ok(std::collections::HashMap::new())
    }
    async fn update_library_item(&self, _id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::Internal(
            "library item update not implemented".into(),
        ))
    }
    async fn unified_search(&self, _query: &str, _sources: Option<&str>) -> Result<Value> {
        Err(MonarrError::Internal(
            "unified search not implemented".into(),
        ))
    }
    async fn unified_search_add(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::Internal(
            "unified search add not implemented".into(),
        ))
    }
}

/// Opaque authenticated caller context returned by [`McpHttpBridge::authorize_http_token`]
/// (e.g., carrying caller policy metadata) without coupling `monarr-kernel` or
/// `monarr-web` directly to `monarr-mcp`.
#[derive(Clone, Debug)]
pub struct McpHttpAuthContext {
    inner: std::sync::Arc<dyn std::any::Any + Send + Sync>,
}

impl McpHttpAuthContext {
    /// Wrap an arbitrary typed caller policy or auth payload inside an opaque context.
    pub fn new<T: Send + Sync + 'static>(ctx: T) -> Self {
        Self {
            inner: std::sync::Arc::new(ctx),
        }
    }

    /// Borrow the underlying concrete auth payload if it matches `T`.
    pub fn downcast_ref<T: 'static>(&self) -> Option<&T> {
        self.inner.downcast_ref::<T>()
    }

    /// Clone the underlying `Arc<T>` if the concrete auth payload matches `T`.
    pub fn downcast_arc<T: Send + Sync + 'static>(&self) -> Option<std::sync::Arc<T>> {
        std::sync::Arc::clone(&self.inner).downcast::<T>().ok()
    }
}

/// Authorization failure returned by [`McpHttpBridge::authorize_http_token`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpHttpAuthError {
    Unauthorized(String),
    ScopeDenied(String),
}

impl std::fmt::Display for McpHttpAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized(msg) => write!(f, "unauthorized: {msg}"),
            Self::ScopeDenied(msg) => write!(f, "scope denied: {msg}"),
        }
    }
}

impl std::error::Error for McpHttpAuthError {}

/// Decoupled HTTP transport bridge for Streamable HTTP `/mcp` so `monarr-web`
/// does not depend on `monarr-mcp` at compile time.
#[async_trait]
pub trait McpHttpBridge: Send + Sync {
    fn auth_token(&self) -> Option<&SecretString>;
    fn max_message_bytes(&self) -> usize {
        24 * 1024 * 1024
    }
    async fn handle_jsonrpc_bytes(&self, body: &[u8]) -> Option<Value>;

    /// Verify a bearer/API token (such as a `cap1.*` capability token) for HTTP `/mcp`.
    async fn authorize_http_token(
        &self,
        _token: &str,
    ) -> std::result::Result<Option<McpHttpAuthContext>, McpHttpAuthError> {
        Ok(None)
    }

    /// Dispatch raw JSON-RPC bytes using an optional authenticated context from
    /// [`McpHttpBridge::authorize_http_token`].
    async fn handle_jsonrpc_bytes_with_auth(
        &self,
        body: &[u8],
        _auth: Option<McpHttpAuthContext>,
    ) -> Option<Value> {
        self.handle_jsonrpc_bytes(body).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MinimalBridge;

    #[async_trait]
    impl McpHttpBridge for MinimalBridge {
        fn auth_token(&self) -> Option<&SecretString> {
            None
        }

        async fn handle_jsonrpc_bytes(&self, body: &[u8]) -> Option<Value> {
            serde_json::from_slice(body).ok()
        }
    }

    #[tokio::test]
    async fn mcp_http_bridge_defaults_and_auth_context_work() {
        let bridge = MinimalBridge;
        assert_eq!(bridge.max_message_bytes(), 24 * 1024 * 1024);
        assert!(bridge.authorize_http_token("any").await.unwrap().is_none());

        #[derive(Debug, PartialEq, Eq)]
        struct TestPolicy(&'static str);
        let ctx = McpHttpAuthContext::new(TestPolicy("cap1"));
        assert_eq!(ctx.downcast_ref::<TestPolicy>(), Some(&TestPolicy("cap1")));
        assert!(ctx.downcast_ref::<u32>().is_none());
        let arc_ctx = ctx.downcast_arc::<TestPolicy>().unwrap();
        assert_eq!(*arc_ctx, TestPolicy("cap1"));

        let res = bridge
            .handle_jsonrpc_bytes_with_auth(br#"{"jsonrpc":"2.0"}"#, Some(ctx))
            .await
            .unwrap();
        assert_eq!(res["jsonrpc"], "2.0");

        let unauth = McpHttpAuthError::Unauthorized("bad token".into());
        let denied = McpHttpAuthError::ScopeDenied("missing mcp:admin".into());
        assert_eq!(unauth.to_string(), "unauthorized: bad token");
        assert_eq!(denied.to_string(), "scope denied: missing mcp:admin");
    }
}
