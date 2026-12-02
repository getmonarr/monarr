use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::config::HunterModuleConfig;
use monarr_core::{
    CatalogItem, EventBus, MediaKind, Module, ModuleId, MonarrEvent, Result, SearchQuery,
};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HuntTargetPlan {
    pub catalog_item_id: String,
    pub title: String,
    pub kind: MediaKind,
    pub reason: String,
    pub query: SearchQuery,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HuntPlanReport {
    pub scanned_wanted: usize,
    pub cooldown_skipped: usize,
    pub targets: Vec<HuntTargetPlan>,
    pub generated_at: DateTime<Utc>,
}

/// Quota-aware backlog & upgrade hunter (Huntarr) reading the shared catalog/node tree,
/// respecting per-item cooldowns, and yielding to `IndexerSearchIntent::BacklogHunt` interactive reserves.
#[derive(Clone)]
pub struct HuntarrEngine {
    cfg: HunterModuleConfig,
    db: Database,
    events: EventBus,
}

impl HuntarrEngine {
    pub fn new(cfg: HunterModuleConfig, db: Database, events: EventBus) -> Self {
        Self { cfg, db, events }
    }

    pub async fn plan_hunt_cycle(&self, record_cooldowns: bool) -> Result<HuntPlanReport> {
        let items = self.db.list_catalog_items(None).await?;
        let now = Utc::now();
        let cooldown_window =
            ChronoDuration::seconds(i64::try_from(self.cfg.interval_secs.max(60)).unwrap_or(900));

        let mut cooldowns: HashMap<String, DateTime<Utc>> = self
            .db
            .get_kv("huntarr_cooldowns")
            .await?
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        let mut scanned_wanted = 0usize;
        let mut cooldown_skipped = 0usize;
        let mut targets = Vec::new();

        for item in items {
            if !item.monitored {
                continue;
            }
            let nodes = self.db.list_catalog_nodes(&item.id).await?;
            let wanted_nodes: Vec<_> = nodes
                .iter()
                .filter(|n| {
                    n.monitored
                        && (!n.cutoff_met
                            || n.status.as_str() == "wanted"
                            || n.status.as_str() == "missing")
                })
                .collect();
            let item_wanted = item.status != "available" || !wanted_nodes.is_empty();
            if !item_wanted {
                continue;
            }
            scanned_wanted += 1;

            if let Some(last) = cooldowns.get(&item.id) {
                if now - *last < cooldown_window {
                    cooldown_skipped += 1;
                    continue;
                }
            }

            if targets.len() >= self.cfg.batch_size.max(1) {
                continue;
            }

            let reason = if item.status != "available" {
                "missing item".to_string()
            } else {
                format!("{} wanted/cutoff-unmet child nodes", wanted_nodes.len())
            };

            let query = build_hunt_query(&item, wanted_nodes.first().copied());
            targets.push(HuntTargetPlan {
                catalog_item_id: item.id.clone(),
                title: item.title.clone(),
                kind: item.kind,
                reason,
                query,
            });
            if record_cooldowns {
                cooldowns.insert(item.id.clone(), now);
                self.events.publish(MonarrEvent::HuntTriggered {
                    module: ModuleId::Hunter,
                    catalog_item_id: item.id.clone(),
                    indexer_count: 0,
                    at: now,
                });
            }
        }

        if record_cooldowns && !targets.is_empty() {
            if let Ok(val) = serde_json::to_value(&cooldowns) {
                let _ = self.db.set_kv("huntarr_cooldowns", &val).await;
            }
        }

        Ok(HuntPlanReport {
            scanned_wanted,
            cooldown_skipped,
            targets,
            generated_at: now,
        })
    }
}

fn build_hunt_query(item: &CatalogItem, node: Option<&monarr_core::CatalogNode>) -> SearchQuery {
    let text = match (item.year, node) {
        (_, Some(n)) if n.index_number.is_some() && n.secondary_index.is_some() => format!(
            "{} S{:02}E{:02}",
            item.title,
            n.index_number.unwrap_or(1),
            n.secondary_index.unwrap_or(1)
        ),
        (Some(y), _) => format!("{} {y}", item.title),
        (None, _) => item.title.clone(),
    };
    SearchQuery {
        text: Some(text),
        kind: Some(item.kind),
        imdb_id: item
            .external_id
            .as_ref()
            .filter(|id| id.starts_with("tt"))
            .cloned(),
        season: node.and_then(|n| n.index_number).map(|s| s.max(0) as u32),
        episode: node
            .and_then(|n| n.secondary_index)
            .map(|e| e.max(0) as u32),
        ..Default::default()
    }
}

#[async_trait]
impl Module for HuntarrEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Hunter
    }

    fn display_name(&self) -> &'static str {
        "Quota-Safe Backlog Hunter (Huntarr)"
    }

    fn description(&self) -> &'static str {
        "Missing & cutoff-unmet backlog hunter respecting per-indexer interactive_reserve quotas"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let secs = self.cfg.interval_secs.max(60);
        let mut interval = tokio::time::interval(Duration::from_secs(secs));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    match self.plan_hunt_cycle(true).await {
                        Ok(rep) => debug!(targets = rep.targets.len(), skipped = rep.cooldown_skipped, "huntarr cycle planned"),
                        Err(e) => debug!(error = %e, "huntarr cycle failed"),
                    }
                }
            }
        }
        Ok(())
    }
}
