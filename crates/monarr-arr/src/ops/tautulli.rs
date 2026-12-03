use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::TelemetryModuleConfig;
use monarr_core::{
    ArrModuleMeta, EventBus, LifecycleCoordinator, Module, ModuleId, MonarrEvent, Result,
    WatchTelemetryEvent,
};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySummaryReport {
    pub total_events: usize,
    pub completed_plays: usize,
    pub unique_items_watched: usize,
    pub recent_events: Vec<WatchTelemetryEvent>,
}

/// Watch telemetry & analytics engine (Tautulli / Tracearr).
#[derive(Clone)]
pub struct TelemetryEngine {
    cfg: Arc<RwLock<TelemetryModuleConfig>>,
    db: Database,
    events: EventBus,
}

impl TelemetryEngine {
    pub fn new(cfg: TelemetryModuleConfig, db: Database, events: EventBus) -> Self {
        Self {
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            events,
        }
    }

    pub fn update_config(&self, cfg: TelemetryModuleConfig) {
        if let Ok(mut guard) = self.cfg.write() {
            *guard = cfg;
        }
    }

    fn current_cfg(&self) -> TelemetryModuleConfig {
        self.cfg
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub async fn record_watch_event(
        &self,
        catalog_item_id: &str,
        media_file_id: &str,
        profile_name: &str,
        position_secs: f64,
        duration_secs: f64,
        completed: bool,
    ) -> Result<WatchTelemetryEvent> {
        let ev = WatchTelemetryEvent {
            id: Uuid::new_v4().to_string(),
            catalog_item_id: catalog_item_id.to_string(),
            media_file_id: media_file_id.to_string(),
            profile_name: profile_name.to_string(),
            position_secs,
            duration_secs,
            completed,
            watched_at: Utc::now(),
        };
        self.db.insert_watch_event(&ev).await?;
        self.events.publish(MonarrEvent::WatchEventRecorded {
            catalog_item_id: ev.catalog_item_id.clone(),
            media_file_id: ev.media_file_id.clone(),
            profile_name: ev.profile_name.clone(),
            completed: ev.completed,
            at: ev.watched_at,
        });
        Ok(ev)
    }

    pub async fn summary(&self) -> Result<TelemetrySummaryReport> {
        let items = self.db.list_catalog_items(None).await?;
        let mut all = Vec::new();
        let mut unique_items = 0usize;
        for item in &items {
            let evs = self.db.list_watch_events(&item.id).await?;
            if !evs.is_empty() {
                unique_items += 1;
                all.extend(evs);
            }
        }
        all.sort_by(|a, b| b.watched_at.cmp(&a.watched_at));
        let completed_plays = all.iter().filter(|e| e.completed).count();
        let total_events = all.len();
        all.truncate(50);
        Ok(TelemetrySummaryReport {
            total_events,
            completed_plays,
            unique_items_watched: unique_items,
            recent_events: all,
        })
    }
}

#[async_trait]
impl LifecycleCoordinator for TelemetryEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::Telemetry)
            .expect("tautulli metadata registered")
    }

    async fn evaluate_dry_run(&self) -> Result<Value> {
        let s = self.summary().await?;
        Ok(json!(s))
    }
}

#[async_trait]
impl Module for TelemetryEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Telemetry
    }

    fn display_name(&self) -> &'static str {
        "Watch Telemetry (Tautulli)"
    }

    fn description(&self) -> &'static str {
        "Playback analytics ledger powering Maintainerr watch-aware retention"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(
            retain_days = self.current_cfg().retain_days,
            "tautulli telemetry module active"
        );
        cancel.cancelled().await;
        Ok(())
    }
}
