use crate::arr::{
    ArrModuleMeta, CatalogNode, DomainScoreResult, ExternalIdRef, PolicyBundleSpec,
    ReleaseGateStatus, SafetyVerdict,
};
use crate::error::{MonarrError, Result};
use crate::qbit::{QbitBatchTransferAction, QbitCategory, QbitQueuePriorityAction};
use crate::secret::SecretString;
use crate::types::{
    AddTransferRequest, CatalogItem, ClientVersionInfo, DeletePolicy, GlobalSpeedLimits,
    MigratedSeedStats, ModuleId, ReleaseCandidate, SearchQuery, TorrentPeerBatch, TransferAction,
    TransferBackendKind, TransferDeltaCompletion, TransferDetailView, TransferFilePriority,
    TransferInfo, TransferTuningPatch,
};
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

/// Core lifecycle contract implemented by every modular capability in Monarr.
#[async_trait]
pub trait Module: Send + Sync {
    fn id(&self) -> ModuleId;
    fn display_name(&self) -> &'static str;
    fn description(&self) -> &'static str;

    /// Start background loops for this module until `cancel` is triggered.
    /// Returning `Ok(())` signals graceful completion.
    async fn run(&self, cancel: CancellationToken) -> Result<()>;

    /// Optional fast health check.
    async fn health_check(&self) -> Result<String> {
        Ok("ok".to_string())
    }
}

/// Unified download/transfer abstraction implemented by external BitTorrent
/// client adapters (qBittorrent/Transmission), Usenet, and TransferRouter.
#[async_trait]
pub trait TransferBackend: Send + Sync {
    fn kind(&self) -> TransferBackendKind;
    fn name(&self) -> &str;

    /// Stable instance identifier (defaults to `self.name()`).
    fn instance_id(&self) -> &str {
        self.name()
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>>;
    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>>;
    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo>;
    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()>;
    async fn health_check(&self) -> Result<()>;

    /// Report real wrapped client & engine versions (e.g., `qBittorrent v5.2.3`, `libtorrent 2.0.14.0`).
    async fn client_version(&self) -> Option<ClientVersionInfo> {
        None
    }

    /// Optional deep per-transfer hydration (file lists, per-tracker status messages) for exhaustive audits.
    async fn hydrate_transfer_details(&self, _transfers: &mut [TransferInfo]) -> Result<()> {
        Ok(())
    }

    /// Request an immediate tracker reannounce for a stalled or newly-added transfer.
    async fn reannounce_transfer(&self, _info_hash: &str) -> Result<()> {
        Ok(())
    }

    /// Export raw `.torrent` metainfo bytes for lossless migration across backends.
    async fn export_torrent(&self, _info_hash: &str) -> Result<Vec<u8>> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "export_torrent not supported".into(),
        })
    }

    /// Import a transfer migrated from another backend, optionally preserving prior seed statistics.
    async fn import_migrated_transfer(
        &self,
        req: AddTransferRequest,
        _seed_stats: Option<MigratedSeedStats>,
    ) -> Result<TransferInfo> {
        self.add_transfer(req).await
    }

    /// Inspect full live transfer details (trackers, peers, limits, flags).
    async fn inspect_transfer(&self, info_hash: &str) -> Result<TransferDetailView> {
        let info = self
            .get_transfer(info_hash)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("transfer '{info_hash}' not found")))?;
        Ok(TransferDetailView {
            info,
            ..Default::default()
        })
    }

    /// Disable client-wide default ratio/seeding-time limits so per-torrent Guardian limits control lifecycle.
    async fn disable_default_share_limits(&self) -> Result<()> {
        Ok(())
    }

    /// Apply per-transfer tuning parameters (category, tags, limits, flags).
    async fn tune_transfer(&self, _info_hash: &str, _patch: &TransferTuningPatch) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "tune_transfer not supported".into(),
        })
    }

    /// Relocate a transfer's save path cleanly within the backend.
    async fn set_location(&self, _info_hash: &str, _new_path: &Path) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "set_location not supported".into(),
        })
    }

    /// Set download priority for specific file indices in a multi-file transfer.
    async fn set_file_priority(
        &self,
        _info_hash: &str,
        _file_ids: &[usize],
        _priority: TransferFilePriority,
    ) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "set_file_priority not supported".into(),
        })
    }

    /// Add, remove, or replace announce URLs on a transfer.
    async fn edit_trackers(
        &self,
        _info_hash: &str,
        _add: &[String],
        _remove: &[String],
        _replace: Option<(&str, &str)>,
    ) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "edit_trackers not supported".into(),
        })
    }

    /// Ban specific peer endpoints (`ip:port`).
    async fn ban_peers(&self, _peers: &[String]) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "ban_peers not supported".into(),
        })
    }

    /// Read global client speed limits and alt-speed state.
    async fn get_global_limits(&self) -> Result<GlobalSpeedLimits> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "get_global_limits not supported".into(),
        })
    }

    /// Update global client speed limits and/or toggle alt-speed mode.
    async fn set_global_limits(
        &self,
        _dl_bps: Option<u64>,
        _ul_bps: Option<u64>,
        _toggle_alt: Option<bool>,
    ) -> Result<GlobalSpeedLimits> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "set_global_limits not supported".into(),
        })
    }

    /// Poll incremental delta sync and return newly completed transfers since last poll.
    async fn poll_delta_completions(&self) -> Result<Vec<TransferDeltaCompletion>> {
        Ok(Vec::new())
    }

    /// Collect live peer telemetry batches across active torrents for the Swarm Globe.
    async fn list_all_peers(&self) -> Result<Vec<TorrentPeerBatch>> {
        Ok(Vec::new())
    }

    /// Return piece availability states (`0` = not downloaded, `1` = downloading, `2` = downloaded).
    async fn piece_states(&self, _info_hash: &str) -> Result<Vec<u8>> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "piece_states not supported".into(),
        })
    }

    /// Return configured BEP-19 webseed URLs for a torrent.
    async fn webseeds(&self, _info_hash: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Rename the display name of a transfer.
    async fn rename_transfer(&self, _info_hash: &str, _new_name: &str) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "rename_transfer not supported".into(),
        })
    }

    /// Rename an individual file inside a torrent.
    async fn rename_file(&self, _info_hash: &str, _old_path: &str, _new_path: &str) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "rename_file not supported".into(),
        })
    }

    /// Rename a folder inside a multi-file torrent.
    async fn rename_folder(
        &self,
        _info_hash: &str,
        _old_path: &str,
        _new_path: &str,
    ) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "rename_folder not supported".into(),
        })
    }

    /// Adjust queue priority (`top`, `bottom`, `increase`, `decrease`) for one or more hashes.
    async fn set_queue_priority(
        &self,
        _hashes: &[String],
        _op: QbitQueuePriorityAction,
    ) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "set_queue_priority not supported".into(),
        })
    }

    /// List categories configured on this client.
    async fn list_categories(&self) -> Result<Vec<QbitCategory>> {
        Ok(Vec::new())
    }

    /// Create or edit a category (with optional incomplete `download_path`).
    async fn upsert_category(
        &self,
        _name: &str,
        _save_path: &str,
        _download_path: Option<&str>,
    ) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "upsert_category not supported".into(),
        })
    }

    /// Remove one or more categories.
    async fn remove_categories(&self, _names: &[String]) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "remove_categories not supported".into(),
        })
    }

    /// List tags configured on this client.
    async fn list_tags(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Create one or more tags.
    async fn create_tags(&self, _tags: &[String]) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "create_tags not supported".into(),
        })
    }

    /// Delete one or more tags.
    async fn delete_tags(&self, _tags: &[String]) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "delete_tags not supported".into(),
        })
    }

    /// Execute a native multi-hash batch control action on this backend.
    async fn batch_control(
        &self,
        _hashes: &[String],
        _action: &QbitBatchTransferAction,
    ) -> Result<()> {
        Err(MonarrError::Transfer {
            backend: self.name().into(),
            message: "batch_control not supported".into(),
        })
    }

    /// Translate a path reported by this client to Monarr's local filesystem path.
    fn translate_remote_to_local(&self, remote: &Path) -> Result<PathBuf> {
        Ok(remote.to_path_buf())
    }

    /// Translate a local Monarr path to the remote path expected by this client.
    fn translate_local_to_remote(&self, local: &Path) -> Result<PathBuf> {
        Ok(local.to_path_buf())
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedDownloadSpec {
    pub url: SecretString,
    pub headers: Vec<(String, SecretString)>,
    pub no_proxy: bool,
}

/// Unified indexer client trait implemented by Torznab, Newznab, Gazelle, UNIT3D, etc.
#[async_trait]
pub trait IndexerClient: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn kind_label(&self) -> &'static str;

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>>;
    async fn test_connection(&self) -> Result<String>;

    /// Optional adapter-specific auth headers required when fetching a `.torrent`/`.nzb`
    /// URL emitted by this adapter (e.g., Gazelle `Authorization`/`Cookie`, PTP headers).
    fn download_auth_headers(&self) -> Vec<(String, SecretString)> {
        Vec::new()
    }

    /// Optional direct torrent-ID -> download spec resolution for IRC racer (`monarr-indexers::irc_resolve`).
    async fn resolve_torrent_download(&self, _torrent_id: &str) -> Result<ResolvedDownloadSpec> {
        Err(MonarrError::Indexer {
            indexer: self.id().to_string(),
            message: format!(
                "direct torrent-id download resolution not supported by {}",
                self.kind_label()
            ),
        })
    }
}

/// First-principles contract capturing how each catalog `*arr` domain differs on top of the
/// shared Monarr catalog/indexer/transfer/hardlink spine.
pub trait ArrCatalogDomain: Send + Sync {
    fn meta(&self) -> ArrModuleMeta;

    fn build_search_queries(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        ids: &[ExternalIdRef],
    ) -> Vec<SearchQuery>;

    fn evaluate_candidate(
        &self,
        release_title: &str,
        profile: &str,
        item: &CatalogItem,
    ) -> DomainScoreResult;

    fn plan_import_path(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        source_path: &Path,
        quality_label: &str,
    ) -> PathBuf;

    fn release_gate(&self, item: &CatalogItem, node: Option<&CatalogNode>) -> ReleaseGateStatus;

    fn should_upgrade(&self, current_score: i32, candidate_score: i32, cutoff: i32) -> bool {
        current_score < cutoff && candidate_score > current_score
    }
}

/// Contract for post-import processors (Bazarr, Tdarr/Unmanic/FileFlows, Checkrr, Kometa)
/// enforcing POSIX inode & Guardian HnR safety before mutating imported files.
#[async_trait]
pub trait PostImportProcessor: Send + Sync {
    fn meta(&self) -> ArrModuleMeta;
    fn check_inode_safety(&self, safety: &SafetyVerdict) -> Result<()>;
    async fn plan_action(
        &self,
        item: &CatalogItem,
        file_path: &Path,
        safety: &SafetyVerdict,
        dry_run: bool,
    ) -> Result<serde_json::Value>;
}

/// Contract for policy-as-code sync providers (Recyclarr, Profilarr, Configarr).
#[async_trait]
pub trait PolicySyncProvider: Send + Sync {
    fn meta(&self) -> ArrModuleMeta;
    async fn diff_bundle(&self, bundle: &PolicyBundleSpec) -> Result<serde_json::Value>;
}

/// Contract for lifecycle & operations coordinators (Seerr, Maintainerr, Tautulli, Notifiarr, Wizarr, Dispatcharr).
#[async_trait]
pub trait LifecycleCoordinator: Send + Sync {
    fn meta(&self) -> ArrModuleMeta;
    async fn evaluate_dry_run(&self) -> Result<serde_json::Value>;
}
