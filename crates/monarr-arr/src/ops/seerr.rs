use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use monarr_core::config::RequestsModuleConfig;
use monarr_core::{
    ArrModuleMeta, CatalogItem, EventBus, LifecycleCoordinator, MediaKind, MediaRequestRecord,
    Module, ModuleId, MonarrError, MonarrEvent, Result,
};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize)]
pub struct SubmitRequestInput {
    pub kind: MediaKind,
    pub title: String,
    pub external_id: Option<String>,
    pub requested_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestSummary {
    pub requests: Vec<MediaRequestRecord>,
    pub pending_count: usize,
    pub approved_count: usize,
    pub available_count: usize,
}

#[async_trait]
pub trait RequestCatalogProvisioner: Send + Sync {
    async fn provision_request(&self, req: &MediaRequestRecord) -> Result<String>;
}

/// Multi-user media request portal (Seerr / Overseerr / Jellyseerr).
/// Enforces weekly per-user quotas, links approved requests directly into `catalog_items`,
/// and automatically marks fulfilled requests `"available"` on `MonarrEvent::FileImported`.
#[derive(Clone)]
pub struct RequestsEngine {
    cfg: Arc<RwLock<RequestsModuleConfig>>,
    db: Database,
    events: EventBus,
    prov: Option<Arc<dyn RequestCatalogProvisioner>>,
}

impl RequestsEngine {
    pub fn new(cfg: RequestsModuleConfig, db: Database, events: EventBus) -> Self {
        Self {
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            events,
            prov: None,
        }
    }

    pub fn with_provisioner(mut self, prov: Arc<dyn RequestCatalogProvisioner>) -> Self {
        self.prov = Some(prov);
        self
    }

    pub fn update_config(&self, cfg: RequestsModuleConfig) {
        if let Ok(mut guard) = self.cfg.write() {
            *guard = cfg;
        }
    }

    fn current_cfg(&self) -> RequestsModuleConfig {
        self.cfg
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub async fn list_requests(&self) -> Result<Vec<MediaRequestRecord>> {
        self.db.list_media_requests().await
    }

    pub async fn submit_request(&self, input: SubmitRequestInput) -> Result<MediaRequestRecord> {
        let cfg = self.current_cfg();
        let title = input.title.trim();
        if title.is_empty() {
            return Err(MonarrError::Parse("request title cannot be empty".into()));
        }
        let user = if input.requested_by.trim().is_empty() {
            "anonymous".to_string()
        } else {
            input.requested_by.trim().to_string()
        };

        let week_ago = Utc::now() - ChronoDuration::days(7);
        let user_recent = self.db.count_user_requests_since(&user, week_ago).await?;
        if user_recent >= usize::try_from(cfg.default_weekly_quota).unwrap_or(10) {
            return Err(MonarrError::Policy(format!(
                "user '{user}' reached weekly request quota ({})",
                cfg.default_weekly_quota
            )));
        }

        if let Some(dup) = self
            .db
            .find_active_duplicate_request(input.kind, title, input.external_id.as_deref())
            .await?
        {
            return Err(MonarrError::Policy(format!(
                "duplicate active request '{}' (status: {})",
                dup.title, dup.status
            )));
        }

        // Check if already in catalog by normalized title or external_id.
        let ext_norm = input
            .external_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let catalog = self.db.list_catalog_items(Some(input.kind)).await?;
        let existing_item = catalog
            .iter()
            .find(|c| {
                c.title.eq_ignore_ascii_case(title)
                    || ext_norm.is_some_and(|eid| c.external_id.as_deref() == Some(eid))
            })
            .cloned();

        let now = Utc::now();
        let initial_status = if existing_item
            .as_ref()
            .is_some_and(|c| c.status == "available")
        {
            "available".to_string()
        } else if cfg.auto_approve_default {
            "approved".to_string()
        } else {
            "pending".to_string()
        };

        let mut rec = MediaRequestRecord {
            id: Uuid::new_v4().to_string(),
            kind: input.kind,
            title: title.to_string(),
            external_id: input.external_id,
            requested_by: user.clone(),
            status: initial_status,
            catalog_item_id: existing_item.map(|c| c.id),
            created_at: now,
            updated_at: now,
            user_id: None,
            tmdb_id: None,
            tvdb_id: None,
            season_numbers: None,
            seasons_available: Vec::new(),
            quality_profile: None,
            root_path: None,
            is_4k: false,
            note: None,
            approved_by: None,
            declined_reason: None,
            media_status: "pending".to_string(),
            plex_rating_key: None,
            poster_url: None,
            year: None,
        };

        if rec.status == "approved" && rec.catalog_item_id.is_none() {
            rec.catalog_item_id = Some(self.ensure_catalog_item(&rec).await?);
        }

        self.db.upsert_media_request(&rec).await?;
        self.events.publish(MonarrEvent::MediaRequested {
            request_id: rec.id.clone(),
            kind: rec.kind,
            title: rec.title.clone(),
            requested_by: user,
            at: now,
        });
        Ok(rec)
    }

    pub async fn approve_request(&self, request_id: &str) -> Result<MediaRequestRecord> {
        let mut req = self
            .db
            .get_media_request(request_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("request '{request_id}' not found")))?;
        if req.catalog_item_id.is_none() {
            req.catalog_item_id = Some(self.ensure_catalog_item(&req).await?);
        }
        req.status = "approved".to_string();
        req.updated_at = Utc::now();
        self.db.upsert_media_request(&req).await?;
        Ok(req)
    }

    pub async fn decline_request(&self, request_id: &str) -> Result<MediaRequestRecord> {
        let mut req = self
            .db
            .get_media_request(request_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("request '{request_id}' not found")))?;
        req.status = "declined".to_string();
        req.updated_at = Utc::now();
        self.db.upsert_media_request(&req).await?;
        Ok(req)
    }

    pub async fn delete_request(&self, request_id: &str) -> Result<bool> {
        self.db.delete_media_request(request_id).await
    }

    pub async fn mark_fulfilled_for_item(&self, catalog_item_id: &str) -> Result<usize> {
        let requests = self.db.list_media_requests().await?;
        let mut updated = 0usize;
        for mut req in requests {
            if req.catalog_item_id.as_deref() == Some(catalog_item_id) && req.status != "available"
            {
                req.status = "available".to_string();
                req.updated_at = Utc::now();
                self.db.upsert_media_request(&req).await?;
                updated += 1;
            }
        }
        Ok(updated)
    }

    async fn ensure_catalog_item(&self, req: &MediaRequestRecord) -> Result<String> {
        if let Some(prov) = &self.prov {
            return prov.provision_request(req).await;
        }
        let now = Utc::now();
        let item = CatalogItem {
            id: format!("req:{}", req.id),
            kind: req.kind,
            title: req.title.clone(),
            year: None,
            external_id: req.external_id.clone(),
            monitored: true,
            quality_profile: if req.kind == MediaKind::Music {
                "lossless-flac".to_string()
            } else {
                "default".to_string()
            },
            root_path: PathBuf::from(format!("./monarr-data/media/{}", req.kind.as_str())),
            status: "wanted".to_string(),
            metadata_json: json!({ "requested_by": req.requested_by, "request_id": req.id }),
            created_at: now,
            updated_at: now,
        };
        self.db.upsert_catalog_item(&item).await?;
        Ok(item.id)
    }
}

#[async_trait]
impl LifecycleCoordinator for RequestsEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::Requests)
            .expect("seerr metadata registered")
    }

    async fn evaluate_dry_run(&self) -> Result<Value> {
        let list = self.list_requests().await?;
        Ok(json!({
            "total": list.len(),
            "pending": list.iter().filter(|r| r.status == "pending").count(),
            "approved": list.iter().filter(|r| r.status == "approved").count(),
            "available": list.iter().filter(|r| r.status == "available").count(),
        }))
    }
}

#[async_trait]
impl Module for RequestsEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Requests
    }

    fn display_name(&self) -> &'static str {
        "Media Requests Portal (Seerr)"
    }

    fn description(&self) -> &'static str {
        "Multi-user media request portal with weekly quotas and automatic fulfillment on import"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let mut rx = self.events.subscribe();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                recv = rx.recv() => {
                    match recv {
                        Ok(MonarrEvent::FileImported { catalog_item_id, .. }) => {
                            let _ = self.mark_fulfilled_for_item(&catalog_item_id).await;
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        debug!("seerr requests module stopped");
        Ok(())
    }
}
