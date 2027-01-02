use async_trait::async_trait;
use monarr_core::{
    AddTransferRequest, CatalogItem, DeletePolicy, MediaKind, ModuleDescriptor, ModuleId,
    MonarrError, QbitAddOptions, QbitCategoryOptions, Result, SearchQuery, SecretString,
    TransferAction, TransferInfo,
};
use serde_json::Value;
use std::collections::BTreeMap;

/// Prune requests share one scope parser across HTTP and MCP. Omission means all
/// eligible transfers. An explicitly supplied selection must never expand to all.
#[derive(Debug, serde::Deserialize)]
pub struct GuardianPruneRequest {
    pub dry_run: Option<bool>,
    #[serde(alias = "policy")]
    pub delete_policy: Option<DeletePolicy>,
    #[serde(default, alias = "hashes", deserialize_with = "selected_hashes")]
    pub info_hashes: Option<Vec<String>>,
    pub review_digest: Option<String>,
    pub policy_digest: Option<String>,
}

fn selected_hashes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error> {
    // A JSON null is not an omitted selection.
    serde::Deserialize::deserialize(deserializer).map(Some)
}

impl GuardianPruneRequest {
    pub fn validate_selection(&self) -> Result<()> {
        if self.info_hashes.as_ref().is_some_and(|hashes| {
            hashes.is_empty() || hashes.iter().any(|hash| hash.trim().is_empty())
        }) {
            return Err(MonarrError::Parse(
                "info_hashes must be a non-empty list of non-blank hashes".into(),
            ));
        }
        Ok(())
    }
}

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

/// Aggregate local background job counts across authoritative Monarr queues
/// (`postprocess_jobs`, `retention_queue`, and `transfer_resolution_holds`),
/// excluding completed/terminal records and restricted/orphan catalog data.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobMetrics {
    /// Runnable or in-progress jobs (excluding completed, dry-run/planned, and held items).
    pub active: u64,
    /// Jobs explicitly blocked or withheld from automatic execution.
    pub held: u64,
}

/// Only single-incident actions can be conditional on a review.
pub enum ReviewedIncidentAction {
    Retry,
    Dismiss,
}

/// Local triage has no code execution or repository operations.
pub enum IncidentCommand {
    List {
        include_dismissed: bool,
    },
    Submit(Value),
    Retry(String),
    Dismiss(Option<String>),
    Reviewed {
        id: String,
        action: ReviewedIncidentAction,
        expected: Value,
    },
    Resolve {
        fingerprint: String,
        reason: String,
    },
}

/// Decoupled control-plane interface consumed by `monarr-web` and `monarr-mcp`
/// and implemented by `bin/monarr` according to compiled Cargo features + runtime toggles.
/// A library title that at least one transfer was grabbed for.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct TransferTitle {
    pub id: String,
    pub title: String,
    pub kind: String,
    /// With a poster, the title also has its own position in the picture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct TransferLibrary {
    pub titles: Vec<TransferTitle>,
    /// Transfer hash to its position in `titles`.
    pub links: std::collections::HashMap<String, usize>,
    /// Signed address of the picture. Titles sit left to right, then down.
    pub sheet_url: Option<String>,
    pub sheet_columns: usize,
}

/// The Web host supplies a verified session subject separately. No endpoint,
/// credential, identity, mutation or generic owner command is accepted here.
#[derive(serde::Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum MyceliumWebRead {
    Pairing {},
    GetReadiness {},
    ListReleases {
        #[serde(default)]
        query: String,
        limit: Option<u8>,
        after: Option<String>,
    },
}

pub enum MyceliumWebError {
    Unavailable,
    Denied,
    InvalidRequest,
    StaleCursor,
}

/// Prepare each phase using the current owner. The HTTP and MCP confirmation
/// checks bind the same revision that will be checked again when saving.
/// It is server state, never a field in the caller's JSON.
pub struct SwarmMutation<'a> {
    control: &'a dyn ControlPlane,
    action: &'a str,
    actor: &'a str,
    policy_revision: Option<String>,
}

impl<'a> SwarmMutation<'a> {
    pub async fn prepare(
        control: &'a dyn ControlPlane,
        action: &'a str,
        actor: &'a str,
    ) -> Result<Self> {
        let policy_revision = if action == "ingest_policy_set" {
            Some(control.swarm_policy_revision().await?)
        } else {
            None
        };
        Ok(Self {
            control,
            action,
            actor,
            policy_revision,
        })
    }

    pub fn bind(&self, fingerprint: String) -> String {
        match &self.policy_revision {
            Some(revision) => format!("{fingerprint} [policy revision {revision}]"),
            None => fingerprint,
        }
    }

    pub async fn dispatch(&self, payload: Value) -> Result<Value> {
        match &self.policy_revision {
            Some(revision) => {
                self.control
                    .swarm_set_policy(payload, self.actor, revision)
                    .await
            }
            None => {
                self.control
                    .swarm_dispatch(self.action, payload, self.actor)
                    .await
            }
        }
    }
}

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

    async fn assistant_incident(&self, _command: IncidentCommand) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Web))
    }

    async fn indexer_resource(
        &self,
        _kind: monarr_core::IndexerResource,
        _action: monarr_core::IndexerResourceAction,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }

    async fn list_indexers(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    /// Include account-specific recovery information only for the settings UI.
    async fn list_indexers_for_settings(&self) -> Result<Value> {
        self.list_indexers().await
    }
    async fn sync_indexers(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn test_indexer(&self, _id: &str) -> Result<String> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    /// Single, user-initiated connection test. Bulk checks must use `test_indexer`.
    async fn test_indexer_for_settings(&self, id: &str) -> Result<String> {
        self.test_indexer(id).await
    }
    /// Opaque, local identity for a reviewed active probe.
    async fn indexer_probe_revision(&self, _id: &str) -> Result<String> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn test_indexer_if_current(&self, _id: &str, _revision: &str) -> Result<()> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    /// Inspect locally recorded observations without contacting the provider or changing its breaker.
    async fn diagnose_indexer(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn search_indexers(&self, _query: SearchQuery) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn prowlarr_search(
        &self,
        _query: SearchQuery,
        _principal: &str,
        _application: Option<i64>,
        _page: std::ops::Range<usize>,
        _walk_id: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn prowlarr_stats(&self, _query: monarr_core::IndexerStatsQuery) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn prowlarr_history(
        &self,
        _query: monarr_core::IndexerHistoryQuery,
        _providers: Vec<i64>,
    ) -> Result<(usize, Vec<monarr_core::IndexerHistoryRow>)> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn prowlarr_download(
        &self,
        _principal: &str,
        _indexer: &str,
        _reference: &str,
    ) -> Result<(Vec<u8>, String, String)> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn prowlarr_download_clients(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn prowlarr_grab(
        &self,
        _principal: &str,
        _indexer: &str,
        _reference: &str,
        _request: Value,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers))
    }
    async fn prowlarr_sync_application(&self, _id: i64, _request: Value) -> Result<Value> {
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

    /// Authenticated operator control, independent of downloader compatibility keys.
    async fn usenet_job(
        &self,
        _instance: &str,
        _hash: &str,
        _edit: Option<monarr_core::UsenetJobEdit>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Usenet))
    }

    async fn usenet_queue(
        &self,
        _driver: monarr_core::config::UsenetQueueDriver,
        _command: monarr_core::UsenetQueueCommand,
        _authenticated: &monarr_core::config::UsenetCompatConfig,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Usenet))
    }
    async fn annotate_transfer_rows(&self, _rows: &mut [TransferInfo]) {}
    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    /// Library `title` and signed `poster_url` by transfer hash. Pass visible
    /// transfers only. A transfer without one clear title is left out.
    async fn transfer_titles(
        &self,
        _hashes: &[String],
    ) -> Result<std::collections::HashMap<String, Value>> {
        Ok(Default::default())
    }
    /// Every library title with a transfer, the transfer hashes that name exactly
    /// one of them, and the picture that holds their small posters.
    async fn transfer_library(&self) -> Result<TransferLibrary> {
        Ok(Default::default())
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
    /// The caller must echo a current job reference for scoped mutations.
    async fn transfer_attempts(&self, _hash: &str) -> Result<Vec<monarr_core::TransferAttemptRef>> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn control_transfer_attempt(
        &self,
        _reference: &monarr_core::TransferAttemptRef,
        _action: TransferAction,
        _policy: DeletePolicy,
    ) -> Result<()> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn control_transfer(
        &self,
        _info_hash: &str,
        _action: TransferAction,
        _delete_policy: DeletePolicy,
    ) -> Result<()> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    #[allow(clippy::too_many_arguments)]
    async fn control_transfer_reviewed(
        &self,
        info_hash: &str,
        delete_policy: DeletePolicy,
        dry_run: Option<bool>,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
        attempt: Option<&monarr_core::TransferAttemptRef>,
    ) -> Result<Value> {
        let eff_dry = dry_run.unwrap_or(true);
        self.transfer_batch_control(serde_json::json!({
            "hashes": [info_hash],
            "instance_id": attempt.map(|a| a.instance_id.as_str()),
            "action": { "action": "remove", "delete_policy": delete_policy },
            "dry_run": eff_dry,
            "principal": principal,
            "review_digest": review_digest,
            "policy_digest": policy_digest,
            "attempt": attempt,
        }))
        .await
    }
    async fn list_staging_receipts(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }
    async fn restore_staging_receipt(&self, _receipt_id: &str, _dry_run: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
    }

    /// None retains the legacy, unversioned catalog contract for other backends.
    async fn catalog_revision(&self) -> Result<Option<String>> {
        Ok(None)
    }
    /// Atomically change title monitoring for an exact selection. None signals
    /// a stale review, including a module change or missing title.
    async fn set_library_monitoring(
        &self,
        _revision: &str,
        _items: &[&CatalogItem],
        _monitored: bool,
    ) -> Result<Option<usize>> {
        Err(MonarrError::ModuleUnavailable("library monitoring".into()))
    }

    /// Only called with already-authorized catalog rows from a versioned reader.
    async fn library_window_artwork(&self, _items: &[&CatalogItem]) -> Result<Value> {
        self.library_artwork_enrichment().await
    }
    async fn library_window_quality(&self, _ids: Vec<String>) -> Result<Value> {
        Ok(Value::Null)
    }
    async fn library_quality(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn library_storage(&self, _principal: &str, _request: Option<Value>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn library_duplicates(&self, _principal: &str, _request: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn library_cleanup(&self, _principal: &str, _request: Option<Value>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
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

    async fn guardian_review_replacement(&self, _source: &str, _alternate: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_review_duplicates(
        &self,
        _catalog_item_id: Option<&str>,
        _limit: usize,
        _after: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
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
    async fn guardian_prune_selected_reviewed(
        &self,
        dry_run: Option<bool>,
        policy: Option<DeletePolicy>,
        info_hashes: Option<Vec<String>>,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
    ) -> Result<Value> {
        let eff_dry = dry_run.unwrap_or(true);
        if !eff_dry
            && (principal.trim().is_empty()
                || review_digest.map(str::trim).is_none_or(str::is_empty)
                || policy_digest.map(str::trim).is_none_or(str::is_empty))
        {
            return Err(MonarrError::Policy(
                "guardian_prune requires principal, review_digest, and policy_digest from a current preview"
                    .into(),
            ));
        }
        self.guardian_prune_selected(Some(eff_dry), policy, info_hashes)
            .await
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
    async fn sync_policy_bundle_reviewed(
        &self,
        bundle_id: &str,
        dry_run: Option<bool>,
        _expected_review_id: Option<&str>,
        _expected_preview_revision: Option<&str>,
        _expected_content_digest: Option<&str>,
    ) -> Result<Value> {
        self.sync_policy_bundle(bundle_id, dry_run).await
    }
    /// Native read-only joint catalog/request projection. Compatibility backends may lack it.
    async fn request_tracking(&self) -> Result<Option<Value>> {
        Ok(None)
    }
    async fn list_requests(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_compat_request_snapshot(&self) -> Result<Value> {
        self.list_requests().await
    }
    async fn seerr_compat_request_ids(&self) -> Result<std::collections::HashMap<String, u64>> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    /// Resolve the existing validated Seerr numeric compat ID for an enabled user.
    async fn seerr_compat_user_id(&self, _user_id: &str) -> Result<u64> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_compat_user_request_snapshot(&self, _user_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("requests".into()))
    }
    async fn requester_suggestions(&self, _user_id: &str, _action: Option<Value>) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("requests".into()))
    }
    async fn submit_request(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    /// Native web service admins only. Keep the verified authority separate from
    /// the request payload. Older backends retain their normal quota policy.
    async fn submit_admin_request(&self, req: Value) -> Result<Value> {
        self.submit_request(req).await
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
    async fn retention_item_exempt(&self, _id: &str, _exempt: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Retention))
    }
    async fn retention_queue_list(&self, _status: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Retention))
    }
    async fn retention_queue_execute(&self, _dry_run: Option<bool>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Retention))
    }
    async fn retention_queue_execute_reviewed(
        &self,
        dry_run: Option<bool>,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
    ) -> Result<Value> {
        let eff_dry = dry_run.unwrap_or(true);
        if !eff_dry
            && (principal.trim().is_empty()
                || review_digest.map(str::trim).is_none_or(str::is_empty)
                || policy_digest.map(str::trim).is_none_or(str::is_empty))
        {
            return Err(MonarrError::Policy(
                "retention_queue_execute requires principal, review_digest, and policy_digest from a current preview"
                    .into(),
            ));
        }
        self.retention_queue_execute(Some(eff_dry)).await
    }
    async fn retention_queue_restore(
        &self,
        _operation: &str,
        _dry_run: Option<bool>,
    ) -> Result<Value> {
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
    async fn wanted_search(
        &self,
        kind: MediaKind,
        _cutoff: bool,
        _limit: usize,
        _preview_only: bool,
        _after: Option<String>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(match kind {
            MediaKind::Movie => ModuleId::MediaMovies,
            _ => ModuleId::MediaTv,
        }))
    }
    async fn wanted_search_with_selection(
        &self,
        kind: MediaKind,
        cutoff: bool,
        limit: usize,
        preview_only: bool,
        after: Option<String>,
        expected_selection_revision: Option<String>,
    ) -> Result<Value> {
        if expected_selection_revision.is_some() {
            return Err(MonarrError::Policy(
                "wanted_search selection revision verification is unsupported".into(),
            ));
        }
        self.wanted_search(kind, cutoff, limit, preview_only, after)
            .await
    }
    async fn activity_queue(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn activity_records(
        &self,
        _blocked: bool,
        _offset: u32,
        _search: &str,
        _indexer: &str,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn activity_history(&self, _item_id: Option<&str>, _limit: usize) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    /// Query native TV/movie history (`HistoryResource` rows) filtered by item or timestamp.
    async fn video_history(
        &self,
        kind: MediaKind,
        _query: monarr_core::VideoHistoryQuery,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(match kind {
            MediaKind::Movie => ModuleId::MediaMovies,
            _ => ModuleId::MediaTv,
        }))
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
    async fn sonarr_compat_episode_file_update_batch(
        &self,
        _updates: Vec<(u64, Value)>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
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
    /// Resolve the current queue row in the owning domain. Never authorize a
    /// removal from the web cache or an unscoped download hash.
    async fn arr_compat_queue_delete(
        &self,
        _kind: MediaKind,
        _queue_id: u64,
        _remove_from_client: bool,
        _blocklist: bool,
        _skip_redownload: bool,
    ) -> Result<Value> {
        Err(MonarrError::Policy(
            "scoped queue deletion unavailable".into(),
        ))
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
    async fn arr_compat_backups_list(&self, _domain: &str) -> Result<Value> {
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
    async fn radarr_compat_movie_file_update_batch(
        &self,
        _updates: Vec<(u64, Value)>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn radarr_compat_movie_file_delete(&self, _file_id: u64) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
    }
    async fn lidarr_compat_track_file_update_batch(
        &self,
        _updates: Vec<(u64, Value)>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMusic))
    }
    async fn arr_compat_custom_filters(
        &self,
        _domain: &str,
        _principal: &str,
        _op: Value,
    ) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable(
            "arr_compat_custom_filters".into(),
        ))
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
    // Native Music Automation & Lidarr v1 Compatibility Surface
    // -------------------------------------------------------------------------

    /// Return a Lidarr v1 compatibility catalog snapshot (`artists`, `albums`, `tracks`, `trackFiles`).
    async fn music_catalog_snapshot(&self, _artist_id: Option<u64>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMusic))
    }
    /// Query native music history (`HistoryResource` rows) for Lidarr v1 compatibility.
    async fn lidarr_history(&self, _query: monarr_core::LidarrHistoryQuery) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMusic))
    }
    /// List Lidarr v1 compatibility commands.
    async fn lidarr_command_list(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMusic))
    }
    /// Fetch a single Lidarr v1 compatibility command by ID.
    async fn lidarr_command_get(&self, _id: u64) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMusic))
    }
    /// Execute a bounded Lidarr v1 compatibility command (`RescanFolders`).
    async fn lidarr_command_execute(
        &self,
        _body: Value,
        _idempotency_key: Option<String>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMusic))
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
    async fn youtube_channel_grab_all(&self, _channel_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_channel_delete(&self, _channel_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_videos_list(&self, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn youtube_video_channel(&self, _video_id: &str) -> Result<Value> {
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
    async fn globe_lookup_wan(&self) -> Result<Value> {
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
    /// Read configured Plex server preferences or preview a typed patch. Only a
    /// matching revision allows an apply, followed by independent readback.
    async fn plex_server_settings(
        &self,
        _changes: Value,
        _expected_revision: Option<&str>,
    ) -> Result<Value> {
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
    async fn plex_item_matches(
        &self,
        _rating_key: &str,
        _title: Option<&str>,
        _year: Option<u16>,
        _agent: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_item_match_apply(&self, _rating_key: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_item_refresh(&self, _rating_key: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_drift_link(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_drift_ignore(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    async fn plex_section_empty_trash(&self, _section_key: &str) -> Result<Value> {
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
    /// Return aggregated Plex watch history for a single scoped Plex account and section.
    ///
    /// Only authenticated admin callers may supply a server-derived principal ID and a
    /// single scoped Plex account and section.
    async fn plex_history_aggregate(
        &self,
        _principal_id: &str,
        _account_id: &str,
        _section_key: &str,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
    }
    /// Return combined scoped watch history counts (Plex observed + verified local stops)
    /// for an explicitly linked Plex account, section, and authenticated admin principal.
    async fn plex_combined_history(
        &self,
        _principal_id: &str,
        _account_id: &str,
        _section_key: &str,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Plex))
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
    async fn bulk_catalog_delete_preview(&self, _req: Value) -> Result<Value> {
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
    /// Principal is derived by the authentication gate, never by a query parameter.
    async fn torznab_proxy_request_scoped(
        &self,
        indexer_id: Option<&str>,
        query_params: std::collections::BTreeMap<String, String>,
        _principal: Option<&str>,
    ) -> Result<Value> {
        self.torznab_proxy_request(indexer_id, query_params).await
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
    async fn import_policy_profiles(&self, _request: Value, _dry_run: bool) -> Result<Value> {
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
    async fn rss_export_opml(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn rss_import_opml(&self, _xml: &str, _apply: bool) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
    }
    async fn rss_prune_retention(&self, _apply: bool) -> Result<Value> {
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
    /// Stage only explicitly selected orphan records. A live submission must
    /// match the file and policy digests returned by a preview.
    async fn guardian_stage_orphans_reviewed(
        &self,
        _ids: Vec<String>,
        _dry_run: bool,
        _principal: &str,
        _review_digest: Option<&str>,
        _policy_digest: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_restore_orphan(&self, _id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_purge_orphans(&self, _dry_run: Option<bool>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_purge_orphans_reviewed(
        &self,
        _ids: Option<Vec<String>>,
        dry_run: bool,
        _principal: &str,
        _review_digest: Option<&str>,
        _policy_digest: Option<&str>,
    ) -> Result<Value> {
        if dry_run {
            return self.guardian_purge_orphans(Some(true)).await;
        }
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_ignore_orphan_path(&self, _path: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Guardian))
    }
    async fn guardian_unignore_orphan_path(&self, _path: &str) -> Result<Value> {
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
    /// Create a Seerr client request for the account identified by a verified
    /// session. A missing implementation must never fall back to the shared key.
    async fn seerr_submit_compat_user_request(&self, _user_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_submit_rich_request(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_approve_request_rich(&self, _id: &str, _opts: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_get_issue(&self, _issue_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_reopen_issue(&self, _issue_id: &str) -> Result<Value> {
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
    async fn seerr_add_own_issue_comment(
        &self,
        _issue_id: &str,
        _authenticated_user_id: &str,
        _req: Value,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_resolve_issue(&self, _issue_id: &str, _resolved_by: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_delete_issue(&self, _issue_id: &str) -> Result<bool> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_get_issue_comment(
        &self,
        _comment_id: &str,
        _actor_user_id: Option<&str>,
        _is_privileged: bool,
    ) -> Result<Option<Value>> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_update_issue_comment(
        &self,
        _comment_id: &str,
        _body: &str,
        _actor_user_id: Option<&str>,
        _is_privileged: bool,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_delete_issue_comment(
        &self,
        _comment_id: &str,
        _actor_user_id: Option<&str>,
        _is_privileged: bool,
    ) -> Result<bool> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_edit_request(&self, _request_id: &str, _patch: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_retry_request(&self, _request_id: &str, _opts: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_authenticate_plex(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_request_password_reset(&self, _email: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_confirm_password_reset(
        &self,
        _guid: &str,
        _new_password: &str,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_user_settings_get(&self, _user_id: &str, _section: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_user_settings_update(
        &self,
        _user_id: &str,
        _section: &str,
        _patch: Value,
        _is_privileged: bool,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_watchlist_list(&self, _user_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_watchlist_add(&self, _user_id: &str, _item: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_watchlist_remove(
        &self,
        _user_id: &str,
        _tmdb_id: u64,
        _kind: Option<MediaKind>,
    ) -> Result<bool> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_override_rules_list(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_override_rule_create(&self, _rule: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_override_rule_update(&self, _rule_id: u64, _rule: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_override_rule_delete(&self, _rule_id: u64) -> Result<bool> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_blocklist_list(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_blocklist_add(&self, _entry: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    /// Record the collection and its individual movie blocks in the same transaction.
    async fn seerr_blocklist_collection_add(
        &self,
        _collection_id: u64,
        _movies: Vec<(u64, Option<String>)>,
        _title: Option<String>,
        _user_id: Option<String>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_blocklist_collection_remove(&self, _collection_id: u64) -> Result<bool> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_blocklist_remove(
        &self,
        _tmdb_id: u64,
        _kind: Option<MediaKind>,
    ) -> Result<bool> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_media_list(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_media_set_status(&self, _media_id: &str, _status: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    async fn seerr_media_delete(&self, _media_id: &str) -> Result<bool> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }
    /// Atomically detach catalog file records (`media_files` + `media_file_details`)
    /// for a single non-restricted Movie/TV catalog item without deleting files on disk,
    /// mutating protected seeds, or erasing request/Seerr media history.
    async fn detach_catalog_item_files(
        &self,
        _media_id: &str,
        _is_4k: Option<bool>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }

    /// Detach only the reviewed selection, rechecking membership in the write transaction.
    async fn detach_catalog_item_files_reviewed(
        &self,
        _media_id: &str,
        _is_4k: Option<bool>,
        _expected_file_ids: &[String],
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
    }

    // -------------------------------------------------------------------------
    // Prowlarr Custom Filters & Command History (Durable SQLite kv_settings)
    // -------------------------------------------------------------------------

    async fn prowlarr_custom_filters_list(&self, _principal_key: &str) -> Result<Value> {
        Ok(Value::Array(Vec::new()))
    }
    async fn prowlarr_custom_filter_upsert(
        &self,
        _principal_key: &str,
        _id: Option<i64>,
        _filter: Value,
    ) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable(
            "prowlarr_custom_filter".into(),
        ))
    }
    async fn prowlarr_custom_filter_delete(&self, _principal_key: &str, _id: i64) -> Result<bool> {
        Ok(false)
    }
    async fn prowlarr_commands_list(&self) -> Result<Value> {
        Ok(Value::Array(Vec::new()))
    }
    async fn prowlarr_command_get(&self, _id: u64) -> Result<Option<Value>> {
        Ok(None)
    }
    async fn prowlarr_command_record(&self, _entry: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("prowlarr_command".into()))
    }
    async fn prowlarr_command_delete(&self, _id: u64) -> Result<bool> {
        Ok(false)
    }

    // -------------------------------------------------------------------------
    // Native Usenet Policy, Library File Editing, Music, Offline Migration & Reading Variants
    // -------------------------------------------------------------------------

    async fn usenet_native_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Usenet))
    }
    async fn usenet_quotas_get(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Usenet))
    }
    async fn usenet_quotas_put(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Usenet))
    }
    async fn usenet_schedule_get(&self) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Usenet))
    }
    async fn usenet_schedule_put(&self, _body: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Usenet))
    }
    async fn usenet_pause_set(
        &self,
        _paused: bool,
        _duration_secs: Option<u64>,
        _clear_manual: bool,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Usenet))
    }
    async fn usenet_speed_limit_set(&self, _bytes_per_second: Option<u64>) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Usenet))
    }
    async fn native_library_files_list(
        &self,
        _catalog_item_id: Option<&str>,
        _domain: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn native_library_files_edit(
        &self,
        _catalog_item_id: Option<&str>,
        _domain: Option<&str>,
        _updates: Vec<(u64, Value)>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
    }
    async fn native_verify_audio_file(
        &self,
        _catalog_item_id: &str,
        _file_id: &str,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMusic))
    }
    async fn music_albums_monitor(
        &self,
        _album_ids: Vec<String>,
        _monitored: bool,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMusic))
    }
    async fn music_retag_preview(
        &self,
        _artist_id: Option<&str>,
        _album_id: Option<&str>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMusic))
    }
    async fn transition_import_books(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("transition".into()))
    }
    async fn transition_import_comics(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("transition".into()))
    }
    async fn books_evaluate_variants(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaBooks))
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
        if opts.write_mode != monarr_core::QbitCategoryWriteMode::Upsert
            || opts.expected_current.is_some()
        {
            return Err(MonarrError::Policy(
                "This backend does not support separate category creation and editing.".into(),
            ));
        }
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
    async fn livetv_list_epg_channels(&self, _query: Value) -> Result<Value> {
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
    async fn livetv_playout_get(&self, _channel_id: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_playout_publish(&self, _channel_id: &str, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_playout_guide(&self, _channel_id: &str, _query: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::LiveTv))
    }
    async fn livetv_playout_handoff(&self, _channel_id: &str, _query: Value) -> Result<Value> {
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
    /// Labels and download rules are scoped to one enabled video domain.
    async fn catalog_video_tags(&self, _kind: MediaKind, _item_id: Option<&str>) -> Result<Value> {
        Ok(Value::Null)
    }
    async fn bulk_edit_movie_tags(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::MediaMovies))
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
    /// Broad YouTube discovery requires a separate, explicit opt-in.
    async fn unified_search_with_options(
        &self,
        query: &str,
        sources: Option<&str>,
        _youtube_all: bool,
        _language: Option<&str>,
    ) -> Result<Value> {
        self.unified_search(query, sources).await
    }
    async fn unified_search_add(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::Internal(
            "unified search add not implemented".into(),
        ))
    }

    /// Return aggregate active and held counts across authoritative local job queues.
    ///
    /// - `active`: runnable or in-progress jobs (`postprocess_jobs` in
    ///   `queued`/`running`/`retry_wait`, `retention_queue` in `queued`/`staging`/`restoring`
    ///   without `executed_at` or `blocked_reason`).
    /// - `held`: explicitly blocked or withheld jobs (`postprocess_jobs` in `blocked`,
    ///   `retention_queue` in `blocked`/`held` or `queued` with a non-empty `blocked_reason`,
    ///   and unresolved `transfer_resolution_holds`).
    /// - Completed/terminal records and restricted/private/orphan catalog references are excluded.
    /// - Missing or unreadable sources fail closed with an error rather than returning zero.
    async fn job_metrics(&self) -> Result<JobMetrics> {
        Err(MonarrError::ModuleUnavailable("job_metrics".into()))
    }

    /// Disabled unless the host explicitly configures a separate Web reader.
    async fn mycelium_web_read(
        &self,
        _user_id: &str,
        _request: MyceliumWebRead,
    ) -> std::result::Result<Value, MyceliumWebError> {
        Err(MyceliumWebError::Unavailable)
    }

    async fn swarm_policy_revision(&self) -> Result<String> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Swarm))
    }

    async fn swarm_set_policy(
        &self,
        _payload: Value,
        _actor: &str,
        _revision: &str,
    ) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Swarm))
    }

    /// Policy updates use the separate, revision-checked method above.
    async fn swarm_dispatch(&self, _action: &str, _payload: Value, _actor: &str) -> Result<Value> {
        Err(MonarrError::ModuleNotCompiled(ModuleId::Swarm))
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
    /// Explicit agent grants preclude implicit web session or LAN authorization.
    async fn requires_mcp_credentials(&self) -> bool {
        false
    }
    fn http_path(&self) -> &str {
        "/mcp"
    }
    async fn http_enabled(&self) -> bool {
        true
    }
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

    struct MinimalControlPlane;

    #[async_trait]
    impl ControlPlane for MinimalControlPlane {
        async fn status_json(&self) -> Result<Value> {
            unimplemented!()
        }

        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            unimplemented!()
        }

        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            unimplemented!()
        }

        async fn get_redacted_config(&self) -> Result<Value> {
            unimplemented!()
        }

        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn legacy_category_control_never_downgrades_explicit_writes_to_upserts() {
        use monarr_core::QbitCategoryWriteMode::{Create, Edit, Upsert};
        let cp = MinimalControlPlane;
        for write_mode in [Create, Edit, Upsert] {
            let opts = QbitCategoryOptions {
                write_mode,
                ..Default::default()
            };
            let result = cp.bt_upsert_category_with_options(None, "tv", opts).await;
            if write_mode == Upsert {
                assert!(matches!(
                    result,
                    Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal))
                ));
            } else {
                assert!(matches!(result, Err(MonarrError::Policy(_))));
            }
        }
    }

    #[tokio::test]
    async fn plex_history_aggregate_default_returns_module_not_compiled() {
        let cp = MinimalControlPlane;
        let err = cp
            .plex_history_aggregate("admin-1", "acct-1", "1")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            MonarrError::ModuleNotCompiled(ModuleId::Plex)
        ));
    }

    #[tokio::test]
    async fn plex_combined_history_default_returns_module_not_compiled() {
        let cp = MinimalControlPlane;
        let err = cp
            .plex_combined_history("admin-1", "acct-1", "1")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            MonarrError::ModuleNotCompiled(ModuleId::Plex)
        ));
    }

    #[tokio::test]
    async fn music_catalog_snapshot_default_returns_module_not_compiled() {
        let cp = MinimalControlPlane;
        let err = cp.music_catalog_snapshot(None).await.unwrap_err();
        assert!(matches!(
            err,
            MonarrError::ModuleNotCompiled(ModuleId::MediaMusic)
        ));
    }

    #[tokio::test]
    async fn lidarr_history_default_returns_module_not_compiled() {
        let cp = MinimalControlPlane;
        let err = cp
            .lidarr_history(monarr_core::LidarrHistoryQuery::default())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            MonarrError::ModuleNotCompiled(ModuleId::MediaMusic)
        ));
        assert!(err.is_module_unavailable());
    }

    #[tokio::test]
    async fn lidarr_command_defaults_return_module_not_compiled() {
        let cp = MinimalControlPlane;
        let list_err = cp.lidarr_command_list().await.unwrap_err();
        assert!(matches!(
            list_err,
            MonarrError::ModuleNotCompiled(ModuleId::MediaMusic)
        ));
        assert!(list_err.is_module_unavailable());

        let get_err = cp.lidarr_command_get(1).await.unwrap_err();
        assert!(matches!(
            get_err,
            MonarrError::ModuleNotCompiled(ModuleId::MediaMusic)
        ));
        assert!(get_err.is_module_unavailable());

        let exec_err = cp
            .lidarr_command_execute(serde_json::json!({}), None)
            .await
            .unwrap_err();
        assert!(matches!(
            exec_err,
            MonarrError::ModuleNotCompiled(ModuleId::MediaMusic)
        ));
        assert!(exec_err.is_module_unavailable());
    }

    struct MockRequestsControlPlane;

    #[async_trait]
    impl ControlPlane for MockRequestsControlPlane {
        async fn status_json(&self) -> Result<Value> {
            unimplemented!()
        }

        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            unimplemented!()
        }

        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            unimplemented!()
        }

        async fn get_redacted_config(&self) -> Result<Value> {
            unimplemented!()
        }

        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            unimplemented!()
        }

        async fn list_requests(&self) -> Result<Value> {
            Ok(serde_json::json!([{ "id": "req-1" }]))
        }
    }

    #[tokio::test]
    async fn seerr_compat_request_snapshot_default_delegates_to_list_requests() {
        let minimal = MinimalControlPlane;
        let err = minimal.seerr_compat_request_snapshot().await.unwrap_err();
        assert!(matches!(
            err,
            MonarrError::ModuleNotCompiled(ModuleId::Requests)
        ));

        let mock = MockRequestsControlPlane;
        let snapshot = mock.seerr_compat_request_snapshot().await.unwrap();
        assert_eq!(snapshot, serde_json::json!([{ "id": "req-1" }]));
    }

    #[tokio::test]
    async fn seerr_compat_request_ids_default_returns_module_not_compiled() {
        let minimal = MinimalControlPlane;
        let err = minimal.seerr_compat_request_ids().await.unwrap_err();
        assert!(matches!(
            err,
            MonarrError::ModuleNotCompiled(ModuleId::Requests)
        ));

        let mock = MockRequestsControlPlane;
        let mock_err = mock.seerr_compat_request_ids().await.unwrap_err();
        assert!(matches!(
            mock_err,
            MonarrError::ModuleNotCompiled(ModuleId::Requests)
        ));
    }

    #[tokio::test]
    async fn seerr_compat_user_id_default_returns_module_not_compiled() {
        let minimal = MinimalControlPlane;
        let err = minimal.seerr_compat_user_id("user-1").await.unwrap_err();
        assert!(matches!(
            err,
            MonarrError::ModuleNotCompiled(ModuleId::Requests)
        ));
        assert!(err.is_module_unavailable());

        let mock = MockRequestsControlPlane;
        let mock_err = mock.seerr_compat_user_id("user-1").await.unwrap_err();
        assert!(matches!(
            mock_err,
            MonarrError::ModuleNotCompiled(ModuleId::Requests)
        ));
        assert!(mock_err.is_module_unavailable());
    }

    #[tokio::test]
    async fn seerr_compat_user_request_snapshot_default_returns_module_unavailable_without_fallback(
    ) {
        let minimal = MinimalControlPlane;
        let err = minimal
            .seerr_compat_user_request_snapshot("user-1")
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::ModuleUnavailable(_)));
        assert!(err.is_module_unavailable());

        let mock = MockRequestsControlPlane;
        let mock_err = mock
            .seerr_compat_user_request_snapshot("user-1")
            .await
            .unwrap_err();
        assert!(matches!(mock_err, MonarrError::ModuleUnavailable(_)));
        assert!(mock_err.is_module_unavailable());
    }

    #[tokio::test]
    async fn requester_suggestions_default_returns_module_unavailable_without_fallback() {
        let minimal = MinimalControlPlane;
        let err = minimal
            .requester_suggestions("user-1", None)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::ModuleUnavailable(_)));
        assert!(err.is_module_unavailable());

        let mock = MockRequestsControlPlane;
        let mock_err = mock
            .requester_suggestions(
                "user-1",
                Some(serde_json::json!({ "op": "consent", "enabled": false })),
            )
            .await
            .unwrap_err();
        assert!(matches!(mock_err, MonarrError::ModuleUnavailable(_)));
        assert!(mock_err.is_module_unavailable());
    }

    #[tokio::test]
    async fn rss_opml_defaults_return_module_not_compiled() {
        let cp = MinimalControlPlane;
        let export_err = cp.rss_export_opml().await.unwrap_err();
        assert!(matches!(
            export_err,
            MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds)
        ));
        let import_err = cp.rss_import_opml("<opml/>", false).await.unwrap_err();
        assert!(matches!(
            import_err,
            MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds)
        ));
        let prune_err = cp.rss_prune_retention(false).await.unwrap_err();
        assert!(matches!(
            prune_err,
            MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds)
        ));
    }

    #[tokio::test]
    async fn seerr_add_own_issue_comment_default_fails_closed() {
        let minimal = MinimalControlPlane;
        let err = minimal
            .seerr_add_own_issue_comment("issue-1", "user-1", serde_json::json!({ "body": "hi" }))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            MonarrError::ModuleNotCompiled(ModuleId::Requests)
        ));
        assert!(err.is_module_unavailable());

        let mock = MockRequestsControlPlane;
        let mock_err = mock
            .seerr_add_own_issue_comment("issue-1", "user-1", serde_json::json!({ "body": "hi" }))
            .await
            .unwrap_err();
        assert!(matches!(
            mock_err,
            MonarrError::ModuleNotCompiled(ModuleId::Requests)
        ));
        assert!(mock_err.is_module_unavailable());
    }

    #[tokio::test]
    async fn job_metrics_default_returns_module_unavailable_and_trait_is_dyn_compatible() {
        let minimal = MinimalControlPlane;
        let dyn_cp: &dyn ControlPlane = &minimal;
        let err = dyn_cp.job_metrics().await.unwrap_err();
        assert!(matches!(err, MonarrError::ModuleUnavailable(_)));
        assert!(err.is_module_unavailable());
        assert_eq!(JobMetrics::default(), JobMetrics { active: 0, held: 0 });
    }

    #[tokio::test]
    async fn video_history_default_fails_closed() {
        let minimal = MinimalControlPlane;
        let tv_err = minimal
            .video_history(MediaKind::Tv, monarr_core::VideoHistoryQuery::default())
            .await
            .unwrap_err();
        assert!(matches!(
            tv_err,
            MonarrError::ModuleNotCompiled(ModuleId::MediaTv)
        ));
        assert!(tv_err.is_module_unavailable());

        let movie_err = minimal
            .video_history(MediaKind::Movie, monarr_core::VideoHistoryQuery::default())
            .await
            .unwrap_err();
        assert!(matches!(
            movie_err,
            MonarrError::ModuleNotCompiled(ModuleId::MediaMovies)
        ));
        assert!(movie_err.is_module_unavailable());
    }

    #[tokio::test]
    async fn wanted_search_default_fails_closed() {
        let minimal = MinimalControlPlane;
        let dyn_cp: &dyn ControlPlane = &minimal;

        let tv_err = dyn_cp
            .wanted_search(MediaKind::Tv, false, 5, true, None)
            .await
            .unwrap_err();
        assert!(matches!(
            tv_err,
            MonarrError::ModuleNotCompiled(ModuleId::MediaTv)
        ));
        assert!(tv_err.is_module_unavailable());

        let movie_err = dyn_cp
            .wanted_search(MediaKind::Movie, true, 5, false, None)
            .await
            .unwrap_err();
        assert!(matches!(
            movie_err,
            MonarrError::ModuleNotCompiled(ModuleId::MediaMovies)
        ));
        assert!(movie_err.is_module_unavailable());
    }

    struct LegacyWantedSearchControlPlane {
        wanted_search_calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ControlPlane for LegacyWantedSearchControlPlane {
        async fn status_json(&self) -> Result<Value> {
            unimplemented!()
        }

        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            unimplemented!()
        }

        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            unimplemented!()
        }

        async fn get_redacted_config(&self) -> Result<Value> {
            unimplemented!()
        }

        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            unimplemented!()
        }

        async fn wanted_search(
            &self,
            kind: MediaKind,
            cutoff: bool,
            limit: usize,
            preview_only: bool,
            after: Option<String>,
        ) -> Result<Value> {
            self.wanted_search_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(serde_json::json!({
                "kind": kind.as_str(),
                "cutoff": cutoff,
                "limit": limit,
                "preview_only": preview_only,
                "after": after,
                "legacy": true,
            }))
        }
    }

    #[tokio::test]
    async fn wanted_search_with_selection_default_rejects_expected_without_legacy_dispatch() {
        let minimal = MinimalControlPlane;
        let dyn_minimal: &dyn ControlPlane = &minimal;
        let minimal_none_err = dyn_minimal
            .wanted_search_with_selection(MediaKind::Tv, false, 5, true, None, None)
            .await
            .unwrap_err();
        assert!(matches!(
            minimal_none_err,
            MonarrError::ModuleNotCompiled(ModuleId::MediaTv)
        ));
        let minimal_some_err = dyn_minimal
            .wanted_search_with_selection(
                MediaKind::Tv,
                false,
                5,
                false,
                None,
                Some("0".repeat(64)),
            )
            .await
            .unwrap_err();
        assert!(matches!(minimal_some_err, MonarrError::Policy(_)));

        let legacy = LegacyWantedSearchControlPlane {
            wanted_search_calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let dyn_legacy: &dyn ControlPlane = &legacy;
        let expected_err = dyn_legacy
            .wanted_search_with_selection(
                MediaKind::Tv,
                false,
                5,
                false,
                None,
                Some("a".repeat(64)),
            )
            .await
            .unwrap_err();
        assert!(matches!(expected_err, MonarrError::Policy(_)));
        assert_eq!(
            legacy
                .wanted_search_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        let passthrough = dyn_legacy
            .wanted_search_with_selection(MediaKind::Movie, true, 5, true, None, None)
            .await
            .unwrap();
        assert_eq!(passthrough["legacy"], true);
        assert_eq!(passthrough["kind"], "movie");
        assert_eq!(
            legacy
                .wanted_search_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn p08_wave15_seerr_and_prowlarr_control_defaults_fail_closed() {
        let minimal = MinimalControlPlane;
        let dyn_cp: &dyn ControlPlane = &minimal;

        assert!(matches!(
            dyn_cp
                .seerr_edit_request("req-1", serde_json::json!({}))
                .await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp
                .seerr_retry_request("req-1", serde_json::json!({}))
                .await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_delete_issue("iss-1").await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_get_issue_comment("cmt-1", None, true).await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp
                .seerr_update_issue_comment("cmt-1", "hi", None, true)
                .await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_delete_issue_comment("cmt-1", None, true).await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_authenticate_plex(serde_json::json!({})).await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp
                .seerr_request_password_reset("alice@example.test")
                .await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp
                .seerr_confirm_password_reset("guid-1", "NewPass123!")
                .await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_user_settings_get("uid-1", "main").await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp
                .seerr_user_settings_update("uid-1", "main", serde_json::json!({}), false)
                .await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_watchlist_list("uid-1").await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp
                .seerr_watchlist_add("uid-1", serde_json::json!({}))
                .await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_watchlist_remove("uid-1", 550, None).await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_override_rules_list().await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp
                .seerr_override_rule_create(serde_json::json!({}))
                .await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp
                .seerr_override_rule_update(1, serde_json::json!({}))
                .await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_override_rule_delete(1).await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_blocklist_list().await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_blocklist_add(serde_json::json!({})).await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_blocklist_remove(550, None).await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_media_list().await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_media_set_status("m-1", "available").await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));
        assert!(matches!(
            dyn_cp.seerr_media_delete("m-1").await,
            Err(MonarrError::ModuleNotCompiled(ModuleId::Requests))
        ));

        assert_eq!(
            dyn_cp.prowlarr_custom_filters_list("admin").await.unwrap(),
            serde_json::json!([])
        );
        assert!(matches!(
            dyn_cp
                .prowlarr_custom_filter_upsert("admin", None, serde_json::json!({}))
                .await,
            Err(MonarrError::ModuleUnavailable(_))
        ));
        assert!(!dyn_cp
            .prowlarr_custom_filter_delete("admin", 1)
            .await
            .unwrap());
        assert_eq!(
            dyn_cp.prowlarr_commands_list().await.unwrap(),
            serde_json::json!([])
        );
        assert!(dyn_cp.prowlarr_command_get(1).await.unwrap().is_none());
        assert!(matches!(
            dyn_cp.prowlarr_command_record(serde_json::json!({})).await,
            Err(MonarrError::ModuleUnavailable(_))
        ));
        assert!(!dyn_cp.prowlarr_command_delete(1).await.unwrap());
    }
}
