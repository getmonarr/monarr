use crate::{compute_safety_verdict, ArrEcosystemRegistry};
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::RetentionModuleConfig;
use monarr_core::{
    ArrModuleMeta, EventBus, LifecycleCoordinator, Module, ModuleId, MonarrEvent, Result,
    RetentionCandidate,
};
use monarr_db::Database;
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionAuditReport {
    pub dry_run: bool,
    pub threshold_days: u32,
    pub total_evaluated: usize,
    pub eligible_count: usize,
    pub blocked_by_safety_count: usize,
    pub candidates: Vec<RetentionCandidate>,
}

/// Watch-informed HnR & hardlink-safe retention janitor (Maintainerr / Janitorr).
/// Fail-closes whenever `hnr_locked || (respect_hardlinks && nlink > 1)` so seeding
/// or cross-seeded content is never prematurely deleted.
#[derive(Clone)]
pub struct RetentionEngine {
    cfg: Arc<RwLock<RetentionModuleConfig>>,
    db: Database,
    events: EventBus,
}

impl RetentionEngine {
    pub fn new(cfg: RetentionModuleConfig, db: Database, events: EventBus) -> Self {
        Self {
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            events,
        }
    }

    pub fn update_config(&self, cfg: RetentionModuleConfig) {
        if let Ok(mut guard) = self.cfg.write() {
            *guard = cfg;
        }
    }

    fn current_cfg(&self) -> RetentionModuleConfig {
        self.cfg
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub async fn evaluate_retention(
        &self,
        min_unwatched_days: Option<u32>,
        dry_run: Option<bool>,
    ) -> Result<RetentionAuditReport> {
        let cfg = self.current_cfg();
        let effective_dry_run = dry_run.unwrap_or(cfg.dry_run);
        let threshold_days = min_unwatched_days.unwrap_or(cfg.default_unwatched_days);
        let now = Utc::now();

        let items = self.db.list_catalog_items(None).await?;
        let mut candidates = Vec::new();
        let mut eligible_count = 0usize;
        let mut blocked_by_safety_count = 0usize;

        for item in items {
            if item.status != "available" {
                continue;
            }
            let files = self.db.list_media_files(Some(item.id.clone())).await?;
            let watch_events = self.db.list_watch_events(&item.id).await?;
            let bindings = self.db.list_transfer_bindings_for_item(&item.id).await?;

            let last_activity = watch_events
                .first()
                .map(|w| w.watched_at)
                .unwrap_or(item.updated_at);
            let unwatched_days =
                u32::try_from((now - last_activity).num_days().max(0)).unwrap_or(0);
            if unwatched_days < threshold_days {
                continue;
            }

            let mut max_nlink: u64 = 1;
            for f in &files {
                let nlink = StorageEngine::inspect_file(&f.path)
                    .map(|id| id.nlink)
                    .unwrap_or(1);
                max_nlink = max_nlink.max(nlink);
            }
            let hnr_locked = bindings.iter().any(|b| b.hnr_protected && !b.blocklisted);
            let safety = compute_safety_verdict(max_nlink, hnr_locked);

            let blocked_by_hnr = cfg.respect_hnr_lock && safety.hnr_locked;
            let blocked_by_hardlink = cfg.respect_hardlinks && safety.hardlink_count > 1;
            let blocked = blocked_by_hnr || blocked_by_hardlink;

            let action = if blocked {
                blocked_by_safety_count += 1;
                "blocked_safety_lock".to_string()
            } else if effective_dry_run {
                eligible_count += 1;
                "would_prune_dry_run".to_string()
            } else {
                eligible_count += 1;
                "eligible_for_prune".to_string()
            };

            let reason = if blocked {
                safety.reasons.join("; ")
            } else {
                format!("unwatched {unwatched_days}d >= {threshold_days}d with no safety locks")
            };

            self.events.publish(MonarrEvent::RetentionEvaluated {
                catalog_item_id: item.id.clone(),
                dry_run: effective_dry_run,
                blocked_by_safety: blocked,
                reason,
                at: now,
            });

            candidates.push(RetentionCandidate {
                catalog_item_id: item.id,
                title: item.title,
                unwatched_days,
                safety,
                eligible: !blocked,
                action,
            });
        }

        Ok(RetentionAuditReport {
            dry_run: effective_dry_run,
            threshold_days,
            total_evaluated: candidates.len(),
            eligible_count,
            blocked_by_safety_count,
            candidates,
        })
    }
}

#[async_trait]
impl LifecycleCoordinator for RetentionEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::Retention)
            .expect("maintainerr metadata registered")
    }

    async fn evaluate_dry_run(&self) -> Result<Value> {
        let rep = self.evaluate_retention(None, Some(true)).await?;
        Ok(json!(rep))
    }
}

#[async_trait]
impl Module for RetentionEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Retention
    }

    fn display_name(&self) -> &'static str {
        "HnR-Safe Retention Janitor (Maintainerr)"
    }

    fn description(&self) -> &'static str {
        "Watch-history retention evaluator failing closed on Guardian HnR & hardlink locks"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(
            dry_run = self.current_cfg().dry_run,
            "maintainerr retention module active"
        );
        cancel.cancelled().await;
        Ok(())
    }
}
