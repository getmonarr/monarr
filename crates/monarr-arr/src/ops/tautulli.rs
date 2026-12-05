use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use monarr_core::config::TelemetryModuleConfig;
use monarr_core::{
    ArrModuleMeta, EventBus, LifecycleCoordinator, Module, ModuleId, MonarrEvent, Result,
    WatchTelemetryEvent,
};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryUserStat {
    pub profile_name: String,
    pub plays: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryItemStat {
    pub catalog_item_id: String,
    pub title: String,
    pub plays: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySummaryReport {
    pub total_events: usize,
    pub completed_plays: usize,
    pub unique_items_watched: usize,
    #[serde(default)]
    pub top_users: Vec<TelemetryUserStat>,
    #[serde(default)]
    pub top_items: Vec<TelemetryItemStat>,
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
        let agg = self.db.watch_telemetry_summary(50).await?;
        Ok(TelemetrySummaryReport {
            total_events: agg.total_events,
            completed_plays: agg.completed_plays,
            unique_items_watched: agg.unique_items_watched,
            top_users: agg
                .top_users
                .into_iter()
                .map(|(profile_name, plays)| TelemetryUserStat {
                    profile_name,
                    plays,
                })
                .collect(),
            top_items: agg
                .top_items
                .into_iter()
                .map(|(catalog_item_id, title, plays)| TelemetryItemStat {
                    catalog_item_id,
                    title,
                    plays,
                })
                .collect(),
            recent_events: agg.recent_events,
        })
    }

    pub async fn prune_expired_events(&self) -> Result<usize> {
        let retain_days = i64::from(self.current_cfg().retain_days.max(1));
        let cutoff = Utc::now() - ChronoDuration::days(retain_days);
        self.db.prune_watch_events_older_than(cutoff).await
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
        let mut ticker = tokio::time::interval(Duration::from_secs(24 * 3600));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let _ = self.prune_expired_events().await;
                }
            }
        }
        Ok(())
    }
}
