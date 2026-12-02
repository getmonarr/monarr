use crate::arr::{
    ArrModuleMeta, CatalogNode, DomainScoreResult, ExternalIdRef, PolicyBundleSpec,
    ReleaseGateStatus, SafetyVerdict,
};
use crate::error::Result;
use crate::types::{
    AddTransferRequest, CatalogItem, ClientVersionInfo, DeletePolicy, ModuleId, ReleaseCandidate,
    SearchQuery, TransferAction, TransferBackendKind, TransferInfo,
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

/// Unified download/transfer abstraction implemented by native BitTorrent,
/// external client adapters (qBittorrent/Transmission), Usenet, and TransferRouter.
#[async_trait]
pub trait TransferBackend: Send + Sync {
    fn kind(&self) -> TransferBackendKind;
    fn name(&self) -> &str;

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
}

/// Unified indexer client trait implemented by Torznab, Newznab, Gazelle, UNIT3D, etc.
#[async_trait]
pub trait IndexerClient: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn kind_label(&self) -> &'static str;

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>>;
    async fn test_connection(&self) -> Result<String>;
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
