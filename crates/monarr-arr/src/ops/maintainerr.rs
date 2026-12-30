use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use monarr_core::config::RetentionModuleConfig;
use monarr_core::{
    ActiveReaderEvidence, ArrModuleMeta, BatchReviewReceipt, CatalogItem, DeletePolicy, EventBus,
    LifecycleCoordinator, Module, ModuleId, MonarrError, MonarrEvent, ObservedFileIdentity,
    ObservedMountInfo, Result, RetentionCandidate, SafetyDecision, SafetyEvidenceFacts,
    TrackerRuleEvidence, WriterLeaseEvidence,
};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::{Database, MediaFileEntry, RetentionQueueRow, RetentionRuleRow};
use monarr_storage::{FileIdentity, RecycleLocation, StorageEngine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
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

    /// Returns `false` when Guardian is disabled, offline, or unable to certify safety.
    async fn guardian_available(&self) -> bool {
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionAuditReport {
    pub dry_run: bool,
    pub threshold_days: u32,
    pub total_evaluated: usize,
    pub eligible_count: usize,
    pub blocked_by_safety_count: usize,
    pub candidates: Vec<RetentionCandidate>,
    #[serde(default)]
    pub review_digest: String,
    #[serde(default)]
    pub policy_digest: String,
    #[serde(default)]
    pub decisions: Vec<SafetyDecision>,
}

type RetentionCheckFn = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone, Serialize, Deserialize)]
struct RecycleFile {
    media: MediaFileEntry,
    identity: FileIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<(u64, u64)>,
    destination: PathBuf,
}

#[derive(Clone, Serialize, Deserialize)]
struct RecycleProposal {
    operation: Uuid,
    rule: RetentionRuleRow,
    root: PathBuf,
    item_updated_at: chrono::DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prior: Option<PriorCatalog>,
    files: Vec<RecycleFile>,
}

impl RecycleProposal {
    // Existing receipts may predate enrollment. Recheck before the first live
    // stage or restore, including recovery of an interrupted operation.
    fn check_movie_scope(&self) -> Result<()> {
        if let Some(o) = monarr_core::movie_owner::current()? {
            if self.files.iter().any(|f| {
                f.media.catalog_item_id == o.item_id
                    || o.overlaps(&f.media.path)
                    || o.overlaps(&f.destination)
            }) {
                return Err(hold("reserved movie files cannot be recycled or restored"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct PriorCatalog {
    status: String,
    monitored: bool,
    fingerprint: String,
    coverage: String,
}

impl PriorCatalog {
    // These fields must remain unchanged throughout staging and restoration.
    fn fingerprint(item: &CatalogItem) -> String {
        let fields = json!([
            item.id,
            item.kind,
            item.title,
            item.year,
            item.external_id,
            item.quality_profile,
            item.root_path,
            item.metadata_json,
            item.created_at
        ]);
        hex::encode(Sha256::digest(fields.to_string().as_bytes()))
    }

    // Node and mapping writes need not change the parent item's timestamp.
    // Exclude the paths and active flags changed by retention itself.
    fn coverage(conn: &monarr_db::rusqlite::Connection, item: &str) -> Result<String> {
        let mut digest = Sha256::new();
        for sql in [
            "SELECT json_array('node',id,parent_node_id,node_kind,index_number,secondary_index,
                monitored,status,cutoff_met,created_at) FROM catalog_nodes
             WHERE catalog_item_id=?1 ORDER BY id",
            "SELECT json_array('file',f.id,d.node_ids_json,hex(r.sha256)) FROM media_files f
             LEFT JOIN media_file_details d ON d.media_file_id=f.id
             LEFT JOIN media_file_revisions r ON r.media_file_id=f.id
             WHERE f.catalog_item_id=?1 ORDER BY f.id",
        ] {
            let mut stmt = conn.prepare_cached(sql).map_err(db_error)?;
            let rows = stmt
                .query_map([item], |r| r.get::<_, String>(0))
                .map_err(db_error)?;
            for row in rows {
                digest.update(row.map_err(db_error)?.as_bytes());
            }
        }
        Ok(hex::encode(digest.finalize()))
    }
}

impl RecycleProposal {
    async fn lock(&self) -> Result<Arc<std::fs::File>> {
        let first = self
            .files
            .first()
            .ok_or_else(|| hold("empty proposal"))?
            .clone();
        tokio::task::spawn_blocking(move || {
            StorageEngine::lock_recycle_pair(
                &disk_path(&first.media.path),
                &disk_path(&first.destination),
                &first.identity,
            )
            .map(Arc::new)
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?
    }
}

#[derive(Clone)]
struct RestoreReceipt {
    value: Value,
    updated: String,
}

#[derive(Default)]
struct RetentionSafetyState {
    kept_items: HashSet<String>,
    watch_progress_latest: HashMap<String, chrono::DateTime<Utc>>,
    active_request_items: HashSet<String>,
    unresolved_reader_items: HashSet<String>,
}

const ACTIVE_MEDIA_REQUEST_MATCH_SQL: &str = "
    (
        lower(trim(r.status)) IN ('pending', 'approved', 'processing', 'partially_available')
        OR (
            lower(trim(r.status)) NOT IN ('declined', 'failed', 'available')
            AND (
                lower(trim(COALESCE(r.media_status, ''))) IN ('pending', 'processing', 'partially_available')
                OR EXISTS (
                    SELECT 1 FROM request_reservations rr
                    WHERE rr.request_id = r.id AND rr.provision = 'pending'
                )
            )
        )
    )
    AND (
        r.catalog_item_id = c.id
        OR (
            r.catalog_item_id IS NULL
            AND r.kind = c.kind
            AND (
                (
                    r.tmdb_id IS NOT NULL
                    AND (
                        lower(trim(COALESCE(c.external_id, ''))) IN (
                            CAST(r.tmdb_id AS TEXT),
                            'tmdb:' || CAST(r.tmdb_id AS TEXT)
                        )
                        OR (
                            json_valid(c.metadata_json)
                            AND json_extract(c.metadata_json, '$.tmdb_id') = r.tmdb_id
                        )
                        OR EXISTS (
                            SELECT 1 FROM external_ids ei
                            WHERE ei.catalog_item_id = c.id
                              AND lower(ei.scheme) = 'tmdb'
                              AND ei.value = CAST(r.tmdb_id AS TEXT)
                        )
                    )
                )
                OR (
                    r.tvdb_id IS NOT NULL
                    AND (
                        lower(trim(COALESCE(c.external_id, ''))) IN (
                            CAST(r.tvdb_id AS TEXT),
                            'tvdb:' || CAST(r.tvdb_id AS TEXT)
                        )
                        OR (
                            json_valid(c.metadata_json)
                            AND json_extract(c.metadata_json, '$.tvdb_id') = r.tvdb_id
                        )
                        OR EXISTS (
                            SELECT 1 FROM external_ids ei
                            WHERE ei.catalog_item_id = c.id
                              AND lower(ei.scheme) = 'tvdb'
                              AND ei.value = CAST(r.tvdb_id AS TEXT)
                        )
                    )
                )
                OR (
                    r.external_id IS NOT NULL
                    AND trim(r.external_id) <> ''
                    AND (
                        (
                            c.external_id IS NOT NULL
                            AND trim(c.external_id) <> ''
                            AND (
                                lower(trim(r.external_id)) = lower(trim(c.external_id))
                                OR (r.kind = 'movie' AND lower(trim(r.external_id)) = 'tmdb:' || lower(trim(c.external_id)))
                                OR (r.kind = 'movie' AND lower(trim(c.external_id)) = 'tmdb:' || lower(trim(r.external_id)))
                                OR (r.kind = 'tv' AND lower(trim(r.external_id)) = 'tvdb:' || lower(trim(c.external_id)))
                                OR (r.kind = 'tv' AND lower(trim(c.external_id)) = 'tvdb:' || lower(trim(r.external_id)))
                            )
                        )
                        OR (
                            json_valid(c.metadata_json)
                            AND (
                                (json_extract(c.metadata_json, '$.tmdb_id') IS NOT NULL
                                    AND lower(trim(r.external_id)) IN (
                                        CAST(json_extract(c.metadata_json, '$.tmdb_id') AS TEXT),
                                        'tmdb:' || CAST(json_extract(c.metadata_json, '$.tmdb_id') AS TEXT)
                                    )
                                    AND r.kind = 'movie')
                                OR (json_extract(c.metadata_json, '$.tvdb_id') IS NOT NULL
                                    AND lower(trim(r.external_id)) IN (
                                        CAST(json_extract(c.metadata_json, '$.tvdb_id') AS TEXT),
                                        'tvdb:' || CAST(json_extract(c.metadata_json, '$.tvdb_id') AS TEXT)
                                    )
                                    AND r.kind = 'tv')
                            )
                        )
                        OR EXISTS (
                            SELECT 1 FROM external_ids ei
                            WHERE ei.catalog_item_id = c.id
                              AND (
                                  lower(ei.scheme || ':' || ei.value) = lower(trim(r.external_id))
                                  OR (
                                      lower(ei.value) = lower(trim(r.external_id))
                                      AND (
                                          (r.kind = 'movie' AND lower(ei.scheme) = 'tmdb')
                                          OR (r.kind = 'tv' AND lower(ei.scheme) = 'tvdb')
                                      )
                                  )
                              )
                        )
                    )
                )
            )
        )
    )";

const UNRESOLVED_READER_DELIVERY_SQL: &str = "
    mf.superseded IN (0, 1)
    AND rd.state <> 'confirmed'";

fn hold(reason: &str) -> MonarrError {
    MonarrError::Storage(format!("retention hold: {reason}"))
}

fn db_error(error: monarr_db::rusqlite::Error) -> MonarrError {
    MonarrError::Database(error.to_string())
}

fn update_queue_exemption(
    conn: &monarr_db::rusqlite::Connection,
    id: &str,
    exempt: bool,
) -> Result<Value> {
    let tx = monarr_db::rusqlite::Transaction::new_unchecked(
        conn,
        monarr_db::rusqlite::TransactionBehavior::Immediate,
    )
    .map_err(db_error)?;
    let raw: String = tx
        .query_row(
            "SELECT metadata_json FROM catalog_items
                 WHERE id=?1 AND status='available' AND NOT monarr_restricted_kind(kind)",
            [id],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?
        .ok_or_else(|| MonarrError::NotFound("Available title not found".into()))?;
    let mut metadata: Value =
        serde_json::from_str(&raw).map_err(|_| hold("unreadable catalog metadata"))?;
    let fields = metadata
        .as_object_mut()
        .ok_or_else(|| hold("unreadable catalog metadata"))?;
    let busy: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM retention_queue
                        WHERE catalog_item_id=?1 AND status IN ('staging','restoring'))",
            [id],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if busy {
        return Err(hold(
            "finish the pending file move before changing this protection",
        ));
    }

    // Only remove protection that this command established. In particular,
    // a restored item or an independent opt-out must remain protected.
    let held = fields.get("retention_opt_out").is_some_and(|v| v != false);
    let manual = fields.get("retention_manual_keep").and_then(Value::as_bool) == Some(true);
    if held && !manual {
        return Err(hold("this title is already protected separately"));
    }
    let (from, to) = if exempt {
        ("queued", "exempt")
    } else {
        ("exempt", "cancelled")
    };
    let now = Utc::now().to_rfc3339();
    let changed = tx
        .execute(
            "UPDATE retention_queue SET status=?1, eligible=0, updated_at=?2
                 WHERE catalog_item_id=?3 AND status=?4",
            params![to, now, id, from],
        )
        .map_err(db_error)?;
    if changed == 0 {
        return Err(hold(
            "the retention queue changed. Refresh it before trying again",
        ));
    }
    if exempt {
        fields.insert("retention_opt_out".into(), json!(true));
        fields.insert("retention_manual_keep".into(), json!(true));
    } else if manual {
        fields.remove("retention_manual_keep");
        fields.remove("retention_opt_out");
    }
    tx.execute(
        "UPDATE catalog_items SET metadata_json=?1, updated_at=?2 WHERE id=?3",
        params![metadata.to_string(), now, id],
    )
    .map_err(db_error)?;
    tx.commit().map_err(db_error)?;
    Ok(json!({"catalog_item_id":id,"exempt":exempt,"updated":changed}))
}

fn opted_out(item: &CatalogItem) -> bool {
    !item.monitored
        || item
            .metadata_json
            .get("retention_opt_out")
            .is_some_and(|v| v != false)
}

fn disk_path(path: &Path) -> PathBuf {
    // macOS exposes these system temp roots as aliases to /private.
    // All application-controlled components still undergo a no-follow walk.
    #[cfg(target_vendor = "apple")]
    for alias in ["/tmp", "/var"] {
        if path.starts_with(alias) {
            return Path::new("/private").join(path.strip_prefix("/").unwrap_or(path));
        }
    }
    path.to_owned()
}

fn destination(cfg: &RetentionModuleConfig, operation: Uuid, id: &str) -> Result<PathBuf> {
    let root = cfg
        .recycle_dir
        .as_ref()
        .filter(|p| p.is_absolute())
        .ok_or_else(|| hold("configure an absolute recycle directory"))?;
    Ok(root
        .join(operation.to_string())
        .join(hex::encode(Sha256::digest(id.as_bytes()))))
}

impl RecycleFile {
    fn check(&self, stage: bool) -> Result<RecycleLocation> {
        StorageEngine::recycle_file_under_parent(
            &disk_path(&self.media.path),
            &disk_path(&self.destination),
            &self.identity,
            self.parent,
            stage,
        )
    }

    // A later member's digest can take time. Check the earlier names and
    // ctimes again before committing a whole item, including on recovery.
    fn observation(&self) -> Result<(RecycleLocation, i64, i64)> {
        let location = self.check(false)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let path = match location {
                RecycleLocation::Original => &self.media.path,
                RecycleLocation::Staged => &self.destination,
            };
            let meta = std::fs::symlink_metadata(path)?;
            if !meta.is_file() || (meta.dev(), meta.ino()) != (self.identity.dev, self.identity.ino)
            {
                return Err(hold("file changed after checking both names"));
            }
            Ok((location, meta.ctime(), meta.ctime_nsec()))
        }
        #[cfg(not(unix))]
        Ok((location, 0, 0))
    }

    async fn confirm_set(observed: Vec<(Self, (RecycleLocation, i64, i64))>) -> Result<()> {
        tokio::task::spawn_blocking(move || {
            for (file, stamp) in observed {
                if file.observation()? != stamp {
                    return Err(hold("file changed while verifying the operation"));
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Snapshot {
    Check,
    BeforeMove(usize),
    RecordIntent,
    Finalize,
}

enum Decision {
    Preview(usize),
    Staged(usize),
    Watched,
}

/// The queue stores proposals. Only a freshly validated, durable staging
/// intent can authorize a recoverable move. No retention path unlinks files.
#[derive(Clone)]
pub struct RetentionEngine {
    cfg: Arc<RwLock<RetentionModuleConfig>>,
    db: Database,
    events: EventBus,
    safety_checker: Option<Arc<dyn RetentionSafetyChecker>>,
    stream_deferral_check: Arc<RwLock<Option<RetentionCheckFn>>>,
    mutation_lock_check: Arc<RwLock<Option<RetentionCheckFn>>>,
    staging_preview_check: Arc<RwLock<Option<RetentionCheckFn>>>,
    guardian_available_check: Arc<RwLock<Option<RetentionCheckFn>>>,
    tick_interval: Arc<RwLock<Duration>>,
    writer: Arc<tokio::sync::Mutex<()>>,
    review_store: monarr_core::ReviewReceiptStore,
    scheduled_write_gate: Arc<RwLock<Option<Arc<dyn monarr_core::ScheduledWriteGate>>>>,
}

/// Optional async pre-stage authority gate (e.g., W04 production writer fence recheck).
pub type RetentionPreStageGate<'a> = &'a (dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>>
         + Send
         + Sync);

impl RetentionEngine {
    pub fn new(cfg: RetentionModuleConfig, db: Database, events: EventBus) -> Self {
        Self {
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            events,
            safety_checker: None,
            writer: Arc::new(tokio::sync::Mutex::new(())),
            stream_deferral_check: Arc::new(RwLock::new(None)),
            mutation_lock_check: Arc::new(RwLock::new(None)),
            staging_preview_check: Arc::new(RwLock::new(None)),
            guardian_available_check: Arc::new(RwLock::new(None)),
            tick_interval: Arc::new(RwLock::new(Duration::from_secs(3600))),
            review_store: monarr_core::ReviewReceiptStore::default(),
            scheduled_write_gate: Arc::new(RwLock::new(None)),
        }
    }

    pub fn with_scheduled_write_gate(
        self,
        gate: Option<Arc<dyn monarr_core::ScheduledWriteGate>>,
    ) -> Self {
        self.set_scheduled_write_gate(gate);
        self
    }

    pub fn set_scheduled_write_gate(&self, gate: Option<Arc<dyn monarr_core::ScheduledWriteGate>>) {
        *self
            .scheduled_write_gate
            .write()
            .unwrap_or_else(|e| e.into_inner()) = gate;
    }

    fn scheduled_write_gate(&self) -> Option<Arc<dyn monarr_core::ScheduledWriteGate>> {
        self.scheduled_write_gate
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    async fn enforce_write_gates(
        &self,
        action: &str,
        kind: monarr_core::MediaKind,
        pre_stage_gate: Option<RetentionPreStageGate<'_>>,
    ) -> Result<monarr_core::ScheduledWritePermit> {
        let permit = monarr_core::ScheduledWritePermit::acquire(
            self.scheduled_write_gate().as_deref(),
            action,
            Some(kind),
        )
        .await?;
        if let Some(gate) = pre_stage_gate {
            gate().await?;
        }
        Ok(permit)
    }

    pub fn with_safety_checker(mut self, checker: Arc<dyn RetentionSafetyChecker>) -> Self {
        self.safety_checker = Some(checker);
        self
    }

    /// Attaches a predicate reporting whether Guardian is enabled and online (`true` = online).
    pub fn with_guardian_available_check(self, check: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        *self
            .guardian_available_check
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(check);
        self
    }

    async fn is_guardian_online(&self, has_bindings: bool) -> bool {
        if self
            .guardian_available_check
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|chk| !chk())
        {
            return false;
        }
        match &self.safety_checker {
            Some(checker) => checker.guardian_available().await,
            None => !has_bindings,
        }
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

    /// Attaches a dynamic predicate that forces destructive staging into preview mode.
    pub fn with_staging_preview_check(self, check: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.set_staging_preview_check(check);
        self
    }

    /// Updates the dynamic predicate that forces destructive staging into preview mode.
    pub fn set_staging_preview_check(&self, check: Arc<dyn Fn() -> bool + Send + Sync>) {
        *self
            .staging_preview_check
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

    fn is_staging_preview_forced(&self) -> bool {
        self.staging_preview_check
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|f| f())
    }

    fn current_tick_interval(&self) -> Duration {
        *self.tick_interval.read().unwrap_or_else(|e| e.into_inner())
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
                if let Err(err) = self
                    .process_due_with_auth(
                        monarr_core::RemovalApplyAuth::AutomatedPolicy {
                            scheduler_owner: "retention_scheduler".into(),
                            policy_digest: None,
                        },
                        true,
                        None,
                    )
                    .await
                {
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
        let effective_dry_run = cfg.dry_run || dry_run.unwrap_or(true);
        let threshold_days = min_unwatched_days.unwrap_or(cfg.default_unwatched_days);
        let now = Utc::now();
        let policy_rev = format!(
            "retention:dry={};days={};defer={}",
            cfg.dry_run, threshold_days, cfg.defer_during_active_streams
        );
        let policy_digest = monarr_core::compute_policy_digest(&policy_rev, None);

        let items = self.db.list_catalog_items(None).await?;
        let available_items: Vec<_> = items
            .into_iter()
            .filter(|i| i.status == "available" && !i.kind.is_restricted())
            .collect();
        if available_items.is_empty() {
            let empty_receipt = BatchReviewReceipt::from_decisions(&policy_digest, &[], now, 300);
            return Ok(RetentionAuditReport {
                dry_run: effective_dry_run,
                threshold_days,
                total_evaluated: 0,
                eligible_count: 0,
                blocked_by_safety_count: 0,
                candidates: Vec::new(),
                review_digest: empty_receipt.review_digest,
                policy_digest: empty_receipt.policy_digest,
                decisions: Vec::new(),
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
        let mut latest_watches = self.db.list_latest_watch_events_map().await?;
        let safety_state = self.load_retention_safety_state().await?;
        for (item_id, dt) in safety_state.watch_progress_latest {
            latest_watches
                .entry(item_id)
                .and_modify(|prev| {
                    if dt > *prev {
                        *prev = dt;
                    }
                })
                .or_insert(dt);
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

        let mut candidates = Vec::new();
        let mut decisions = Vec::new();
        let mut eligible_count = 0usize;
        let mut blocked_by_safety_count = 0usize;

        // Hoist guardian availability check once per evaluation pass instead of once per item.
        let guardian_check_ok = !self
            .guardian_available_check
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|chk| !chk());
        let guardian_checker_online = match &self.safety_checker {
            Some(checker) if guardian_check_ok => Some(checker.guardian_available().await),
            Some(_) => Some(false),
            None => None,
        };

        // Pre-filter items needing disk inspection and stat them in one batched spawn_blocking task.
        let mut pending_items = Vec::new();
        let mut stat_inputs = Vec::new();
        for item in available_items {
            // AS-57: Use max(latest_watch, item.updated_at) so freshly upgraded/re-imported
            // items are not immediately pruned based on an ancient pre-upgrade watch event.
            let last_activity = latest_watches
                .get(&item.id)
                .copied()
                .map(|w| w.max(item.updated_at))
                .unwrap_or(item.updated_at);
            let unwatched_days =
                u32::try_from((now - last_activity).num_days().max(0)).unwrap_or(0);
            if unwatched_days < threshold_days {
                continue;
            }
            let paths = files_by_item.remove(&item.id).unwrap_or_default();
            if paths.is_empty() {
                continue;
            }
            stat_inputs.push((item.root_path.clone(), paths));
            pending_items.push((item, unwatched_days));
        }

        let recycle_check = cfg.recycle_dir.clone();
        let (staging_dev, stat_results) = tokio::task::spawn_blocking(move || {
            let staging_dev = recycle_check
                .as_ref()
                .filter(|p| p.exists())
                .and_then(|p| std::fs::symlink_metadata(p).ok())
                .map(|_m| {
                    #[cfg(unix)]
                    {
                        _m.dev()
                    }
                    #[cfg(not(unix))]
                    {
                        0u64
                    }
                });
            let mut results = Vec::with_capacity(stat_inputs.len());
            for (root_path_check, paths) in stat_inputs {
                let mut observed = Vec::with_capacity(paths.len());
                let mut total_bytes = 0u64;
                let root_dev = std::fs::symlink_metadata(&root_path_check).ok().map(|_m| {
                    #[cfg(unix)]
                    {
                        _m.dev()
                    }
                    #[cfg(not(unix))]
                    {
                        0u64
                    }
                });
                for path in paths {
                    match StorageEngine::inspect_file(&path) {
                        Ok(id) => {
                            let (uid, gid, mode) = std::fs::symlink_metadata(&path)
                                .ok()
                                .map(|_m| {
                                    #[cfg(unix)]
                                    {
                                        (Some(_m.uid()), Some(_m.gid()), Some(_m.mode()))
                                    }
                                    #[cfg(not(unix))]
                                    {
                                        (None, None, None)
                                    }
                                })
                                .unwrap_or((None, None, None));
                            total_bytes = total_bytes.saturating_add(id.size_bytes);
                            observed.push(ObservedFileIdentity {
                                path: path.to_string_lossy().into_owned(),
                                dev: id.dev,
                                ino: id.ino,
                                nlink: id.nlink,
                                size_bytes: id.size_bytes,
                                revision: None,
                                stat_ok: true,
                                library_owned: true,
                                uid,
                                gid,
                                mode,
                            });
                        }
                        Err(_) => {
                            observed.push(ObservedFileIdentity {
                                path: path.to_string_lossy().into_owned(),
                                dev: 0,
                                ino: 0,
                                nlink: 0,
                                size_bytes: 0,
                                revision: None,
                                stat_ok: false,
                                library_owned: true,
                                uid: None,
                                gid: None,
                                mode: None,
                            });
                        }
                    }
                }
                results.push((observed, total_bytes, root_dev));
            }
            (staging_dev, results)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("retention stat failed: {e}")))?;

        for ((item, unwatched_days), (observed_files, total_bytes, root_dev)) in
            pending_items.into_iter().zip(stat_results.into_iter())
        {
            let bindings = bindings_by_item.get(&item.id);
            let has_bindings = bindings.is_some_and(|bs| !bs.is_empty());
            let legacy_hnr_protected = bindings
                .is_some_and(|bs| bs.iter().any(|b| b.hnr_protected || b.info_hash.is_empty()));
            let guardian_online =
                guardian_checker_online.unwrap_or(guardian_check_ok && !has_bindings);
            let (checker_ok, checker_protected) = match &self.safety_checker {
                Some(checker) if has_bindings => match checker.is_hnr_protected(&item.id).await {
                    Ok(protected) => (true, protected),
                    Err(_) => (false, true),
                },
                _ => (true, false),
            };
            let has_active_request = safety_state.active_request_items.contains(&item.id);
            let has_unresolved_reader = safety_state.unresolved_reader_items.contains(&item.id);
            let stream_active = cfg.defer_during_active_streams && self.is_stream_deferred();

            let mut reader_sources = Vec::new();
            if has_unresolved_reader {
                reader_sources.push("unresolved_reader_delivery".into());
            }
            if stream_active {
                reader_sources.push("active_playback_stream".into());
            }
            if has_active_request {
                reader_sources.push("active_media_request".into());
            }

            let mount_dev =
                root_dev.or_else(|| observed_files.iter().find(|f| f.stat_ok).map(|f| f.dev));
            let same_mount_for_all_files = match mount_dev {
                Some(mdev) => observed_files
                    .iter()
                    .filter(|f| f.stat_ok)
                    .all(|f| f.dev == mdev),
                None => false,
            };
            let staging_same_mount = match (mount_dev, staging_dev) {
                (Some(mdev), Some(sdev)) => mdev == sdev,
                (Some(_), None) => true,
                (None, _) => false,
            };

            let facts = SafetyEvidenceFacts {
                instance_id: Some("maintainerr".into()),
                info_hash: item.id.clone(),
                attempt_generation: None,
                delete_policy: Some(DeletePolicy::SafeHardlink),
                policy_revision: Some(policy_rev.clone()),
                file_list_present: !observed_files.is_empty(),
                files: observed_files,
                total_bytes,
                is_private_metainfo: Some(has_bindings),
                legacy_hnr_protected,
                tracker_rule: Some(TrackerRuleEvidence {
                    tracker_domain: None,
                    matched_rule: Some("retention-safety".into()),
                    rule_verified: checker_ok && guardian_online,
                    duty_satisfied: !legacy_hnr_protected && !checker_protected,
                    remaining_seed_secs: 0,
                    bonus_point_keep: false,
                    min_seed_hours: 0.0,
                    min_ratio: 0.0,
                    max_seed_days: None,
                }),
                protected_tag_or_category: opted_out(&item)
                    || safety_state.kept_items.contains(&item.id),
                active_transfer_busy: false,
                siblings: Vec::new(),
                offline_siblings: 0,
                mirrored_instance_ambiguous: false,
                mount: ObservedMountInfo {
                    root_path: item.root_path.to_string_lossy().into_owned(),
                    exists: mount_dev.is_some(),
                    dev: mount_dev,
                    same_mount_for_all_files,
                    staging_same_mount,
                },
                active_readers: ActiveReaderEvidence {
                    check_available: true,
                    active_count: reader_sources.len(),
                    blocks_detach: false,
                    sources: reader_sources,
                },
                writer_lease: WriterLeaseEvidence::default(),
                guardian_enabled: guardian_online,
                guardian_healthy: guardian_online && checker_ok,
                caller_owns_catalog_item: true,
                target_present: true,
                evidence_timestamp: Some(now),
                observation_max_age_secs: 300,
                policy_context: policy_rev.clone(),
            };

            let decision = SafetyDecision::evaluate(facts, now);
            let mut safety = decision.to_legacy_verdict();
            if !decision.permissions.stage.is_known_safe() {
                safety.safe_to_delete_file = false;
                safety.safe_to_transcode_in_place = false;
            }
            if opted_out(&item) || safety_state.kept_items.contains(&item.id) {
                safety.reasons.push("item opted out of retention".into());
            }
            if has_active_request {
                safety.reasons.push("active media request".into());
            }
            if has_unresolved_reader {
                safety.reasons.push("unresolved reader delivery".into());
            }
            if stream_active {
                safety.reasons.push("active playback stream".into());
            }
            if !guardian_online || !checker_ok {
                safety
                    .reasons
                    .push("guardian unavailable for safety check".into());
            }
            safety.reasons.sort();
            safety.reasons.dedup();
            let blocked = !safety.safe_to_delete_file;
            decisions.push(decision);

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

        let review = BatchReviewReceipt::from_decisions(&policy_digest, &decisions, now, 300);

        Ok(RetentionAuditReport {
            dry_run: effective_dry_run,
            threshold_days,
            total_evaluated: candidates.len(),
            eligible_count,
            blocked_by_safety_count,
            candidates,
            review_digest: review.review_digest,
            policy_digest: review.policy_digest,
            decisions,
        })
    }

    async fn load_retention_safety_state(&self) -> Result<RetentionSafetyState> {
        self.db
            .with_conn(|conn| {
                let mut state = RetentionSafetyState::default();
                // A stale provider write may replace catalog metadata. Keep the user's
                // explicit queue hold independently effective until they release it.
                let mut kept = conn
                    .prepare_cached(
                        "SELECT catalog_item_id FROM retention_queue WHERE status = 'exempt'",
                    )
                    .map_err(db_error)?;
                state.kept_items = kept
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(db_error)?
                    .collect::<std::result::Result<HashSet<_>, _>>()
                    .map_err(db_error)?;
                {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT m.catalog_item_id, w.updated_at
                             FROM watch_progress w
                             JOIN media_files m ON m.id = w.media_file_id
                             JOIN catalog_items c ON c.id = m.catalog_item_id
                             WHERE m.superseded IN (0, 1)
                               AND NOT monarr_restricted_kind(c.kind)",
                        )
                        .map_err(db_error)?;
                    let rows = stmt
                        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                        .map_err(db_error)?;
                    for row in rows {
                        let (item_id, ts) = row.map_err(db_error)?;
                        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&ts) {
                            let utc = dt.with_timezone(&Utc);
                            state
                                .watch_progress_latest
                                .entry(item_id)
                                .and_modify(|prev| {
                                    if utc > *prev {
                                        *prev = utc;
                                    }
                                })
                                .or_insert(utc);
                        }
                    }
                }
                {
                    let sql = format!(
                        "SELECT DISTINCT c.id
                         FROM catalog_items c
                         JOIN media_requests r ON {ACTIVE_MEDIA_REQUEST_MATCH_SQL}"
                    );
                    let mut stmt = conn.prepare_cached(&sql).map_err(db_error)?;
                    let rows = stmt
                        .query_map([], |r| r.get::<_, String>(0))
                        .map_err(db_error)?;
                    for row in rows {
                        state.active_request_items.insert(row.map_err(db_error)?);
                    }
                }
                {
                    let sql = format!(
                        "SELECT DISTINCT mf.catalog_item_id
                         FROM reader_deliveries rd
                         JOIN media_files mf ON mf.id = rd.media_file_id
                         WHERE {UNRESOLVED_READER_DELIVERY_SQL}"
                    );
                    let mut stmt = conn.prepare_cached(&sql).map_err(db_error)?;
                    let rows = stmt
                        .query_map([], |r| r.get::<_, String>(0))
                        .map_err(db_error)?;
                    for row in rows {
                        state.unresolved_reader_items.insert(row.map_err(db_error)?);
                    }
                }
                Ok(state)
            })
            .await
    }

    pub async fn list_rules(&self) -> Result<Vec<RetentionRuleRow>> {
        self.db.list_retention_rules().await
    }

    pub async fn upsert_rule(&self, mut rule: RetentionRuleRow) -> Result<RetentionRuleRow> {
        // A revocation must be able to land during a slow Guardian query.
        // Every subsequent snapshot compares this revision before moving.
        if rule.id.trim().is_empty() {
            rule.id = Uuid::new_v4().to_string();
        }
        rule.updated_at = Utc::now();
        self.db.upsert_retention_rule(&rule).await?;
        Ok(rule)
    }

    pub async fn delete_rule(&self, id: &str) -> Result<bool> {
        let _guard = self.writer.lock().await;
        if self.list_queue(None).await?.iter().any(|q| {
            q.rule_id == id && matches!(q.status.as_str(), "staging" | "restoring" | "exempt")
        }) {
            return Err(hold(
                "resolve file moves and protected titles before deleting this rule",
            ));
        }
        self.db.delete_retention_rule(id).await
    }

    pub async fn list_queue(&self, status: Option<&str>) -> Result<Vec<RetentionQueueRow>> {
        self.db.list_retention_queue(status).await
    }

    /// A hold applies to the title, including proposals from other rules.
    /// Releasing it retires the old proposals. Only a fresh evaluation may
    /// propose another removal, with a new grace period and review.
    pub async fn set_queue_exemption(&self, item_id: &str, exempt: bool) -> Result<Value> {
        let _guard = self.writer.lock().await;
        let id = item_id.to_owned();
        self.db
            .with_conn(move |conn| update_queue_exemption(conn, &id, exempt))
            .await
    }

    pub async fn queue_candidates(&self, rule_id: &str) -> Result<Vec<RetentionQueueRow>> {
        let _guard = self.writer.lock().await;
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
        if rule.media_kind.is_restricted() {
            return Err(hold("restricted media kind cannot be queued for retention"));
        }
        let report = self
            .evaluate_retention(Some(rule.min_unwatched_days), Some(true))
            .await?;
        let catalog = self.db.list_catalog_items(Some(rule.media_kind)).await?;
        let items: HashMap<_, _> = catalog.into_iter().map(|c| (c.id.clone(), c)).collect();
        let existing = self.db.list_retention_queue(None).await?;
        let active_queued_ids: HashSet<String> = existing
            .into_iter()
            .filter(|q| {
                matches!(
                    q.status.as_str(),
                    "queued" | "staging" | "restoring" | "exempt"
                )
            })
            .map(|q| q.catalog_item_id)
            .collect();
        let all_media = self.db.list_media_files(None).await?;
        let mut media_by_item: HashMap<String, Vec<_>> = HashMap::new();
        for mf in all_media {
            media_by_item
                .entry(mf.catalog_item_id.clone())
                .or_default()
                .push(mf);
        }
        let now = Utc::now();
        let eligible_at = now
            .checked_add_signed(ChronoDuration::days(i64::from(rule.grace_days)))
            .ok_or_else(|| hold("grace period out of range"))?;
        let mut queued = Vec::new();
        for cand in report.candidates {
            let Some(item) = items.get(&cand.catalog_item_id) else {
                continue;
            };
            if !cand.eligible || opted_out(item) || item.kind.is_restricted() {
                continue;
            }
            if active_queued_ids.contains(&cand.catalog_item_id) {
                continue;
            }
            let Some(mut media) = media_by_item.remove(&item.id) else {
                continue;
            };
            if media.is_empty() {
                continue;
            }
            // Match `list_media_files(Some(id))` ordering (`ORDER BY path ASC`);
            // `list_media_files(None)` returns `imported_at DESC, id DESC`.
            media.sort_by(|a, b| a.path.cmp(&b.path));
            let cfg = self.current_cfg();
            let operation = Uuid::new_v4();
            let files = match tokio::task::spawn_blocking(move || -> Result<Vec<RecycleFile>> {
                media
                    .into_iter()
                    .map(|media| {
                        let identity = StorageEngine::inspect_file(&media.path)?;
                        let parent = StorageEngine::inspect_file(
                            media
                                .path
                                .parent()
                                .ok_or_else(|| hold("missing file parent"))?,
                        )?;
                        let destination = destination(&cfg, operation, &media.id)?;
                        Ok(RecycleFile {
                            media,
                            identity,
                            parent: Some((parent.dev, parent.ino)),
                            destination,
                        })
                    })
                    .collect()
            })
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))?
            {
                Ok(f) => f,
                Err(err) => {
                    warn!(catalog_item_id = %item.id, error = %err, "skipping retention candidate with missing/inaccessible file");
                    continue;
                }
            };
            let item_id = item.id.clone();
            let coverage = self
                .db
                .with_conn(move |conn| PriorCatalog::coverage(conn, &item_id))
                .await?;
            let proposal = RecycleProposal {
                operation,
                rule: rule.clone(),
                root: item.root_path.clone(),
                item_updated_at: item.updated_at,
                prior: Some(PriorCatalog {
                    status: item.status.clone(),
                    monitored: item.monitored,
                    fingerprint: PriorCatalog::fingerprint(item),
                    coverage,
                }),
                files,
            };
            let mut verdict = json!(&cand.safety);
            verdict["proposal"] = json!(proposal);
            let row = RetentionQueueRow {
                id: format!("rq:{operation}"),
                rule_id: rule.id.clone(),
                catalog_item_id: cand.catalog_item_id.clone(),
                title: cand.title.clone(),
                status: "queued".to_string(),
                queued_at: now,
                eligible_at,
                verdict_json: verdict,
                updated_at: now,
            };
            queued.push(row);
        }
        self.db.upsert_retention_queue_batch(&queued).await?;
        Ok(queued)
    }

    pub async fn execute_due_queue(&self, dry_run: Option<bool>) -> Result<Value> {
        self.execute_due_queue_for_principal(dry_run, "local-default", None, None, None)
            .await
    }

    pub async fn execute_due_queue_reviewed(
        &self,
        dry_run: Option<bool>,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
    ) -> Result<Value> {
        self.execute_due_queue_for_principal(
            dry_run,
            "local-default",
            review_digest,
            policy_digest,
            None,
        )
        .await
    }

    pub async fn execute_due_queue_for_principal(
        &self,
        dry_run: Option<bool>,
        principal: &str,
        review_digest: Option<&str>,
        policy_digest: Option<&str>,
        pre_stage_gate: Option<RetentionPreStageGate<'_>>,
    ) -> Result<Value> {
        let preview = dry_run.unwrap_or(true);
        let principal_norm = monarr_core::normalize_principal(principal);
        let auth = if preview {
            monarr_core::RemovalApplyAuth::Preview {
                principal: principal_norm,
            }
        } else {
            let rd = review_digest
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Policy(
                        "live retention queue execute requires review_digest from a current preview"
                            .into(),
                    )
                })?;
            let pd = policy_digest
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Policy(
                        "live retention queue execute requires policy_digest from a current preview"
                            .into(),
                    )
                })?;
            let receipt = self.review_store.peek_for_apply(
                monarr_core::ReviewScopeKind::RetentionExecute,
                &principal_norm,
                rd,
                Utc::now(),
            )?;
            monarr_core::RemovalApplyAuth::ManualReviewed {
                principal: principal_norm,
                review_digest: rd.to_string(),
                policy_digest: pd.to_string(),
                receipt,
            }
        };
        self.process_due_with_auth(auth, false, pre_stage_gate)
            .await
    }

    /// Executes due queue items under an explicit internal `AutomatedPolicy` (for scheduled ticks
    /// or automated recovery fixtures; never callable from HTTP or MCP).
    pub async fn execute_due_queue_automated(&self, scheduler_owner: &str) -> Result<Value> {
        self.process_due_with_auth(
            monarr_core::RemovalApplyAuth::AutomatedPolicy {
                scheduler_owner: scheduler_owner.to_string(),
                policy_digest: None,
            },
            true,
            None,
        )
        .await
    }

    /// Explicit operator reversal. Paths always come from the persisted operation.
    /// A restoring receipt fences the automatic queue until every original is back.
    pub async fn restore_recycled(&self, operation: &str, dry_run: Option<bool>) -> Result<Value> {
        let _guard = self.writer.lock().await;
        let id = operation.strip_prefix("rq:").unwrap_or(operation);
        let operation = Uuid::parse_str(id)
            .ok()
            .filter(|v| v.to_string() == id)
            .ok_or_else(|| hold("provide the exact recycle operation UUID"))?;
        let key = format!("retention.recycle.{operation}");
        let mut receipt = self
            .db
            .with_conn(move |conn| {
                let (raw, updated): (String, String) = conn
                    .query_row(
                        "SELECT value_json,updated_at FROM kv_settings WHERE key=?1",
                        [key],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(db_error)?
                    .ok_or_else(|| hold("unknown recycle operation"))?;
                let value =
                    serde_json::from_str(&raw).map_err(|_| hold("invalid recycle receipt"))?;
                Ok(RestoreReceipt { value, updated })
            })
            .await?;
        let plan: RecycleProposal = serde_json::from_value(receipt.value["proposal"].clone())
            .map_err(|_| hold("invalid restoration proposal"))?;
        let first = plan
            .files
            .first()
            .ok_or_else(|| hold("empty restoration proposal"))?;
        let item = &first.media.catalog_item_id;
        let status = receipt.value["status"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if plan.operation != operation
            || !plan.root.is_absolute()
            || item.is_empty()
            || !matches!(
                status.as_str(),
                "staging" | "pruned" | "restoring" | "restored"
            )
            || receipt.value["proposal"] != json!(&plan)
        {
            return Err(hold("inconsistent recycle operation"));
        }
        let mut ids = std::collections::HashSet::new();
        for file in &plan.files {
            let m = &file.media;
            if !ids.insert(&m.id)
                || &m.catalog_item_id != item
                || (plan.prior.is_some() && file.parent.is_none())
                || !m.path.starts_with(&plan.root)
                || m.path == plan.root
                || (m.dev, m.ino, m.size_bytes)
                    != (
                        file.identity.dev,
                        file.identity.ino,
                        file.identity.size_bytes,
                    )
            {
                return Err(hold("invalid restoration file ownership"));
            }
        }
        // AS-57: Explicit live restore (dry_run == Some(false)) is exempt from emergency
        // cfg.dry_run / rule.dry_run so operators are never locked out of restoring media.
        let preview = if dry_run == Some(false) {
            self.restore_preview_required(&plan)?
        } else {
            true
        };
        let done = status == "restored";
        if !preview && !done {
            plan.check_movie_scope()?;
        }
        let lease = plan.lock().await?;
        let _restore_permit = if preview || done {
            None
        } else {
            Some(
                self.enforce_write_gates("retention_scheduled_restore", plan.rule.media_kind, None)
                    .await?,
            )
        };
        let step = if preview || done || status == "restoring" {
            Snapshot::Check
        } else {
            Snapshot::RecordIntent
        };
        receipt = self.restore_snapshot(&plan, receipt, step).await?;
        if !preview && !done {
            for (index, file) in plan.files.iter().enumerate() {
                let permit = self
                    .enforce_write_gates("retention_scheduled_restore", plan.rule.media_kind, None)
                    .await?;
                receipt = self
                    .restore_snapshot(&plan, receipt, Snapshot::BeforeMove(index))
                    .await?;
                let file = file.clone();
                let engine = self.clone();
                let snapshot = plan.clone();
                let lease = lease.clone();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let _lease = lease;
                    let _permit = permit;
                    if engine.restore_preview_required(&snapshot)? {
                        return Err(hold("live restoration disabled"));
                    }
                    StorageEngine::restore_recycled_file(
                        &disk_path(&file.media.path),
                        &disk_path(&file.destination),
                        &file.identity,
                        file.parent,
                    )?;
                    Ok(())
                })
                .await
                .map_err(|e| MonarrError::Internal(e.to_string()))??;
            }
            receipt = self
                .restore_snapshot(&plan, receipt, Snapshot::Finalize)
                .await?;
        }
        Ok(json!({
            "operation":operation,"catalog_item_id":item,"dry_run":preview,"status":receipt.value["status"],
            "files":plan.files.len(),"would_restore":if preview && !done {plan.files.len()} else {0},
            "restored":if !preview && !done {plan.files.len()} else {0},
            "retention_opt_out":done || !preview, "needs_review":plan.prior.is_none()
        }))
    }

    async fn restore_snapshot(
        &self,
        plan: &RecycleProposal,
        mut receipt: RestoreReceipt,
        step: Snapshot,
    ) -> Result<RestoreReceipt> {
        let item = &plan.files[0].media.catalog_item_id;
        let bindings = self.checked_bindings_inner(item, plan, true).await?;
        let catalog = self
            .db
            .get_catalog_item(item)
            .await?
            .ok_or_else(|| hold("catalog item missing"))?;
        let done = receipt.value["status"] == "restored";
        let restoring = receipt.value["status"] == "restoring";
        let origin = if restoring {
            &receipt.value["origin"]
        } else {
            &receipt.value["status"]
        };
        if !done && origin != "staging" && origin != "pruned" {
            return Err(hold("missing restore origin"));
        }
        let historical = origin == "pruned";
        let catalog_stamp = if restoring {
            receipt.value["catalog_updated_at"]
                .as_str()
                .ok_or_else(|| hold("missing catalog revision"))?
                .to_owned()
        } else if historical || done {
            receipt.updated.clone()
        } else {
            plan.item_updated_at.to_rfc3339()
        };
        let (prior_status, prior_monitored) = match &plan.prior {
            Some(prior) => {
                if !prior.monitored
                    || prior.status != "available"
                    || (!done && PriorCatalog::fingerprint(&catalog) != prior.fingerprint)
                {
                    return Err(hold("original catalog state changed"));
                }
                (prior.status.clone(), prior.monitored)
            }
            None => ("restored_hold".into(), false),
        };
        let (expected_status, expected_monitor) = if historical {
            ("recycled", false)
        } else if done {
            (prior_status.as_str(), prior_monitored)
        } else {
            ("available", true)
        };
        if catalog.status != expected_status
            || catalog.monitored != expected_monitor
            || catalog.updated_at.to_rfc3339() != catalog_stamp
            || !catalog.metadata_json.is_object()
            || catalog.root_path != plan.root
            || catalog.kind != plan.rule.media_kind
        {
            return Err(hold("catalog changed since staging"));
        }
        let mut revisions = HashMap::new();
        let mut observed = Vec::new();
        for (index, file) in plan.files.iter().enumerate() {
            if matches!(step,Snapshot::BeforeMove(selected) if index != selected) {
                continue;
            }
            let candidate = file.clone();
            let stamp = tokio::task::spawn_blocking(move || candidate.observation())
                .await
                .map_err(|e| MonarrError::Internal(e.to_string()))??;
            observed.push((file.clone(), stamp));
            let mut media = file.media.clone();
            match stamp.0 {
                RecycleLocation::Original if historical && !restoring => {
                    return Err(hold("original present before restoration intent"))
                }
                RecycleLocation::Staged if done || step == Snapshot::Finalize => {
                    return Err(hold("restore incomplete"))
                }
                RecycleLocation::Staged => media.path.clone_from(&file.destination),
                _ => {}
            }
            revisions.insert(
                media.id.clone(),
                Database::capture_media_revision(&media).await?,
            );
        }
        RecycleFile::confirm_set(observed).await?;
        if self.restore_preview_required(plan)? && step != Snapshot::Check {
            return Err(hold("live restoration disabled"));
        }
        let plan = plan.clone();
        self.db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_error)?;
            let item = &catalog.id;
            if let Some(prior) = &plan.prior {
                if PriorCatalog::coverage(&tx,item)? != prior.coverage {
                    return Err(hold("catalog coverage changed before restore"));
                }
            }
            let key = format!("retention.recycle.{}",plan.operation);
            let queue = format!("rq:{}",plan.operation);
            // A completed prune survives rule deletion. A missing queue with
            // a live rule, or an interrupted stage without its queue, is a hold.
            let has_queue: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM retention_queue WHERE id=?1)",[&queue],|r| r.get(0)
            ).map_err(db_error)?;
            let valid: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM kv_settings k JOIN catalog_items c ON c.id=?4
                 WHERE k.key=?1 AND k.value_json=?2 AND k.updated_at=?3
                 AND c.updated_at=?5 AND c.status=?6 AND c.monitored=?7 AND c.kind=?8
                 AND c.root_path=?9 AND c.metadata_json=?10 AND c.created_at=?11
                 AND c.title=?12 AND c.year IS ?13 AND c.quality_profile=?14 AND c.external_id IS ?15
                 AND NOT EXISTS(SELECT 1 FROM media_files WHERE catalog_item_id=c.id AND superseded=2)
                 AND (SELECT count(*) FROM media_files WHERE catalog_item_id=c.id AND superseded=0)=?16
                 AND (SELECT count(*) FROM transfer_bindings WHERE catalog_item_id=c.id)=?17
                 AND NOT EXISTS(SELECT 1 FROM retention_queue WHERE catalog_item_id=c.id
                    AND id<>?18 AND status IN ('queued','staging','restoring'))
                 AND (EXISTS(SELECT 1 FROM retention_queue WHERE id=?18 AND rule_id=?19
                    AND catalog_item_id=c.id AND status=json_extract(k.value_json,'$.status')
                    AND updated_at=k.updated_at AND json_extract(verdict_json,'$.proposal')=json_extract(k.value_json,'$.proposal'))
                   OR (?20 AND NOT EXISTS(SELECT 1 FROM retention_rules WHERE id=?19))))",
                params![key,receipt.value.to_string(),receipt.updated,item,catalog_stamp,catalog.status,catalog.monitored,
                    catalog.kind.as_str(),catalog.root_path.to_string_lossy(),catalog.metadata_json.to_string(),
                    catalog.created_at.to_rfc3339(),catalog.title,catalog.year,catalog.quality_profile,catalog.external_id,
                    if historical {0} else {plan.files.len()},bindings.len(),queue,plan.rule.id,!has_queue && (historical || done)],
                |r| r.get(0),
            ).map_err(db_error)?;
            if !valid {return Err(hold("receipt, queue or catalog changed during restore"));}
            for b in bindings {
                let valid: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM transfer_bindings WHERE id=?1 AND catalog_item_id=?2
                     AND info_hash=?3 AND hnr_protected=0 AND updated_at=?4)",
                    params![b.id,item,b.info_hash,b.updated_at.to_rfc3339()], |r| r.get(0),
                ).map_err(db_error)?;
                if !valid {return Err(hold("transfer obligations changed"));}
            }
            for file in &plan.files {
                let m = &file.media;
                let path = if historical {&file.destination} else {&m.path};
                let valid: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM media_files f JOIN media_file_revisions r ON r.media_file_id=f.id
                     WHERE f.id=?1 AND f.catalog_item_id=?2 AND f.path=?3 AND f.dev=?4 AND f.ino=?5
                     AND f.size_bytes=?6 AND f.source_info_hash IS ?7 AND f.superseded=?8
                     AND f.quality_label=?9 AND f.score=?10 AND f.imported_at=?11
                     AND (?12 IS NULL OR lower(hex(r.sha256))=?12)
                     AND NOT EXISTS(SELECT 1 FROM media_files WHERE id<>?1
                        AND (path IN (?13,?14) OR (dev=?4 AND ino=?5)))
                     AND NOT EXISTS(SELECT 1 FROM inode_index WHERE (path IN (?13,?14) OR (dev=?4 AND ino=?5))
                        AND (path<>?13 OR dev<>?4 OR ino<>?5 OR nlink<>1 OR size_bytes<>?6
                            OR (source_transfer_hash IS NOT NULL AND source_transfer_hash IS NOT ?7))))",
                    params![m.id,item,path.to_string_lossy(),m.dev as i64,m.ino as i64,m.size_bytes as i64,
                        m.source_info_hash,historical,m.quality_label,m.score,m.imported_at.to_rfc3339(),
                        revisions.get(&m.id).map(|r|r.sha256()),m.path.to_string_lossy(),file.destination.to_string_lossy()],
                    |r| r.get(0),
                ).map_err(db_error)?;
                if !valid {return Err(hold("restore ownership, revision or file mapping changed"));}
            }
            let now = Utc::now().to_rfc3339();
            let status = match step {
                Snapshot::Check | Snapshot::BeforeMove(_) => return Ok(receipt),
                Snapshot::RecordIntent => {
                    receipt.value["origin"] = receipt.value["status"].clone();
                    receipt.value["catalog_updated_at"] = json!(catalog_stamp);
                    "restoring"
                }
                Snapshot::Finalize => {
                    for file in &plan.files {
                        let m = &file.media;
                        revisions[&m.id].record(&tx,&m.id)?;
                        let changed = tx.execute(
                            "UPDATE media_files SET superseded=0,path=?2 WHERE id=?1 AND superseded=?3",
                            params![m.id,m.path.to_string_lossy(),historical],
                        ).map_err(db_error)?;
                        if changed != 1 {return Err(hold("restore file changed before commit"));}
                        tx.execute(
                            "INSERT INTO inode_index(path,dev,ino,nlink,size_bytes,source_transfer_hash,modified_at)
                             VALUES(?1,?2,?3,1,?4,?5,?6) ON CONFLICT(path) DO NOTHING",
                            params![m.path.to_string_lossy(),m.dev as i64,m.ino as i64,m.size_bytes as i64,
                                m.source_info_hash,file.identity.modified_at.to_rfc3339()],
                        ).map_err(db_error)?;
                    }
                    let mut metadata = catalog.metadata_json.clone();
                    metadata["retention_opt_out"] = json!(true);
                    if let Some(obj) = metadata.as_object_mut() {
                        obj.remove("retention_manual_keep");
                    }
                    let changed = tx.execute("UPDATE catalog_items SET status=?2,monitored=?3,updated_at=?4,
                        metadata_json=?5 WHERE id=?1",
                        params![item,prior_status,prior_monitored,now,metadata.to_string()]).map_err(db_error)?;
                    if changed != 1 {return Err(hold("restored catalog update failed"));}
                    "restored"
                }
            };
            receipt.updated = now;
            receipt.value["status"] = json!(status);
            if has_queue {
                let changed = tx.execute("UPDATE retention_queue SET status=?2,updated_at=?3 WHERE id=?1",
                    params![queue,status,receipt.updated]).map_err(db_error)?;
                if changed != 1 {return Err(hold("restoration queue update failed"));}
            }
            let changed = tx.execute("UPDATE kv_settings SET value_json=?2,updated_at=?3 WHERE key=?1",
                params![key,receipt.value.to_string(),receipt.updated]).map_err(db_error)?;
            if changed != 1 {return Err(hold("restoration receipt update failed"));}
            tx.commit().map_err(db_error)?;
            Ok(receipt)
        }).await
    }

    async fn process_due_with_auth(
        &self,
        auth: monarr_core::RemovalApplyAuth,
        automatic: bool,
        pre_stage_gate: Option<RetentionPreStageGate<'_>>,
    ) -> Result<Value> {
        let _guard = self.writer.lock().await;
        let now = Utc::now();
        let preview = auth.is_preview();
        let cfg = self.current_cfg();
        let staging_forced = self.is_staging_preview_forced();
        let effective_preview = preview || staging_forced || cfg.dry_run;
        let mut entries = Vec::new();
        let (mut pruned, mut would_prune, mut blocked, mut deferred_watched) = (0, 0, 0, 0);
        let mut due = self.list_queue(Some("staging")).await?;
        due.extend(self.list_queue(Some("queued")).await?);
        let due_rows: Vec<_> = due.into_iter().filter(|r| r.eligible_at <= now).collect();

        let policy_ctx = format!(
            "retention_queue:dry={};defer={}",
            cfg.dry_run, cfg.defer_during_active_streams
        );
        let current_policy_digest = monarr_core::compute_policy_digest(&policy_ctx, None);
        let mut batch_decisions = Vec::with_capacity(due_rows.len());
        let recycle_dir_for_dev = cfg.recycle_dir.clone();
        for row in &due_rows {
            if let Ok(plan) =
                serde_json::from_value::<RecycleProposal>(row.verdict_json["proposal"].clone())
            {
                let rev = plan.rule.updated_at.to_rfc3339();
                let bindings = self
                    .db
                    .list_transfer_bindings_for_item(&row.catalog_item_id)
                    .await
                    .unwrap_or_default();
                let guardian_available = if let Some(checker) = &self.safety_checker {
                    checker.guardian_available().await
                } else {
                    bindings.is_empty()
                };
                let guardian_healthy =
                    guardian_available && self.is_guardian_online(!bindings.is_empty()).await;
                let legacy_hnr_protected = bindings.iter().any(|b| b.hnr_protected)
                    || if let Some(checker) = &self.safety_checker {
                        checker
                            .is_hnr_protected(&row.catalog_item_id)
                            .await
                            .unwrap_or(true)
                    } else {
                        false
                    };
                let files_to_stat = plan.files.clone();
                let root_path_stat = plan.root.clone();
                let recycle_stat = recycle_dir_for_dev.clone();
                let rev_stat = rev.clone();
                let (observed, root_dev, staging_dev, all_same_mount) =
                    tokio::task::spawn_blocking(move || {
                        let mut observed = Vec::with_capacity(files_to_stat.len());
                        let root_dev = std::fs::symlink_metadata(&root_path_stat).ok().map(|_m| {
                            #[cfg(unix)]
                            {
                                _m.dev()
                            }
                            #[cfg(not(unix))]
                            {
                                0u64
                            }
                        });
                        let staging_dev = recycle_stat
                            .as_ref()
                            .filter(|p| p.exists())
                            .and_then(|p| std::fs::symlink_metadata(p).ok())
                            .map(|_m| {
                                #[cfg(unix)]
                                {
                                    _m.dev()
                                }
                                #[cfg(not(unix))]
                                {
                                    0u64
                                }
                            });
                        let mut all_same_mount = true;
                        for file in &files_to_stat {
                            let stat = StorageEngine::inspect_file(&file.media.path)
                                .or_else(|_| StorageEngine::inspect_file(&file.destination));
                            match stat {
                                Ok(id) => {
                                    if let Some(rd) = root_dev {
                                        if id.dev != rd {
                                            all_same_mount = false;
                                        }
                                    }
                                    observed.push(ObservedFileIdentity {
                                        path: file.media.path.to_string_lossy().into_owned(),
                                        dev: id.dev,
                                        ino: id.ino,
                                        nlink: id.nlink,
                                        size_bytes: id.size_bytes,
                                        revision: Some(rev_stat.clone()),
                                        stat_ok: true,
                                        library_owned: file.media.path.starts_with(&root_path_stat),
                                        uid: None,
                                        gid: None,
                                        mode: None,
                                    });
                                }
                                Err(_) => {
                                    all_same_mount = false;
                                    observed.push(ObservedFileIdentity {
                                        path: file.media.path.to_string_lossy().into_owned(),
                                        dev: file.identity.dev,
                                        ino: file.identity.ino,
                                        nlink: 0,
                                        size_bytes: file.identity.size_bytes,
                                        revision: Some(rev_stat.clone()),
                                        stat_ok: false,
                                        library_owned: file.media.path.starts_with(&root_path_stat),
                                        uid: None,
                                        gid: None,
                                        mode: None,
                                    });
                                }
                            }
                        }
                        (observed, root_dev, staging_dev, all_same_mount)
                    })
                    .await
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                let staging_same_mount =
                    matches!((root_dev, staging_dev), (Some(a), Some(b)) if a == b);
                let target_present = !observed.is_empty() && observed.iter().all(|f| f.stat_ok);
                let facts = SafetyEvidenceFacts {
                    instance_id: Some("maintainerr".into()),
                    info_hash: row.id.clone(),
                    attempt_generation: None,
                    delete_policy: Some(DeletePolicy::SafeHardlink),
                    policy_revision: Some(rev),
                    file_list_present: !observed.is_empty(),
                    files: observed,
                    total_bytes: plan.files.iter().map(|f| f.media.size_bytes).sum(),
                    is_private_metainfo: Some(false),
                    legacy_hnr_protected,
                    tracker_rule: None,
                    protected_tag_or_category: false,
                    active_transfer_busy: !bindings.is_empty() && !guardian_healthy,
                    siblings: Vec::new(),
                    offline_siblings: 0,
                    mirrored_instance_ambiguous: false,
                    mount: ObservedMountInfo {
                        root_path: plan.root.to_string_lossy().into_owned(),
                        exists: root_dev.is_some(),
                        dev: root_dev,
                        same_mount_for_all_files: all_same_mount,
                        staging_same_mount,
                    },
                    active_readers: ActiveReaderEvidence {
                        check_available: true,
                        active_count: usize::from(self.is_stream_deferred()),
                        blocks_detach: cfg.defer_during_active_streams && self.is_stream_deferred(),
                        sources: Vec::new(),
                    },
                    writer_lease: WriterLeaseEvidence::default(),
                    guardian_enabled: guardian_available,
                    guardian_healthy,
                    caller_owns_catalog_item: plan
                        .files
                        .iter()
                        .all(|f| f.media.catalog_item_id == row.catalog_item_id),
                    target_present,
                    evidence_timestamp: Some(now),
                    observation_max_age_secs: 300,
                    policy_context: policy_ctx.clone(),
                };
                batch_decisions.push(SafetyDecision::evaluate(facts, now));
            }
        }
        let receipt = match auth {
            monarr_core::RemovalApplyAuth::Preview { ref principal } => {
                let issued = BatchReviewReceipt::from_decisions_for_principal(
                    &current_policy_digest,
                    principal,
                    &batch_decisions,
                    now,
                    300,
                );
                self.review_store.issue(
                    monarr_core::ReviewScopeKind::RetentionExecute,
                    principal,
                    issued,
                    now,
                )
            }
            monarr_core::RemovalApplyAuth::ManualReviewed {
                ref principal,
                ref review_digest,
                ref policy_digest,
                ref receipt,
            } => {
                // AS-57: Check staging_preview_required / cfg.dry_run BEFORE consuming digest
                // so a forced dry-run never burns the operator's review digest.
                if effective_preview {
                    receipt.clone()
                } else {
                    let consumed = self.review_store.validate_and_consume(
                        monarr_core::ReviewScopeKind::RetentionExecute,
                        principal,
                        review_digest,
                        policy_digest,
                        &batch_decisions,
                        &current_policy_digest,
                        now,
                    )?;
                    if &consumed != receipt {
                        return Err(MonarrError::Policy(
                            "retention review_digest receipt mismatch; re-preview required".into(),
                        ));
                    }
                    consumed
                }
            }
            monarr_core::RemovalApplyAuth::AutomatedPolicy {
                ref scheduler_owner,
                ref policy_digest,
            } => {
                if let Some(expected_pd) = policy_digest {
                    if expected_pd.trim() != current_policy_digest {
                        return Err(MonarrError::Policy(
                            "automated retention policy_digest mismatch; re-evaluation required"
                                .into(),
                        ));
                    }
                }
                BatchReviewReceipt::from_decisions_for_principal(
                    &current_policy_digest,
                    &format!("scheduler:{}", scheduler_owner.trim()),
                    &batch_decisions,
                    now,
                    300,
                )
            }
        };

        let mut fence_hold: Option<String> = None;
        for row in due_rows {
            let mut entry = json!({"id": row.id, "catalog_item_id": row.catalog_item_id});
            if !preview {
                if let Some(ref hold_reason) = fence_hold {
                    blocked += 1;
                    entry["outcome"] = json!("blocked");
                    entry["reasons"] = json!([hold_reason]);
                    entries.push(entry);
                    continue;
                }
            }
            match self
                .process_entry_with_gates(
                    &row,
                    effective_preview,
                    automatic,
                    pre_stage_gate,
                    &mut fence_hold,
                )
                .await
            {
                Ok(Decision::Preview(count)) => {
                    would_prune += 1;
                    entry["outcome"] = json!("would_prune");
                    entry["files"] = json!(count);
                }
                Ok(Decision::Staged(count)) => {
                    pruned += 1;
                    entry["outcome"] = json!("pruned");
                    entry["files_removed"] = json!(count);
                }
                Ok(Decision::Watched) => {
                    deferred_watched += 1;
                    entry["outcome"] = json!("deferred_watched");
                    entry["reasons"] = json!(["watch activity invalidated this proposal"]);
                }
                Err(err) => {
                    blocked += 1;
                    entry["outcome"] = json!("blocked");
                    entry["reasons"] = json!([err.to_string()]);
                    if automatic {
                        warn!(queue_id = %row.id, error = %err, "retention held");
                    }
                }
            }
            entries.push(entry);
        }
        Ok(json!({
            "dry_run": effective_preview,
            "review_digest": receipt.review_digest,
            "policy_digest": receipt.policy_digest,
            "evaluated": entries.len(), "pruned": pruned, "would_prune": would_prune,
            "blocked": blocked, "deferred_watched": deferred_watched, "entries": entries,
        }))
    }

    fn restore_preview_required(&self, plan: &RecycleProposal) -> Result<bool> {
        let cfg = self.current_cfg();
        if self.is_mutation_locked() {
            return Err(hold("library mutations are locked"));
        }
        if cfg.defer_during_active_streams && self.is_stream_deferred() {
            return Err(hold("active stream"));
        }
        for file in &plan.files {
            if destination(&cfg, plan.operation, &file.media.id)? != file.destination {
                return Err(hold("recycle destination changed"));
            }
        }
        Ok(false)
    }

    fn preview_required(&self, plan: &RecycleProposal, automatic: bool) -> Result<bool> {
        let cfg = self.current_cfg();
        if self.is_mutation_locked() {
            return Err(hold("library mutations are locked"));
        }
        if cfg.defer_during_active_streams && self.is_stream_deferred() {
            return Err(hold("active stream"));
        }
        for file in &plan.files {
            if destination(&cfg, plan.operation, &file.media.id)? != file.destination {
                return Err(hold("recycle destination changed"));
            }
        }
        Ok(cfg.dry_run || plan.rule.dry_run || (automatic && !cfg.auto_execute_due))
    }

    fn staging_preview_required(&self, plan: &RecycleProposal, automatic: bool) -> Result<bool> {
        Ok(self.preview_required(plan, automatic)? || self.is_staging_preview_forced())
    }

    async fn process_entry_with_gates(
        &self,
        row: &RetentionQueueRow,
        preview: bool,
        automatic: bool,
        pre_stage_gate: Option<RetentionPreStageGate<'_>>,
        fence_hold: &mut Option<String>,
    ) -> Result<Decision> {
        let plan: RecycleProposal = serde_json::from_value(row.verdict_json["proposal"].clone())
            .map_err(|_| hold("missing or invalid identity manifest, requeue required"))?;
        if plan.files.is_empty()
            || row.rule_id != plan.rule.id
            || !plan.rule.enabled
            || !plan.root.is_absolute()
            || row.id != format!("rq:{}", plan.operation)
            || row
                .queued_at
                .checked_add_signed(ChronoDuration::days(i64::from(plan.rule.grace_days)))
                != Some(row.eligible_at)
        {
            return Err(hold("invalid proposal or grace period"));
        }
        let mut ids = std::collections::HashSet::new();
        for file in &plan.files {
            let m = &file.media;
            if !ids.insert(&m.id)
                || m.catalog_item_id != row.catalog_item_id
                || !m.path.starts_with(&plan.root)
                || m.path == plan.root
                || (m.dev, m.ino, m.size_bytes)
                    != (
                        file.identity.dev,
                        file.identity.ino,
                        file.identity.size_bytes,
                    )
            {
                return Err(hold("file does not match the catalog identity and root"));
            }
        }
        let dry = self.staging_preview_required(&plan, automatic)? || preview;
        if !dry {
            plan.check_movie_scope()?;
        }
        let lease = plan.lock().await?;
        let recovery = row.status == "staging";
        let files = plan.files.clone();
        tokio::task::spawn_blocking(move || {
            for file in files {
                if file.check(false)? == RecycleLocation::Staged && !recovery {
                    return Err(hold("destination occupied before staging intent"));
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))??;

        let mut current = row.clone();
        let acquire_stage = || {
            self.enforce_write_gates(
                "retention_scheduled_stage",
                plan.rule.media_kind,
                pre_stage_gate,
            )
        };
        let mut held = |err: &MonarrError| *fence_hold = Some(err.to_string());
        let _stage_permit = if dry {
            None
        } else {
            Some(acquire_stage().await.inspect_err(&mut held)?)
        };
        let action = if dry || recovery {
            Snapshot::Check
        } else {
            Snapshot::RecordIntent
        };
        if !self
            .apply_snapshot(&current, &plan, action, automatic, &lease, None)
            .await?
        {
            return Ok(Decision::Watched);
        }
        if dry || self.staging_preview_required(&plan, automatic)? {
            return Ok(Decision::Preview(plan.files.len()));
        }

        current.status = "staging".into();
        for index in 0..plan.files.len() {
            let permit = acquire_stage().await.inspect_err(&mut held)?;
            if !self
                .apply_snapshot(
                    &current,
                    &plan,
                    Snapshot::BeforeMove(index),
                    automatic,
                    &lease,
                    Some(permit),
                )
                .await?
            {
                return Ok(Decision::Watched);
            }
        }
        let _finalize = acquire_stage().await.inspect_err(&mut held)?;
        if !self
            .apply_snapshot(&current, &plan, Snapshot::Finalize, automatic, &lease, None)
            .await?
        {
            return Ok(Decision::Watched);
        }
        Ok(Decision::Staged(plan.files.len()))
    }

    async fn checked_bindings(
        &self,
        item: &str,
        plan: &RecycleProposal,
    ) -> Result<Vec<monarr_core::TransferBinding>> {
        self.checked_bindings_inner(item, plan, false).await
    }

    async fn checked_bindings_inner(
        &self,
        item: &str,
        plan: &RecycleProposal,
        is_restore: bool,
    ) -> Result<Vec<monarr_core::TransferBinding>> {
        let bindings = self.db.list_transfer_bindings_for_item(item).await?;
        if is_restore {
            return Ok(bindings);
        }
        if bindings
            .iter()
            .any(|b| b.hnr_protected || b.info_hash.is_empty())
            || plan.files.iter().any(|f| {
                f.media.source_info_hash.as_ref().is_some_and(|hash| {
                    !bindings
                        .iter()
                        .any(|b| b.info_hash.eq_ignore_ascii_case(hash))
                })
            })
        {
            return Err(hold("tracker obligation or unverified transfer ownership"));
        }
        if let Some(checker) = &self.safety_checker {
            if !checker.guardian_available().await {
                return Err(hold("guardian offline or disabled: safety status unknown"));
            }
            if checker.is_hnr_protected(item).await? {
                return Err(hold(
                    "Guardian reports an active or unknown tracker obligation",
                ));
            }
        } else if !bindings.is_empty() {
            return Err(hold("Guardian unavailable for bound transfers"));
        }
        if !self.is_guardian_online(!bindings.is_empty()).await {
            return Err(hold("guardian offline or disabled: safety status unknown"));
        }
        Ok(bindings)
    }

    /// Revalidate all local evidence in one SQLite snapshot after the external
    /// check. Never hold a database transaction across client or filesystem I/O.
    async fn apply_snapshot(
        &self,
        row: &RetentionQueueRow,
        plan: &RecycleProposal,
        action: Snapshot,
        automatic: bool,
        lease: &Arc<std::fs::File>,
        permit: Option<monarr_core::ScheduledWritePermit>,
    ) -> Result<bool> {
        let bindings = self.checked_bindings(&row.catalog_item_id, plan).await?;
        // A Guardian wait can outlive a rewrite with the same inode, size and
        // mtime. Compare the bytes at the surviving name to independent catalog
        // evidence. Before each move only re-read the selected file, so staging
        // a whole season does not make a quadratic number of full-file reads.
        let mut digests = HashMap::new();
        let mut observed = Vec::new();
        for (index, file) in plan.files.iter().enumerate() {
            if matches!(action, Snapshot::BeforeMove(selected) if selected != index) {
                continue;
            }
            let candidate = file.clone();
            let stamp = tokio::task::spawn_blocking(move || candidate.observation())
                .await
                .map_err(|e| MonarrError::Internal(e.to_string()))??;
            observed.push((file.clone(), stamp));
            let mut media = file.media.clone();
            match stamp.0 {
                RecycleLocation::Original if action == Snapshot::Finalize => {
                    return Err(hold("staged file moved before commit"));
                }
                RecycleLocation::Staged if row.status != "staging" => {
                    return Err(hold("destination occupied before staging intent"));
                }
                RecycleLocation::Staged => media.path.clone_from(&file.destination),
                RecycleLocation::Original => {}
            }
            let revision = Database::capture_media_revision(&media).await?;
            digests.insert(media.id, revision.sha256());
        }
        let movement = if matches!(action, Snapshot::BeforeMove(_)) {
            let (file, stamp) = observed
                .pop()
                .ok_or_else(|| hold("missing staging member"))?;
            Some((plan.clone(), file, stamp))
        } else {
            RecycleFile::confirm_set(observed).await?;
            if action != Snapshot::Check && self.staging_preview_required(plan, automatic)? {
                return Err(hold("live execution disabled before retention write"));
            }
            None
        };
        let plan = plan.clone();
        let row = row.clone();
        let approval = self.db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_error)?;
            let rule = &plan.rule;
            let item = &row.catalog_item_id;
            if let Some(prior) = &plan.prior {
                if PriorCatalog::coverage(&tx,item)? != prior.coverage {
                    return Err(hold("catalog coverage changed before staging"));
                }
            }
            let valid: bool = tx.query_row(
                "SELECT EXISTS (
                    SELECT 1 FROM retention_queue q
                    JOIN retention_rules r ON r.id=q.rule_id
                    JOIN catalog_items c ON c.id=q.catalog_item_id
                    WHERE q.id=?1 AND q.status=?2 AND q.eligible=1 AND q.queued_at=?3
                      AND q.eligible_at=?4 AND q.verdict_json=?5 AND r.id=?6 AND r.enabled=1
                      AND r.updated_at=?7 AND r.dry_run=?8 AND r.min_unwatched_days=?9
                      AND r.grace_days=?10 AND r.media_kind=?11 AND c.id=?12 AND c.kind=r.media_kind
                      AND NOT monarr_restricted_kind(c.kind)
                      AND c.status='available' AND c.monitored=1 AND c.updated_at=?13 AND c.root_path=?14
                      AND COALESCE(json_type(c.metadata_json, '$.retention_opt_out'), 'false')='false'
                      AND NOT EXISTS (SELECT 1 FROM retention_queue held
                                      WHERE held.catalog_item_id=c.id AND held.status='exempt')
                      AND NOT EXISTS (SELECT 1 FROM media_files WHERE catalog_item_id=c.id AND superseded=2)
                      AND r.respect_hnr_lock=?15 AND r.respect_hardlinks=?16
                      AND (SELECT COUNT(*) FROM media_files WHERE catalog_item_id=c.id AND superseded=0)=?17
                      AND (SELECT COUNT(*) FROM transfer_bindings WHERE catalog_item_id=c.id)=?18
                )",
                params![row.id, row.status, row.queued_at.to_rfc3339(), row.eligible_at.to_rfc3339(),
                        row.verdict_json.to_string(), rule.id, rule.updated_at.to_rfc3339(), rule.dry_run,
                        rule.min_unwatched_days, rule.grace_days, rule.media_kind.as_str(), item,
                        plan.item_updated_at.to_rfc3339(), plan.root.to_string_lossy(),
                        rule.respect_hnr_lock, rule.respect_hardlinks, plan.files.len(), bindings.len()],
                |r| r.get(0),
            ).map_err(db_error)?;
            if !valid || row.eligible_at > Utc::now() {
                return Err(hold("rule, grace, opt-out, catalog or queue changed"));
            }
            let has_active_request: bool = tx
                .query_row(
                    &format!(
                        "SELECT EXISTS (
                            SELECT 1 FROM media_requests r
                            JOIN catalog_items c ON c.id = ?1
                            WHERE {ACTIVE_MEDIA_REQUEST_MATCH_SQL}
                        )"
                    ),
                    [item],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            if has_active_request {
                return Err(hold("active media request"));
            }
            let has_unresolved_reader: bool = tx
                .query_row(
                    &format!(
                        "SELECT EXISTS (
                            SELECT 1 FROM reader_deliveries rd
                            JOIN media_files mf ON mf.id = rd.media_file_id
                            WHERE mf.catalog_item_id = ?1
                              AND {UNRESOLVED_READER_DELIVERY_SQL}
                        )"
                    ),
                    [item],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            if has_unresolved_reader {
                return Err(hold("unresolved reader delivery"));
            }
            for b in bindings {
                let valid: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM transfer_bindings WHERE id=?1 AND catalog_item_id=?2
                     AND info_hash=?3 AND hnr_protected=0 AND updated_at=?4)",
                    params![b.id, item, b.info_hash, b.updated_at.to_rfc3339()], |r| r.get(0),
                ).map_err(db_error)?;
                if !valid {
                    return Err(hold("transfer obligations changed"));
                }
            }
            let mut last_activity = None;
            {
                let mut stmt = tx.prepare(
                    "SELECT watched_at FROM watch_events WHERE catalog_item_id=?1
                     UNION ALL SELECT w.updated_at FROM watch_progress w JOIN media_files m ON m.id=w.media_file_id
                     WHERE m.catalog_item_id=?1",
                ).map_err(db_error)?;
                let times = stmt.query_map([item], |r| r.get::<_, String>(0)).map_err(db_error)?;
                for timestamp in times {
                    let time = chrono::DateTime::parse_from_rfc3339(&timestamp.map_err(db_error)?)
                        .map_err(|_| hold("invalid watch timestamp"))?.with_timezone(&Utc);
                    last_activity = last_activity.max(Some(time));
                }
            }
            if last_activity.is_some_and(|time| time >= row.queued_at)
                || (Utc::now()
                    - last_activity
                        .map(|t| t.max(plan.item_updated_at))
                        .unwrap_or(plan.item_updated_at))
                .num_days()
                    < i64::from(rule.min_unwatched_days)
            {
                // A recorded intent may already have moved members. Never
                // report that set as deferred. Hold it for explicit restore.
                if row.status == "staging" {
                    return Err(hold("watch activity after staging began, restore the partially staged set"));
                }
                return Ok(false);
            }
            for file in &plan.files {
                let m = &file.media;
                let valid: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM media_files
                       WHERE id=?1 AND catalog_item_id=?2 AND path=?3 AND dev=?4 AND ino=?5
                       AND size_bytes=?6 AND source_info_hash IS ?7 AND superseded=0
                       AND EXISTS (SELECT 1 FROM media_file_revisions r WHERE r.media_file_id=?1
                           AND (?8 IS NULL OR lower(hex(r.sha256))=?8))
                       AND NOT EXISTS (SELECT 1 FROM inode_index WHERE dev=?4 AND ino=?5
                           AND (path<>?3 OR nlink<>1 OR (source_transfer_hash IS NOT NULL
                               AND source_transfer_hash IS NOT ?7))))",
                    params![m.id, item, m.path.to_string_lossy(), m.dev as i64, m.ino as i64,
                        m.size_bytes as i64, m.source_info_hash, digests.get(&m.id)], |r| r.get(0),
                ).map_err(db_error)?;
                if !valid {
                    return Err(hold("media ownership, revision, inode or link evidence changed"));
                }
            }
            let key = format!("retention.recycle.{}", plan.operation);
            let now = Utc::now().to_rfc3339();
            let intent = json!({"status":"staging", "proposal":plan}).to_string();
            if row.status == "staging" {
                let recorded: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1 AND value_json=?2)",
                    params![key, intent], |r| r.get(0),
                ).map_err(db_error)?;
                if !recorded {
                    return Err(hold("missing or inconsistent recovery record"));
                }
            }
            match action {
                Snapshot::Check | Snapshot::BeforeMove(_) => return Ok(true),
                Snapshot::RecordIntent => {
                    // Keep a separate receipt even if catalog or rule deletion cascades to the queue.
                    tx.execute("INSERT INTO kv_settings(key, value_json, updated_at) VALUES(?1, ?2, ?3)",
                        params![key, intent, now]).map_err(db_error)?;
                    tx.execute("UPDATE retention_queue SET status='staging', updated_at=?2 WHERE id=?1",
                        params![row.id, now]).map_err(db_error)?;
                }
                Snapshot::Finalize => {
                    for file in &plan.files {
                        let m = &file.media;
                        // Retain the file ID and associated watch history for restoration.
                        let count = tx.execute(
                            "UPDATE media_files SET superseded=1, path=?2 WHERE id=?1 AND superseded=0",
                            params![m.id, file.destination.to_string_lossy()],
                        ).map_err(db_error)?;
                        if count != 1 {
                            return Err(hold("media row changed before commit"));
                        }
                        tx.execute("DELETE FROM inode_index WHERE path=?1 AND dev=?2 AND ino=?3",
                            params![m.path.to_string_lossy(), m.dev as i64, m.ino as i64]).map_err(db_error)?;
                    }
                    tx.execute("UPDATE catalog_items SET monitored=0, status='recycled', updated_at=?2 WHERE id=?1",
                        params![item, now]).map_err(db_error)?;
                    tx.execute("UPDATE retention_queue SET status='pruned', executed_at=?2, updated_at=?2 WHERE id=?1",
                        params![row.id, now]).map_err(db_error)?;
                    tx.execute("UPDATE kv_settings SET value_json=?2, updated_at=?3 WHERE key=?1",
                        params![key, json!({"status":"pruned","proposal":plan}).to_string(), now]).map_err(db_error)?;
                }
            }
            tx.commit().map_err(db_error)?;
            Ok(true)
        });
        let Some((snapshot, file, stamp)) = movement else {
            return approval.await;
        };
        let engine = self.clone();
        let lease = lease.clone();
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            // Cancelling the async caller does not stop this blocking worker.
            let _permit = permit;
            if engine.staging_preview_required(&snapshot, automatic)? {
                return Err(hold("live execution disabled during staging"));
            }
            // Poll the single SQLite check only after acquiring a blocking
            // worker. The actor runs on its own thread and never waits on
            // this pool. A revocation while queued must win over the move.
            if !tokio::runtime::Handle::current().block_on(approval)? {
                return Ok(false);
            }
            if file.observation()? != stamp {
                return Err(hold("file changed while verifying the operation"));
            }
            if engine.staging_preview_required(&snapshot, automatic)? {
                return Err(hold("live execution disabled during staging"));
            }
            file.check(true)?;
            Ok(true)
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?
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

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{
        MediaKind, MediaRequestRecord, TransferBinding, TransferBindingState, WatchTelemetryEvent,
    };
    use monarr_db::WatchProgressRow;
    use tempfile::TempDir;

    struct HnrSafetyChecker(bool);

    #[async_trait]
    impl RetentionSafetyChecker for HnrSafetyChecker {
        async fn is_hnr_protected(&self, _catalog_item_id: &str) -> Result<bool> {
            Ok(self.0)
        }
    }

    fn test_retention_config(recycle_dir: PathBuf) -> RetentionModuleConfig {
        RetentionModuleConfig {
            dry_run: false,
            default_unwatched_days: 30,
            respect_hnr_lock: true,
            respect_hardlinks: true,
            check_interval_secs: 3600,
            auto_execute_due: false,
            recycle_dir: Some(recycle_dir),
            defer_during_active_streams: false,
        }
    }

    async fn setup_engine() -> (TempDir, Database, RetentionEngine, PathBuf) {
        let dir = TempDir::new().expect("create tempdir");
        let db_path = dir.path().join("retention-test.db");
        let db = Database::open(&db_path).expect("open file-backed db");
        let recycle_dir = dir.path().join("recycle");
        std::fs::create_dir_all(&recycle_dir).expect("create recycle dir");
        let cfg = test_retention_config(recycle_dir);
        let engine = RetentionEngine::new(cfg, db.clone(), EventBus::new(64));
        let library_dir = dir.path().join("library");
        std::fs::create_dir_all(&library_dir).expect("create library dir");
        (dir, db, engine, library_dir)
    }

    async fn seed_item_with_files(
        db: &Database,
        library_dir: &Path,
        item_id: &str,
        file_names: &[(&str, &[u8])],
    ) -> (CatalogItem, Vec<MediaFileEntry>) {
        let root_path = library_dir.join(item_id);
        std::fs::create_dir_all(&root_path).expect("create item root");
        let old_time = Utc::now() - ChronoDuration::days(60);
        let item = CatalogItem {
            id: item_id.to_string(),
            kind: MediaKind::Movie,
            title: format!("Title {item_id}"),
            year: Some(2020),
            external_id: Some(format!("tmdb:{item_id}")),
            monitored: true,
            quality_profile: "HD-1080p".to_string(),
            root_path: root_path.clone(),
            status: "available".to_string(),
            metadata_json: json!({}),
            created_at: old_time,
            updated_at: old_time,
        };
        let mut media_files = Vec::with_capacity(file_names.len());
        for (name, bytes) in file_names {
            let file_path = root_path.join(name);
            std::fs::write(&file_path, bytes).expect("write media file");
            let meta = std::fs::metadata(&file_path).expect("stat media file");
            media_files.push(MediaFileEntry::discovered(&item.id, file_path, &meta));
        }
        db.register_discovered_media(std::slice::from_ref(&item), media_files.clone())
            .await
            .expect("register discovered media");
        (item, media_files)
    }

    async fn create_rule(engine: &RetentionEngine, rule_id: &str) -> RetentionRuleRow {
        let rule = RetentionRuleRow {
            id: rule_id.to_string(),
            name: format!("Rule {rule_id}"),
            media_kind: MediaKind::Movie,
            min_unwatched_days: 30,
            grace_days: 0,
            respect_hnr_lock: true,
            respect_hardlinks: true,
            dry_run: false,
            enabled: true,
            updated_at: Utc::now(),
        };
        engine.upsert_rule(rule).await.expect("upsert rule")
    }

    #[tokio::test]
    async fn manual_keep_blocks_retention_and_never_revives_old_removals() {
        let (_dir, db, engine, library_dir) = setup_engine().await;
        let (item, files) =
            seed_item_with_files(&db, &library_dir, "keep-me", &[("film.mkv", b"video")]).await;
        let rule = create_rule(&engine, "keep").await;
        let rows = engine.queue_candidates(&rule.id).await.unwrap();
        assert_eq!(rows.len(), 1);
        let preview = engine.execute_due_queue(Some(true)).await.unwrap();
        assert_eq!(preview["would_prune"], 1);
        assert!(engine.set_queue_exemption(&rows[0].id, true).await.is_err());
        engine.set_queue_exemption(&item.id, true).await.unwrap();
        assert!(engine.list_queue(Some("queued")).await.unwrap().is_empty());
        assert_eq!(engine.list_queue(Some("exempt")).await.unwrap().len(), 1);
        assert_eq!(
            engine.execute_due_queue(Some(true)).await.unwrap()["would_prune"],
            0
        );
        assert!(engine.delete_rule(&rule.id).await.is_err());
        let stale = engine
            .execute_due_queue_reviewed(
                Some(false),
                preview["review_digest"].as_str(),
                preview["policy_digest"].as_str(),
            )
            .await;
        assert!(stale.is_err() || stale.unwrap()["pruned"] == 0);
        // Simulate a provider refresh writing a pre-hold copy of the item.
        db.upsert_catalog_item(&item).await.unwrap();
        assert!(engine.queue_candidates(&rule.id).await.unwrap().is_empty());
        assert_eq!(
            engine
                .evaluate_retention(Some(30), Some(true))
                .await
                .unwrap()
                .eligible_count,
            0
        );
        engine.set_queue_exemption(&item.id, false).await.unwrap();
        assert!(engine.list_queue(Some("queued")).await.unwrap().is_empty());
        assert_eq!(engine.list_queue(Some("cancelled")).await.unwrap().len(), 1);
        assert!(files[0].path.exists());
    }

    #[tokio::test]
    async fn late_watch_event_defers_staged_action_after_preview() {
        let (_dir, db, engine, library_dir) = setup_engine().await;
        let (item, files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-watch",
            &[("movie.mkv", b"video-data")],
        )
        .await;
        let rule = create_rule(&engine, "rule-watch").await;

        let queued = engine.queue_candidates(&rule.id).await.expect("queue");
        assert_eq!(queued.len(), 1);

        let preview = engine.execute_due_queue(Some(true)).await.expect("preview");
        assert_eq!(preview["would_prune"], json!(1));
        assert_eq!(preview["pruned"], json!(0));

        db.insert_watch_event(&WatchTelemetryEvent {
            id: Uuid::new_v4().to_string(),
            catalog_item_id: item.id.clone(),
            media_file_id: files[0].id.clone(),
            profile_name: "default".to_string(),
            position_secs: 300.0,
            duration_secs: 3600.0,
            completed: false,
            watched_at: Utc::now(),
        })
        .await
        .expect("insert late watch event");

        let staged = engine
            .execute_due_queue_reviewed(
                Some(false),
                preview["review_digest"].as_str(),
                preview["policy_digest"].as_str(),
            )
            .await
            .expect("execute");
        assert_eq!(staged["deferred_watched"], json!(1));
        assert_eq!(staged["pruned"], json!(0));
        assert!(files[0].path.exists());
    }

    #[tokio::test]
    async fn revoked_rule_blocks_staged_action_after_preview() {
        let (_dir, db, engine, library_dir) = setup_engine().await;
        let (_item, files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-revoke",
            &[("movie.mkv", b"video-data")],
        )
        .await;
        let mut rule = create_rule(&engine, "rule-revoke").await;

        let queued = engine.queue_candidates(&rule.id).await.expect("queue");
        assert_eq!(queued.len(), 1);

        let preview = engine.execute_due_queue(Some(true)).await.expect("preview");
        assert_eq!(preview["would_prune"], json!(1));

        rule.enabled = false;
        engine.upsert_rule(rule).await.expect("revoke rule");

        let staged = engine
            .execute_due_queue_reviewed(
                Some(false),
                preview["review_digest"].as_str(),
                preview["policy_digest"].as_str(),
            )
            .await
            .expect("execute");
        assert_eq!(staged["blocked"], json!(1));
        assert_eq!(staged["pruned"], json!(0));
        assert!(files[0].path.exists());
    }

    #[tokio::test]
    async fn rechecks_file_revision_and_seed_holds_before_staging() {
        let (_dir, db, engine, library_dir) = setup_engine().await;
        let rule = create_rule(&engine, "rule-safety").await;

        // 1. File revision mismatch (same size, modified bytes).
        let (_item_rev, rev_files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-rev",
            &[("rev.mkv", b"original-16bytes")],
        )
        .await;
        // 2. Hardlink seed hold (nlink > 1 on disk).
        let (_item_link, link_files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-link",
            &[("link.mkv", b"hardlinked-bytes")],
        )
        .await;
        // 3. Active HnR transfer binding hold.
        let (item_hnr, hnr_files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-hnr",
            &[("hnr.mkv", b"protected-bytes!")],
        )
        .await;

        let queued = engine.queue_candidates(&rule.id).await.expect("queue");
        assert_eq!(queued.len(), 3);

        std::fs::write(&rev_files[0].path, b"tampered-16bytes").expect("tamper bytes");
        let hardlink_alias = library_dir.join("seed-hardlink.mkv");
        std::fs::hard_link(&link_files[0].path, &hardlink_alias).expect("create hardlink");
        db.upsert_transfer_binding(&TransferBinding {
            id: "tb-hnr".to_string(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".to_string(),
            catalog_item_id: item_hnr.id.clone(),
            node_ids: vec![],
            indexer_id: None,
            release_title: "Protected.Release".to_string(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::Seeding,
            hnr_protected: true,
            blocklisted: false,
            blocklist_reason: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
        .await
        .expect("upsert hnr binding");

        let engine = engine.with_safety_checker(Arc::new(HnrSafetyChecker(true)));
        let res = engine
            .execute_due_queue_automated("test")
            .await
            .expect("execute");
        assert_eq!(res["evaluated"], json!(3));
        assert_eq!(res["blocked"], json!(3));
        assert_eq!(res["pruned"], json!(0));
        assert!(rev_files[0].path.exists());
        assert!(link_files[0].path.exists());
        assert!(hnr_files[0].path.exists());
    }

    #[tokio::test]
    async fn safe_reversal_after_interrupted_stage_preserves_aliases_and_no_deletion() {
        let (_dir, db, engine, library_dir) = setup_engine().await;
        let (item, files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-restore",
            &[
                ("part1.mkv", b"part-one-bytes"),
                ("part2.mkv", b"part-two-bytes"),
            ],
        )
        .await;
        let rule = create_rule(&engine, "rule-restore").await;

        let queued = engine.queue_candidates(&rule.id).await.expect("queue");
        assert_eq!(queued.len(), 1);
        let row = &queued[0];
        let plan: RecycleProposal =
            serde_json::from_value(row.verdict_json["proposal"].clone()).expect("parse proposal");
        let lease = plan.lock().await.expect("lock recycle pair");

        assert!(engine
            .apply_snapshot(row, &plan, Snapshot::RecordIntent, false, &lease, None)
            .await
            .expect("record intent"));
        let mut staging_row = row.clone();
        staging_row.status = "staging".to_string();
        assert!(engine
            .apply_snapshot(
                &staging_row,
                &plan,
                Snapshot::BeforeMove(0),
                false,
                &lease,
                None
            )
            .await
            .expect("move first file"));
        drop(lease);

        assert!(!files[0].path.exists());
        assert!(
            db.open_verified_media_file(&files[0].id)
                .await
                .expect("check quarantined first file")
                .is_none(),
            "quarantined file must not be visible through open_verified_media_file"
        );
        assert!(plan.files[0].destination.exists());
        assert!(files[1].path.exists());

        let preview = engine
            .restore_recycled(&row.id, Some(true))
            .await
            .expect("preview restore");
        assert_eq!(preview["would_restore"], json!(2));
        assert_eq!(preview["restored"], json!(0));
        assert!(plan.files[0].destination.exists());

        let restored = engine
            .restore_recycled(&row.id, Some(false))
            .await
            .expect("live restore");
        assert_eq!(restored["status"], json!("restored"));
        assert_eq!(restored["restored"], json!(2));
        assert_eq!(restored["retention_opt_out"], json!(true));

        assert!(files[0].path.exists());
        assert!(files[1].path.exists());
        assert!(!plan.files[0].destination.exists());

        let db_files = db
            .list_media_files(Some(item.id.clone()))
            .await
            .expect("list media files");
        assert_eq!(db_files.len(), 2);
        let expected_paths: std::collections::HashSet<_> =
            files.iter().map(|f| f.path.clone()).collect();
        let actual_paths: std::collections::HashSet<_> =
            db_files.into_iter().map(|f| f.path).collect();
        assert_eq!(actual_paths, expected_paths);

        let db_item = db
            .get_catalog_item(&item.id)
            .await
            .expect("get catalog item")
            .expect("catalog item exists");
        assert_eq!(db_item.status, "available");
        assert!(db_item.monitored);
        assert_eq!(db_item.metadata_json["retention_opt_out"], json!(true));
    }

    async fn assert_verified_media_readable(
        db: &Database,
        file: &MediaFileEntry,
        expected_bytes: &[u8],
    ) {
        let (verified, mut handle) = db
            .open_verified_media_file(&file.id)
            .await
            .expect("open verified media file")
            .expect("verified media file should be readable");
        assert_eq!(verified.id, file.id);
        assert_eq!(verified.path, file.path);
        assert_eq!(verified.size_bytes, expected_bytes.len() as u64);
        assert_eq!(
            handle.metadata().expect("stat verified media handle").len(),
            expected_bytes.len() as u64
        );
        let mut actual_bytes = Vec::new();
        std::io::Read::read_to_end(&mut handle, &mut actual_bytes)
            .expect("read verified media handle");
        assert_eq!(actual_bytes, expected_bytes);
    }

    #[tokio::test]
    async fn safe_reversal_across_db_reopen_restores_exact_bytes_ids_and_is_idempotent_on_retry() {
        let (dir, db, engine, library_dir) = setup_engine().await;
        let db_path = dir.path().join("retention-test.db");
        let recycle_dir = dir.path().join("recycle");
        let (item, files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-restore-reopen",
            &[
                ("part1.mkv", b"part-one-bytes"),
                ("part2.mkv", b"part-two-bytes"),
            ],
        )
        .await;
        let expected_files: std::collections::HashSet<_> = files
            .iter()
            .map(|f| (f.id.clone(), f.path.clone(), f.dev, f.ino, f.size_bytes))
            .collect();
        let rule = create_rule(&engine, "rule-restore-reopen").await;

        let queued = engine.queue_candidates(&rule.id).await.expect("queue");
        assert_eq!(queued.len(), 1);
        let row = queued[0].clone();
        let plan: RecycleProposal =
            serde_json::from_value(row.verdict_json["proposal"].clone()).expect("parse proposal");
        let lease = plan.lock().await.expect("lock recycle pair");

        assert!(engine
            .apply_snapshot(&row, &plan, Snapshot::RecordIntent, false, &lease, None)
            .await
            .expect("record intent"));
        let mut staging_row = row.clone();
        staging_row.status = "staging".to_string();
        assert!(engine
            .apply_snapshot(
                &staging_row,
                &plan,
                Snapshot::BeforeMove(0),
                false,
                &lease,
                None
            )
            .await
            .expect("move first file"));
        drop(lease);

        assert!(!files[0].path.exists());
        assert!(
            db.open_verified_media_file(&files[0].id)
                .await
                .expect("check quarantined first file")
                .is_none(),
            "quarantined file must not be visible through open_verified_media_file"
        );
        assert_eq!(
            std::fs::read(&plan.files[0].destination).expect("read staged file"),
            b"part-one-bytes"
        );
        assert_eq!(
            std::fs::read(&files[1].path).expect("read unstaged file"),
            b"part-two-bytes"
        );

        // Close the durable DB handle and engine completely before restoring.
        drop(engine);
        drop(db);

        let db = Database::open(&db_path).expect("reopen file-backed db for restore");
        let engine = RetentionEngine::new(
            test_retention_config(recycle_dir.clone()),
            db.clone(),
            EventBus::new(64),
        );

        let preview = engine
            .restore_recycled(&row.id, Some(true))
            .await
            .expect("preview restore after reopen");
        assert_eq!(preview["would_restore"], json!(2));
        assert_eq!(preview["restored"], json!(0));
        assert!(plan.files[0].destination.exists());

        let restored = engine
            .restore_recycled(&row.id, Some(false))
            .await
            .expect("live restore after reopen");
        assert_eq!(restored["status"], json!("restored"));
        assert_eq!(restored["restored"], json!(2));
        assert_eq!(restored["retention_opt_out"], json!(true));

        assert_eq!(
            std::fs::read(&files[0].path).expect("read restored first file"),
            b"part-one-bytes"
        );
        assert_eq!(
            std::fs::read(&files[1].path).expect("read restored second file"),
            b"part-two-bytes"
        );
        assert!(!plan.files[0].destination.exists());
        assert!(!plan.files[1].destination.exists());

        let db_files = db
            .list_media_files(Some(item.id.clone()))
            .await
            .expect("list media files after restore");
        let actual_files: std::collections::HashSet<_> = db_files
            .into_iter()
            .map(|f| (f.id, f.path, f.dev, f.ino, f.size_bytes))
            .collect();
        assert_eq!(actual_files, expected_files);

        let db_items = db
            .list_catalog_items(Some(MediaKind::Movie))
            .await
            .expect("list catalog items after restore");
        let listed_item = db_items
            .into_iter()
            .find(|c| c.id == item.id)
            .expect("restored catalog item visible in library list");
        assert_eq!(listed_item.status, "available");
        assert!(listed_item.monitored);
        assert_eq!(listed_item.metadata_json["retention_opt_out"], json!(true));
        assert_verified_media_readable(&db, &files[0], b"part-one-bytes").await;
        assert_verified_media_readable(&db, &files[1], b"part-two-bytes").await;

        // Reopen a second time and retry restore, queueing, and due execution.
        drop(engine);
        drop(db);

        let db = Database::open(&db_path).expect("reopen file-backed db for retry");
        let engine = RetentionEngine::new(
            test_retention_config(recycle_dir),
            db.clone(),
            EventBus::new(64),
        );

        let retry = engine
            .restore_recycled(&row.id, Some(false))
            .await
            .expect("idempotent second restore");
        assert_eq!(retry["status"], json!("restored"));
        assert_eq!(retry["would_restore"], json!(0));
        assert_eq!(retry["restored"], json!(0));
        assert_eq!(retry["retention_opt_out"], json!(true));

        let requeued = engine
            .queue_candidates(&rule.id)
            .await
            .expect("requeue after restore");
        assert!(requeued.is_empty());

        let due_exec = engine
            .execute_due_queue_automated("test")
            .await
            .expect("execute due after restore");
        assert_eq!(due_exec["evaluated"], json!(0));
        assert_eq!(due_exec["pruned"], json!(0));
        assert_eq!(due_exec["would_prune"], json!(0));
        assert_eq!(due_exec["blocked"], json!(0));

        let queue_rows = engine.list_queue(None).await.expect("list queue");
        assert_eq!(queue_rows.len(), 1);
        assert_eq!(queue_rows[0].id, row.id);
        assert_eq!(queue_rows[0].status, "restored");

        let db_files_after = db
            .list_media_files(Some(item.id.clone()))
            .await
            .expect("list media files after retry");
        let actual_files_after: std::collections::HashSet<_> = db_files_after
            .into_iter()
            .map(|f| (f.id, f.path, f.dev, f.ino, f.size_bytes))
            .collect();
        assert_eq!(actual_files_after, expected_files);
        assert_eq!(
            std::fs::read(&files[0].path).expect("read first file after retry"),
            b"part-one-bytes"
        );
        assert_eq!(
            std::fs::read(&files[1].path).expect("read second file after retry"),
            b"part-two-bytes"
        );
        assert_verified_media_readable(&db, &files[0], b"part-one-bytes").await;
        assert_verified_media_readable(&db, &files[1], b"part-two-bytes").await;
    }

    #[tokio::test]
    async fn full_quarantine_hides_verified_media_until_restore_across_db_reopen() {
        let (dir, db, engine, library_dir) = setup_engine().await;
        let db_path = dir.path().join("retention-test.db");
        let recycle_dir = dir.path().join("recycle");
        let (_item, files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-full-quarantine",
            &[("movie.mkv", b"full-quarantine-bytes")],
        )
        .await;
        let rule = create_rule(&engine, "rule-full-quarantine").await;

        assert_verified_media_readable(&db, &files[0], b"full-quarantine-bytes").await;

        let queued = engine.queue_candidates(&rule.id).await.expect("queue");
        assert_eq!(queued.len(), 1);
        let row = queued[0].clone();

        let preview = engine
            .execute_due_queue_reviewed(Some(true), None, None)
            .await
            .expect("preview due quarantine");
        let staged = engine
            .execute_due_queue_reviewed(
                Some(false),
                preview["review_digest"].as_str(),
                preview["policy_digest"].as_str(),
            )
            .await
            .expect("execute due quarantine");
        assert_eq!(staged["pruned"], json!(1));
        assert!(!files[0].path.exists());
        assert!(
            db.open_verified_media_file(&files[0].id)
                .await
                .expect("check quarantined media file")
                .is_none(),
            "quarantined file must not be visible through open_verified_media_file"
        );

        drop(engine);
        drop(db);

        let db = Database::open(&db_path).expect("reopen file-backed db while quarantined");
        let engine = RetentionEngine::new(
            test_retention_config(recycle_dir.clone()),
            db.clone(),
            EventBus::new(64),
        );
        assert!(
            db.open_verified_media_file(&files[0].id)
                .await
                .expect("check quarantined media file after reopen")
                .is_none(),
            "quarantined file must remain invisible after db reopen"
        );

        let restored = engine
            .restore_recycled(&row.id, Some(false))
            .await
            .expect("restore quarantined item");
        assert_eq!(restored["status"], json!("restored"));
        assert_eq!(restored["restored"], json!(1));
        assert_verified_media_readable(&db, &files[0], b"full-quarantine-bytes").await;

        drop(engine);
        drop(db);

        let db = Database::open(&db_path).expect("reopen file-backed db after restore");
        assert_verified_media_readable(&db, &files[0], b"full-quarantine-bytes").await;
    }

    fn make_media_request(
        id: &str,
        kind: MediaKind,
        title: &str,
        external_id: Option<&str>,
        status: &str,
        catalog_item_id: Option<&str>,
    ) -> MediaRequestRecord {
        let now = Utc::now();
        MediaRequestRecord {
            id: id.to_string(),
            kind,
            title: title.to_string(),
            external_id: external_id.map(ToOwned::to_owned),
            requested_by: "tester".to_string(),
            status: status.to_string(),
            catalog_item_id: catalog_item_id.map(ToOwned::to_owned),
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
            media_status: status.to_string(),
            plex_rating_key: None,
            poster_url: None,
            year: None,
        }
    }

    async fn seed_reader_delivery(
        db: &Database,
        item: &CatalogItem,
        file: &MediaFileEntry,
        confirmed: bool,
    ) {
        let file_id = file.id.clone();
        let item_id = item.id.clone();
        let kind = item.kind.as_str().to_string();
        let imported_at = file.imported_at.to_rfc3339();
        db.with_conn(move |conn| {
            let revision = [1u8; 32];
            let target = [2u8; 32];
            conn.execute(
                "INSERT INTO import_effects (media_file_id, catalog_item_id, kind, revision, imported_at, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'done')
                 ON CONFLICT(media_file_id) DO NOTHING",
                params![file_id, item_id, kind, revision.as_slice(), imported_at],
            )
            .map_err(db_error)?;
            let state = if confirmed { "confirmed" } else { "claimed" };
            let confirmed_at: Option<i64> = confirmed.then_some(1);
            conn.execute(
                "INSERT INTO reader_deliveries (media_file_id, target, revision, state, confirmed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![file_id, target.as_slice(), revision.as_slice(), state, confirmed_at],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
        .expect("seed reader delivery");
    }

    #[tokio::test]
    async fn progress_only_watch_holds_preview_candidacy_and_late_progress_defers_staged_action() {
        let (_dir, db, engine, library_dir) = setup_engine().await;
        let (_item_progress, progress_files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-progress-only",
            &[("progress.mkv", b"progress-data")],
        )
        .await;
        let (_item_late, late_files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-late-progress",
            &[("late.mkv", b"late-data")],
        )
        .await;
        let rule = create_rule(&engine, "rule-progress").await;

        db.upsert_watch_progress(&WatchProgressRow {
            media_file_id: progress_files[0].id.clone(),
            profile_name: "default".to_string(),
            position_secs: 120.0,
            duration_secs: 3600.0,
            completed: false,
            updated_at: Utc::now(),
        })
        .await
        .expect("upsert progress-only row");

        let report = engine
            .evaluate_retention(Some(rule.min_unwatched_days), Some(true))
            .await
            .expect("evaluate retention");
        assert_eq!(report.eligible_count, 1);
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].catalog_item_id, "item-late-progress");

        let queued = engine.queue_candidates(&rule.id).await.expect("queue");
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].catalog_item_id, "item-late-progress");

        let preview = engine.execute_due_queue(Some(true)).await.expect("preview");
        assert_eq!(preview["would_prune"], json!(1));

        db.upsert_watch_progress(&WatchProgressRow {
            media_file_id: late_files[0].id.clone(),
            profile_name: "default".to_string(),
            position_secs: 60.0,
            duration_secs: 3600.0,
            completed: false,
            updated_at: Utc::now(),
        })
        .await
        .expect("upsert late progress row");

        let preview_after = engine
            .execute_due_queue(Some(true))
            .await
            .expect("preview after progress");
        assert_eq!(preview_after["deferred_watched"], json!(1));
        assert_eq!(preview_after["would_prune"], json!(0));

        let staged = engine
            .execute_due_queue_reviewed(
                Some(false),
                preview_after["review_digest"].as_str(),
                preview_after["policy_digest"].as_str(),
            )
            .await
            .expect("execute");
        assert_eq!(staged["deferred_watched"], json!(1));
        assert_eq!(staged["pruned"], json!(0));
        assert!(progress_files[0].path.exists());
        assert!(late_files[0].path.exists());
    }

    #[tokio::test]
    async fn active_media_request_holds_candidacy_and_execute_without_unrelated_false_hold() {
        let (_dir, db, engine, library_dir) = setup_engine().await;
        let (item_pending, pending_files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-req-pending",
            &[("pending.mkv", b"pending-bytes")],
        )
        .await;
        let (item_ext, ext_files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-req-ext",
            &[("ext.mkv", b"ext-bytes")],
        )
        .await;
        let (item_late, late_files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-req-late",
            &[("late.mkv", b"late-bytes")],
        )
        .await;
        let (_item_free, free_files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-req-free",
            &[("free.mkv", b"free-bytes")],
        )
        .await;
        let rule = create_rule(&engine, "rule-requests").await;

        db.upsert_media_request(&make_media_request(
            "req-pending",
            MediaKind::Movie,
            &item_pending.title,
            item_pending.external_id.as_deref(),
            "pending",
            Some(&item_pending.id),
        ))
        .await
        .expect("upsert pending request");
        db.upsert_media_request(&make_media_request(
            "req-approved-ext",
            MediaKind::Movie,
            "Different Title",
            item_ext.external_id.as_deref(),
            "approved",
            None,
        ))
        .await
        .expect("upsert approved request by external id");
        db.upsert_media_request(&make_media_request(
            "req-declined",
            MediaKind::Movie,
            &item_late.title,
            item_late.external_id.as_deref(),
            "declined",
            Some(&item_late.id),
        ))
        .await
        .expect("upsert declined request");
        db.upsert_media_request(&make_media_request(
            "req-unrelated",
            MediaKind::Movie,
            "Unrelated Movie",
            Some("tmdb:unrelated-999"),
            "pending",
            Some("unrelated-item"),
        ))
        .await
        .expect("upsert unrelated request");

        let report = engine
            .evaluate_retention(Some(rule.min_unwatched_days), Some(true))
            .await
            .expect("evaluate retention");
        assert_eq!(report.eligible_count, 2);
        assert_eq!(report.blocked_by_safety_count, 2);

        let queued = engine.queue_candidates(&rule.id).await.expect("queue");
        assert_eq!(queued.len(), 2);

        let preview = engine.execute_due_queue(Some(true)).await.expect("preview");
        assert_eq!(preview["would_prune"], json!(2));

        db.upsert_media_request(&make_media_request(
            "req-late-approved",
            MediaKind::Movie,
            &item_late.title,
            item_late.external_id.as_deref(),
            "approved",
            Some(&item_late.id),
        ))
        .await
        .expect("upsert late approved request");

        let staged = engine
            .execute_due_queue_reviewed(
                Some(false),
                preview["review_digest"].as_str(),
                preview["policy_digest"].as_str(),
            )
            .await
            .expect("execute");
        assert_eq!(staged["evaluated"], json!(2));
        assert_eq!(staged["blocked"], json!(1));
        assert_eq!(staged["pruned"], json!(1));
        assert!(pending_files[0].path.exists());
        assert!(ext_files[0].path.exists());
        assert!(late_files[0].path.exists());
        assert!(!free_files[0].path.exists());
    }

    #[tokio::test]
    async fn unresolved_reader_delivery_holds_candidacy_and_execute_and_allows_restore_after_rule_revoked(
    ) {
        let (_dir, db, engine, library_dir) = setup_engine().await;
        let (item_claimed, claimed_files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-reader-claimed",
            &[("claimed.mkv", b"claimed-bytes")],
        )
        .await;
        let (item_late, late_files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-reader-late",
            &[("late.mkv", b"late-bytes")],
        )
        .await;
        let (item_confirmed, confirmed_files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-reader-confirmed",
            &[("confirmed.mkv", b"confirmed-bytes")],
        )
        .await;
        let mut rule = create_rule(&engine, "rule-reader").await;

        seed_reader_delivery(&db, &item_claimed, &claimed_files[0], false).await;
        seed_reader_delivery(&db, &item_confirmed, &confirmed_files[0], true).await;

        let report = engine
            .evaluate_retention(Some(rule.min_unwatched_days), Some(true))
            .await
            .expect("evaluate retention");
        assert_eq!(report.eligible_count, 2);
        assert_eq!(report.blocked_by_safety_count, 1);

        let queued = engine.queue_candidates(&rule.id).await.expect("queue");
        assert_eq!(queued.len(), 2);
        let confirmed_row = queued
            .iter()
            .find(|q| q.catalog_item_id == item_confirmed.id)
            .expect("confirmed item queued")
            .clone();

        let preview = engine.execute_due_queue(Some(true)).await.expect("preview");
        assert_eq!(preview["would_prune"], json!(2));

        seed_reader_delivery(&db, &item_late, &late_files[0], false).await;

        let staged = engine
            .execute_due_queue_reviewed(
                Some(false),
                preview["review_digest"].as_str(),
                preview["policy_digest"].as_str(),
            )
            .await
            .expect("execute");
        assert_eq!(staged["evaluated"], json!(2));
        assert_eq!(staged["blocked"], json!(1));
        assert_eq!(staged["pruned"], json!(1));
        assert!(claimed_files[0].path.exists());
        assert!(late_files[0].path.exists());
        assert!(!confirmed_files[0].path.exists());

        rule.enabled = false;
        engine.upsert_rule(rule).await.expect("revoke rule");

        let restored = engine
            .restore_recycled(&confirmed_row.id, Some(false))
            .await
            .expect("restore after rule revoked");
        assert_eq!(restored["status"], json!("restored"));
        assert_eq!(restored["restored"], json!(1));
        assert!(confirmed_files[0].path.exists());
    }

    #[tokio::test]
    async fn retention_hard_locks_preview_blocks_restricted_kind_and_defers_active_stream() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let tmp = tempfile::tempdir().expect("tempdir");
        let library_dir = tmp.path().join("library");
        let recycle_dir = tmp.path().join("recycle");
        std::fs::create_dir_all(&library_dir).unwrap();
        std::fs::create_dir_all(&recycle_dir).unwrap();
        let db = Database::open(&tmp.path().join("retention-lock-test.db")).unwrap();
        let active_stream = Arc::new(AtomicBool::new(false));

        let mut cfg = test_retention_config(recycle_dir);
        cfg.dry_run = true;
        cfg.defer_during_active_streams = true;
        let engine = RetentionEngine::new(cfg.clone(), db.clone(), EventBus::default())
            .with_stream_deferral_check({
                let flag = Arc::clone(&active_stream);
                Arc::new(move || flag.load(Ordering::SeqCst))
            });

        let (_item, files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-preview-lock",
            &[("movie.mkv", b"orig")],
        )
        .await;

        // Seed a legacy restricted item directly via SQL (upsert_catalog_item fails closed on Adult)
        // and verify it never enters retention evaluation or queue.
        let now = Utc::now();
        let stale_str = (now - ChronoDuration::days(120)).to_rfc3339();
        let root_str = library_dir.to_string_lossy().to_string();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items
                 (id, kind, title, year, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES ('item-restricted-ret', 'adult', 'Restricted Never Pruned', 2024, 1, 'hd', ?1, 'available', '{}', ?2, ?2)",
                monarr_db::rusqlite::params![root_str, stale_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let restricted_rule = RetentionRuleRow {
            id: "rule-restricted".into(),
            name: "Restricted Rule".into(),
            media_kind: MediaKind::Adult,
            min_unwatched_days: 30,
            grace_days: 0,
            respect_hnr_lock: true,
            respect_hardlinks: true,
            dry_run: false,
            enabled: true,
            updated_at: now,
        };
        engine.upsert_rule(restricted_rule).await.unwrap();
        assert!(engine.queue_candidates("rule-restricted").await.is_err());

        let report = engine
            .evaluate_retention(Some(30), Some(false))
            .await
            .unwrap();
        assert!(report.dry_run, "cfg.dry_run=true must hard-lock preview");
        assert_eq!(report.total_evaluated, 1);
        assert_eq!(report.eligible_count, 1);

        let mut rule = create_rule(&engine, "rule-live-lock").await;
        rule.dry_run = true;
        engine.upsert_rule(rule.clone()).await.unwrap();
        let queued = engine.queue_candidates(&rule.id).await.unwrap();
        assert_eq!(queued.len(), 1);

        // Even with explicit dry_run=Some(false), unreviewed execution refuses, and preview stays dry.
        assert!(engine.execute_due_queue(Some(false)).await.is_err());
        let still_preview = engine.execute_due_queue(Some(true)).await.unwrap();
        assert_eq!(still_preview["would_prune"], json!(1));
        assert_eq!(still_preview["pruned"], json!(0));
        assert!(files[0].path.exists());

        // Enable live policy on both config and rule, then verify active viewer blocks live staging.
        cfg.dry_run = false;
        engine.update_config(cfg);
        rule.dry_run = false;
        engine.upsert_rule(rule.clone()).await.unwrap();
        let queued_live = engine.queue_candidates(&rule.id).await.unwrap();
        assert!(
            queued_live.is_empty(),
            "existing queued row remains tracked"
        );
        // Re-queue against updated live rule revision by deleting old queued row first.
        db.with_conn(|conn| {
            conn.execute("DELETE FROM retention_queue", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let queued_live = engine.queue_candidates(&rule.id).await.unwrap();
        assert_eq!(queued_live.len(), 1);

        active_stream.store(true, Ordering::SeqCst);
        let p_stream = engine.execute_due_queue(Some(true)).await.unwrap();
        let deferred = engine
            .execute_due_queue_reviewed(
                Some(false),
                p_stream["review_digest"].as_str(),
                p_stream["policy_digest"].as_str(),
            )
            .await
            .unwrap();
        assert_eq!(deferred["blocked"], json!(1));
        assert_eq!(deferred["pruned"], json!(0));
        assert!(files[0].path.exists());

        // Clear active stream -> re-preview -> live staging succeeds and is fully reversible.
        active_stream.store(false, Ordering::SeqCst);
        let p_clear = engine.execute_due_queue(Some(true)).await.unwrap();
        let staged = engine
            .execute_due_queue_reviewed(
                Some(false),
                p_clear["review_digest"].as_str(),
                p_clear["policy_digest"].as_str(),
            )
            .await
            .unwrap();
        assert_eq!(staged["pruned"], json!(1));
        assert!(!files[0].path.exists());

        let restored = engine
            .restore_recycled(&queued_live[0].id, Some(false))
            .await
            .unwrap();
        assert_eq!(restored["restored"], json!(1));
        assert_eq!(std::fs::read(&files[0].path).unwrap(), b"orig");
    }

    #[tokio::test]
    async fn guardian_offline_and_review_digest_block_stale_or_unverified_retention() {
        let (_dir, db, mut engine, root) = setup_engine().await;
        let (_item, files) =
            seed_item_with_files(&db, &root, "item-w02", &[("movie.mkv", b"retention-bytes")])
                .await;
        let mut cfg = engine.current_cfg();
        cfg.dry_run = false;
        engine.update_config(cfg.clone());
        let mut rule = create_rule(&engine, "rule-w02").await;
        rule.dry_run = false;
        engine.upsert_rule(rule.clone()).await.unwrap();

        let queued = engine.queue_candidates(&rule.id).await.unwrap();
        assert_eq!(queued.len(), 1);

        // 1. Offline Guardian marks evaluate_retention ineligible (Unknown) and blocks execution.
        let guardian_online = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let g_flag = Arc::clone(&guardian_online);
        engine = engine.with_guardian_available_check(Arc::new(move || {
            g_flag.load(std::sync::atomic::Ordering::SeqCst)
        }));
        let off_eval = engine
            .evaluate_retention(Some(30), Some(true))
            .await
            .unwrap();
        assert_eq!(off_eval.eligible_count, 0);
        assert_eq!(off_eval.blocked_by_safety_count, 1);
        assert_eq!(
            off_eval.decisions[0].disposition,
            monarr_core::SafetyDisposition::Unknown
        );
        let off_exec = engine.execute_due_queue_automated("test").await.unwrap();
        assert_eq!(off_exec["blocked"], json!(1));
        assert_eq!(off_exec["pruned"], json!(0));
        assert!(files[0].path.exists());

        // 2. Restore Guardian online -> unreviewed live execute refuses; preview binds principal & digests.
        guardian_online.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(engine.execute_due_queue(Some(false)).await.is_err());

        let preview = engine
            .execute_due_queue_for_principal(None, "bearer:alice", None, None, None)
            .await
            .unwrap();
        assert_eq!(preview["dry_run"], json!(true));
        let rd = preview["review_digest"].as_str().unwrap().to_string();
        let pd = preview["policy_digest"].as_str().unwrap().to_string();
        assert!(!rd.is_empty() && !pd.is_empty());

        // Wrong principal fails without consuming alice's receipt.
        let wrong_principal = engine
            .execute_due_queue_for_principal(Some(false), "bearer:bob", Some(&rd), Some(&pd), None)
            .await
            .unwrap_err();
        assert!(
            wrong_principal.to_string().contains("principal"),
            "{wrong_principal}"
        );
        assert!(files[0].path.exists());

        let stale_err = engine
            .execute_due_queue_for_principal(
                Some(false),
                "bearer:alice",
                Some("stale-digest"),
                Some(&pd),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            stale_err.to_string().contains("review_digest"),
            "{stale_err}"
        );
        assert!(files[0].path.exists());

        let applied = engine
            .execute_due_queue_for_principal(
                Some(false),
                "bearer:alice",
                Some(&rd),
                Some(&pd),
                None,
            )
            .await
            .unwrap();
        assert_eq!(applied["pruned"], json!(1));
        assert!(!files[0].path.exists());

        // Single-use replay rejected.
        let replay_err = engine
            .execute_due_queue_for_principal(
                Some(false),
                "bearer:alice",
                Some(&rd),
                Some(&pd),
                None,
            )
            .await
            .unwrap_err();
        assert!(replay_err.to_string().contains("consumed"), "{replay_err}");
    }

    #[tokio::test]
    async fn p16e_plex_preview_restriction_holds_live_stage_while_non_plex_stages_and_restores_exact_bytes(
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (_dir, db, mut engine, library_dir) = setup_engine().await;
        let payload = b"disposable-staging-exact-bytes-p16e";
        let (_item, files) = seed_item_with_files(
            &db,
            &library_dir,
            "item-p16e-disposable",
            &[("disposable.mkv", payload)],
        )
        .await;
        let mut cfg = engine.current_cfg();
        cfg.dry_run = false;
        engine.update_config(cfg);
        let mut rule = create_rule(&engine, "rule-p16e-disposable").await;
        rule.dry_run = false;
        engine.upsert_rule(rule.clone()).await.unwrap();

        let queued = engine.queue_candidates(&rule.id).await.unwrap();
        assert_eq!(queued.len(), 1);

        // 1) Plex preview restriction active: even with dry_run=false + valid review digests,
        //    staging is hard-held in preview and original bytes stay untouched on disk.
        let plex_preview_restricted = Arc::new(AtomicBool::new(true));
        let plex_flag = Arc::clone(&plex_preview_restricted);
        engine =
            engine.with_staging_preview_check(Arc::new(move || plex_flag.load(Ordering::SeqCst)));

        let preview = engine.execute_due_queue(Some(true)).await.unwrap();
        let rd = preview["review_digest"].as_str().unwrap().to_string();
        let pd = preview["policy_digest"].as_str().unwrap().to_string();
        let held_preview = engine
            .execute_due_queue_reviewed(Some(false), Some(&rd), Some(&pd))
            .await
            .unwrap();
        assert_eq!(held_preview["dry_run"], json!(true));
        assert_eq!(held_preview["pruned"], json!(0));
        assert_eq!(held_preview["would_prune"], json!(1));
        assert!(files[0].path.exists());
        assert_eq!(std::fs::read(&files[0].path).unwrap(), payload);

        // 2) Independently satisfied non-Plex source (restriction cleared): fresh preview receipt
        //    stages reversibly on disposable storage (no permanent unlink/purge) and restores once.
        plex_preview_restricted.store(false, Ordering::SeqCst);
        let preview_live = engine.execute_due_queue(Some(true)).await.unwrap();
        let staged = engine
            .execute_due_queue_reviewed(
                Some(false),
                preview_live["review_digest"].as_str(),
                preview_live["policy_digest"].as_str(),
            )
            .await
            .unwrap();
        assert_eq!(staged["pruned"], json!(1));
        assert!(!files[0].path.exists());

        let restored = engine
            .restore_recycled(&queued[0].id, Some(false))
            .await
            .unwrap();
        assert_eq!(restored["status"], json!("restored"));
        assert_eq!(restored["restored"], json!(1));
        assert_eq!(restored["retention_opt_out"], json!(true));
        assert_eq!(std::fs::read(&files[0].path).unwrap(), payload);

        // Idempotent second restore preserves bytes and does not fail or double-mutate.
        let retry_restore = engine
            .restore_recycled(&queued[0].id, Some(false))
            .await
            .unwrap();
        assert_eq!(retry_restore["status"], json!("restored"));
        assert_eq!(std::fs::read(&files[0].path).unwrap(), payload);
    }

    #[tokio::test]
    async fn as12_as57_protects_processing_partial_and_normalized_requests_and_allows_dry_run_restore(
    ) {
        let (_dir, db, engine, lib) = setup_engine().await;
        let old = Utc::now() - ChronoDuration::days(400);
        let fresh = Utc::now();

        let seed_movie =
            |id: String, ext: String, updated_at: chrono::DateTime<Utc>, path: PathBuf| {
                let db = db.clone();
                async move {
                    let bytes = format!("data-{id}");
                    std::fs::write(&path, bytes.as_bytes()).unwrap();
                    let meta = std::fs::metadata(&path).unwrap();
                    db.upsert_catalog_item(&CatalogItem {
                        id: id.clone(),
                        kind: MediaKind::Movie,
                        title: format!("Movie {id}"),
                        year: Some(2024),
                        external_id: Some(ext),
                        monitored: true,
                        quality_profile: "default".into(),
                        root_path: path.parent().unwrap().to_path_buf(),
                        status: "available".into(),
                        metadata_json: json!({}),
                        created_at: old,
                        updated_at,
                    })
                    .await
                    .unwrap();
                    let mut mf = MediaFileEntry::discovered(&id, path, &meta);
                    mf.id = format!("mf-{id}");
                    db.insert_media_file(&mf).await.unwrap();
                }
            };

        // 1) Protected via 'partially_available' request linked by catalog_item_id.
        seed_movie(
            "m-part".into(),
            "tmdb:101".into(),
            old,
            lib.join("part.mkv"),
        )
        .await;
        // 2) Protected via unlinked 'processing' request with "tmdb:550" vs catalog "550".
        seed_movie("m-norm".into(), "550".into(), old, lib.join("norm.mkv")).await;
        // 3) Recently updated item with 400d-old watch event must NOT be proposed.
        seed_movie(
            "m-fresh".into(),
            "tmdb:202".into(),
            fresh,
            lib.join("fresh.mkv"),
        )
        .await;
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO media_requests (id, kind, title, external_id, requested_by, status, catalog_item_id, created_at, updated_at)
                 VALUES ('r-part', 'movie', 'Part', 'tmdb:101', 'alice', 'partially_available', 'm-part', ?1, ?1)",
                [old.to_rfc3339()],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO media_requests (id, kind, title, external_id, requested_by, status, catalog_item_id, created_at, updated_at)
                 VALUES ('r-norm', 'movie', 'Norm', 'tmdb:550', 'alice', 'processing', NULL, ?1, ?1)",
                [old.to_rfc3339()],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO watch_events (id, catalog_item_id, media_file_id, profile_name, position_secs, duration_secs, completed, watched_at)
                 VALUES ('we-1', 'm-fresh', 'mf-m-fresh', 'default', 3600.0, 3600.0, 1, ?1)",
                [old.to_rfc3339()],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();

        let mut cfg = engine.current_cfg();
        cfg.dry_run = true;
        cfg.auto_execute_due = false;
        engine.update_config(cfg);
        let rule = create_rule(&engine, "rule-as12").await;
        let queued = engine.queue_candidates(&rule.id).await.unwrap();
        assert!(
            queued.is_empty(),
            "expected all 3 items protected/skipped, got {queued:?}"
        );
    }
}
