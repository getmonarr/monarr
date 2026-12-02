use crate::error::Result;
use crate::types::{
    AddTransferRequest, ClientVersionInfo, DeletePolicy, ModuleId, ReleaseCandidate, SearchQuery,
    TransferAction, TransferBackendKind, TransferInfo,
};
use async_trait::async_trait;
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
