use crate::{compute_safety_verdict, ArrEcosystemRegistry};
use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use monarr_core::config::RetentionModuleConfig;
use monarr_core::{
    ArrModuleMeta, EventBus, LifecycleCoordinator, Module, ModuleId, MonarrError, MonarrEvent,
    Result, RetentionCandidate,
};
use monarr_db::{Database, RetentionQueueRow, RetentionRuleRow};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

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
        let available_items: Vec<_> = items
            .into_iter()
            .filter(|i| i.status == "available")
            .collect();
        if available_items.is_empty() {
            return Ok(RetentionAuditReport {
                dry_run: effective_dry_run,
                threshold_days,
                total_evaluated: 0,
                eligible_count: 0,
                blocked_by_safety_count: 0,
                candidates: Vec::new(),
            });
        }

        let all_files = self.db.list_media_files(None).await?;
        let mut files_by_item: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for f in all_files {
            files_by_item
                .entry(f.catalog_item_id)
                .or_default()
                .push(f.path);
        }
        let latest_watches = self.db.list_latest_watch_events_map().await?;
        let all_bindings = self.db.list_all_transfer_bindings().await?;
        let mut bindings_by_item: HashMap<String, Vec<monarr_core::TransferBinding>> =
            HashMap::new();
        for b in all_bindings {
            bindings_by_item
                .entry(b.catalog_item_id.clone())
                .or_default()
                .push(b);
        }

        let mut candidates = Vec::new();
        let mut eligible_count = 0usize;
        let mut blocked_by_safety_count = 0usize;

        for item in available_items {
            let last_activity = latest_watches
                .get(&item.id)
                .copied()
                .unwrap_or(item.updated_at);
            let unwatched_days =
                u32::try_from((now - last_activity).num_days().max(0)).unwrap_or(0);
            if unwatched_days < threshold_days {
                continue;
            }

            let paths = files_by_item.remove(&item.id).unwrap_or_default();
            let max_nlink = tokio::task::spawn_blocking(move || {
                let mut max_n: u64 = 1;
                for p in paths {
                    let nlink = StorageEngine::inspect_file(&p)
                        .map(|id| id.nlink)
                        .unwrap_or(1);
                    max_n = max_n.max(nlink);
                }
                max_n
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("retention stat failed: {e}")))?;
            let hnr_locked = bindings_by_item
                .get(&item.id)
                .is_some_and(|bs| bs.iter().any(|b| b.hnr_protected && !b.blocklisted));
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

    pub async fn list_rules(&self) -> Result<Vec<RetentionRuleRow>> {
        self.db.list_retention_rules().await
    }

    pub async fn upsert_rule(&self, mut rule: RetentionRuleRow) -> Result<RetentionRuleRow> {
        if rule.id.trim().is_empty() {
            rule.id = Uuid::new_v4().to_string();
        }
        rule.updated_at = Utc::now();
        self.db.upsert_retention_rule(&rule).await?;
        Ok(rule)
    }

    pub async fn delete_rule(&self, id: &str) -> Result<bool> {
        self.db.delete_retention_rule(id).await
    }

    pub async fn list_queue(&self, status: Option<&str>) -> Result<Vec<RetentionQueueRow>> {
        self.db.list_retention_queue(status).await
    }

    pub async fn queue_candidates(&self, rule_id: &str) -> Result<Vec<RetentionQueueRow>> {
        let rule = self
            .db
            .list_retention_rules()
            .await?
            .into_iter()
            .find(|r| r.id == rule_id)
            .ok_or_else(|| MonarrError::NotFound(format!("retention rule '{rule_id}' not found")))?;
        if !rule.enabled {
            return Ok(Vec::new());
        }
        let report = self
            .evaluate_retention(Some(rule.min_unwatched_days), Some(true))
            .await?;
        let catalog = self.db.list_catalog_items(Some(rule.media_kind)).await?;
        let kind_ids: std::collections::HashSet<String> =
            catalog.into_iter().map(|c| c.id).collect();
        let existing = self.db.list_retention_queue(None).await?;
        let now = Utc::now();
        let eligible_at = now + ChronoDuration::days(i64::from(rule.grace_days));
        let mut queued = Vec::new();
        for cand in report.candidates {
            if !cand.eligible || !kind_ids.contains(&cand.catalog_item_id) {
                continue;
            }
            if existing
                .iter()
                .any(|q| q.catalog_item_id == cand.catalog_item_id && q.status == "queued")
            {
                continue;
            }
            let row = RetentionQueueRow {
                id: format!("rq:{}:{}", rule.id, cand.catalog_item_id),
                rule_id: rule.id.clone(),
                catalog_item_id: cand.catalog_item_id.clone(),
                title: cand.title.clone(),
                status: "queued".to_string(),
                queued_at: now,
                eligible_at,
                verdict_json: json!(&cand.safety),
                updated_at: now,
            };
            queued.push(row);
        }
        self.db.upsert_retention_queue_batch(&queued).await?;
        Ok(queued)
    }

    pub async fn execute_due_queue(&self, dry_run: Option<bool>) -> Result<Value> {
        let cfg = self.current_cfg();
        let rules = self.db.list_retention_rules().await?;
        let due_rows = self.db.list_retention_queue(Some("queued")).await?;
        let now = Utc::now();
        let mut evaluated = 0usize;
        let mut pruned = 0usize;
        let mut would_prune = 0usize;
        let mut blocked = 0usize;
        let mut entries = Vec::new();
        let mut updated_queue_rows = Vec::new();

        let has_due = due_rows.iter().any(|e| e.eligible_at <= now);
        let (mut files_by_item, bindings_by_item) = if has_due {
            let all_files = self.db.list_media_files(None).await?;
            let mut f_map: HashMap<String, Vec<PathBuf>> = HashMap::new();
            for f in all_files {
                f_map.entry(f.catalog_item_id).or_default().push(f.path);
            }
            let all_bindings = self.db.list_all_transfer_bindings().await?;
            let mut b_map: HashMap<String, Vec<monarr_core::TransferBinding>> = HashMap::new();
            for b in all_bindings {
                b_map.entry(b.catalog_item_id.clone()).or_default().push(b);
            }
            (f_map, b_map)
        } else {
            (HashMap::new(), HashMap::new())
        };

        for mut entry in due_rows {
            if entry.eligible_at > now {
                continue;
            }
            evaluated += 1;
            let rule = rules.iter().find(|r| r.id == entry.rule_id);
            let effective_dry_run = dry_run
                .unwrap_or_else(|| rule.map(|r| r.dry_run).unwrap_or(cfg.dry_run) || cfg.dry_run);
            let respect_hnr = rule
                .map(|r| r.respect_hnr_lock)
                .unwrap_or(cfg.respect_hnr_lock);
            let respect_hardlinks = rule
                .map(|r| r.respect_hardlinks)
                .unwrap_or(cfg.respect_hardlinks);

            let paths = files_by_item
                .remove(&entry.catalog_item_id)
                .unwrap_or_default();
            let file_count = paths.len();
            let stat_paths = paths.clone();
            let max_nlink = tokio::task::spawn_blocking(move || {
                let mut max_n: u64 = 1;
                for p in stat_paths {
                    let nlink = StorageEngine::inspect_file(&p)
                        .map(|id| id.nlink)
                        .unwrap_or(1);
                    max_n = max_n.max(nlink);
                }
                max_n
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("retention queue stat failed: {e}")))?;

            let hnr_locked = bindings_by_item
                .get(&entry.catalog_item_id)
                .is_some_and(|bs| bs.iter().any(|b| b.hnr_protected && !b.blocklisted));
            let safety = compute_safety_verdict(max_nlink, hnr_locked);
            let is_unsafe =
                (respect_hnr && safety.hnr_locked) || (respect_hardlinks && safety.hardlink_count > 1);
            entry.verdict_json = json!(&safety);
            entry.updated_at = now;

            if is_unsafe {
                blocked += 1;
                entry.status = "blocked".to_string();
                updated_queue_rows.push(entry.clone());
                entries.push(json!({
                    "id": entry.id,
                    "catalog_item_id": entry.catalog_item_id,
                    "outcome": "blocked",
                    "reasons": safety.reasons,
                }));
                continue;
            }

            if effective_dry_run {
                would_prune += 1;
                entries.push(json!({
                    "id": entry.id,
                    "catalog_item_id": entry.catalog_item_id,
                    "outcome": "would_prune",
                    "files": file_count,
                }));
                continue;
            }

            let deleted_files = tokio::task::spawn_blocking(move || {
                let mut removed = 0usize;
                for p in paths {
                    if p.exists() && std::fs::remove_file(&p).is_ok() {
                        removed += 1;
                    }
                }
                removed
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("retention prune IO failed: {e}")))?;

            pruned += 1;
            entry.status = "pruned".to_string();
            updated_queue_rows.push(entry.clone());
            entries.push(json!({
                "id": entry.id,
                "catalog_item_id": entry.catalog_item_id,
                "outcome": "pruned",
                "files_removed": deleted_files,
            }));
        }

        self.db
            .upsert_retention_queue_batch(&updated_queue_rows)
            .await?;

        Ok(json!({
            "evaluated": evaluated,
            "pruned": pruned,
            "would_prune": would_prune,
            "blocked": blocked,
            "entries": entries,
        }))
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
