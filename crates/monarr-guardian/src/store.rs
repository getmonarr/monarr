use chrono::{DateTime, Duration, Utc};
use monarr_core::config::GuardianConfig;
use monarr_core::{DeletePolicy, MediaKind, MonarrError, Result};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerRuleRecord {
    #[serde(default)]
    pub id: String,
    pub tracker_domain: String,
    pub display_name: String,
    #[serde(default)]
    pub tracker_tag: Option<String>,
    pub min_seed_hours: f64,
    pub min_ratio: f64,
    #[serde(default)]
    pub max_seed_days: Option<f64>,
    #[serde(default)]
    pub max_ratio: Option<f64>,
    #[serde(default)]
    pub max_inactive_days: Option<f64>,
    pub enforce_hnr: bool,
    pub protect_bonus_points: bool,
    pub delete_policy: DeletePolicy,
    pub priority: i32,
    pub enabled: bool,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareLimitRuleRecord {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub priority: i32,
    pub enabled: bool,
    #[serde(default)]
    pub include_categories: Vec<String>,
    #[serde(default)]
    pub exclude_categories: Vec<String>,
    #[serde(default)]
    pub include_all_tags: Vec<String>,
    #[serde(default)]
    pub include_any_tags: Vec<String>,
    #[serde(default)]
    pub exclude_tags: Vec<String>,
    #[serde(default)]
    pub tracker_domains: Vec<String>,
    #[serde(default)]
    pub max_ratio: Option<f64>,
    #[serde(default)]
    pub max_seeding_time_mins: Option<i64>,
    #[serde(default)]
    pub max_inactive_time_mins: Option<i64>,
    pub min_seeding_time_mins: i64,
    #[serde(default)]
    pub limit_upload_speed_kib: Option<i64>,
    pub cleanup: bool,
    #[serde(default)]
    pub delete_hardlinked: bool,
    pub resume_torrent_after_change: bool,
    pub add_group_to_tag: bool,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AutomationMatcher {
    pub categories: Vec<String>,
    pub exclude_categories: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub tracker_pattern: Option<String>,
    pub path_prefix: Option<String>,
    pub min_age_secs: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AutomationAction {
    pub add_tag: Option<String>,
    pub remove_tag_when_unmatched: bool,
    pub set_category: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationRuleRecord {
    pub id: String,
    pub name: String,
    pub rule_kind: String,
    pub enabled: bool,
    pub priority: i32,
    #[serde(default)]
    pub matcher: AutomationMatcher,
    #[serde(default)]
    pub action: AutomationAction,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GuardianRuleSet {
    pub tracker_rules: Vec<TrackerRuleRecord>,
    pub share_limit_rules: Vec<ShareLimitRuleRecord>,
    pub automation_rules: Vec<AutomationRuleRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanRecycleRecord {
    pub id: String,
    pub original_path: PathBuf,
    #[serde(default)]
    pub staged_path: Option<PathBuf>,
    pub dev: u64,
    pub ino: u64,
    pub size_bytes: u64,
    pub nlink_at_scan: u64,
    pub state: String,
    pub first_seen_at: DateTime<Utc>,
    #[serde(default)]
    pub staged_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub purge_after: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanuperrAuditRecord {
    pub id: String,
    pub info_hash: String,
    pub release_title: String,
    #[serde(default)]
    pub category: Option<String>,
    pub verdict: String,
    pub action_taken: String,
    pub dry_run: bool,
    pub blocklisted: bool,
    pub retry_emitted: bool,
    pub reason: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct AtomicBlocklistRequest {
    pub info_hash: String,
    pub release_title: String,
    pub reason: String,
    pub catalog_item_id: Option<String>,
    pub node_ids: Vec<String>,
    pub indexer: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AtomicBlocklistOutcome {
    pub bindings_updated: usize,
    pub inserted_blocklist_entry: bool,
    pub inserted_grab_history: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TransferCatalogContext {
    pub catalog_item_id: Option<String>,
    pub node_ids: Vec<String>,
    pub kind: Option<MediaKind>,
    pub indexer_id: Option<String>,
    pub release_title: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ProtectedInodeContext {
    pub library_paths: HashSet<PathBuf>,
    pub library_inodes: HashSet<(u64, u64)>,
    pub shared_inodes: HashSet<(u64, u64)>,
    pub crossseed_paths: HashSet<PathBuf>,
    pub crossseed_hashes: HashSet<String>,
    pub inode_count: u64,
}

#[derive(Clone)]
pub struct GuardianStore {
    db: Database,
}

impl GuardianStore {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    pub fn database(&self) -> &Database {
        &self.db
    }

    pub async fn load_rule_set(&self) -> Result<GuardianRuleSet> {
        self.db
            .with_conn(|conn| {
                let tracker_rules = Self::query_tracker_rules(conn)?;
                let share_limit_rules = Self::query_share_limit_rules(conn)?;
                let automation_rules = Self::query_automation_rules(conn)?;
                Ok(GuardianRuleSet {
                    tracker_rules,
                    share_limit_rules,
                    automation_rules,
                })
            })
            .await
    }

    pub async fn seed_from_config(&self, cfg: &GuardianConfig) -> Result<()> {
        let cfg_clone = cfg.clone();
        self.db
            .with_conn(move |conn| {
                let now = Utc::now().to_rfc3339();
                let tx = conn
                    .unchecked_transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                {
                    let mut stmt = tx
                        .prepare_cached(
                            "INSERT OR IGNORE INTO guardian_tracker_rules (
                                id, tracker_domain, display_name, tracker_tag,
                                min_seed_hours, min_ratio, max_seed_days, max_ratio, max_inactive_days,
                                enforce_hnr, protect_bonus_points, delete_policy, priority, enabled, updated_at
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;

                    for (idx, tr) in cfg_clone.tracker_rules.iter().enumerate() {
                        let domain = tr.tracker_domain.trim().to_ascii_lowercase();
                        if domain.is_empty() {
                            continue;
                        }
                        let id = format!("cfg-{domain}");
                        let dp = delete_policy_to_str(
                            tr.delete_policy.unwrap_or(cfg_clone.default_delete_policy),
                        );
                        stmt.execute(params![
                            id,
                            domain,
                            tr.tracker_domain.trim(),
                            Option::<String>::None,
                            tr.min_seed_hours,
                            tr.min_ratio,
                            tr.max_seed_days,
                            Option::<f64>::None,
                            Option::<f64>::None,
                            i64::from(cfg_clone.enforce_hnr),
                            i64::from(tr.bonus_point_keep),
                            dp,
                            (idx as i32) + 10,
                            1i64,
                            now,
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                }

                if cfg_clone.tag_nohardlinks_enabled {
                    let existing_nohl: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM guardian_automation_rules WHERE rule_kind = 'no_hardlinks'",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if existing_nohl == 0 {
                        let matcher = AutomationMatcher {
                            categories: cfg_clone.nohardlinks_categories.clone(),
                            exclude_categories: vec!["cross-seed".into()],
                            exclude_tags: cfg_clone.protected_tags.clone(),
                            ..Default::default()
                        };
                        let action = AutomationAction {
                            add_tag: Some(cfg_clone.nohardlinks_tag.clone()),
                            remove_tag_when_unmatched: true,
                            set_category: None,
                        };
                        tx.execute(
                            "INSERT OR IGNORE INTO guardian_automation_rules (
                                id, name, rule_kind, enabled, priority, matcher_json, action_json, updated_at
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                            params![
                                "preset-nohl",
                                "tag_nohardlinks",
                                "no_hardlinks",
                                1i64,
                                10i32,
                                encode_automation_matcher(&matcher),
                                encode_automation_action(&action),
                                now,
                            ],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn list_tracker_rules(&self) -> Result<Vec<TrackerRuleRecord>> {
        self.db
            .with_conn(|conn| Self::query_tracker_rules(conn))
            .await
    }

    pub async fn upsert_tracker_rule(&self, rule: &TrackerRuleRecord) -> Result<()> {
        let r = rule.clone();
        self.db
            .with_conn(move |conn| {
                let domain = r.tracker_domain.trim().to_ascii_lowercase();
                if domain.is_empty() {
                    return Err(MonarrError::Config(
                        "tracker_domain must not be empty".into(),
                    ));
                }
                let id = if r.id.trim().is_empty() {
                    format!("trk-{}", stable_slug(&domain))
                } else {
                    r.id.trim().to_string()
                };
                conn.execute(
                    "INSERT INTO guardian_tracker_rules (
                        id, tracker_domain, display_name, tracker_tag,
                        min_seed_hours, min_ratio, max_seed_days, max_ratio, max_inactive_days,
                        enforce_hnr, protect_bonus_points, delete_policy, priority, enabled, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                     ON CONFLICT(tracker_domain) DO UPDATE SET
                        display_name = excluded.display_name,
                        tracker_tag = excluded.tracker_tag,
                        min_seed_hours = excluded.min_seed_hours,
                        min_ratio = excluded.min_ratio,
                        max_seed_days = excluded.max_seed_days,
                        max_ratio = excluded.max_ratio,
                        max_inactive_days = excluded.max_inactive_days,
                        enforce_hnr = excluded.enforce_hnr,
                        protect_bonus_points = excluded.protect_bonus_points,
                        delete_policy = excluded.delete_policy,
                        priority = excluded.priority,
                        enabled = excluded.enabled,
                        updated_at = excluded.updated_at",
                    params![
                        id,
                        domain,
                        r.display_name.trim(),
                        r.tracker_tag.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                        r.min_seed_hours,
                        r.min_ratio,
                        r.max_seed_days,
                        r.max_ratio,
                        r.max_inactive_days,
                        i64::from(r.enforce_hnr),
                        i64::from(r.protect_bonus_points),
                        delete_policy_to_str(r.delete_policy),
                        r.priority,
                        i64::from(r.enabled),
                        r.updated_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn delete_tracker_rule(&self, id: &str) -> Result<usize> {
        let id_s = id.trim().to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "DELETE FROM guardian_tracker_rules WHERE id = ?1 OR tracker_domain = ?1",
                    params![id_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn list_share_limit_rules(&self) -> Result<Vec<ShareLimitRuleRecord>> {
        self.db
            .with_conn(|conn| Self::query_share_limit_rules(conn))
            .await
    }

    pub async fn upsert_share_limit_rule(&self, rule: &ShareLimitRuleRecord) -> Result<()> {
        let r = rule.clone();
        self.db
            .with_conn(move |conn| {
                let name = r.name.trim().to_string();
                if name.is_empty() {
                    return Err(MonarrError::Config(
                        "share limit rule name must not be empty".into(),
                    ));
                }
                let id = if r.id.trim().is_empty() {
                    format!("sl-{}", stable_slug(&name))
                } else {
                    r.id.trim().to_string()
                };
                conn.execute(
                    "INSERT INTO guardian_share_limit_rules (
                        id, name, priority, enabled,
                        include_categories_json, exclude_categories_json,
                        include_all_tags_json, include_any_tags_json, exclude_tags_json,
                        tracker_domains_json, max_ratio, max_seeding_time_mins,
                        max_inactive_time_mins, min_seeding_time_mins, limit_upload_speed_kib,
                        cleanup, resume_torrent_after_change, add_group_to_tag, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
                     ON CONFLICT(name) DO UPDATE SET
                        priority = excluded.priority,
                        enabled = excluded.enabled,
                        include_categories_json = excluded.include_categories_json,
                        exclude_categories_json = excluded.exclude_categories_json,
                        include_all_tags_json = excluded.include_all_tags_json,
                        include_any_tags_json = excluded.include_any_tags_json,
                        exclude_tags_json = excluded.exclude_tags_json,
                        tracker_domains_json = excluded.tracker_domains_json,
                        max_ratio = excluded.max_ratio,
                        max_seeding_time_mins = excluded.max_seeding_time_mins,
                        max_inactive_time_mins = excluded.max_inactive_time_mins,
                        min_seeding_time_mins = excluded.min_seeding_time_mins,
                        limit_upload_speed_kib = excluded.limit_upload_speed_kib,
                        cleanup = excluded.cleanup,
                        resume_torrent_after_change = excluded.resume_torrent_after_change,
                        add_group_to_tag = excluded.add_group_to_tag,
                        updated_at = excluded.updated_at",
                    params![
                        id,
                        name,
                        r.priority,
                        i64::from(r.enabled),
                        encode_string_array(&r.include_categories),
                        encode_string_array(&r.exclude_categories),
                        encode_string_array(&r.include_all_tags),
                        encode_string_array(&r.include_any_tags),
                        encode_string_array(&r.exclude_tags),
                        encode_string_array(&r.tracker_domains),
                        r.max_ratio,
                        r.max_seeding_time_mins,
                        r.max_inactive_time_mins,
                        r.min_seeding_time_mins,
                        r.limit_upload_speed_kib,
                        i64::from(r.cleanup),
                        i64::from(r.resume_torrent_after_change),
                        i64::from(r.add_group_to_tag),
                        r.updated_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn delete_share_limit_rule(&self, id: &str) -> Result<usize> {
        let id_s = id.trim().to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "DELETE FROM guardian_share_limit_rules WHERE id = ?1 OR name = ?1",
                    params![id_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn list_automation_rules(&self) -> Result<Vec<AutomationRuleRecord>> {
        self.db
            .with_conn(|conn| Self::query_automation_rules(conn))
            .await
    }

    pub async fn upsert_automation_rule(&self, rule: &AutomationRuleRecord) -> Result<()> {
        let r = rule.clone();
        self.db
            .with_conn(move |conn| {
                let name = r.name.trim().to_string();
                if name.is_empty() {
                    return Err(MonarrError::Config(
                        "automation rule name must not be empty".into(),
                    ));
                }
                let id = if r.id.trim().is_empty() {
                    format!("auto-{}", stable_slug(&name))
                } else {
                    r.id.trim().to_string()
                };
                conn.execute(
                    "INSERT INTO guardian_automation_rules (
                        id, name, rule_kind, enabled, priority, matcher_json, action_json, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(name) DO UPDATE SET
                        rule_kind = excluded.rule_kind,
                        enabled = excluded.enabled,
                        priority = excluded.priority,
                        matcher_json = excluded.matcher_json,
                        action_json = excluded.action_json,
                        updated_at = excluded.updated_at",
                    params![
                        id,
                        name,
                        r.rule_kind.trim(),
                        i64::from(r.enabled),
                        r.priority,
                        encode_automation_matcher(&r.matcher),
                        encode_automation_action(&r.action),
                        r.updated_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn delete_automation_rule(&self, id: &str) -> Result<usize> {
        let id_s = id.trim().to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "DELETE FROM guardian_automation_rules WHERE id = ?1 OR name = ?1",
                    params![id_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn upsert_orphan_detected_batch(
        &self,
        rows: &[OrphanRecycleRecord],
    ) -> Result<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        let batch = rows.to_vec();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .unchecked_transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                {
                    let mut stmt = tx
                        .prepare_cached(
                            "INSERT INTO guardian_orphan_recycle (
                                id, original_path, staged_path, dev, ino, size_bytes,
                                nlink_at_scan, state, first_seen_at, staged_at, purge_after, updated_at
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                             ON CONFLICT(original_path) DO UPDATE SET
                                dev = excluded.dev,
                                ino = excluded.ino,
                                size_bytes = excluded.size_bytes,
                                nlink_at_scan = excluded.nlink_at_scan,
                                state = CASE
                                    WHEN guardian_orphan_recycle.state IN ('staged', 'purged') THEN guardian_orphan_recycle.state
                                    ELSE 'detected'
                                END,
                                updated_at = excluded.updated_at",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in &batch {
                        stmt.execute(params![
                            r.id,
                            r.original_path.to_string_lossy().as_ref(),
                            r.staged_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                            r.dev as i64,
                            r.ino as i64,
                            r.size_bytes as i64,
                            r.nlink_at_scan as i64,
                            r.state,
                            r.first_seen_at.to_rfc3339(),
                            r.staged_at.map(|d| d.to_rfc3339()),
                            r.purge_after.map(|d| d.to_rfc3339()),
                            r.updated_at.to_rfc3339(),
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(batch.len())
            })
            .await
    }

    pub async fn list_orphan_recycle(
        &self,
        state: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<OrphanRecycleRecord>> {
        let state_filter = state.map(ToOwned::to_owned);
        let lim = i64::try_from(limit.clamp(1, 1000)).unwrap_or(100);
        let off = i64::try_from(offset).unwrap_or(0);
        self.db
            .with_conn(move |conn| {
                let sql = if state_filter.is_some() {
                    "SELECT id, original_path, staged_path, dev, ino, size_bytes,
                            nlink_at_scan, state, first_seen_at, staged_at, purge_after, updated_at
                     FROM guardian_orphan_recycle
                     WHERE state = ?1
                     ORDER BY first_seen_at ASC
                     LIMIT ?2 OFFSET ?3"
                } else {
                    "SELECT id, original_path, staged_path, dev, ino, size_bytes,
                            nlink_at_scan, state, first_seen_at, staged_at, purge_after, updated_at
                     FROM guardian_orphan_recycle
                     ORDER BY updated_at DESC
                     LIMIT ?1 OFFSET ?2"
                };
                let mut stmt = conn
                    .prepare(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = if let Some(st) = state_filter {
                    stmt.query_map(params![st, lim, off], map_orphan_row)
                } else {
                    stmt.query_map(params![lim, off], map_orphan_row)
                }
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn get_orphan_recycle(&self, id: &str) -> Result<Option<OrphanRecycleRecord>> {
        let id_s = id.to_string();
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT id, original_path, staged_path, dev, ino, size_bytes,
                            nlink_at_scan, state, first_seen_at, staged_at, purge_after, updated_at
                     FROM guardian_orphan_recycle WHERE id = ?1",
                    params![id_s],
                    map_orphan_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn mark_orphan_staged(
        &self,
        id: &str,
        staged_path: &Path,
        staged_at: DateTime<Utc>,
        purge_after: DateTime<Utc>,
    ) -> Result<()> {
        let id_s = id.to_string();
        let staged_s = staged_path.to_string_lossy().to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE guardian_orphan_recycle
                     SET staged_path = ?2, state = 'staged', staged_at = ?3,
                         purge_after = ?4, updated_at = ?3
                     WHERE id = ?1",
                    params![
                        id_s,
                        staged_s,
                        staged_at.to_rfc3339(),
                        purge_after.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn mark_orphan_restored(&self, id: &str) -> Result<()> {
        let id_s = id.to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE guardian_orphan_recycle
                     SET state = 'restored', staged_path = NULL, purge_after = NULL, updated_at = ?2
                     WHERE id = ?1",
                    params![id_s, Utc::now().to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn mark_orphan_purged(&self, id: &str) -> Result<()> {
        let id_s = id.to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE guardian_orphan_recycle
                     SET state = 'purged', updated_at = ?2
                     WHERE id = ?1",
                    params![id_s, Utc::now().to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn list_expired_staged_orphans(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<OrphanRecycleRecord>> {
        let now_s = now.to_rfc3339();
        let lim = i64::try_from(limit.clamp(1, 1000)).unwrap_or(100);
        self.db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, original_path, staged_path, dev, ino, size_bytes,
                                nlink_at_scan, state, first_seen_at, staged_at, purge_after, updated_at
                         FROM guardian_orphan_recycle
                         WHERE state = 'staged' AND purge_after IS NOT NULL AND purge_after <= ?1
                         ORDER BY purge_after ASC
                         LIMIT ?2",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![now_s, lim], map_orphan_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn record_cleanuperr_audit_batch(
        &self,
        rows: &[CleanuperrAuditRecord],
        retention_days: u32,
    ) -> Result<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        let batch = rows.to_vec();
        self.db
            .with_conn(move |conn| {
                let cutoff =
                    (Utc::now() - Duration::days(i64::from(retention_days.max(1)))).to_rfc3339();
                let tx = conn
                    .unchecked_transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                {
                    let mut stmt = tx
                        .prepare_cached(
                            "INSERT INTO cleanuperr_audit_log (
                                id, info_hash, release_title, category, verdict, action_taken,
                                dry_run, blocklisted, retry_emitted, reason, created_at
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in &batch {
                        stmt.execute(params![
                            r.id,
                            r.info_hash.to_ascii_lowercase(),
                            r.release_title,
                            r.category,
                            r.verdict,
                            r.action_taken,
                            i64::from(r.dry_run),
                            i64::from(r.blocklisted),
                            i64::from(r.retry_emitted),
                            r.reason,
                            r.created_at.to_rfc3339(),
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                }
                tx.execute(
                    "DELETE FROM cleanuperr_audit_log WHERE created_at < ?1",
                    params![cutoff],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(batch.len())
            })
            .await
    }

    pub async fn list_cleanuperr_audit_log(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<CleanuperrAuditRecord>> {
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(100);
        let off = i64::try_from(offset).unwrap_or(0);
        self.db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, info_hash, release_title, category, verdict, action_taken,
                                dry_run, blocklisted, retry_emitted, reason, created_at
                         FROM cleanuperr_audit_log
                         ORDER BY created_at DESC
                         LIMIT ?1 OFFSET ?2",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![lim, off], |row| {
                        let created_s: String = row.get(10)?;
                        Ok(CleanuperrAuditRecord {
                            id: row.get(0)?,
                            info_hash: row.get(1)?,
                            release_title: row.get(2)?,
                            category: row.get(3)?,
                            verdict: row.get(4)?,
                            action_taken: row.get(5)?,
                            dry_run: row.get::<_, i64>(6)? != 0,
                            blocklisted: row.get::<_, i64>(7)? != 0,
                            retry_emitted: row.get::<_, i64>(8)? != 0,
                            reason: row.get(9)?,
                            created_at: parse_rfc3339(&created_s),
                        })
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
    }

    /// Single-owner atomic blocklist write executed inside one SQLite WAL transaction:
    /// 1. Marks matching `transfer_bindings` rows as `blocklisted = 1`.
    /// 2. Inserts an idempotent row into `blocklist_entries` (deduped on `info_hash`).
    /// 3. Appends `grab_history` outcome `'blocklisted'` when `catalog_item_id` is known.
    pub async fn atomic_blocklist_transfer(
        &self,
        req: &AtomicBlocklistRequest,
    ) -> Result<AtomicBlocklistOutcome> {
        let req_c = req.clone();
        self.db
            .with_conn(move |conn| {
                let ih = req_c.info_hash.trim().to_ascii_lowercase();
                let now_s = Utc::now().to_rfc3339();
                let tx = conn
                    .unchecked_transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let bindings_updated = tx
                    .execute(
                        "UPDATE transfer_bindings
                         SET blocklisted = 1, state = 'blocklisted', blocklist_reason = ?2, updated_at = ?3
                         WHERE LOWER(info_hash) = ?1",
                        params![ih, req_c.reason, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let already_present: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM blocklist_entries WHERE LOWER(info_hash) = ?1",
                        params![ih],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let mut inserted_blocklist_entry = false;
                if already_present == 0 {
                    let bl_id = format!("bl-cleanuperr-{}", stable_slug(&ih));
                    let node_ids_json = encode_string_array(&req_c.node_ids);
                    tx.execute(
                        "INSERT INTO blocklist_entries (
                            id, catalog_item_id, node_ids_json, source_title, info_hash,
                            protocol, indexer, quality_json, languages_json, message, created_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, 'torrent', ?6, '{}', '[]', ?7, ?8)
                         ON CONFLICT(id) DO NOTHING",
                        params![
                            bl_id,
                            req_c.catalog_item_id,
                            node_ids_json,
                            req_c.release_title,
                            ih,
                            req_c.indexer,
                            req_c.reason,
                            now_s,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    inserted_blocklist_entry = true;
                }

                let mut inserted_grab_history = false;
                if let Some(ref item_id) = req_c.catalog_item_id {
                    let gh_id = format!("gh-bl-{}-{}", stable_slug(&ih), Utc::now().timestamp_nanos_opt().unwrap_or(0));
                    let first_node = req_c.node_ids.first().cloned();
                    tx.execute(
                        "INSERT INTO grab_history (
                            id, indexer_id, catalog_item_id, node_id, info_hash,
                            release_title, score, outcome, reason, created_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 'blocklisted', ?7, ?8)",
                        params![
                            gh_id,
                            req_c.indexer.clone().unwrap_or_else(|| "cleanuperr".into()),
                            item_id,
                            first_node,
                            ih,
                            req_c.release_title,
                            req_c.reason,
                            now_s,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    inserted_grab_history = true;
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                Ok(AtomicBlocklistOutcome {
                    bindings_updated,
                    inserted_blocklist_entry,
                    inserted_grab_history,
                })
            })
            .await
    }

    pub async fn resolve_transfer_catalog_context(
        &self,
        info_hash: &str,
    ) -> Result<TransferCatalogContext> {
        let ih = info_hash.trim().to_ascii_lowercase();
        self.db
            .with_conn(move |conn| {
                let row = conn
                    .query_row(
                        "SELECT tb.catalog_item_id, tb.node_ids_json, tb.indexer_id, tb.release_title, ci.kind
                         FROM transfer_bindings tb
                         LEFT JOIN catalog_items ci ON ci.id = tb.catalog_item_id
                         WHERE LOWER(tb.info_hash) = ?1
                         ORDER BY tb.updated_at DESC
                         LIMIT 1",
                        params![ih],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, Option<String>>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, Option<String>>(4)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let Some((item_id, node_ids_json, indexer_id, release_title, kind_s)) = row else {
                    return Ok(TransferCatalogContext::default());
                };
                let kind = kind_s.and_then(|s| parse_media_kind(&s));
                Ok(TransferCatalogContext {
                    catalog_item_id: Some(item_id),
                    node_ids: decode_string_array(&node_ids_json),
                    kind,
                    indexer_id,
                    release_title: if release_title.trim().is_empty() {
                        None
                    } else {
                        Some(release_title)
                    },
                })
            })
            .await
    }

    pub async fn load_protected_inode_context(&self) -> Result<ProtectedInodeContext> {
        self.db
            .with_conn(|conn| {
                let mut ctx = ProtectedInodeContext::default();

                {
                    let mut stmt = conn
                        .prepare("SELECT path, dev, ino FROM media_files WHERE superseded = 0")
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                            ))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for row in rows {
                        let (path_s, dev, ino) =
                            row.map_err(|e| MonarrError::Database(e.to_string()))?;
                        ctx.library_paths.insert(PathBuf::from(path_s));
                        if ino > 0 {
                            ctx.library_inodes.insert((dev.max(0) as u64, ino as u64));
                        }
                    }
                }

                {
                    let mut stmt = conn
                        .prepare(
                            "SELECT source_info_hash, candidate_info_hash, link_path, source_path
                             FROM crossseed_records",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, Option<String>>(3)?,
                            ))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for row in rows {
                        let (src_h, cand_h, link_p, src_p) =
                            row.map_err(|e| MonarrError::Database(e.to_string()))?;
                        if !src_h.trim().is_empty() {
                            ctx.crossseed_hashes.insert(src_h.trim().to_ascii_lowercase());
                        }
                        if !cand_h.trim().is_empty() {
                            ctx.crossseed_hashes.insert(cand_h.trim().to_ascii_lowercase());
                        }
                        if !link_p.trim().is_empty() {
                            ctx.crossseed_paths.insert(PathBuf::from(link_p));
                        }
                        if let Some(sp) = src_p.filter(|s| !s.trim().is_empty()) {
                            ctx.crossseed_paths.insert(PathBuf::from(sp));
                        }
                    }
                }

                {
                    let inode_count: i64 = conn
                        .query_row("SELECT COUNT(*) FROM inode_index", [], |r| r.get(0))
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    ctx.inode_count = inode_count.max(0) as u64;

                    let mut stmt = conn
                        .prepare(
                            "SELECT dev, ino FROM inode_index WHERE nlink > 1
                             UNION
                             SELECT dev, ino FROM inode_index GROUP BY dev, ino HAVING COUNT(*) > 1",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for row in rows {
                        let (dev, ino) = row.map_err(|e| MonarrError::Database(e.to_string()))?;
                        if ino > 0 {
                            ctx.shared_inodes.insert((dev.max(0) as u64, ino as u64));
                        }
                    }
                }

                Ok(ctx)
            })
            .await
    }

    pub async fn load_kv_timestamps(&self, key: &str) -> Result<BTreeMap<String, DateTime<Utc>>> {
        let k = key.to_string();
        self.db
            .with_conn(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT value_json FROM kv_settings WHERE key = ?1",
                        params![k],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(raw.map(|s| decode_timestamp_map(&s)).unwrap_or_default())
            })
            .await
    }

    pub async fn save_kv_timestamps(
        &self,
        key: &str,
        map: &BTreeMap<String, DateTime<Utc>>,
    ) -> Result<()> {
        let k = key.to_string();
        let encoded = encode_timestamp_map(map);
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO kv_settings (key, value_json, updated_at)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                        value_json = excluded.value_json,
                        updated_at = excluded.updated_at",
                    params![k, encoded, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn load_cleanuperr_strikes(&self) -> Result<crate::cleanuperr::StrikeCounter> {
        self.db
            .with_conn(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT value_json FROM kv_settings WHERE key = ?1",
                        params!["guardian.cleanuperr_strikes"],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut counter = raw
                    .and_then(|s| {
                        match serde_json::from_str::<crate::cleanuperr::StrikeCounter>(&s) {
                            Ok(c) => Some(c),
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    "failed to decode guardian.cleanuperr_strikes; resetting"
                                );
                                None
                            }
                        }
                    })
                    .unwrap_or_default();
                counter.enforce_entry_cap();
                Ok(counter)
            })
            .await
    }

    pub async fn save_cleanuperr_strikes(
        &self,
        strikes: &crate::cleanuperr::StrikeCounter,
    ) -> Result<()> {
        let mut bounded = strikes.clone();
        bounded.enforce_entry_cap();
        let encoded = serde_json::to_string(&bounded)
            .map_err(|e| MonarrError::Internal(format!("serialize cleanuperr strikes: {e}")))?;
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO kv_settings (key, value_json, updated_at)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                        value_json = excluded.value_json,
                        updated_at = excluded.updated_at",
                    params!["guardian.cleanuperr_strikes", encoded, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    fn query_tracker_rules(
        conn: &monarr_db::rusqlite::Connection,
    ) -> Result<Vec<TrackerRuleRecord>> {
        let mut stmt = conn
            .prepare(
                "SELECT id, tracker_domain, display_name, tracker_tag,
                        min_seed_hours, min_ratio, max_seed_days, max_ratio, max_inactive_days,
                        enforce_hnr, protect_bonus_points, delete_policy, priority, enabled, updated_at
                 FROM guardian_tracker_rules
                 ORDER BY priority ASC, tracker_domain ASC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                let dp_s: String = row.get(11)?;
                let up_s: String = row.get(14)?;
                Ok(TrackerRuleRecord {
                    id: row.get(0)?,
                    tracker_domain: row.get(1)?,
                    display_name: row.get(2)?,
                    tracker_tag: row.get(3)?,
                    min_seed_hours: row.get(4)?,
                    min_ratio: row.get(5)?,
                    max_seed_days: row.get(6)?,
                    max_ratio: row.get(7)?,
                    max_inactive_days: row.get(8)?,
                    enforce_hnr: row.get::<_, i64>(9)? != 0,
                    protect_bonus_points: row.get::<_, i64>(10)? != 0,
                    delete_policy: parse_delete_policy(&dp_s),
                    priority: row.get(12)?,
                    enabled: row.get::<_, i64>(13)? != 0,
                    updated_at: parse_rfc3339(&up_s),
                })
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    }

    fn query_share_limit_rules(
        conn: &monarr_db::rusqlite::Connection,
    ) -> Result<Vec<ShareLimitRuleRecord>> {
        let mut stmt = conn
            .prepare(
                "SELECT id, name, priority, enabled,
                        include_categories_json, exclude_categories_json,
                        include_all_tags_json, include_any_tags_json, exclude_tags_json,
                        tracker_domains_json, max_ratio, max_seeding_time_mins,
                        max_inactive_time_mins, min_seeding_time_mins, limit_upload_speed_kib,
                        cleanup, resume_torrent_after_change, add_group_to_tag, updated_at
                 FROM guardian_share_limit_rules
                 ORDER BY priority ASC, name ASC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                let inc_cat: String = row.get(4)?;
                let exc_cat: String = row.get(5)?;
                let inc_all: String = row.get(6)?;
                let inc_any: String = row.get(7)?;
                let exc_tag: String = row.get(8)?;
                let doms: String = row.get(9)?;
                let up_s: String = row.get(18)?;
                Ok(ShareLimitRuleRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    priority: row.get(2)?,
                    enabled: row.get::<_, i64>(3)? != 0,
                    include_categories: decode_string_array(&inc_cat),
                    exclude_categories: decode_string_array(&exc_cat),
                    include_all_tags: decode_string_array(&inc_all),
                    include_any_tags: decode_string_array(&inc_any),
                    exclude_tags: decode_string_array(&exc_tag),
                    tracker_domains: decode_string_array(&doms),
                    max_ratio: row.get(10)?,
                    max_seeding_time_mins: row.get(11)?,
                    max_inactive_time_mins: row.get(12)?,
                    min_seeding_time_mins: row.get(13)?,
                    limit_upload_speed_kib: row.get(14)?,
                    cleanup: row.get::<_, i64>(15)? != 0,
                    delete_hardlinked: false,
                    resume_torrent_after_change: row.get::<_, i64>(16)? != 0,
                    add_group_to_tag: row.get::<_, i64>(17)? != 0,
                    updated_at: parse_rfc3339(&up_s),
                })
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    }

    fn query_automation_rules(
        conn: &monarr_db::rusqlite::Connection,
    ) -> Result<Vec<AutomationRuleRecord>> {
        let mut stmt = conn
            .prepare(
                "SELECT id, name, rule_kind, enabled, priority, matcher_json, action_json, updated_at
                 FROM guardian_automation_rules
                 ORDER BY priority ASC, name ASC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                let mj: String = row.get(5)?;
                let aj: String = row.get(6)?;
                let up_s: String = row.get(7)?;
                Ok(AutomationRuleRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    rule_kind: row.get(2)?,
                    enabled: row.get::<_, i64>(3)? != 0,
                    priority: row.get(4)?,
                    matcher: decode_automation_matcher(&mj),
                    action: decode_automation_action(&aj),
                    updated_at: parse_rfc3339(&up_s),
                })
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    }
}

/// Live NAS `qbit_manage` parity preset: `tv_noHL_cleanup` (5 days seed time on `tv-sonarr` + `noHL`,
/// strictly excluding `cross-seed`, `cross-seed-partial`, and `keep`).
pub fn nas_tv_nohl_cleanup_preset() -> ShareLimitRuleRecord {
    ShareLimitRuleRecord {
        id: "preset-tv-nohl-cleanup".into(),
        name: "tv_noHL_cleanup".into(),
        priority: 10,
        enabled: true,
        include_categories: vec!["tv-sonarr".into()],
        exclude_categories: vec!["cross-seed".into()],
        include_all_tags: vec!["noHL".into()],
        include_any_tags: Vec::new(),
        exclude_tags: vec![
            "cross-seed".into(),
            "cross-seed-partial".into(),
            "keep".into(),
        ],
        tracker_domains: Vec::new(),
        max_ratio: Some(-1.0),
        max_seeding_time_mins: Some(7200),
        max_inactive_time_mins: None,
        min_seeding_time_mins: 0,
        limit_upload_speed_kib: None,
        cleanup: true,
        delete_hardlinked: false,
        resume_torrent_after_change: false,
        add_group_to_tag: false,
        updated_at: Utc::now(),
    }
}

/// Canonical private tracker HnR presets (BTN, PTP, BHD, HDB, RED, OPS, MTV, BLU, ATH).
pub fn builtin_tracker_presets() -> Vec<TrackerRuleRecord> {
    let now = Utc::now();
    let specs: &[(&str, &str, &str, f64, f64, bool)] = &[
        ("broadcasthe.net", "BTN", "btn", 24.0, 1.0, true),
        ("passthepopcorn.me", "PTP", "ptp", 48.0, 1.0, true),
        ("beyond-hd.me", "BHD", "bhd", 72.0, 1.0, true),
        ("hdbits.org", "HDB", "hdb", 72.0, 1.0, true),
        ("redacted.sh", "RED", "red", 0.0, 0.6, false),
        ("orpheus.network", "OPS", "ops", 72.0, 1.0, false),
        ("morethantv.me", "MTV", "mtv", 72.0, 1.0, true),
        ("blutopia.cc", "BLU", "blu", 72.0, 1.0, true),
        ("aither.cc", "ATH", "ath", 72.0, 1.0, true),
    ];
    specs
        .iter()
        .enumerate()
        .map(
            |(idx, &(domain, name, tag, min_h, min_r, enforce))| TrackerRuleRecord {
                id: format!("preset-{tag}"),
                tracker_domain: domain.into(),
                display_name: name.into(),
                tracker_tag: Some(tag.into()),
                min_seed_hours: min_h,
                min_ratio: min_r,
                max_seed_days: None,
                max_ratio: None,
                max_inactive_days: None,
                enforce_hnr: enforce,
                protect_bonus_points: false,
                delete_policy: DeletePolicy::SafeHardlink,
                priority: 100 + (idx as i32) * 10,
                enabled: true,
                updated_at: now,
            },
        )
        .collect()
}

fn delete_policy_to_str(policy: DeletePolicy) -> &'static str {
    match policy {
        DeletePolicy::TorrentOnly => "torrent_only",
        DeletePolicy::SafeHardlink => "safe_hardlink",
        DeletePolicy::ForceDelete => "force_delete",
    }
}

fn parse_delete_policy(raw: &str) -> DeletePolicy {
    match raw.trim().to_ascii_lowercase().as_str() {
        "torrent_only" => DeletePolicy::TorrentOnly,
        "force_delete" => DeletePolicy::ForceDelete,
        _ => DeletePolicy::SafeHardlink,
    }
}

fn parse_media_kind(raw: &str) -> Option<MediaKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tv" => Some(MediaKind::Tv),
        "movie" => Some(MediaKind::Movie),
        "music" => Some(MediaKind::Music),
        "book" => Some(MediaKind::Book),
        "audiobook" => Some(MediaKind::Audiobook),
        "comic" => Some(MediaKind::Comic),
        "manga" => Some(MediaKind::Manga),
        "adult" => Some(MediaKind::Adult),
        "channel_feed" | "channelfeed" | "youtube" => Some(MediaKind::ChannelFeed),
        "live_channel" | "livechannel" | "podcast" => Some(MediaKind::LiveChannel),
        "subtitle" => Some(MediaKind::Subtitle),
        _ => None,
    }
}

fn parse_rfc3339(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn map_orphan_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<OrphanRecycleRecord> {
    let orig: String = row.get(1)?;
    let staged: Option<String> = row.get(2)?;
    let first_s: String = row.get(8)?;
    let staged_s: Option<String> = row.get(9)?;
    let purge_s: Option<String> = row.get(10)?;
    let up_s: String = row.get(11)?;
    Ok(OrphanRecycleRecord {
        id: row.get(0)?,
        original_path: PathBuf::from(orig),
        staged_path: staged.map(PathBuf::from),
        dev: row.get::<_, i64>(3)?.max(0) as u64,
        ino: row.get::<_, i64>(4)?.max(0) as u64,
        size_bytes: row.get::<_, i64>(5)?.max(0) as u64,
        nlink_at_scan: row.get::<_, i64>(6)?.max(0) as u64,
        state: row.get(7)?,
        first_seen_at: parse_rfc3339(&first_s),
        staged_at: staged_s.as_deref().map(parse_rfc3339),
        purge_after: purge_s.as_deref().map(parse_rfc3339),
        updated_at: parse_rfc3339(&up_s),
    })
}

fn stable_slug(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(48));
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 48 {
            break;
        }
    }
    out.trim_matches('-').to_string()
}

// ---- Lightweight zero-dependency JSON helpers for 0025 TEXT JSON columns ----

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let code = c as u32;
                out.push_str(&format!("\\u{code:04x}"));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(crate) fn encode_string_array(items: &[String]) -> String {
    let mut out = String::from("[");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&json_escape(item));
    }
    out.push(']');
    out
}

pub(crate) fn decode_string_array(raw: &str) -> Vec<String> {
    match parse_json_str(raw) {
        Some(JsonMini::Array(arr)) => arr
            .into_iter()
            .filter_map(|v| match v {
                JsonMini::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn encode_automation_matcher(m: &AutomationMatcher) -> String {
    let mut parts = vec![
        format!("\"categories\":{}", encode_string_array(&m.categories)),
        format!(
            "\"exclude_categories\":{}",
            encode_string_array(&m.exclude_categories)
        ),
        format!("\"exclude_tags\":{}", encode_string_array(&m.exclude_tags)),
    ];
    if let Some(ref tp) = m.tracker_pattern {
        parts.push(format!("\"tracker_pattern\":{}", json_escape(tp)));
    }
    if let Some(ref pp) = m.path_prefix {
        parts.push(format!("\"path_prefix\":{}", json_escape(pp)));
    }
    if let Some(age) = m.min_age_secs {
        parts.push(format!("\"min_age_secs\":{age}"));
    }
    format!("{{{}}}", parts.join(","))
}

fn decode_automation_matcher(raw: &str) -> AutomationMatcher {
    let mut out = AutomationMatcher::default();
    if let Some(JsonMini::Object(map)) = parse_json_str(raw) {
        if let Some(JsonMini::Array(arr)) = map.get("categories") {
            out.categories = arr.iter().filter_map(JsonMini::as_string).collect();
        }
        if let Some(JsonMini::Array(arr)) = map.get("exclude_categories") {
            out.exclude_categories = arr.iter().filter_map(JsonMini::as_string).collect();
        }
        if let Some(JsonMini::Array(arr)) = map.get("exclude_tags") {
            out.exclude_tags = arr.iter().filter_map(JsonMini::as_string).collect();
        }
        if let Some(s) = map.get("tracker_pattern").and_then(JsonMini::as_string) {
            out.tracker_pattern = Some(s);
        }
        if let Some(s) = map.get("path_prefix").and_then(JsonMini::as_string) {
            out.path_prefix = Some(s);
        }
        if let Some(n) = map.get("min_age_secs").and_then(JsonMini::as_i64) {
            out.min_age_secs = Some(n);
        }
    }
    out
}

fn encode_automation_action(a: &AutomationAction) -> String {
    let mut parts = vec![format!(
        "\"remove_tag_when_unmatched\":{}",
        if a.remove_tag_when_unmatched {
            "true"
        } else {
            "false"
        }
    )];
    if let Some(ref tag) = a.add_tag {
        parts.push(format!("\"add_tag\":{}", json_escape(tag)));
    }
    if let Some(ref cat) = a.set_category {
        parts.push(format!("\"set_category\":{}", json_escape(cat)));
    }
    format!("{{{}}}", parts.join(","))
}

fn decode_automation_action(raw: &str) -> AutomationAction {
    let mut out = AutomationAction::default();
    if let Some(JsonMini::Object(map)) = parse_json_str(raw) {
        if let Some(s) = map.get("add_tag").and_then(JsonMini::as_string) {
            out.add_tag = Some(s);
        }
        if let Some(b) = map
            .get("remove_tag_when_unmatched")
            .and_then(JsonMini::as_bool)
        {
            out.remove_tag_when_unmatched = b;
        }
        if let Some(s) = map.get("set_category").and_then(JsonMini::as_string) {
            out.set_category = Some(s);
        }
    }
    out
}

fn encode_timestamp_map(map: &BTreeMap<String, DateTime<Utc>>) -> String {
    let mut out = String::from("{");
    for (idx, (k, v)) in map.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&json_escape(k));
        out.push(':');
        out.push_str(&json_escape(&v.to_rfc3339()));
    }
    out.push('}');
    out
}

fn decode_timestamp_map(raw: &str) -> BTreeMap<String, DateTime<Utc>> {
    let mut out = BTreeMap::new();
    if let Some(JsonMini::Object(map)) = parse_json_str(raw) {
        for (k, v) in map {
            if let Some(s) = v.as_string() {
                if let Ok(dt) = DateTime::parse_from_rfc3339(&s) {
                    out.insert(k, dt.with_timezone(&Utc));
                }
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
enum JsonMini {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonMini>),
    Object(HashMap<String, JsonMini>),
}

impl JsonMini {
    fn as_string(&self) -> Option<String> {
        match self {
            Self::String(s) => Some(s.clone()),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(s) => s.parse::<i64>().ok(),
            _ => None,
        }
    }
}

fn parse_json_str(raw: &str) -> Option<JsonMini> {
    let bytes = raw.as_bytes();
    let mut idx = 0usize;
    parse_json_value(bytes, &mut idx)
}

fn skip_ws(b: &[u8], i: &mut usize) {
    while *i < b.len() && b[*i].is_ascii_whitespace() {
        *i += 1;
    }
}

fn parse_json_value(b: &[u8], i: &mut usize) -> Option<JsonMini> {
    skip_ws(b, i);
    if *i >= b.len() {
        return None;
    }
    match b[*i] {
        b'"' => parse_json_string(b, i).map(JsonMini::String),
        b'[' => {
            *i += 1;
            let mut arr = Vec::new();
            skip_ws(b, i);
            if *i < b.len() && b[*i] == b']' {
                *i += 1;
                return Some(JsonMini::Array(arr));
            }
            loop {
                arr.push(parse_json_value(b, i)?);
                skip_ws(b, i);
                if *i >= b.len() {
                    return None;
                }
                if b[*i] == b',' {
                    *i += 1;
                } else if b[*i] == b']' {
                    *i += 1;
                    break;
                } else {
                    return None;
                }
            }
            Some(JsonMini::Array(arr))
        }
        b'{' => {
            *i += 1;
            let mut obj = HashMap::new();
            skip_ws(b, i);
            if *i < b.len() && b[*i] == b'}' {
                *i += 1;
                return Some(JsonMini::Object(obj));
            }
            loop {
                skip_ws(b, i);
                let key = parse_json_string(b, i)?;
                skip_ws(b, i);
                if *i >= b.len() || b[*i] != b':' {
                    return None;
                }
                *i += 1;
                let val = parse_json_value(b, i)?;
                obj.insert(key, val);
                skip_ws(b, i);
                if *i >= b.len() {
                    return None;
                }
                if b[*i] == b',' {
                    *i += 1;
                } else if b[*i] == b'}' {
                    *i += 1;
                    break;
                } else {
                    return None;
                }
            }
            Some(JsonMini::Object(obj))
        }
        b't' if b[*i..].starts_with(b"true") => {
            *i += 4;
            Some(JsonMini::Bool(true))
        }
        b'f' if b[*i..].starts_with(b"false") => {
            *i += 5;
            Some(JsonMini::Bool(false))
        }
        b'n' if b[*i..].starts_with(b"null") => {
            *i += 4;
            Some(JsonMini::Null)
        }
        b'-' | b'0'..=b'9' => {
            let start = *i;
            while *i < b.len()
                && (b[*i].is_ascii_digit() || matches!(b[*i], b'-' | b'+' | b'.' | b'e' | b'E'))
            {
                *i += 1;
            }
            let num = std::str::from_utf8(&b[start..*i]).ok()?.to_string();
            Some(JsonMini::Number(num))
        }
        _ => None,
    }
}

fn parse_json_string(b: &[u8], i: &mut usize) -> Option<String> {
    if *i >= b.len() || b[*i] != b'"' {
        return None;
    }
    *i += 1;
    let mut out = String::new();
    while *i < b.len() {
        let byte = b[*i];
        if byte == b'"' {
            *i += 1;
            return Some(out);
        }
        if byte == b'\\' {
            *i += 1;
            if *i >= b.len() {
                return None;
            }
            match b[*i] {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'b' => out.push('\x08'),
                b'f' => out.push('\x0c'),
                b'u' => {
                    if *i + 4 >= b.len() {
                        return None;
                    }
                    let hex_s = std::str::from_utf8(&b[*i + 1..*i + 5]).ok()?;
                    let code = u32::from_str_radix(hex_s, 16).ok()?;
                    if let Some(c) = char::from_u32(code) {
                        out.push(c);
                    }
                    *i += 4;
                }
                other => out.push(other as char),
            }
            *i += 1;
        } else {
            let rest = std::str::from_utf8(&b[*i..]).ok()?;
            let ch = rest.chars().next()?;
            out.push(ch);
            *i += ch.len_utf8();
        }
    }
    None
}
