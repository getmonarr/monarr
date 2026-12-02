use async_trait::async_trait;
use monarr_core::{
    AddTransferRequest, CatalogItem, DeletePolicy, MediaKind, ModuleDescriptor, ModuleId,
    MonarrError, Result, SearchQuery, TransferAction, TransferInfo,
};
use serde_json::Value;

/// Decoupled control-plane interface consumed by `monarr-web` and `monarr-mcp`
/// and implemented by `bin/monarr` according to compiled Cargo features + runtime toggles.
#[async_trait]
pub trait ControlPlane: Send + Sync {
    async fn status_json(&self) -> Result<Value>;
    async fn list_modules(&self) -> Vec<ModuleDescriptor>;
    async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor>;

    async fn get_redacted_config(&self) -> Result<Value>;
    async fn patch_config(&self, patch: Value) -> Result<Value>;

    async fn list_indexers(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("indexers".into()))
    }
    async fn sync_indexers(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("indexers".into()))
    }
    async fn test_indexer(&self, _id: &str) -> Result<String> {
        Err(MonarrError::ModuleUnavailable("indexers".into()))
    }
    async fn search_indexers(&self, _query: SearchQuery) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("indexers".into()))
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Err(MonarrError::ModuleUnavailable("transfers".into()))
    }
    async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
        Err(MonarrError::ModuleUnavailable("transfers".into()))
    }
    async fn control_transfer(
        &self,
        _info_hash: &str,
        _action: TransferAction,
        _delete_policy: DeletePolicy,
    ) -> Result<()> {
        Err(MonarrError::ModuleUnavailable("transfers".into()))
    }

    async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        Err(MonarrError::ModuleUnavailable("media".into()))
    }
    async fn add_library_item(&self, _req: Value) -> Result<CatalogItem> {
        Err(MonarrError::ModuleUnavailable("media".into()))
    }
    async fn discover_library(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("media".into()))
    }

    async fn discover_local_arr(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("arr_discover".into()))
    }
    async fn port_local_arr(&self, _req: Value) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("arr_port".into()))
    }

    async fn crossseed_scan(&self, _torrent_bytes: Vec<u8>, _dry_run: bool) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("crossseed".into()))
    }

    async fn guardian_audit(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("guardian".into()))
    }
    async fn guardian_prune(
        &self,
        _dry_run: Option<bool>,
        _policy: Option<DeletePolicy>,
    ) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("guardian".into()))
    }

    async fn mediaserver_status(&self) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("mediaserver".into()))
    }
}
