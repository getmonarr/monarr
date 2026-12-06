use crate::{compute_safety_verdict, ArrEcosystemRegistry};
use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use monarr_core::config::RetentionModuleConfig;
use monarr_core::{
    ArrModuleMeta, DeletePolicy, EventBus, LifecycleCoordinator, Module, ModuleId, MonarrError,
    MonarrEvent, Result, RetentionCandidate,
};
use monarr_db::rusqlite::params;
use monarr_db::{Database, MediaFileEntry, RetentionQueueRow, RetentionRuleRow};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

/// Optional Guardian HnR safety bridge injected by Stage 3 runtime without creating a Cargo cycle.
#[async_trait]
pub trait RetentionSafetyChecker: Send + Sync {
    async fn is_hnr_protected(&self, catalog_item_id: &str) -> Result<bool>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionAuditReport {
    pub dry_run: bool,
    pub threshold_days: u32,
    pub total_evaluated: usize,
    pub eligible_count: usize,
    pub blocked_by_safety_count: usize,
    pub candidates: Vec<RetentionCandidate>,
}

type RetentionCheckFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Watch-informed HnR & hardlink-safe retention janitor (Maintainerr / Janitorr).
/// Fail-closes whenever `hnr_locked || (respect_hardlinks && nlink > 1)` so seeding
/// or cross-seeded content is never prematurely deleted.
#[derive(Clone)]
pub struct RetentionEngine {
    cfg: Arc<RwLock<RetentionModuleConfig>>,
    db: Database,
    events: EventBus,
    safety_checker: Option<Arc<dyn RetentionSafetyChecker>>,
    stream_deferral_check: Arc<RwLock<Option<RetentionCheckFn>>>,
    mutation_lock_check: Arc<RwLock<Option<RetentionCheckFn>>>,
    tick_interval: Arc<RwLock<Duration>>,
}

impl RetentionEngine {
    pub fn new(cfg: RetentionModuleConfig, db: Database, events: EventBus) -> Self {
        Self {
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            events,
            safety_checker: None,
            stream_deferral_check: Arc::new(RwLock::new(None)),
            mutation_lock_check: Arc::new(RwLock::new(None)),
            tick_interval: Arc::new(RwLock::new(Duration::from_secs(3600))),
        }
    }

    pub fn with_safety_checker(mut self, checker: Arc<dyn RetentionSafetyChecker>) -> Self {
        self.safety_checker = Some(checker);
        self
    }

    pub fn with_stream_deferral_check(self, check: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.set_stream_deferral_check(check);
        self
    }

    pub fn set_stream_deferral_check(&self, check: Arc<dyn Fn() -> bool + Send + Sync>) {
        *self
            .stream_deferral_check
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(check);
    }

    pub fn with_mutation_lock_check(self, check: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.set_mutation_lock_check(check);
        self
    }

    pub fn set_mutation_lock_check(&self, check: Arc<dyn Fn() -> bool + Send + Sync>) {
        *self
            .mutation_lock_check
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(check);
    }

    pub fn with_tick_interval(self, interval: Duration) -> Self {
        *self
            .tick_interval
            .write()
            .unwrap_or_else(|e| e.into_inner()) = interval;
        self
    }

    fn is_stream_deferred(&self) -> bool {
        self.stream_deferral_check
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|f| f())
    }

    fn is_mutation_locked(&self) -> bool {
        self.mutation_lock_check
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|f| f())
    }

    fn current_tick_interval(&self) -> Duration {
        *self
            .tick_interval
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub async fn run_retention_tick(&self) {
        if let Err(err) = self.evaluate_retention(None, None).await {
            warn!(error = %err, "periodic retention tick failed");
            return;
        }
        if let Ok(rules) = self.list_rules().await {
            for rule in rules.into_iter().filter(|r| r.enabled) {
                if let Err(err) = self.queue_candidates(&rule.id).await {
                    warn!(
                        rule_id = %rule.id,
                        error = %err,
                        "periodic retention queue_candidates failed"
                    );
                }
            }
        }
        let cfg_snap = self.current_cfg();
        if cfg_snap.auto_execute_due && !cfg_snap.dry_run && !self.is_mutation_locked() {
            let deferred = cfg_snap.defer_during_active_streams && self.is_stream_deferred();
            if !deferred {
                if let Err(err) = self.execute_due_queue(Some(false)).await {
                    warn!(error = %err, "periodic retention execute_due_queue failed");
                }
            }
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
            .ok_or_else(|| {
                MonarrError::NotFound(format!("retention rule '{rule_id}' not found"))
            })?;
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
        let due_rows: Vec<RetentionQueueRow> = self
            .db
            .list_retention_queue(Some("queued"))
            .await?
            .into_iter()
            .filter(|e| e.eligible_at <= Utc::now())
            .collect();
        let now = Utc::now();
        if due_rows.is_empty() {
            return Ok(json!({
                "evaluated": 0,
                "pruned": 0,
                "would_prune": 0,
                "blocked": 0,
                "deferred_watched": 0,
                "entries": [],
            }));
        }

        let all_files = self.db.list_media_files(None).await?;
        let mut files_by_item: HashMap<String, Vec<MediaFileEntry>> = HashMap::new();
        for f in all_files {
            files_by_item
                .entry(f.catalog_item_id.clone())
                .or_default()
                .push(f);
        }
        let all_bindings = self.db.list_all_transfer_bindings().await?;
        let mut bindings_by_item: HashMap<String, Vec<monarr_core::TransferBinding>> =
            HashMap::new();
        for b in all_bindings {
            bindings_by_item
                .entry(b.catalog_item_id.clone())
                .or_default()
                .push(b);
        }
        // TOCTOU guard: re-read latest watch telemetry right before executing queue entries.
        let latest_watches = self.db.list_latest_watch_events_map().await?;

        // Batch stat inspection across all due items' files in a single blocking task (no per-item spawn_blocking loop).
        let stat_targets: Vec<(String, PathBuf)> = due_rows
            .iter()
            .flat_map(|entry| {
                files_by_item
                    .get(&entry.catalog_item_id)
                    .into_iter()
                    .flatten()
                    .map(|mf| (mf.id.clone(), mf.path.clone()))
            })
            .collect();
        let inspected_by_file_id: HashMap<String, (u64, u64, u64)> =
            tokio::task::spawn_blocking(move || {
                let mut map = HashMap::with_capacity(stat_targets.len());
                for (mf_id, p) in stat_targets {
                    if let Ok(id) = StorageEngine::inspect_file(&p) {
                        map.insert(mf_id, (id.nlink, id.dev, id.ino));
                    }
                }
                map
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("retention batch stat failed: {e}")))?;

        // Batch inode_index sibling counts for any inspected (dev, ino) pairs.
        let dev_inos: Vec<(u64, u64)> = inspected_by_file_id
            .values()
            .filter(|(_, _, ino)| *ino != 0)
            .map(|(_, dev, ino)| (*dev, *ino))
            .collect();
        let indexed_link_counts: HashMap<(u64, u64), usize> = if dev_inos.is_empty() {
            HashMap::new()
        } else {
            self.db
                .with_conn(move |conn| {
                    let mut counts: HashMap<(u64, u64), usize> = HashMap::new();
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT COUNT(*) FROM inode_index WHERE dev = ?1 AND ino = ?2",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for (dev, ino) in dev_inos {
                        if counts.contains_key(&(dev, ino)) {
                            continue;
                        }
                        let cnt: i64 = stmt
                            .query_row(params![dev as i64, ino as i64], |r| r.get(0))
                            .unwrap_or(0);
                        counts.insert((dev, ino), usize::try_from(cnt.max(0)).unwrap_or(0));
                    }
                    Ok(counts)
                })
                .await
                .unwrap_or_default()
        };

        let mut evaluated = 0usize;
        let mut pruned = 0usize;
        let mut would_prune = 0usize;
        let mut blocked = 0usize;
        let mut deferred_watched = 0usize;
        let mut entries = Vec::new();
        let mut updated_queue_rows = Vec::new();
        let mut live_prune_batch: Vec<(RetentionQueueRow, Vec<MediaFileEntry>)> = Vec::new();

        for mut entry in due_rows {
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
            let min_unwatched_days = rule
                .map(|r| r.min_unwatched_days)
                .unwrap_or(cfg.default_unwatched_days);

            // TOCTOU re-check against `watch_events`: cancel/defer if watched after queuing or recently.
            if let Some(last_watch) = latest_watches.get(&entry.catalog_item_id).copied() {
                let unwatched_days =
                    u32::try_from((now - last_watch).num_days().max(0)).unwrap_or(0);
                if last_watch >= entry.queued_at || unwatched_days < min_unwatched_days {
                    deferred_watched += 1;
                    entry.status = "cancelled".to_string();
                    entry.verdict_json = json!({
                        "safe_to_delete_file": false,
                        "reasons": [format!("watched at {} (TOCTOU re-check)", last_watch.to_rfc3339())],
                    });
                    entry.updated_at = now;
                    updated_queue_rows.push(entry.clone());
                    entries.push(json!({
                        "id": entry.id,
                        "catalog_item_id": entry.catalog_item_id,
                        "outcome": "deferred_watched",
                    }));
                    continue;
                }
            }

            let item_files = files_by_item
                .remove(&entry.catalog_item_id)
                .unwrap_or_default();
            let file_count = item_files.len();

            let mut max_nlink: u64 = 1;
            for mf in &item_files {
                if let Some(&(nlink, dev, ino)) = inspected_by_file_id.get(&mf.id) {
                    max_nlink = max_nlink.max(nlink);
                    if ino != 0 && indexed_link_counts.get(&(dev, ino)).copied().unwrap_or(0) > 1 {
                        max_nlink = max_nlink.max(2);
                    }
                }
            }

            let binding_hnr = bindings_by_item
                .get(&entry.catalog_item_id)
                .is_some_and(|bs| bs.iter().any(|b| b.hnr_protected && !b.blocklisted));
            let guardian_hnr = if let Some(ref checker) = self.safety_checker {
                checker
                    .is_hnr_protected(&entry.catalog_item_id)
                    .await
                    .unwrap_or(true)
            } else {
                false
            };
            let hnr_locked = binding_hnr || guardian_hnr;

            let safety = compute_safety_verdict(max_nlink, hnr_locked);
            let is_unsafe = (respect_hnr && safety.hnr_locked)
                || (respect_hardlinks && safety.hardlink_count > 1);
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

            live_prune_batch.push((entry, item_files));
        }

        // Batch .RecycleBin atomic staging for all live-prune entries in one blocking pass,
        // falling back to StorageEngine::delete_with_policy(SafeHardlink) when cross-device or unconfigured.
        let recycle_dir = cfg.recycle_dir.clone();
        let stage_inputs: Vec<(String, String, PathBuf)> = live_prune_batch
            .iter()
            .flat_map(|(entry, mfs)| {
                mfs.iter().map(|mf| {
                    (
                        entry.catalog_item_id.clone(),
                        mf.id.clone(),
                        mf.path.clone(),
                    )
                })
            })
            .collect();
        let staged_results: HashMap<String, bool> = if recycle_dir.is_some()
            && !stage_inputs.is_empty()
        {
            let recycle_root = recycle_dir.expect("checked Some");
            tokio::task::spawn_blocking(move || {
                let mut res = HashMap::with_capacity(stage_inputs.len());
                for (cid, mf_id, src) in stage_inputs {
                    if !src.exists() {
                        res.insert(mf_id, true);
                        continue;
                    }
                    let Ok(id_now) = StorageEngine::inspect_file(&src) else {
                        res.insert(mf_id, false);
                        continue;
                    };
                    if id_now.nlink > 1 {
                        res.insert(mf_id, false);
                        continue;
                    }
                    let fname = src
                        .file_name()
                        .map(|s| s.to_os_string())
                        .unwrap_or_else(|| std::ffi::OsString::from("retained.bin"));
                    let dest_dir = recycle_root.join(&cid);
                    let dest = dest_dir.join(fname);
                    let ok = std::fs::create_dir_all(&dest_dir).is_ok()
                        && std::fs::rename(&src, &dest).is_ok();
                    res.insert(mf_id, ok);
                }
                res
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("retention recycle staging failed: {e}")))?
        } else {
            HashMap::new()
        };

        let storage = StorageEngine::new(self.db.clone());
        let mut pruned_catalog_item_ids: Vec<String> = Vec::new();
        for (mut entry, mfs) in live_prune_batch {
            let mut removed = 0usize;
            let mut any_protected_abort = false;
            for mf in mfs {
                let already_staged = staged_results.get(&mf.id).copied().unwrap_or(false);
                if already_staged {
                    let _ = self.db.remove_inode(&mf.path).await;
                    let _ = self.db.delete_media_file(&mf.id).await;
                    removed += 1;
                    continue;
                }
                match storage
                    .delete_with_policy(&mf.path, DeletePolicy::SafeHardlink, false)
                    .await
                {
                    Ok(out) if out.deleted || !Path::new(&mf.path).exists() => {
                        let _ = self.db.remove_inode(&mf.path).await;
                        let _ = self.db.delete_media_file(&mf.id).await;
                        removed += 1;
                    }
                    Ok(out) => {
                        warn!(path = %mf.path.display(), reason = %out.reason, "retention safe delete refused");
                        any_protected_abort = true;
                    }
                    Err(e) => {
                        warn!(path = %mf.path.display(), error = %e, "retention safe delete failed");
                        any_protected_abort = true;
                    }
                }
            }

            if any_protected_abort && removed == 0 {
                blocked += 1;
                entry.status = "blocked".to_string();
                updated_queue_rows.push(entry.clone());
                entries.push(json!({
                    "id": entry.id,
                    "catalog_item_id": entry.catalog_item_id,
                    "outcome": "blocked",
                    "reasons": ["safe_hardlink delete_with_policy refused"],
                }));
            } else {
                pruned += 1;
                entry.status = "pruned".to_string();
                pruned_catalog_item_ids.push(entry.catalog_item_id.clone());
                updated_queue_rows.push(entry.clone());
                entries.push(json!({
                    "id": entry.id,
                    "catalog_item_id": entry.catalog_item_id,
                    "outcome": "pruned",
                    "files_removed": removed,
                }));
            }
        }

        self.db
            .upsert_retention_queue_batch(&updated_queue_rows)
            .await?;

        for cid in pruned_catalog_item_ids {
            let remaining = self
                .db
                .list_media_files(Some(cid.clone()))
                .await
                .unwrap_or_default();
            if remaining.is_empty() {
                let _ = self.db.delete_catalog_item(&cid).await;
            }
        }

        Ok(json!({
            "evaluated": evaluated,
            "pruned": pruned,
            "would_prune": would_prune,
            "blocked": blocked,
            "deferred_watched": deferred_watched,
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
        loop {
            let interval = self.current_tick_interval();
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(interval) => {
                    self.run_retention_tick().await;
                }
            }
        }
        Ok(())
    }
}
