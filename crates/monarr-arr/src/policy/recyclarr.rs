use crate::policy::trash_client::TrashGuidesClient;
use crate::policy::yaml_import::{
    parse_recyclarr_yaml, ParsedCustomFormatBlock, ParsedQualityProfileSpec, YamlImportResult,
};
use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::PolicySyncModuleConfig;
use monarr_core::{
    ArrModuleMeta, EventBus, MediaKind, Module, ModuleId, MonarrError, MonarrEvent,
    PolicyBundleSpec, PolicySyncProvider, Result, ScheduledWriteGate,
};
use monarr_db::{Database, PolicySyncStateRow, QualityDefinitionRow};
use monarr_kernel::http::{
    read_bounded_bytes, redact_error, send_with_ssrf_redirects_with_policy, HttpClientPool,
    IpScopePolicy,
};
use monarr_kernel::SharedAdmissionController;
use monarr_scoring::{
    apply_policy_sync_tx, builtin_trash_naming_json, builtin_trash_quality_definitions,
    delete_policy_sync_config, get_canonical_policy_sync_state, get_policy_sync_config, is_hex64,
    kind_policy_revision_snapshot, list_canonical_custom_formats,
    list_canonical_policy_sync_states, list_canonical_quality_profiles, list_policy_sync_configs,
    next_policy_review_id, parse_trash_quality_sizes_json, upsert_policy_sync_config, ArrQuality,
    ArrQualityProfile, CanonicalCustomFormat, CanonicalCustomFormatRow, CanonicalPolicySnapshot,
    CanonicalPolicySyncStateRow, CanonicalQualityProfileRow, CustomFormat, CustomFormatRule,
    PolicySyncApplyBatch, PolicySyncApplyStats, PolicySyncConfigRow, QualityDefinition,
    QualityProfile, QualityProfileItem, RadarrNamingConfig, SonarrNamingConfig,
    TrashRadarrNamingPreset, TrashSonarrNamingPreset,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct PolicySyncDiff {
    pub added_custom_formats: Vec<String>,
    pub updated_custom_formats: Vec<String>,
    pub profile_created: bool,
    pub profile_updated: bool,
    pub upstream_etag: Option<String>,
    pub not_modified: bool,
    #[serde(default)]
    pub review_id: Option<String>,
    #[serde(default)]
    pub content_digest: Option<String>,
    #[serde(default)]
    pub local_preview_revision: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PolicyReviewExpectation {
    pub expected_review_id: Option<String>,
    pub expected_preview_revision: Option<String>,
    pub expected_content_digest: Option<String>,
    pub require_explicit_token: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyBundleCatalogEntry {
    pub spec: PolicyBundleSpec,
    pub profile: QualityProfile,
    pub synced_revision: Option<String>,
    pub drift_detected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicySyncResult {
    pub bundle_id: String,
    pub profile_name: String,
    pub dry_run: bool,
    pub previous_revision: Option<String>,
    pub target_revision: String,
    pub custom_format_count: usize,
    pub applied: bool,
    pub drift_summary: String,
    #[serde(default)]
    pub review_id: Option<String>,
    #[serde(default)]
    pub content_digest: Option<String>,
    #[serde(default)]
    pub local_preview_revision: Option<String>,
    #[serde(default)]
    pub diff: Option<PolicySyncDiff>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CfDiffItem {
    pub id: String,
    pub trash_id: Option<String>,
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScoreDelta {
    pub cf_id: String,
    pub cf_name: String,
    pub old_score: Option<i32>,
    pub new_score: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QpDiffItem {
    pub id: String,
    pub name: String,
    pub action: String,
    pub score_changes: Vec<ScoreDelta>,
    pub settings_changes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QdDiffItem {
    pub quality_id: u32,
    pub title: String,
    pub old_min: Option<f64>,
    pub old_max: Option<f64>,
    pub old_preferred: Option<f64>,
    pub new_min: f64,
    pub new_max: f64,
    pub new_preferred: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NamingDiffItem {
    pub field: String,
    pub old_value: String,
    pub new_value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TrashSyncDiff {
    pub added_custom_formats: Vec<CfDiffItem>,
    pub updated_custom_formats: Vec<CfDiffItem>,
    pub pruned_custom_formats: Vec<CfDiffItem>,
    pub quality_profiles: Vec<QpDiffItem>,
    pub quality_definitions: Vec<QdDiffItem>,
    pub naming_changes: Vec<NamingDiffItem>,
    pub naming_preview: Option<Value>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub not_modified: bool,
    pub tree_sha: Option<String>,
    pub etag: Option<String>,
    #[serde(default)]
    pub review_id: Option<String>,
    #[serde(default)]
    pub content_digest: Option<String>,
    #[serde(default)]
    pub local_preview_revision: Option<String>,
}

impl TrashSyncDiff {
    pub fn total_changes(&self) -> usize {
        self.added_custom_formats.len()
            + self.updated_custom_formats.len()
            + self.pruned_custom_formats.len()
            + self.quality_profiles.len()
            + self.quality_definitions.len()
            + self.naming_changes.len()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrashSyncReport {
    pub config_id: String,
    pub config_name: String,
    pub kind: MediaKind,
    pub dry_run: bool,
    pub applied: bool,
    pub target_revision: String,
    #[serde(default)]
    pub review_id: Option<String>,
    #[serde(default)]
    pub content_digest: Option<String>,
    #[serde(default)]
    pub local_preview_revision: Option<String>,
    pub diff: TrashSyncDiff,
    pub stats: Option<PolicySyncApplyStats>,
}

/// Policy & scoring-as-code sync engine (Recyclarr / TRaSH Guides).
/// Computes structured drift diffs against SQLite (`policy_sync_configs`, `policy_sync_state`,
/// `custom_formats`, `quality_profiles`, `quality_definitions`, `naming_configs`) with
/// conditional `ETag`/`If-None-Match` + `tree_sha` + per-file blob SHA caching and single-transaction
/// atomic apply when `dry_run = false`.
#[derive(Clone)]
pub struct PolicySyncEngine {
    cfg: Arc<RwLock<PolicySyncModuleConfig>>,
    db: Database,
    events: EventBus,
    http_pool: HttpClientPool,
    override_http: Option<reqwest::Client>,
    upstream_base_url: Option<String>,
    admission: Option<SharedAdmissionController>,
    write_gate: Option<Arc<dyn ScheduledWriteGate>>,
    sync_lock: Arc<AsyncMutex<()>>,
}

impl PolicySyncEngine {
    /// Resolve an explicit optional preview flag against default configuration
    /// before write-authority checks run.
    pub fn resolve_effective_preview(requested: Option<bool>, default_preview: bool) -> bool {
        requested.unwrap_or(default_preview)
    }

    pub fn new(cfg: PolicySyncModuleConfig, db: Database, events: EventBus) -> Self {
        Self {
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            events,
            http_pool: HttpClientPool::default(),
            override_http: None,
            upstream_base_url: None,
            admission: None,
            write_gate: None,
            sync_lock: Arc::new(AsyncMutex::new(())),
        }
    }

    pub fn with_http_pool(mut self, pool: HttpClientPool) -> Self {
        self.http_pool = pool;
        self
    }

    pub fn with_upstream_base_url(mut self, base: String) -> Self {
        self.upstream_base_url = Some(base);
        self
    }

    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.override_http = Some(client);
        self
    }

    pub fn with_admission(mut self, admission: SharedAdmissionController) -> Self {
        self.admission = Some(admission);
        self
    }

    pub fn with_write_gate(mut self, gate: Arc<dyn ScheduledWriteGate>) -> Self {
        self.write_gate = Some(gate);
        self
    }

    async fn acquire_write(
        &self,
        action: &str,
        kind: Option<MediaKind>,
    ) -> Result<monarr_core::ScheduledWritePermit> {
        monarr_core::ScheduledWritePermit::acquire(self.write_gate.as_deref(), action, kind).await
    }

    fn trash_client(&self) -> TrashGuidesClient {
        let mut c = TrashGuidesClient::new(self.http_pool.clone())
            .with_upstream_base_url(self.upstream_base_url.clone());
        if let Some(ref admission) = self.admission {
            c = c.with_admission(admission.clone());
        }
        if let Some(ref client) = self.override_http {
            c = c.with_http_client(client.clone());
        }
        c
    }

    pub fn update_config(&self, cfg: PolicySyncModuleConfig) {
        if let Ok(mut guard) = self.cfg.write() {
            *guard = cfg;
        }
    }

    fn current_cfg(&self) -> PolicySyncModuleConfig {
        self.cfg
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn builtin_bundles() -> Vec<(PolicyBundleSpec, QualityProfile)> {
        vec![
            (
                PolicyBundleSpec {
                    id: "trash-uhd-remux".into(),
                    name: "TRaSH UHD Bluray + WEB (2160p)".into(),
                    source: "TRaSH-Guides".into(),
                    target_kind: MediaKind::Movie,
                    profile_name: "uhd-remux".into(),
                    custom_format_count: QualityProfile::preset("uhd-remux").custom_formats.len(),
                    revision: "2026.12.01".into(),
                },
                QualityProfile::preset("uhd-remux"),
            ),
            (
                PolicyBundleSpec {
                    id: "trash-hd-bluray-web".into(),
                    name: "TRaSH HD Bluray + WEB (1080p)".into(),
                    source: "TRaSH-Guides".into(),
                    target_kind: MediaKind::Tv,
                    profile_name: "hd-bluray-web".into(),
                    custom_format_count: QualityProfile::preset("hd-bluray-web")
                        .custom_formats
                        .len(),
                    revision: "2026.12.01".into(),
                },
                QualityProfile::preset("hd-bluray-web"),
            ),
            (
                PolicyBundleSpec {
                    id: "trash-anime-dual-audio".into(),
                    name: "TRaSH Anime Dual-Audio".into(),
                    source: "TRaSH-Guides".into(),
                    target_kind: MediaKind::Tv,
                    profile_name: "anime-dual-audio".into(),
                    custom_format_count: QualityProfile::preset("anime-dual-audio")
                        .custom_formats
                        .len(),
                    revision: "2026.12.01".into(),
                },
                QualityProfile::preset("anime-dual-audio"),
            ),
            (
                PolicyBundleSpec {
                    id: "dictionarry-lossless-flac".into(),
                    name: "Dictionarry Lossless FLAC / Log+Cue".into(),
                    source: "Dictionarry".into(),
                    target_kind: MediaKind::Music,
                    profile_name: "lossless-flac".into(),
                    custom_format_count: QualityProfile::preset("lossless-flac")
                        .custom_formats
                        .len(),
                    revision: "2026.12.01".into(),
                },
                QualityProfile::preset("lossless-flac"),
            ),
            (
                PolicyBundleSpec {
                    id: "chaptarr-audiobook-m4b".into(),
                    name: "Chaptarr Chaptered Audiobook (M4B)".into(),
                    source: "Monarr-Curated".into(),
                    target_kind: MediaKind::Audiobook,
                    profile_name: "audiobook-m4b".into(),
                    custom_format_count: QualityProfile::preset("audiobook-m4b")
                        .custom_formats
                        .len(),
                    revision: "2026.12.01".into(),
                },
                QualityProfile::preset("audiobook-m4b"),
            ),
            (
                PolicyBundleSpec {
                    id: "kapowarr-comics-cbz".into(),
                    name: "Kapowarr Digital Comics (CBZ)".into(),
                    source: "Monarr-Curated".into(),
                    target_kind: MediaKind::Comic,
                    profile_name: "comics-cbz".into(),
                    custom_format_count: QualityProfile::preset("comics-cbz").custom_formats.len(),
                    revision: "2026.12.01".into(),
                },
                QualityProfile::preset("comics-cbz"),
            ),
        ]
    }

    pub async fn list_bundles_with_drift(&self) -> Result<Vec<PolicyBundleCatalogEntry>> {
        let existing = self.db.list_policy_bundles().await?;
        Ok(Self::builtin_bundles()
            .into_iter()
            .map(|(spec, profile)| {
                let synced = existing.iter().find(|b| b.id == spec.id);
                let synced_rev = synced.map(|s| s.revision.clone());
                let drift_detected = synced_rev.as_deref() != Some(spec.revision.as_str());
                PolicyBundleCatalogEntry {
                    spec,
                    profile,
                    synced_revision: synced_rev,
                    drift_detected,
                }
            })
            .collect())
    }

    /// Import approved local snapshots without running SQL or resolving remote references.
    pub async fn import_policy_profiles(&self, request: Value, dry_run: bool) -> Result<Value> {
        let _guard = self.sync_lock.lock().await;
        let kind = request
            .get("application")
            .and_then(Value::as_str)
            .and_then(|s| match s {
                "sonarr" | "tv" => Some(MediaKind::Tv),
                "radarr" | "movie" => Some(MediaKind::Movie),
                "lidarr" | "music" => Some(MediaKind::Music),
                "readarr" | "book" => Some(MediaKind::Book),
                "audiobook" => Some(MediaKind::Audiobook),
                "comic" => Some(MediaKind::Comic),
                "manga" => Some(MediaKind::Manga),
                _ => None,
            });
        let _permit = if !dry_run {
            Some(self.acquire_write("policy.import_bundle", kind).await?)
        } else {
            None
        };
        let out = super::bundle::import(&self.db, request, dry_run).await?;
        if !dry_run
            && out
                .get("applied")
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 0)
        {
            self.events.publish(MonarrEvent::PolicyBundleSynced {
                bundle_id: out
                    .get("plan_id")
                    .and_then(Value::as_str)
                    .unwrap_or("bundle")
                    .to_string(),
                dry_run: false,
                changes: out.get("applied").and_then(Value::as_u64).unwrap_or(0) as usize,
                at: Utc::now(),
            });
        }
        Ok(out)
    }

    /// Resolve optional preview flag upfront and import a supplied policy bundle.
    pub async fn import_policy_profiles_opt(
        &self,
        request: Value,
        dry_run: Option<bool>,
    ) -> Result<Value> {
        let effective = Self::resolve_effective_preview(dry_run, self.current_cfg().dry_run);
        self.import_policy_profiles(request, effective).await
    }

    /// Parse & optionally save a Recyclarr `recyclarr.yml` payload into `policy_sync_configs`.
    pub async fn import_recyclarr_yaml(
        &self,
        yaml: &str,
        dry_run: bool,
    ) -> Result<YamlImportResult> {
        let cfg = self.current_cfg();
        let mut res = parse_recyclarr_yaml(yaml, &cfg.source_repo, &cfg.source_branch)?;
        if !dry_run && !res.preview_diff_ready {
            return Err(MonarrError::Policy(
                "resolve policy warnings before import".into(),
            ));
        }
        let _permit = if !dry_run {
            Some(
                self.acquire_write("policy.import_recyclarr_yaml", None)
                    .await?,
            )
        } else {
            None
        };
        res.changed_config_ids = monarr_scoring::trash_sync::import_policy_configs(
            &self.db,
            &res.imported_configs,
            dry_run,
        )
        .await?;
        if !dry_run && !res.changed_config_ids.is_empty() {
            self.events.publish(MonarrEvent::PolicyBundleSynced {
                bundle_id: res.changed_config_ids.join(","),
                dry_run: false,
                changes: res.changed_config_ids.len(),
                at: Utc::now(),
            });
        }
        Ok(res)
    }

    pub async fn list_policy_configs_with_state(
        &self,
    ) -> Result<Vec<(PolicySyncConfigRow, Option<CanonicalPolicySyncStateRow>)>> {
        let configs = list_policy_sync_configs(&self.db, None).await?;
        let states = list_canonical_policy_sync_states(&self.db).await?;
        let state_map: HashMap<String, CanonicalPolicySyncStateRow> = states
            .into_iter()
            .map(|s| (s.bundle_id.clone(), s))
            .collect();
        Ok(configs
            .into_iter()
            .map(|c| {
                let st = state_map.get(&c.id).cloned();
                (c, st)
            })
            .collect())
    }

    pub async fn upsert_policy_config(&self, row: &PolicySyncConfigRow) -> Result<()> {
        upsert_policy_sync_config(&self.db, row).await
    }

    pub async fn delete_policy_config(&self, id: &str) -> Result<bool> {
        delete_policy_sync_config(&self.db, id).await
    }

    /// Synchronize a declarative `PolicySyncConfigRow` against TRaSH Guides (remote GitHub repo or
    /// local/builtin presets), computing a full dry-run diff and applying atomically when `!dry_run`.
    pub async fn sync_policy_config(
        &self,
        config_id: &str,
        dry_run: Option<bool>,
        force_refresh: bool,
        github_token: Option<&str>,
    ) -> Result<TrashSyncReport> {
        self.sync_policy_config_inner(
            config_id,
            dry_run,
            force_refresh,
            github_token,
            PolicyReviewExpectation::default(),
            false,
        )
        .await
    }

    pub async fn sync_policy_config_reviewed(
        &self,
        config_id: &str,
        dry_run: Option<bool>,
        force_refresh: bool,
        github_token: Option<&str>,
        expected: PolicyReviewExpectation,
    ) -> Result<TrashSyncReport> {
        self.sync_policy_config_inner(
            config_id,
            dry_run,
            force_refresh,
            github_token,
            expected,
            false,
        )
        .await
    }

    pub async fn sync_policy_config_scheduled(
        &self,
        config_id: &str,
        dry_run: Option<bool>,
        force_refresh: bool,
        github_token: Option<&str>,
    ) -> Result<TrashSyncReport> {
        self.sync_policy_config_inner(
            config_id,
            dry_run,
            force_refresh,
            github_token,
            PolicyReviewExpectation::default(),
            true,
        )
        .await
    }

    async fn sync_policy_config_inner(
        &self,
        config_id: &str,
        dry_run: Option<bool>,
        force_refresh: bool,
        github_token: Option<&str>,
        expected: PolicyReviewExpectation,
        scheduled: bool,
    ) -> Result<TrashSyncReport> {
        let _guard = self
            .sync_lock
            .try_lock()
            .map_err(|_| MonarrError::Policy("conflict: policy sync already in progress".into()))?;

        let cfg = self.current_cfg();
        let effective_dry_run = Self::resolve_effective_preview(dry_run, cfg.dry_run);
        let config = get_policy_sync_config(&self.db, config_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("policy sync config '{config_id}' not found"))
            })?;
        if !effective_dry_run {
            let _preflight = self
                .acquire_write("policy.sync_policy_config", Some(config.kind))
                .await?;
        }

        let revision = monarr_scoring::trash_sync::policy_revision(&self.db, &config).await?;
        let prior_kind_rev = kind_policy_revision_snapshot(&self.db, config.kind).await?;
        let prev_state = get_canonical_policy_sync_state(&self.db, &config.id).await?;
        let config_scope_key = format!("config:{}", config.id);
        let existing_pin = self.db.get_policy_sync_pin(&config_scope_key).await?;
        let manual_pin = if !effective_dry_run && !scheduled {
            validate_review_expectation_format(&expected)?;
            let raw_pin = existing_pin.as_ref().ok_or_else(|| {
                MonarrError::Policy(
                    "missing or invalid unapplied policy preview pin; re-run preview before applying"
                        .into(),
                )
            })?;
            let (pinned_meta, pin_applied) =
                parse_valid_config_pin(Some(raw_pin), &config.id, None, None).ok_or_else(|| {
                    MonarrError::Policy(
                        "missing or invalid unapplied policy preview pin; re-run preview before applying"
                            .into(),
                    )
                })?;
            let rev_id = match_existing_review_pin(
                &expected,
                raw_pin,
                pin_applied,
                &pinned_meta.base_kind_rev,
                &prior_kind_rev,
            )?;
            Some((raw_pin.clone(), pinned_meta, rev_id))
        } else {
            None
        };
        let has_valid_unapplied_pin = manual_pin.is_some();
        let force_refresh =
            force_refresh || (!revision.matches_applied && !has_valid_unapplied_pin);
        let is_movie = config.kind == MediaKind::Movie;
        let now = Utc::now();

        let requested_cf_blocks = parse_cf_blocks(&config.custom_formats_json);
        let requested_profiles = parse_profile_specs(&config.quality_profiles_json);
        if config
            .custom_formats_json
            .get("templates")
            .and_then(Value::as_array)
            .is_some_and(|v| !v.is_empty())
            || config
                .custom_formats_json
                .get("blocks")
                .unwrap_or(&config.custom_formats_json)
                .as_array()
                .is_none_or(|v| v.len() != requested_cf_blocks.len())
            || config
                .quality_profiles_json
                .as_array()
                .is_none_or(|v| v.len() != requested_profiles.len())
            || requested_cf_blocks
                .iter()
                .flat_map(|b| &b.assign_scores_to)
                .any(|a| {
                    !requested_profiles.iter().any(|p| {
                        p.name.eq_ignore_ascii_case(&a.name)
                            || (a.trash_id.is_some() && a.trash_id == p.trash_id)
                    })
                })
        {
            return Err(MonarrError::Policy(
                "invalid profile, format or unresolved assignment".into(),
            ));
        }

        let mut desired_trash_ids: Vec<String> = Vec::new();
        let mut desired_trash_set: HashSet<String> = HashSet::new();
        for blk in &requested_cf_blocks {
            for tid in &blk.trash_ids {
                if desired_trash_set.insert(tid.clone()) {
                    desired_trash_ids.push(tid.clone());
                }
            }
        }
        let mut desired_profile_trash_ids: Vec<String> = Vec::new();
        let mut desired_profile_trash_set: HashSet<String> = HashSet::new();
        for qp in &requested_profiles {
            if let Some(ref tid) = qp.trash_id {
                if desired_profile_trash_set.insert(tid.clone()) {
                    desired_profile_trash_ids.push(tid.clone());
                }
            }
        }

        // Load current DB state for diff computation
        let existing_cfs = list_canonical_custom_formats(&self.db, Some(config.kind)).await?;
        let existing_profiles =
            list_canonical_quality_profiles(&self.db, Some(config.kind)).await?;
        let existing_qdefs = self.db.list_quality_definitions(config.kind).await?;
        let all_configs_same_kind = list_policy_sync_configs(&self.db, Some(config.kind)).await?;

        let mut diff = TrashSyncDiff::default();
        let mut next_file_shas = prev_state
            .as_ref()
            .map(|s| s.file_shas.clone())
            .unwrap_or_default();
        let mut fetched_cfs: HashMap<String, CanonicalCustomFormat> = HashMap::new();
        let mut fetched_trash_profiles: BTreeMap<String, Value> = BTreeMap::new();
        let mut fetched_qdefs: Option<Vec<QualityDefinition>> = None;
        let mut fetched_naming_val: Option<Value> = None;
        let mut target_revision = prev_state
            .as_ref()
            .and_then(|s| s.tree_sha.clone())
            .unwrap_or_else(|| "builtin".to_string());

        let mut hydrated_from_pin = false;
        if config.source_repo.eq_ignore_ascii_case("builtin") {
            target_revision = "builtin".to_string();
            for cf in monarr_scoring::builtin_trash_custom_formats(config.kind) {
                if let Some(ref tid) = cf.trash_id {
                    fetched_cfs.insert(tid.clone(), cf);
                }
            }
            if let Some(ref qdef_type) = config.quality_definition_type {
                let ratio = config
                    .naming_preset_json
                    .get("preferred_ratio")
                    .and_then(Value::as_f64);
                fetched_qdefs = Some(builtin_trash_quality_definitions(
                    config.kind,
                    qdef_type,
                    ratio,
                ));
            }
            if has_naming_keys(&config.naming_preset_json) {
                fetched_naming_val = Some(builtin_trash_naming_json(config.kind));
            }
        } else {
            let client = self.trash_client();
            let prev_etag = prev_state
                .as_ref()
                .and_then(|s| s.etag.as_deref())
                .or_else(|| {
                    existing_pin
                        .as_ref()
                        .and_then(|p| p.get("etag").and_then(Value::as_str))
                });
            let mut tree = client
                .fetch_tree(
                    &config.source_repo,
                    &config.source_branch,
                    prev_etag,
                    github_token,
                    force_refresh,
                )
                .await?;

            diff.etag = tree.etag.clone();
            if tree.not_modified {
                diff.not_modified = true;
                diff.tree_sha = prev_state
                    .as_ref()
                    .and_then(|s| s.tree_sha.clone())
                    .or_else(|| {
                        existing_pin
                            .as_ref()
                            .and_then(|p| p.get("tree_sha").and_then(Value::as_str))
                            .map(ToOwned::to_owned)
                    });
                let resp_etag = tree.etag.as_deref().or(prev_etag);
                let parsed_pin = parse_valid_config_pin(
                    existing_pin.as_ref(),
                    &config.id,
                    resp_etag,
                    diff.tree_sha.as_deref(),
                );
                match parsed_pin {
                    Some((pinned, pin_applied)) => {
                        if scheduled && revision.matches_applied {
                            revision.ensure_current(&self.db).await?;
                            let rev_id = existing_pin
                                .as_ref()
                                .and_then(|p| p.get("snapshot_json"))
                                .and_then(|s| s.get("review_id"))
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned);
                            let dig = existing_pin
                                .as_ref()
                                .and_then(|p| p.get("content_digest").and_then(Value::as_str))
                                .map(ToOwned::to_owned);
                            let prev_rev = existing_pin
                                .as_ref()
                                .and_then(|p| {
                                    p.get("local_preview_revision").and_then(Value::as_str)
                                })
                                .map(ToOwned::to_owned);
                            diff.review_id = rev_id.clone();
                            diff.content_digest = dig.clone();
                            diff.local_preview_revision = prev_rev.clone();
                            return Ok(TrashSyncReport {
                                config_id: config.id,
                                config_name: config.name,
                                kind: config.kind,
                                dry_run: effective_dry_run,
                                applied: !effective_dry_run,
                                target_revision,
                                review_id: rev_id,
                                content_digest: dig,
                                local_preview_revision: prev_rev,
                                diff,
                                stats: (!effective_dry_run).then(PolicySyncApplyStats::default),
                            });
                        }
                        let can_hydrate = if effective_dry_run {
                            true
                        } else {
                            !pin_applied && pinned.base_kind_rev == prior_kind_rev
                        };
                        if can_hydrate {
                            // Promote materialized 200 preview pin across 304 without preset fallback.
                            target_revision = pinned.target_revision;
                            diff.tree_sha = pinned.tree_sha.or(diff.tree_sha);
                            next_file_shas = pinned.file_shas;
                            for (tid, raw) in pinned.fetched_cfs {
                                if let Ok(ccf) =
                                    CustomFormat::from_canonical_or_arr_json(&raw, config.kind)
                                {
                                    fetched_cfs.insert(tid, ccf);
                                }
                            }
                            fetched_trash_profiles = pinned.fetched_trash_profiles;
                            fetched_qdefs = pinned.fetched_qdefs;
                            fetched_naming_val = pinned.fetched_naming_val;
                            hydrated_from_pin = true;
                        } else {
                            return Err(MonarrError::Policy(
                                "remote revision unavailable for changed policy".into(),
                            ));
                        }
                    }
                    None => {
                        if !effective_dry_run && !scheduled {
                            return Err(MonarrError::Policy(
                                "304 Not Modified without valid materialized config pin; re-run preview before applying"
                                    .into(),
                            ));
                        }
                        // Materialized pin missing or mismatched on 304 (scheduled or dry-run preview) -> 1 bounded unconditional refetch.
                        tree = client
                            .fetch_tree(
                                &config.source_repo,
                                &config.source_branch,
                                None,
                                github_token,
                                true,
                            )
                            .await?;
                        if tree.not_modified {
                            return Err(MonarrError::Policy(
                                "304 Not Modified without valid materialized config pin".into(),
                            ));
                        }
                        diff.not_modified = false;
                        diff.etag = tree.etag.clone();
                    }
                }
            }

            if !hydrated_from_pin {
                let tree_ref = if tree.tree_sha.is_empty() {
                    config.source_branch.as_str()
                } else {
                    target_revision = tree.tree_sha.clone();
                    diff.tree_sha = Some(tree.tree_sha.clone());
                    tree.tree_sha.as_str()
                };

                let metadata = client
                    .fetch_metadata(&config.source_repo, tree_ref, github_token)
                    .await?;
                let domain_paths = metadata.for_kind(is_movie);
                let tree_entry_by_path: HashMap<
                    &str,
                    &crate::policy::trash_client::TrashTreeEntry,
                > = tree.entries.iter().map(|e| (e.path.as_str(), e)).collect();
                if let Some(meta_entry) = tree_entry_by_path.get("metadata.json") {
                    next_file_shas.insert(meta_entry.path.clone(), meta_entry.sha.clone());
                }

                // Build targeted list of JSON paths to fetch from the Git tree
                let mut cf_paths_to_fetch = Vec::new();
                let existing_cf_by_tid: HashMap<&str, &CanonicalCustomFormatRow> = existing_cfs
                    .iter()
                    .filter_map(|c| c.trash_id.as_deref().map(|t| (t, c)))
                    .collect();

                // First fetch any referenced quality-profiles/*.json so we know their formatItems trash_ids too
                if !desired_profile_trash_ids.is_empty() {
                    let qp_paths =
                        matching_tree_paths(&tree.entries, &domain_paths.quality_profiles);
                    let qp_fetched = client
                        .fetch_json_batch(&config.source_repo, tree_ref, &qp_paths, github_token)
                        .await?;
                    for (path, val) in qp_fetched {
                        if let Some(tid) = val.get("trash_id").and_then(Value::as_str) {
                            if desired_profile_trash_set.contains(tid) {
                                for cf_tid in guide_format_ids(&val) {
                                    if desired_trash_set.insert(cf_tid.to_string()) {
                                        desired_trash_ids.push(cf_tid.to_string());
                                    }
                                }
                                fetched_trash_profiles.insert(tid.to_string(), val);
                                if let Some(e) = tree_entry_by_path.get(path.as_str()) {
                                    next_file_shas.insert(path, e.sha.clone());
                                }
                            }
                        }
                    }
                }

                let all_cf_entries: Vec<&crate::policy::trash_client::TrashTreeEntry> = tree
                    .entries
                    .iter()
                    .filter(|e| path_under_any(&e.path, &domain_paths.custom_formats))
                    .collect();

                // Check if any desired trash_id is not yet in DB or if any CF blob SHA changed
                let need_all_cf_scan = !desired_trash_ids.is_empty();
                if need_all_cf_scan {
                    for entry in all_cf_entries {
                        let prev_sha = prev_state
                            .as_ref()
                            .and_then(|s| s.file_shas.get(&entry.path))
                            .map(String::as_str);
                        let missing_in_db = desired_trash_ids
                            .iter()
                            .any(|tid| !existing_cf_by_tid.contains_key(tid.as_str()));
                        if prev_sha != Some(entry.sha.as_str()) || missing_in_db || force_refresh {
                            cf_paths_to_fetch.push(entry.path.clone());
                        }
                    }
                }

                if !cf_paths_to_fetch.is_empty() {
                    let fetched = client
                        .fetch_json_batch(
                            &config.source_repo,
                            tree_ref,
                            &cf_paths_to_fetch,
                            github_token,
                        )
                        .await?;
                    for (path, val) in fetched {
                        match CustomFormat::from_canonical_or_arr_json(&val, config.kind) {
                            Ok(ccf) => {
                                if let Some(e) = tree_entry_by_path.get(path.as_str()) {
                                    next_file_shas.insert(path.clone(), e.sha.clone());
                                }
                                if let Some(ref tid) = ccf.trash_id {
                                    if desired_trash_ids.is_empty()
                                        || desired_trash_set.contains(tid.as_str())
                                    {
                                        fetched_cfs.insert(tid.clone(), ccf);
                                    }
                                }
                            }
                            Err(err) => {
                                diff.errors.push(format!("{path}: {err}"));
                            }
                        }
                    }
                }

                // Rehydrate any unchanged desired CFs from existing DB rows if their blob SHA did not change
                for tid in &desired_trash_ids {
                    if !force_refresh && !fetched_cfs.contains_key(tid) {
                        if let Some(existing) = existing_cf_by_tid.get(tid.as_str()) {
                            fetched_cfs.insert(tid.clone(), existing.to_canonical_custom_format());
                        }
                    }
                }

                // Fetch selected quality definition file
                if let Some(ref qdef_type) = config.quality_definition_type {
                    let qd_paths = matching_tree_paths(&tree.entries, &domain_paths.qualities);
                    let target_file = format!("{}.json", qdef_type.trim().to_ascii_lowercase());
                    if let Some(path) = qd_paths.iter().find(|p| {
                        p.rsplit('/')
                            .next()
                            .is_some_and(|f| f.eq_ignore_ascii_case(&target_file))
                    }) {
                        match client
                            .fetch_raw_json(&config.source_repo, tree_ref, path, github_token)
                            .await
                        {
                            Ok(val) => {
                                let ratio = config
                                    .naming_preset_json
                                    .get("preferred_ratio")
                                    .and_then(Value::as_f64);
                                match parse_trash_quality_sizes_json(&val, config.kind, ratio) {
                                    Ok(defs) => {
                                        fetched_qdefs = Some(defs);
                                        if let Some(e) = tree_entry_by_path.get(path.as_str()) {
                                            next_file_shas.insert(path.clone(), e.sha.clone());
                                        }
                                    }
                                    Err(err) => diff.errors.push(format!("{path}: {err}")),
                                }
                            }
                            Err(e) => diff.errors.push(format!("{path}: {e}")),
                        }
                    } else {
                        diff.warnings.push(format!(
                            "quality_definition '{qdef_type}' not found in upstream paths; skipping"
                        ));
                    }
                }

                // Fetch naming scheme JSON if naming presets are requested
                if has_naming_keys(&config.naming_preset_json) {
                    let naming_paths = matching_tree_paths(&tree.entries, &domain_paths.naming);
                    if let Some(path) = naming_paths.first() {
                        match client
                            .fetch_raw_json(&config.source_repo, tree_ref, path, github_token)
                            .await
                        {
                            Ok(val) => {
                                fetched_naming_val = Some(val);
                                if let Some(e) = tree_entry_by_path.get(path.as_str()) {
                                    next_file_shas.insert(path.clone(), e.sha.clone());
                                }
                            }
                            Err(e) => diff.errors.push(format!("{path}: {e}")),
                        }
                    }
                }
            }
        }

        // Fail cleanly before touching SQLite if any upstream file parse failed
        if !diff.errors.is_empty() {
            return Err(MonarrError::Parse(format!(
                "TRaSH sync aborted due to {} upstream error(s): {}",
                diff.errors.len(),
                diff.errors.join("; ")
            )));
        }

        // A pinned preview answers a 304 without the profile download above, so the
        // formats that guide profiles list have to be added here as well.
        for tid in fetched_trash_profiles.values().flat_map(guide_format_ids) {
            if desired_trash_set.insert(tid.to_string()) {
                desired_trash_ids.push(tid.to_string());
            }
        }

        for tid in &desired_trash_ids {
            if !fetched_cfs.contains_key(tid) {
                diff.warnings.push(format!(
                    "requested TRaSH custom format '{tid}' was not found in upstream repository"
                ));
            }
        }

        let allow_builtin_profile_fallback = config.source_repo.eq_ignore_ascii_case("builtin");
        if (!allow_builtin_profile_fallback
            && desired_profile_trash_ids
                .iter()
                .any(|tid| !fetched_trash_profiles.contains_key(tid)))
            || (has_naming_keys(&config.naming_preset_json) && fetched_naming_val.is_none())
            || !diff.warnings.is_empty()
        {
            return Err(MonarrError::Policy(
                "unresolved policy references, existing revision retained".into(),
            ));
        }
        // Build CF diff + upsert rows
        let mut batch = PolicySyncApplyBatch {
            guard: Some(revision.clone()),
            ..Default::default()
        };
        let mut active_cfs_by_tid: HashMap<String, CanonicalCustomFormat> = HashMap::new();
        for existing in &existing_cfs {
            if let Some(ref tid) = existing.trash_id {
                active_cfs_by_tid.insert(tid.clone(), existing.to_canonical_custom_format());
            }
        }

        for tid in &desired_trash_ids {
            let Some(ccf) = fetched_cfs.get(tid) else {
                continue;
            };
            let matched = existing_cfs
                .iter()
                .find(|c| c.trash_id.as_deref() == Some(tid.as_str()))
                .or_else(|| {
                    if config.replace_existing_custom_formats {
                        existing_cfs
                            .iter()
                            .find(|c| c.name.eq_ignore_ascii_case(&ccf.format.name))
                    } else {
                        None
                    }
                });

            if let Some(prev) = matched {
                if prev.managed_by == "user" {
                    return Err(MonarrError::Policy(format!(
                        "cannot overwrite user-owned custom format '{}'",
                        prev.name
                    )));
                }
            }
            let target_id = matched
                .map(|m| m.id.clone())
                .unwrap_or_else(|| ccf.format.id.clone());

            let row = CanonicalCustomFormatRow {
                id: target_id.clone(),
                name: ccf.format.name.clone(),
                kind: config.kind,
                include_when_renaming: ccf.format.include_when_renaming,
                specifications: ccf.format.specifications.clone(),
                trash_id: Some(tid.clone()),
                default_score: ccf.format.default_score,
                managed_by: "trash".to_string(),
                trash_scores: ccf.trash_scores.clone(),
                updated_at: now,
            };

            let mut canonical_updated = ccf.clone();
            canonical_updated.format.id = target_id.clone();
            canonical_updated.managed_by = "trash".to_string();
            active_cfs_by_tid.insert(tid.clone(), canonical_updated);

            match matched {
                None => {
                    diff.added_custom_formats.push(CfDiffItem {
                        id: target_id,
                        trash_id: Some(tid.clone()),
                        name: ccf.format.name.clone(),
                        reason: "new TRaSH custom format".into(),
                    });
                    batch.upsert_custom_formats.push(row);
                }
                Some(prev) => {
                    let changed = prev.name != row.name
                        || prev.include_when_renaming != row.include_when_renaming
                        || prev.specifications != row.specifications
                        || prev.trash_scores != row.trash_scores
                        || prev.trash_id != row.trash_id
                        || prev.default_score != row.default_score;
                    if changed {
                        diff.updated_custom_formats.push(CfDiffItem {
                            id: target_id,
                            trash_id: Some(tid.clone()),
                            name: ccf.format.name.clone(),
                            reason: "specs or scores changed".into(),
                        });
                        batch.upsert_custom_formats.push(row);
                    }
                }
            }
        }

        // Scoped pruning (`delete_old_custom_formats`): ONLY prune `managed_by = 'trash'` CFs
        // whose `trash_id` is absent from all enabled configs for this `MediaKind`.
        if config.delete_old_custom_formats {
            let mut active_tids_for_kind: HashSet<String> =
                desired_trash_ids.iter().cloned().collect();
            for other in &all_configs_same_kind {
                if !other.enabled || other.id == config.id {
                    continue;
                }
                for blk in parse_cf_blocks(&other.custom_formats_json) {
                    active_tids_for_kind.extend(blk.trash_ids);
                }
                // A guide profile names its formats upstream, not in the config.
                for spec in parse_profile_specs(&other.quality_profiles_json) {
                    let Some(profile) = existing_profiles
                        .iter()
                        .find(|p| p.trash_id.is_some() && p.trash_id == spec.trash_id)
                    else {
                        continue;
                    };
                    active_tids_for_kind.extend(
                        existing_cfs
                            .iter()
                            .filter(|cf| profile.profile.format_scores.contains_key(&cf.id))
                            .filter_map(|cf| cf.trash_id.clone()),
                    );
                }
            }
            for prev in &existing_cfs {
                if prev.managed_by != "trash" {
                    continue;
                }
                let still_referenced = prev
                    .trash_id
                    .as_deref()
                    .is_some_and(|t| active_tids_for_kind.contains(t));
                if !still_referenced {
                    diff.pruned_custom_formats.push(CfDiffItem {
                        id: prev.id.clone(),
                        trash_id: prev.trash_id.clone(),
                        name: prev.name.clone(),
                        reason: "delete_old_custom_formats (managed_by=trash)".into(),
                    });
                    batch
                        .prune_custom_format_ids
                        .push((prev.id.clone(), config.kind));
                }
            }
        }

        // Build Quality Profiles diff + upserts
        let cf_ref_map: HashMap<String, &CanonicalCustomFormat> = active_cfs_by_tid
            .iter()
            .map(|(k, v)| (k.clone(), v))
            .collect();
        let cf_by_id: HashMap<&str, &CanonicalCustomFormat> = active_cfs_by_tid
            .values()
            .map(|v| (v.format.id.as_str(), v))
            .collect();
        let pruned_id_set: HashSet<&str> = batch
            .prune_custom_format_ids
            .iter()
            .map(|(id, _)| id.as_str())
            .collect();

        for qp_spec in &requested_profiles {
            let existing = qp_spec
                .trash_id
                .as_deref()
                .and_then(|tid| {
                    existing_profiles
                        .iter()
                        .find(|p| p.trash_id.as_deref() == Some(tid))
                })
                .or_else(|| {
                    existing_profiles
                        .iter()
                        .find(|p| p.name.eq_ignore_ascii_case(&qp_spec.name))
                });

            if let Some(prev) = existing {
                if prev.managed_by == "user" {
                    return Err(MonarrError::Policy(format!(
                        "cannot overwrite user-owned quality profile '{}'",
                        prev.name
                    )));
                }
            }
            let mut next_profile = if let Some(val) = qp_spec
                .trash_id
                .as_deref()
                .and_then(|tid| fetched_trash_profiles.get(tid))
            {
                ArrQualityProfile::from_trash_profile_json(
                    val,
                    config.kind,
                    &cf_ref_map,
                    qp_spec.score_set.as_deref(),
                )
                .map_err(|_| MonarrError::Parse("invalid upstream quality profile".into()))?
            } else if let Some(prev) = existing {
                prev.profile.clone()
            } else {
                ArrQualityProfile::preset(&qp_spec.name, config.kind)
            };

            let target_qp_id = existing.map(|e| e.id.clone()).unwrap_or_else(|| {
                qp_spec
                    .trash_id
                    .as_ref()
                    .map(|t| format!("trash:{}:{t}", config.kind.as_str()))
                    .unwrap_or_else(|| {
                        format!(
                            "policy:{}:{}",
                            config.kind.as_str(),
                            slugify_id(&qp_spec.name)
                        )
                    })
            });
            next_profile.id = target_qp_id.clone();
            // Without a name of its own the entry is called after its guide id.
            let unnamed = qp_spec.trash_id.as_ref() == Some(&qp_spec.name);
            if let Some(prev) = existing.filter(|_| unnamed) {
                next_profile.name = prev.name.clone();
            } else if !unnamed || next_profile.name.trim().is_empty() {
                next_profile.name = qp_spec.name.clone();
            }
            next_profile.kind = config.kind;

            let old_profile_snapshot = existing.map(|e| e.profile.clone());
            let mut settings_changes = Vec::new();

            if let Some(min_fs) = qp_spec.min_format_score {
                if next_profile.min_format_score != min_fs {
                    settings_changes.push(format!(
                        "min_format_score: {} -> {min_fs}",
                        next_profile.min_format_score
                    ));
                    next_profile.min_format_score = min_fs;
                }
            }
            if let Some(min_up) = qp_spec.min_upgrade_format_score {
                if next_profile.min_upgrade_format_score != min_up {
                    settings_changes.push(format!(
                        "min_upgrade_format_score: {} -> {min_up}",
                        next_profile.min_upgrade_format_score
                    ));
                    next_profile.min_upgrade_format_score = min_up;
                }
            }
            if let Some(ref up) = qp_spec.upgrade {
                if let Some(allowed) = up.allowed {
                    if next_profile.upgrade_allowed != allowed {
                        settings_changes.push(format!(
                            "upgrade_allowed: {} -> {allowed}",
                            next_profile.upgrade_allowed
                        ));
                        next_profile.upgrade_allowed = allowed;
                    }
                }
                if let Some(until_score) = up.until_score {
                    if next_profile.cutoff_format_score != until_score {
                        settings_changes.push(format!(
                            "cutoff_format_score: {} -> {until_score}",
                            next_profile.cutoff_format_score
                        ));
                        next_profile.cutoff_format_score = until_score;
                    }
                }
            }

            if !qp_spec.qualities.is_empty() {
                apply_yaml_qualities_to_profile(
                    &mut next_profile,
                    qp_spec,
                    config.kind,
                    &mut settings_changes,
                );
            }
            if let Some(ref until_q) = qp_spec
                .upgrade
                .as_ref()
                .and_then(|u| u.until_quality.clone())
            {
                if let Some(found_id) = find_profile_item_id(&next_profile, until_q) {
                    if next_profile.cutoff_id != found_id {
                        settings_changes.push(format!(
                            "cutoff_id: {} -> {found_id} ({until_q})",
                            next_profile.cutoff_id
                        ));
                        next_profile.cutoff_id = found_id;
                    }
                }
            }
            next_profile.ensure_valid_cutoff();

            // Remove scores for pruned CFs
            next_profile
                .format_scores
                .retain(|k, _| !pruned_id_set.contains(k.as_str()));

            // Apply reset_unmatched_scores
            let mut assigned_cf_ids: HashSet<String> = HashSet::new();
            let score_set = qp_spec
                .score_set
                .as_deref()
                .or_else(|| existing.and_then(|e| e.score_set.as_deref()));

            for blk in &requested_cf_blocks {
                let target_assign = blk.assign_scores_to.iter().find(|a| {
                    a.name.eq_ignore_ascii_case(&qp_spec.name)
                        || (a.trash_id.is_some() && a.trash_id == qp_spec.trash_id)
                });
                let Some(assign) = target_assign else {
                    continue;
                };
                for tid in &blk.trash_ids {
                    if let Some(ccf) = active_cfs_by_tid.get(tid) {
                        let resolved_score = assign
                            .score
                            .or_else(|| ccf.score_for_set(score_set))
                            .unwrap_or(0);
                        assigned_cf_ids.insert(ccf.format.id.clone());
                        next_profile
                            .format_scores
                            .insert(ccf.format.id.clone(), resolved_score);
                    }
                }
            }

            if let Some(ref reset) = qp_spec.reset_unmatched_scores {
                if reset.enabled {
                    let except_l: Vec<String> = reset
                        .except
                        .iter()
                        .map(|s| s.trim().to_ascii_lowercase())
                        .collect();
                    let keys: Vec<String> = next_profile.format_scores.keys().cloned().collect();
                    for k in keys {
                        if assigned_cf_ids.contains(&k) {
                            continue;
                        }
                        let cf_name_l = cf_by_id
                            .get(k.as_str())
                            .map(|c| c.format.name.to_ascii_lowercase())
                            .unwrap_or_else(|| k.to_ascii_lowercase());
                        let is_except = except_l
                            .iter()
                            .any(|ex| ex == &k.to_ascii_lowercase() || ex == &cf_name_l);
                        if !is_except {
                            next_profile.format_scores.insert(k, 0);
                        }
                    }
                }
            }

            if let Some(ref prev) = old_profile_snapshot {
                settings_changes = profile_setting_changes(prev, &next_profile);
            }

            let mut score_changes = Vec::new();
            for (cf_id, &old_score) in old_profile_snapshot.iter().flat_map(|p| &p.format_scores) {
                if old_score != 0
                    && !next_profile.format_scores.contains_key(cf_id)
                    && !pruned_id_set.contains(cf_id.as_str())
                {
                    score_changes.push(ScoreDelta {
                        cf_id: cf_id.clone(),
                        cf_name: cf_by_id
                            .get(cf_id.as_str())
                            .map_or_else(|| cf_id.clone(), |c| c.format.name.clone()),
                        old_score: Some(old_score),
                        new_score: 0,
                    });
                }
            }
            for (cf_id, &new_score) in &next_profile.format_scores {
                let old_score = old_profile_snapshot
                    .as_ref()
                    .and_then(|p| p.format_scores.get(cf_id).copied());
                if old_score != Some(new_score) {
                    let cf_name = cf_by_id
                        .get(cf_id.as_str())
                        .map(|c| c.format.name.clone())
                        .unwrap_or_else(|| cf_id.clone());
                    score_changes.push(ScoreDelta {
                        cf_id: cf_id.clone(),
                        cf_name,
                        old_score,
                        new_score,
                    });
                }
            }

            if existing.is_none() || !score_changes.is_empty() || !settings_changes.is_empty() {
                let action = if existing.is_none() {
                    "create"
                } else {
                    "update"
                }
                .to_string();
                diff.quality_profiles.push(QpDiffItem {
                    id: target_qp_id.clone(),
                    name: next_profile.name.clone(),
                    action,
                    score_changes,
                    settings_changes,
                });
                batch
                    .upsert_quality_profiles
                    .push(CanonicalQualityProfileRow {
                        id: target_qp_id,
                        name: next_profile.name.clone(),
                        kind: config.kind,
                        source_app: Some("TRaSH-Guides".to_string()),
                        profile: next_profile,
                        trash_id: qp_spec.trash_id.clone(),
                        score_set: qp_spec.score_set.clone(),
                        managed_by: "trash".to_string(),
                        updated_at: now,
                    });
            }
        }

        // Build Quality Definitions diff + upserts
        if let Some(ref defs) = fetched_qdefs {
            let is_movie = config.kind == MediaKind::Movie;
            for d in defs {
                let qid = if is_movie {
                    d.quality.radarr_id()
                } else {
                    d.quality.sonarr_id()
                };
                if qid == 0 && d.quality != ArrQuality::Unknown {
                    continue;
                }
                let new_min = d.min_size.unwrap_or(0.0);
                let new_max = d.max_size.unwrap_or(0.0);
                let new_pref = d.preferred_size.unwrap_or(95.0);
                let prev = existing_qdefs.iter().find(|r| r.quality_id == qid);
                let changed = match prev {
                    None => true,
                    Some(p) => {
                        (p.min_size - new_min).abs() > 0.01
                            || (p.max_size - new_max).abs() > 0.01
                            || (p.preferred_size - new_pref).abs() > 0.01
                    }
                };
                if changed {
                    diff.quality_definitions.push(QdDiffItem {
                        quality_id: qid,
                        title: d.title.clone(),
                        old_min: prev.map(|p| p.min_size),
                        old_max: prev.map(|p| p.max_size),
                        old_preferred: prev.map(|p| p.preferred_size),
                        new_min,
                        new_max,
                        new_preferred: new_pref,
                    });
                    batch.upsert_quality_definitions.push(QualityDefinitionRow {
                        kind: config.kind,
                        quality_id: qid,
                        title: d.title.clone(),
                        min_size: new_min,
                        max_size: new_max,
                        preferred_size: new_pref,
                        updated_at: now,
                    });
                }
            }
        }

        // Build Naming Config diff + upsert
        if let Some(ref naming_val) = fetched_naming_val {
            let existing_naming_json = self.db.get_naming_config(config.kind).await?;
            if is_movie {
                let old_cfg = existing_naming_json
                    .as_ref()
                    .and_then(|v| RadarrNamingConfig::from_canonical_or_arr_json(v).ok())
                    .unwrap_or_default();
                let mut new_cfg = old_cfg.clone();
                let preset: TrashRadarrNamingPreset =
                    serde_json::from_value(config.naming_preset_json.clone()).unwrap_or_default();
                new_cfg
                    .apply_trash_naming(naming_val, &preset)
                    .map_err(MonarrError::Parse)?;
                if old_cfg.movie_folder_format != new_cfg.movie_folder_format {
                    diff.naming_changes.push(NamingDiffItem {
                        field: "movie_folder_format".into(),
                        old_value: old_cfg.movie_folder_format,
                        new_value: new_cfg.movie_folder_format.clone(),
                    });
                }
                if old_cfg.standard_movie_format != new_cfg.standard_movie_format {
                    diff.naming_changes.push(NamingDiffItem {
                        field: "standard_movie_format".into(),
                        old_value: old_cfg.standard_movie_format,
                        new_value: new_cfg.standard_movie_format.clone(),
                    });
                }
                if old_cfg.rename_movies != new_cfg.rename_movies {
                    diff.naming_changes.push(NamingDiffItem {
                        field: "rename_movies".into(),
                        old_value: old_cfg.rename_movies.to_string(),
                        new_value: new_cfg.rename_movies.to_string(),
                    });
                }
                diff.naming_preview = Some(new_cfg.preview_sample());
                if !diff.naming_changes.is_empty() {
                    batch.upsert_naming_config = Some((
                        config.kind,
                        serde_json::to_value(&new_cfg)
                            .map_err(|e| MonarrError::Internal(e.to_string()))?,
                    ));
                }
            } else {
                let old_cfg = existing_naming_json
                    .as_ref()
                    .and_then(|v| SonarrNamingConfig::from_canonical_or_arr_json(v).ok())
                    .unwrap_or_default();
                let mut new_cfg = old_cfg.clone();
                let preset: TrashSonarrNamingPreset =
                    serde_json::from_value(config.naming_preset_json.clone()).unwrap_or_default();
                new_cfg
                    .apply_trash_naming(naming_val, &preset)
                    .map_err(MonarrError::Parse)?;
                if old_cfg.series_folder_format != new_cfg.series_folder_format {
                    diff.naming_changes.push(NamingDiffItem {
                        field: "series_folder_format".into(),
                        old_value: old_cfg.series_folder_format,
                        new_value: new_cfg.series_folder_format.clone(),
                    });
                }
                if old_cfg.season_folder_format != new_cfg.season_folder_format {
                    diff.naming_changes.push(NamingDiffItem {
                        field: "season_folder_format".into(),
                        old_value: old_cfg.season_folder_format,
                        new_value: new_cfg.season_folder_format.clone(),
                    });
                }
                if old_cfg.standard_episode_format != new_cfg.standard_episode_format {
                    diff.naming_changes.push(NamingDiffItem {
                        field: "standard_episode_format".into(),
                        old_value: old_cfg.standard_episode_format,
                        new_value: new_cfg.standard_episode_format.clone(),
                    });
                }
                if old_cfg.daily_episode_format != new_cfg.daily_episode_format {
                    diff.naming_changes.push(NamingDiffItem {
                        field: "daily_episode_format".into(),
                        old_value: old_cfg.daily_episode_format,
                        new_value: new_cfg.daily_episode_format.clone(),
                    });
                }
                if old_cfg.anime_episode_format != new_cfg.anime_episode_format {
                    diff.naming_changes.push(NamingDiffItem {
                        field: "anime_episode_format".into(),
                        old_value: old_cfg.anime_episode_format,
                        new_value: new_cfg.anime_episode_format.clone(),
                    });
                }
                if old_cfg.rename_episodes != new_cfg.rename_episodes {
                    diff.naming_changes.push(NamingDiffItem {
                        field: "rename_episodes".into(),
                        old_value: old_cfg.rename_episodes.to_string(),
                        new_value: new_cfg.rename_episodes.to_string(),
                    });
                }
                diff.naming_preview = Some(new_cfg.preview_sample());
                if !diff.naming_changes.is_empty() {
                    batch.upsert_naming_config = Some((
                        config.kind,
                        serde_json::to_value(&new_cfg)
                            .map_err(|e| MonarrError::Internal(e.to_string()))?,
                    ));
                }
            }
        }

        let total_changes = diff.total_changes();
        let serialized_cfs: BTreeMap<String, Value> = fetched_cfs
            .iter()
            .filter_map(|(k, v)| serde_json::to_value(v).ok().map(|val| (k.clone(), val)))
            .collect();
        let pin_digest = sha256_json(&(
            &config.id,
            &config.source_repo,
            &target_revision,
            &diff.tree_sha,
            &next_file_shas,
            &serialized_cfs,
            &fetched_trash_profiles,
            &fetched_qdefs,
            &fetched_naming_val,
        ))?;
        let preview_rev = sha256_json(&(
            "config-preview-v1",
            &config_scope_key,
            &prior_kind_rev,
            &pin_digest,
            &target_revision,
        ))?;
        let review_id = if effective_dry_run {
            next_policy_review_id()
        } else if let Some((ref raw_pin, ref pinned_meta, ref expected_rev_id)) = manual_pin {
            if pinned_meta.base_kind_rev != prior_kind_rev {
                return Err(MonarrError::Policy(
                    "policy changed locally after preview; re-run preview before applying".into(),
                ));
            }
            let same_digest = raw_pin.get("content_digest").and_then(Value::as_str)
                == Some(pin_digest.as_str())
                && raw_pin
                    .get("local_preview_revision")
                    .and_then(Value::as_str)
                    == Some(preview_rev.as_str());
            if !same_digest {
                return Err(MonarrError::Policy(
                    "upstream policy content changed since preview; re-run preview before applying"
                        .into(),
                ));
            }
            expected_rev_id.clone()
        } else {
            next_policy_review_id()
        };

        diff.review_id = Some(review_id.clone());
        diff.content_digest = Some(pin_digest.clone());
        diff.local_preview_revision = Some(preview_rev.clone());
        let diff_json =
            serde_json::to_value(&diff).map_err(|e| MonarrError::Internal(e.to_string()))?;

        let pinned_cfg = PinnedConfigSnapshot {
            config_id: config.id.clone(),
            source_repo: config.source_repo.clone(),
            target_revision: target_revision.clone(),
            tree_sha: diff.tree_sha.clone(),
            base_kind_rev: prior_kind_rev.clone(),
            file_shas: next_file_shas.clone(),
            fetched_cfs: serialized_cfs,
            fetched_trash_profiles,
            fetched_qdefs,
            fetched_naming_val,
            review_id: Some(review_id.clone()),
        };
        let mut pin_val = json!({
            "scope_key": config_scope_key,
            "source": if config.source_repo.eq_ignore_ascii_case("builtin") { "builtin" } else { "recyclarr" },
            "kind": config.kind.as_str(),
            "etag": diff.etag,
            "tree_sha": diff.tree_sha,
            "upstream_revision": target_revision,
            "content_digest": pin_digest,
            "local_preview_revision": preview_rev,
            "snapshot_json": pinned_cfg,
            "pinned_at": now.to_rfc3339(),
        });

        let stats = if effective_dry_run {
            // Previews validate there were no concurrent edits and only update the pinned upstream snapshot.
            revision.ensure_current(&self.db).await?;
            self.db.upsert_policy_sync_pin(&pin_val).await?;
            None
        } else {
            let _permit = self
                .acquire_write("policy.sync_policy_config", Some(config.kind))
                .await?;
            if let Some(obj) = pin_val.as_object_mut() {
                obj.insert("applied_revision".into(), json!(target_revision));
                obj.insert("applied_digest".into(), json!(pin_digest));
                obj.insert("applied_at".into(), json!(now.to_rfc3339()));
            }
            batch.upsert_pin = Some(pin_val);
            batch.expected_kind_revision = Some((config.kind, prior_kind_rev.clone()));
            if !scheduled {
                batch.expected_unapplied_pin = Some((
                    config_scope_key.clone(),
                    review_id.clone(),
                    pin_digest.clone(),
                    preview_rev.clone(),
                ));
            }
            batch.history_record = Some((
                config_scope_key,
                config.kind,
                "recyclarr".into(),
                prior_kind_rev,
                target_revision.clone(),
            ));
            batch.upsert_sync_state = Some(CanonicalPolicySyncStateRow {
                bundle_id: config.id.clone(),
                etag: diff.etag.clone(),
                upstream_sha: diff.tree_sha.clone(),
                tree_sha: diff.tree_sha.clone(),
                file_shas: next_file_shas,
                last_checked_at: now,
                last_applied_at: Some(now),
                last_diff_json: diff_json,
            });
            let stats = apply_policy_sync_tx(&self.db, &batch).await?;
            self.events.publish(MonarrEvent::PolicyBundleSynced {
                bundle_id: config.id.clone(),
                dry_run: false,
                changes: total_changes,
                at: now,
            });
            Some(stats)
        };

        Ok(TrashSyncReport {
            config_id: config.id,
            config_name: config.name,
            kind: config.kind,
            dry_run: effective_dry_run,
            applied: !effective_dry_run,
            target_revision,
            review_id: Some(review_id),
            content_digest: Some(pin_digest),
            local_preview_revision: Some(preview_rev),
            diff,
            stats,
        })
    }

    pub async fn sync_all_enabled_configs(
        &self,
        dry_run: Option<bool>,
        force_refresh: bool,
        github_token: Option<&str>,
    ) -> Result<Vec<TrashSyncReport>> {
        self.sync_all_enabled_configs_inner(dry_run, force_refresh, github_token, false)
            .await
    }

    pub async fn sync_all_enabled_configs_scheduled(
        &self,
        dry_run: Option<bool>,
        force_refresh: bool,
        github_token: Option<&str>,
    ) -> Result<Vec<TrashSyncReport>> {
        self.sync_all_enabled_configs_inner(dry_run, force_refresh, github_token, true)
            .await
    }

    async fn sync_all_enabled_configs_inner(
        &self,
        dry_run: Option<bool>,
        force_refresh: bool,
        github_token: Option<&str>,
        scheduled: bool,
    ) -> Result<Vec<TrashSyncReport>> {
        let configs = list_policy_sync_configs(&self.db, None).await?;
        let mut reports = Vec::new();
        let mut errors = Vec::new();
        for cfg in configs.into_iter().filter(|c| c.enabled) {
            // Periodic and batch work cannot implicitly approve deletions.
            let preview = if cfg.delete_old_custom_formats {
                Some(true)
            } else {
                dry_run
            };
            let res = if scheduled {
                self.sync_policy_config_scheduled(&cfg.id, preview, force_refresh, github_token)
                    .await
            } else {
                self.sync_policy_config(&cfg.id, preview, force_refresh, github_token)
                    .await
            };
            match res {
                Ok(report) => reports.push(report),
                Err(err) => {
                    warn!(config_id = %cfg.id, error = %err, "policy sync config failed; continuing remaining configs");
                    errors.push(format!("{}: {err}", cfg.id));
                }
            }
        }
        if reports.is_empty() && !errors.is_empty() {
            return Err(MonarrError::Policy(format!(
                "all enabled policy sync configs failed: {}",
                errors.join("; ")
            )));
        }
        Ok(reports)
    }

    /// Legacy bundle sync endpoint upgraded to resolve a canonical policy snapshot,
    /// guard 304 responses with a pinned materialized payload (refetching once or holding on miss),
    /// revalidate write authority, and commit atomically in one SQLite transaction.
    pub async fn sync_bundle(
        &self,
        bundle_id: &str,
        dry_run: Option<bool>,
    ) -> Result<PolicySyncResult> {
        self.sync_bundle_inner(
            bundle_id,
            dry_run,
            PolicyReviewExpectation::default(),
            false,
        )
        .await
    }

    pub async fn sync_bundle_reviewed(
        &self,
        bundle_id: &str,
        dry_run: Option<bool>,
        expected: PolicyReviewExpectation,
    ) -> Result<PolicySyncResult> {
        self.sync_bundle_inner(bundle_id, dry_run, expected, false)
            .await
    }

    pub async fn sync_bundle_scheduled(
        &self,
        bundle_id: &str,
        dry_run: Option<bool>,
    ) -> Result<PolicySyncResult> {
        self.sync_bundle_inner(bundle_id, dry_run, PolicyReviewExpectation::default(), true)
            .await
    }

    async fn sync_bundle_inner(
        &self,
        bundle_id: &str,
        dry_run: Option<bool>,
        expected: PolicyReviewExpectation,
        scheduled: bool,
    ) -> Result<PolicySyncResult> {
        let _guard = self
            .sync_lock
            .try_lock()
            .map_err(|_| MonarrError::Policy("conflict: policy sync already in progress".into()))?;
        let cfg = self.current_cfg();
        let effective_dry_run = Self::resolve_effective_preview(dry_run, cfg.dry_run);
        let (mut spec, mut profile) = Self::builtin_bundles()
            .into_iter()
            .find(|(s, _)| s.id == bundle_id)
            .ok_or_else(|| {
                MonarrError::NotFound(format!("policy bundle '{bundle_id}' not found"))
            })?;
        if !effective_dry_run {
            let _preflight = self
                .acquire_write("policy.sync_bundle", Some(spec.target_kind))
                .await?;
        }

        let scope_key = format!("bundle:{}", spec.id);
        let prior_kind_rev = kind_policy_revision_snapshot(&self.db, spec.target_kind).await?;
        let existing_bundles = self.db.list_policy_bundles().await?;
        let previous_revision = existing_bundles
            .iter()
            .find(|b| b.id == spec.id)
            .map(|b| b.revision.clone());

        let existing_cfs = list_canonical_custom_formats(&self.db, Some(spec.target_kind)).await?;
        let existing_profile = list_canonical_quality_profiles(&self.db, Some(spec.target_kind))
            .await?
            .into_iter()
            .find(|p| p.name.eq_ignore_ascii_case(&spec.profile_name));

        let prev_sync_state = self.db.get_policy_sync_state(&spec.id).await?;
        let existing_pin = self.db.get_policy_sync_pin(&scope_key).await?;
        let manual_pin = if !effective_dry_run && !scheduled {
            validate_review_expectation_format(&expected)?;
            let raw_pin = existing_pin.as_ref().ok_or_else(|| {
                MonarrError::Policy(
                    "missing or invalid unapplied policy preview pin; re-run preview before applying"
                        .into(),
                )
            })?;
            let (pinned_meta, pin_applied) =
                parse_valid_bundle_pin(Some(raw_pin), &spec.id, spec.target_kind, None)
                    .ok_or_else(|| {
                        MonarrError::Policy(
                            "missing or invalid unapplied policy preview pin; re-run preview before applying"
                                .into(),
                        )
                    })?;
            let rev_id = match_existing_review_pin(
                &expected,
                raw_pin,
                pin_applied,
                &pinned_meta.base_kind_rev,
                &prior_kind_rev,
            )?;
            Some((raw_pin.clone(), pinned_meta, rev_id))
        } else {
            None
        };

        let prev_etag = existing_pin
            .as_ref()
            .and_then(|p| p.get("etag").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .or_else(|| prev_sync_state.as_ref().and_then(|s| s.etag.clone()));

        let mut upstream = self
            .fetch_upstream_bundle(&cfg, &spec, prev_etag.as_deref(), true)
            .await?;

        let mut resp_etag_for_diff = upstream
            .as_ref()
            .and_then(|u| u.etag.clone())
            .or_else(|| prev_sync_state.as_ref().and_then(|s| s.etag.clone()));
        let mut not_modified = false;

        if upstream.as_ref().is_some_and(|u| u.not_modified) {
            not_modified = true;
            let resp_etag = upstream
                .as_ref()
                .and_then(|u| u.etag.as_deref())
                .or(prev_etag.as_deref());
            match parse_valid_bundle_pin(
                existing_pin.as_ref(),
                &spec.id,
                spec.target_kind,
                resp_etag,
            ) {
                Some((pinned, pin_applied)) => {
                    if !effective_dry_run && !scheduled {
                        if pin_applied || pinned.base_kind_rev != prior_kind_rev {
                            return Err(MonarrError::Policy(
                                "policy changed locally after preview; re-run preview before applying"
                                    .into(),
                            ));
                        }
                        let mut restored = pinned.upstream_payload;
                        restored.not_modified = true;
                        restored.etag = resp_etag.map(ToOwned::to_owned).or(restored.etag);
                        upstream = Some(restored);
                    } else if !effective_dry_run
                        && !pin_applied
                        && pinned.base_kind_rev != prior_kind_rev
                    {
                        return Err(MonarrError::Policy(
                            "policy changed locally after preview; re-run preview before applying"
                                .into(),
                        ));
                    } else if pin_applied && existing_profile.is_none() {
                        // Active DB was wiped/missing despite applied pin: force 1 bounded refetch (preview/scheduled only).
                        upstream = self.refetch_bundle_or_hold(&cfg, &spec).await?;
                        not_modified = false;
                        resp_etag_for_diff = upstream.as_ref().and_then(|u| u.etag.clone());
                    } else {
                        let mut restored = pinned.upstream_payload;
                        restored.not_modified = true;
                        restored.etag = resp_etag.map(ToOwned::to_owned).or(restored.etag);
                        upstream = Some(restored);
                    }
                }
                None => {
                    if !effective_dry_run && !scheduled {
                        return Err(MonarrError::Policy(
                            "304 Not Modified without valid materialized pin; re-run preview before applying"
                                .into(),
                        ));
                    }
                    // 304 without valid materialized pin (preview/scheduled) -> 1 bounded unconditional refetch or fail closed.
                    upstream = self.refetch_bundle_or_hold(&cfg, &spec).await?;
                    not_modified = false;
                    resp_etag_for_diff = upstream.as_ref().and_then(|u| u.etag.clone());
                }
            }
        }

        let now = Utc::now();
        let mut extra_cfs: Vec<CanonicalCustomFormat> = Vec::new();
        if let Some(ref up) = upstream {
            if let Some(ref rev) = up.revision {
                spec.revision = rev.clone();
            }
            for cf in &up.custom_formats {
                if !profile
                    .custom_formats
                    .iter()
                    .any(|p| p.name.eq_ignore_ascii_case(&cf.name))
                {
                    profile.custom_formats.push(CustomFormatRule {
                        name: cf.name.clone(),
                        pattern: cf.pattern.clone(),
                        score: cf.score,
                        required: false,
                        banned: cf.score < 0,
                    });
                }
                let raw_obj = json!({
                    "name": cf.name,
                    "includeCustomFormatWhenRenaming": cf.include_when_renaming,
                    "score": cf.score,
                    "specifications": cf.specs_json,
                });
                if let Ok(parsed_cf) =
                    CustomFormat::from_canonical_or_arr_json(&raw_obj, spec.target_kind)
                {
                    extra_cfs.push(parsed_cf);
                }
            }
        }
        spec.custom_format_count = profile.custom_formats.len();

        let mut canonical_cf_rows = Vec::with_capacity(profile.custom_formats.len());
        let mut format_scores = BTreeMap::new();
        let mut diff = PolicySyncDiff {
            upstream_etag: resp_etag_for_diff,
            not_modified,
            ..Default::default()
        };

        for rule in &profile.custom_formats {
            let slug = slugify_id(&rule.name);
            let cf_id = format!("trash:{}:{slug}", spec.target_kind.as_str());
            let extra = extra_cfs
                .iter()
                .find(|c| c.format.name.eq_ignore_ascii_case(&rule.name));

            let (include_when_renaming, specifications, trash_id, trash_scores) = match extra {
                Some(parsed) => (
                    parsed.format.include_when_renaming,
                    parsed.format.specifications.clone(),
                    parsed.trash_id.clone(),
                    parsed.trash_scores.clone(),
                ),
                None => {
                    let raw = json!({
                        "name": rule.name,
                        "specifications": [{
                            "name": rule.name,
                            "implementation": "ReleaseTitleSpecification",
                            "negate": false,
                            "required": rule.required,
                            "fields": { "value": rule.pattern }
                        }]
                    });
                    let parsed = CustomFormat::from_canonical_or_arr_json(&raw, spec.target_kind)
                        .map(|c| c.format.specifications)
                        .unwrap_or_default();
                    (false, parsed, None, BTreeMap::new())
                }
            };

            format_scores.insert(cf_id.clone(), rule.score);

            let row = CanonicalCustomFormatRow {
                id: cf_id.clone(),
                name: rule.name.clone(),
                kind: spec.target_kind,
                include_when_renaming,
                specifications,
                trash_id,
                default_score: Some(rule.score),
                managed_by: "trash".to_string(),
                trash_scores,
                updated_at: now,
            };

            match existing_cfs
                .iter()
                .find(|c| c.id == cf_id || c.name.eq_ignore_ascii_case(&rule.name))
            {
                None => diff.added_custom_formats.push(rule.name.clone()),
                Some(prev) => {
                    if prev.managed_by == "user" {
                        return Err(MonarrError::Policy(format!(
                            "cannot overwrite user-owned custom format '{}'",
                            prev.name
                        )));
                    }
                    if prev.specifications != row.specifications
                        || prev.include_when_renaming != row.include_when_renaming
                    {
                        diff.updated_custom_formats.push(rule.name.clone());
                    }
                }
            }
            canonical_cf_rows.push(row);
        }

        if let Some(ref prev_qp) = existing_profile {
            if prev_qp.managed_by == "user" {
                return Err(MonarrError::Policy(format!(
                    "cannot overwrite user-owned quality profile '{}'",
                    prev_qp.name
                )));
            }
        }

        let qp_id = existing_profile
            .as_ref()
            .map(|p| p.id.clone())
            .unwrap_or_else(|| {
                format!("policy:{}:{}", spec.target_kind.as_str(), spec.profile_name)
            });

        // Build canonical ArrQualityProfile from preset + hydrated format_scores
        let legacy_val =
            serde_json::to_value(&profile).map_err(|e| MonarrError::Internal(e.to_string()))?;
        let mut canonical_qp = ArrQualityProfile::from_canonical_or_legacy_json(
            &legacy_val,
            &qp_id,
            &spec.profile_name,
            spec.target_kind,
        )
        .unwrap_or_else(|_| ArrQualityProfile::preset(&spec.profile_name, spec.target_kind));
        canonical_qp.id = qp_id.clone();
        canonical_qp.source_app = Some(spec.source.clone());
        for (k, v) in format_scores {
            canonical_qp.format_scores.insert(k, v);
        }

        let canonical_qp_val = serde_json::to_value(&canonical_qp)
            .map_err(|e| MonarrError::Internal(e.to_string()))?;

        match existing_profile.as_ref() {
            None => diff.profile_created = true,
            Some(prev)
                if serde_json::to_value(&prev.profile).ok().as_ref() != Some(&canonical_qp_val) =>
            {
                diff.profile_updated = true
            }
            _ => {}
        }

        let mut pinned_payload = upstream.clone().unwrap_or_else(|| UpstreamBundlePayload {
            etag: diff.upstream_etag.clone(),
            sha: None,
            revision: Some(spec.revision.clone()),
            custom_formats: Vec::new(),
            not_modified: false,
        });
        pinned_payload.not_modified = false;
        let content_digest =
            sha256_json(&(&spec.id, spec.target_kind, &spec.revision, &pinned_payload))?;
        let canonical_snap_cfs: Vec<CanonicalCustomFormat> = canonical_cf_rows
            .iter()
            .map(|c| c.to_canonical_custom_format())
            .collect();
        let mut snap_model = CanonicalPolicySnapshot {
            source: spec.source.clone(),
            source_key: scope_key.clone(),
            kind: spec.target_kind,
            content_digest: content_digest.clone(),
            revision: spec.revision.clone(),
            local_preview_revision: String::new(),
            quality_profile: canonical_qp.clone(),
            custom_formats: canonical_snap_cfs,
            delay_profiles: Vec::new(),
            release_profiles: Vec::new(),
            target_tags: Vec::new(),
            score_set: None,
            unrepresentable_fields: Vec::new(),
            legacy_bundle: Some((spec.clone(), canonical_qp_val.clone())),
        };
        snap_model.compute_digests(&prior_kind_rev)?;
        let review_id = if effective_dry_run {
            next_policy_review_id()
        } else if let Some((ref raw_pin, ref pinned_meta, ref expected_rev_id)) = manual_pin {
            if pinned_meta.base_kind_rev != prior_kind_rev {
                return Err(MonarrError::Policy(
                    "policy changed locally after preview; re-run preview before applying".into(),
                ));
            }
            let same_digest = raw_pin.get("content_digest").and_then(Value::as_str)
                == Some(content_digest.as_str())
                && raw_pin
                    .get("local_preview_revision")
                    .and_then(Value::as_str)
                    == Some(snap_model.local_preview_revision.as_str());
            if !same_digest {
                return Err(MonarrError::Policy(
                    "upstream policy content changed since preview; re-run preview before applying"
                        .into(),
                ));
            }
            expected_rev_id.clone()
        } else {
            next_policy_review_id()
        };

        diff.review_id = Some(review_id.clone());
        diff.content_digest = Some(content_digest.clone());
        diff.local_preview_revision = Some(snap_model.local_preview_revision.clone());

        let diff_json =
            serde_json::to_value(&diff).map_err(|e| MonarrError::Internal(e.to_string()))?;

        let pinned_snap = PinnedBundleSnapshot {
            upstream_payload: pinned_payload.clone(),
            upstream_revision: spec.revision.clone(),
            base_kind_rev: prior_kind_rev.clone(),
            review_id: Some(review_id.clone()),
        };
        let mut pin_val = json!({
            "scope_key": scope_key,
            "source": spec.source,
            "kind": spec.target_kind.as_str(),
            "etag": diff.upstream_etag,
            "upstream_revision": spec.revision,
            "content_digest": content_digest,
            "local_preview_revision": snap_model.local_preview_revision,
            "snapshot_json": pinned_snap,
            "pinned_at": now.to_rfc3339(),
        });

        if effective_dry_run {
            let cur_kind_rev = kind_policy_revision_snapshot(&self.db, spec.target_kind).await?;
            if cur_kind_rev != prior_kind_rev {
                return Err(MonarrError::Policy("policy changed during sync".into()));
            }
            self.db.upsert_policy_sync_pin(&pin_val).await?;
            self.db
                .upsert_policy_sync_state(&PolicySyncStateRow {
                    bundle_id: spec.id.clone(),
                    etag: diff.upstream_etag.clone(),
                    upstream_sha: upstream.as_ref().and_then(|u| u.sha.clone()),
                    last_checked_at: now,
                    last_applied_at: prev_sync_state.and_then(|s| s.last_applied_at),
                    last_diff_json: diff_json,
                })
                .await?;
        } else {
            let _permit = self
                .acquire_write("policy.sync_bundle", Some(spec.target_kind))
                .await?;
            if let Some(obj) = pin_val.as_object_mut() {
                obj.insert("applied_revision".into(), json!(spec.revision));
                obj.insert("applied_digest".into(), json!(content_digest));
                obj.insert("applied_at".into(), json!(now.to_rfc3339()));
            }
            let expected_unapplied_pin = (!scheduled).then(|| {
                (
                    scope_key.clone(),
                    review_id.clone(),
                    content_digest.clone(),
                    snap_model.local_preview_revision.clone(),
                )
            });
            let batch = PolicySyncApplyBatch {
                guard: None,
                expected_kind_revision: Some((spec.target_kind, prior_kind_rev.clone())),
                expected_unapplied_pin,
                history_record: Some((
                    scope_key,
                    spec.target_kind,
                    spec.source.clone(),
                    prior_kind_rev,
                    spec.revision.clone(),
                )),
                upsert_custom_formats: canonical_cf_rows,
                prune_custom_format_ids: Vec::new(),
                upsert_quality_profiles: vec![CanonicalQualityProfileRow {
                    id: qp_id,
                    name: spec.profile_name.clone(),
                    kind: spec.target_kind,
                    source_app: Some(spec.source.clone()),
                    profile: canonical_qp,
                    trash_id: None,
                    score_set: None,
                    managed_by: "trash".to_string(),
                    updated_at: now,
                }],
                upsert_quality_definitions: Vec::new(),
                upsert_naming_config: None,
                upsert_delay_profiles: Vec::new(),
                upsert_release_profiles: Vec::new(),
                upsert_policy_bundle: Some((spec.clone(), canonical_qp_val.clone())),
                upsert_kv_entries: vec![(
                    format!("policy_profile:{}", spec.profile_name),
                    canonical_qp_val,
                )],
                upsert_sync_state: Some(CanonicalPolicySyncStateRow {
                    bundle_id: spec.id.clone(),
                    etag: diff.upstream_etag.clone(),
                    upstream_sha: upstream.as_ref().and_then(|u| u.sha.clone()),
                    tree_sha: None,
                    file_shas: BTreeMap::new(),
                    last_checked_at: now,
                    last_applied_at: Some(now),
                    last_diff_json: diff_json,
                }),
                upsert_pin: Some(pin_val),
            };
            apply_policy_sync_tx(&self.db, &batch).await?;
            self.events.publish(MonarrEvent::PolicyBundleSynced {
                bundle_id: spec.id.clone(),
                dry_run: false,
                changes: diff.added_custom_formats.len() + diff.updated_custom_formats.len(),
                at: now,
            });
        }

        let drift_summary = match &previous_revision {
            Some(prev)
                if prev == &spec.revision
                    && diff.added_custom_formats.is_empty()
                    && diff.updated_custom_formats.is_empty()
                    && !diff.profile_created
                    && !diff.profile_updated =>
            {
                format!("up to date at revision {}", spec.revision)
            }
            Some(prev) => format!(
                "drift: {prev} -> {} (+{} new CFs, {} updated)",
                spec.revision,
                diff.added_custom_formats.len(),
                diff.updated_custom_formats.len()
            ),
            None => format!(
                "unsynced -> {} ({} custom formats, {} new)",
                spec.revision,
                spec.custom_format_count,
                diff.added_custom_formats.len()
            ),
        };

        Ok(PolicySyncResult {
            bundle_id: spec.id,
            profile_name: spec.profile_name,
            dry_run: effective_dry_run,
            previous_revision,
            target_revision: spec.revision,
            custom_format_count: spec.custom_format_count,
            applied: !effective_dry_run,
            drift_summary,
            review_id: Some(review_id),
            content_digest: Some(content_digest),
            local_preview_revision: Some(snap_model.local_preview_revision),
            diff: Some(diff),
        })
    }

    async fn refetch_bundle_or_hold(
        &self,
        cfg: &PolicySyncModuleConfig,
        spec: &PolicyBundleSpec,
    ) -> Result<Option<UpstreamBundlePayload>> {
        let refetched = self.fetch_upstream_bundle(cfg, spec, None, false).await?;
        match refetched {
            Some(p) if !p.not_modified => Ok(Some(p)),
            _ => Err(MonarrError::Policy(format!(
                "304 Not Modified without valid materialized pin for '{}' and unconditional refetch failed",
                spec.id
            ))),
        }
    }

    async fn fetch_upstream_bundle(
        &self,
        cfg: &PolicySyncModuleConfig,
        spec: &PolicyBundleSpec,
        prev_etag: Option<&str>,
        allow_conditional: bool,
    ) -> Result<Option<UpstreamBundlePayload>> {
        let allow_priv = self.upstream_base_url.is_some();
        let url = if let Some(ref base) = self.upstream_base_url {
            format!("{}/{}.json", base.trim_end_matches('/'), spec.id)
        } else if cfg.source_repo.starts_with("http://") || cfg.source_repo.starts_with("https://")
        {
            format!("{}/{}.json", cfg.source_repo.trim_end_matches('/'), spec.id)
        } else {
            return Ok(None);
        };

        let send_etag = if allow_conditional {
            prev_etag.filter(|s| !s.is_empty()).map(ToOwned::to_owned)
        } else {
            None
        };
        let resp = if let Some(ref client) = self.override_http {
            let mut req = client.get(&url);
            if let Some(ref etag) = send_etag {
                req = req.header(reqwest::header::IF_NONE_MATCH, etag);
            }
            req.send().await.map_err(|e| {
                MonarrError::Network(format!(
                    "upstream policy fetch failed for '{}': {}",
                    spec.id,
                    redact_error(&e)
                ))
            })?
        } else {
            let policy = if allow_priv {
                IpScopePolicy::AllowPrivateButBlockMetadata
            } else {
                IpScopePolicy::PublicOnly
            };
            send_with_ssrf_redirects_with_policy(
                &self.http_pool,
                reqwest::Method::GET,
                &url,
                policy,
                false,
                5,
                |mut req, same_origin| {
                    if same_origin {
                        if let Some(ref etag) = send_etag {
                            req = req.header(reqwest::header::IF_NONE_MATCH, etag);
                        }
                    }
                    req
                },
            )
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "upstream policy fetch failed for '{}': {e}",
                    spec.id
                ))
            })?
        };
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(Some(UpstreamBundlePayload {
                etag: etag.or_else(|| prev_etag.map(ToOwned::to_owned)),
                sha: None,
                revision: None,
                custom_formats: Vec::new(),
                not_modified: true,
            }));
        }
        if !resp.status().is_success() {
            return Err(MonarrError::Policy(format!(
                "upstream policy server returned HTTP {} for '{}'",
                resp.status(),
                spec.id
            )));
        }
        let bytes = read_bounded_bytes(resp, crate::policy::trash_client::MAX_JSON_BODY_BYTES)
            .await
            .map_err(|e| {
                MonarrError::Policy(format!(
                    "upstream policy response for '{}' exceeded limit or failed: {e}",
                    spec.id
                ))
            })?;
        let val: Value = serde_json::from_slice(&bytes).map_err(|e| {
            MonarrError::Parse(format!(
                "failed parsing upstream policy JSON for '{}': {e}",
                spec.id
            ))
        })?;
        Ok(Some(parse_upstream_payload(&val, etag)))
    }
}

fn parse_cf_blocks(val: &Value) -> Vec<ParsedCustomFormatBlock> {
    if let Some(arr) = val.get("blocks").and_then(Value::as_array) {
        return arr
            .iter()
            .filter_map(|v| serde_json::from_value::<ParsedCustomFormatBlock>(v.clone()).ok())
            .collect();
    }
    if let Some(arr) = val.as_array() {
        return arr
            .iter()
            .filter_map(|v| serde_json::from_value::<ParsedCustomFormatBlock>(v.clone()).ok())
            .collect();
    }
    Vec::new()
}

fn parse_profile_specs(val: &Value) -> Vec<ParsedQualityProfileSpec> {
    serde_json::from_value::<Vec<ParsedQualityProfileSpec>>(val.clone()).unwrap_or_default()
}

/// The custom formats that a guide's quality profile refers to.
fn guide_format_ids(profile: &Value) -> impl Iterator<Item = &str> {
    profile
        .get("formatItems")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|items| items.values().filter_map(Value::as_str))
}

/// What differs from the stored profile, apart from the format scores.
fn profile_setting_changes(old: &ArrQualityProfile, new: &ArrQualityProfile) -> Vec<String> {
    let mut changes = Vec::new();
    let mut note = |field: &str, old: String, new: String| {
        if old != new {
            changes.push(format!("{field}: {old} -> {new}"));
        }
    };
    note("name", old.name.clone(), new.name.clone());
    for (field, old, new) in [
        (
            "min_format_score",
            old.min_format_score,
            new.min_format_score,
        ),
        (
            "min_upgrade_format_score",
            old.min_upgrade_format_score,
            new.min_upgrade_format_score,
        ),
        (
            "cutoff_format_score",
            old.cutoff_format_score,
            new.cutoff_format_score,
        ),
    ] {
        note(field, old.to_string(), new.to_string());
    }
    note(
        "upgrade_allowed",
        old.upgrade_allowed.to_string(),
        new.upgrade_allowed.to_string(),
    );
    note(
        "cutoff_id",
        old.cutoff_id.to_string(),
        new.cutoff_id.to_string(),
    );
    if old.language != new.language {
        changes.push("language".into());
    }
    let order = |p: &ArrQualityProfile| -> Vec<_> {
        p.items
            .iter()
            .map(|i| (i.id, i.quality, i.items.clone(), i.allowed))
            .collect()
    };
    if order(old) != order(new) {
        changes.push(format!(
            "items: {} -> {} entries (updated order/settings)",
            old.items.len(),
            new.items.len()
        ));
    }
    changes
}

fn has_naming_keys(val: &Value) -> bool {
    val.as_object().is_some_and(|obj| {
        obj.iter()
            .any(|(k, v)| k != "preferred_ratio" && !v.is_null())
    })
}

fn path_under_any(path: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|pref| {
        let p = pref.trim_matches('/');
        path == p || path.starts_with(&format!("{p}/"))
    })
}

fn matching_tree_paths(
    entries: &[crate::policy::trash_client::TrashTreeEntry],
    prefixes: &[String],
) -> Vec<String> {
    entries
        .iter()
        .filter(|e| e.path.ends_with(".json") && path_under_any(&e.path, prefixes))
        .map(|e| e.path.clone())
        .collect()
}

fn apply_yaml_qualities_to_profile(
    profile: &mut ArrQualityProfile,
    spec: &ParsedQualityProfileSpec,
    kind: MediaKind,
    changes: &mut Vec<String>,
) {
    let is_movie = kind == MediaKind::Movie;
    let qid = |q: ArrQuality| -> u32 {
        if is_movie {
            q.radarr_id()
        } else {
            q.sonarr_id()
        }
    };
    let mut new_items = Vec::new();
    let mut next_gid = 1000u32;
    for q_entry in &spec.qualities {
        let allowed = q_entry.enabled.unwrap_or(true);
        if !q_entry.qualities.is_empty() {
            let sub: Vec<ArrQuality> = q_entry
                .qualities
                .iter()
                .map(|s| ArrQuality::from_name(s))
                .filter(|q| *q != ArrQuality::Unknown)
                .collect();
            let gid = next_gid;
            next_gid += 1;
            new_items.push(QualityProfileItem {
                id: gid,
                name: Some(q_entry.name.clone()),
                quality: None,
                items: sub,
                allowed,
                min_size: None,
                max_size: None,
                preferred_size: None,
            });
        } else {
            let q = ArrQuality::from_name(&q_entry.name);
            if q != ArrQuality::Unknown {
                new_items.push(QualityProfileItem {
                    id: qid(q),
                    name: Some(q.title().to_string()),
                    quality: Some(q),
                    items: Vec::new(),
                    allowed,
                    min_size: None,
                    max_size: None,
                    preferred_size: None,
                });
            }
        }
    }
    if !new_items.is_empty() {
        // Recyclarr `quality_sort: top` (default) puts highest priority first in YAML;
        // ArrQualityProfile orders lowest -> highest. Honor explicit `quality_sort`, and
        // when omitted compare canonical ArrQuality rank (handles DVD/CAM/Unknown and
        // same-resolution tiers like Remux-1080p > Bluray-1080p > WEB 1080p > HDTV-1080p).
        if new_items.len() >= 2 {
            match spec
                .quality_sort
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("bottom") => {}
                Some("top") => new_items.reverse(),
                _ => {
                    let first_rank = new_items
                        .first()
                        .and_then(|it| {
                            it.quality.or_else(|| {
                                it.items.iter().copied().max_by_key(|q| q.canonical_rank())
                            })
                        })
                        .map(|q| q.canonical_rank())
                        .unwrap_or(0);
                    let last_rank = new_items
                        .last()
                        .and_then(|it| {
                            it.quality.or_else(|| {
                                it.items.iter().copied().max_by_key(|q| q.canonical_rank())
                            })
                        })
                        .map(|q| q.canonical_rank())
                        .unwrap_or(0);
                    if first_rank > last_rank {
                        new_items.reverse();
                    }
                }
            }
        }
        if profile.items != new_items {
            changes.push(format!(
                "items: {} -> {} entries (updated order/settings)",
                profile.items.len(),
                new_items.len()
            ));
        }
        profile.items = new_items;
    }
}

fn find_profile_item_id(profile: &ArrQualityProfile, target: &str) -> Option<u32> {
    let needle = target.trim();
    for item in &profile.items {
        if item
            .name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(needle))
        {
            return Some(item.id);
        }
        if let Some(q) = item.quality {
            if q.title().eq_ignore_ascii_case(needle) || ArrQuality::from_name(needle) == q {
                return Some(item.id);
            }
        }
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ParsedUpstreamCf {
    name: String,
    pattern: String,
    score: i32,
    include_when_renaming: bool,
    specs_json: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UpstreamBundlePayload {
    etag: Option<String>,
    sha: Option<String>,
    revision: Option<String>,
    custom_formats: Vec<ParsedUpstreamCf>,
    not_modified: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PinnedBundleSnapshot {
    upstream_payload: UpstreamBundlePayload,
    upstream_revision: String,
    base_kind_rev: String,
    #[serde(default)]
    review_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PinnedConfigSnapshot {
    #[serde(default)]
    config_id: String,
    #[serde(default)]
    source_repo: String,
    target_revision: String,
    tree_sha: Option<String>,
    base_kind_rev: String,
    file_shas: BTreeMap<String, String>,
    fetched_cfs: BTreeMap<String, Value>,
    fetched_trash_profiles: BTreeMap<String, Value>,
    fetched_qdefs: Option<Vec<QualityDefinition>>,
    fetched_naming_val: Option<Value>,
    #[serde(default)]
    review_id: Option<String>,
}

fn sha256_json<T: Serialize>(value: &T) -> Result<String> {
    let encoded = serde_json::to_vec(value).map_err(|e| MonarrError::Internal(e.to_string()))?;
    Ok(hex::encode(Sha256::digest(&encoded)))
}

fn validate_review_expectation_format(expected: &PolicyReviewExpectation) -> Result<()> {
    if expected.require_explicit_token
        && expected.expected_review_id.is_none()
        && expected.expected_preview_revision.is_none()
    {
        return Err(MonarrError::Policy(
            "policy preview token required; re-preview required".into(),
        ));
    }
    for (label, tok) in [
        ("review_id", &expected.expected_review_id),
        (
            "local_preview_revision",
            &expected.expected_preview_revision,
        ),
        ("content_digest", &expected.expected_content_digest),
    ] {
        if let Some(val) = tok {
            if !is_hex64(val) {
                return Err(MonarrError::Parse(format!(
                    "invalid {label} token; re-preview required"
                )));
            }
        }
    }
    Ok(())
}

fn match_existing_review_pin(
    expected: &PolicyReviewExpectation,
    pin: &Value,
    pin_applied: bool,
    base_kind_rev: &str,
    prior_kind_rev: &str,
) -> Result<String> {
    if pin_applied {
        return Err(MonarrError::Policy(
            "policy preview already applied or stale; re-run preview before applying".into(),
        ));
    }
    let stored_review_id = pin
        .get("snapshot_json")
        .and_then(|s| s.get("review_id"))
        .and_then(Value::as_str)
        .filter(|s| is_hex64(s))
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            MonarrError::Policy(
                "policy preview missing review_id; re-run preview before applying".into(),
            )
        })?;
    let stored_preview_rev = pin
        .get("local_preview_revision")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let stored_content_digest = pin
        .get("content_digest")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if expected
        .expected_review_id
        .as_deref()
        .is_some_and(|exp| exp != stored_review_id)
        || expected
            .expected_preview_revision
            .as_deref()
            .is_some_and(|exp| exp != stored_preview_rev)
        || expected
            .expected_content_digest
            .as_deref()
            .is_some_and(|exp| exp != stored_content_digest)
    {
        return Err(MonarrError::Policy(
            "policy preview was replaced or stale; re-run preview before applying".into(),
        ));
    }
    if base_kind_rev != prior_kind_rev {
        return Err(MonarrError::Policy(
            "policy changed locally after preview; re-run preview before applying".into(),
        ));
    }
    Ok(stored_review_id)
}

fn parse_valid_bundle_pin(
    pin: Option<&Value>,
    bundle_id: &str,
    kind: MediaKind,
    resp_etag: Option<&str>,
) -> Option<(PinnedBundleSnapshot, bool)> {
    let pin = pin?;
    if let Some(etag) = resp_etag {
        if pin.get("etag").and_then(Value::as_str) != Some(etag) {
            return None;
        }
    }
    let expected_digest = pin.get("content_digest").and_then(Value::as_str)?;
    let snap_val = pin.get("snapshot_json")?;
    let parsed: PinnedBundleSnapshot = serde_json::from_value(snap_val.clone()).ok()?;
    let mut normalized_payload = parsed.upstream_payload.clone();
    normalized_payload.not_modified = false;
    let recomputed = sha256_json(&(
        bundle_id,
        kind,
        &parsed.upstream_revision,
        &normalized_payload,
    ))
    .ok()?;
    if recomputed != expected_digest {
        return None;
    }
    let applied = pin
        .get("applied_revision")
        .and_then(Value::as_str)
        .is_some();
    Some((parsed, applied))
}

fn parse_valid_config_pin(
    pin: Option<&Value>,
    config_id: &str,
    resp_etag: Option<&str>,
    expected_tree_sha: Option<&str>,
) -> Option<(PinnedConfigSnapshot, bool)> {
    let pin = pin?;
    if let Some(etag) = resp_etag {
        if pin.get("etag").and_then(Value::as_str) != Some(etag) {
            return None;
        }
    }
    if let Some(ts) = expected_tree_sha {
        if pin.get("tree_sha").and_then(Value::as_str) != Some(ts) {
            return None;
        }
    }
    let expected_digest = pin.get("content_digest").and_then(Value::as_str)?;
    let expected_preview = pin.get("local_preview_revision").and_then(Value::as_str)?;
    let snap_val = pin.get("snapshot_json")?;
    let parsed: PinnedConfigSnapshot = serde_json::from_value(snap_val.clone()).ok()?;
    if parsed.config_id != config_id {
        return None;
    }
    let recomputed = sha256_json(&(
        &parsed.config_id,
        &parsed.source_repo,
        &parsed.target_revision,
        &parsed.tree_sha,
        &parsed.file_shas,
        &parsed.fetched_cfs,
        &parsed.fetched_trash_profiles,
        &parsed.fetched_qdefs,
        &parsed.fetched_naming_val,
    ))
    .ok()?;
    if recomputed != expected_digest {
        return None;
    }
    let config_scope_key = format!("config:{config_id}");
    let recomputed_preview = sha256_json(&(
        "config-preview-v1",
        &config_scope_key,
        &parsed.base_kind_rev,
        expected_digest,
        &parsed.target_revision,
    ))
    .ok()?;
    if recomputed_preview != expected_preview {
        return None;
    }
    let applied = pin
        .get("applied_revision")
        .and_then(Value::as_str)
        .is_some();
    Some((parsed, applied))
}

fn parse_upstream_payload(val: &Value, etag: Option<String>) -> UpstreamBundlePayload {
    let mut cfs = Vec::new();
    let revision = val
        .get("revision")
        .or_else(|| val.get("trash_id"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let sha = val
        .get("sha")
        .or_else(|| val.get("commit"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let parse_one = |obj: &Value| -> Option<ParsedUpstreamCf> {
        let name = obj.get("name").and_then(Value::as_str)?.trim().to_string();
        if name.is_empty() {
            return None;
        }
        let specs_json = obj
            .get("specifications")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([]));
        let pattern = specs_json
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|s| s.get("fields"))
            .and_then(|f| f.get("value"))
            .and_then(Value::as_str)
            .unwrap_or(&name)
            .to_string();
        let score = obj
            .get("score")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(100);
        let include_when_renaming = obj
            .get("includeCustomFormatWhenRenaming")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Some(ParsedUpstreamCf {
            name,
            pattern,
            score,
            include_when_renaming,
            specs_json,
        })
    };

    if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(cf) = parse_one(item) {
                cfs.push(cf);
            }
        }
    } else if let Some(arr) = val.get("custom_formats").and_then(Value::as_array) {
        for item in arr {
            if let Some(cf) = parse_one(item) {
                cfs.push(cf);
            }
        }
    } else if let Some(cf) = parse_one(val) {
        cfs.push(cf);
    }

    UpstreamBundlePayload {
        etag,
        sha,
        revision,
        custom_formats: cfs,
        not_modified: false,
    }
}

fn slugify_id(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "custom".to_string()
    } else {
        out
    }
}

#[async_trait]
impl PolicySyncProvider for PolicySyncEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::PolicySync)
            .expect("recyclarr metadata registered")
    }

    async fn diff_bundle(&self, bundle: &PolicyBundleSpec) -> Result<Value> {
        let res = self.sync_bundle(&bundle.id, Some(true)).await?;
        Ok(json!(res))
    }
}

#[async_trait]
impl Module for PolicySyncEngine {
    fn id(&self) -> ModuleId {
        ModuleId::PolicySync
    }

    fn display_name(&self) -> &'static str {
        "Policy & TRaSH Sync (Recyclarr/Profilarr)"
    }

    fn description(&self) -> &'static str {
        "Versioned TRaSH/Dictionarry custom-format & profile sync with dry-run drift detection"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let cfg = self.current_cfg();
        debug!(source = %cfg.source_repo, dry_run = cfg.dry_run, "policy sync module active");
        let interval_secs = cfg.sync_interval_secs.max(60);
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let cur = self.current_cfg();
                    let requested_dry = Self::resolve_effective_preview(
                        Some(!cur.auto_apply_drift || cur.dry_run),
                        cur.dry_run,
                    );
                    let dry = if !requested_dry {
                        if let Err(e) = self.acquire_write("policy.scheduled_sync", None).await {
                            warn!(error = %e, "scheduled policy live apply blocked by write gate; forcing preview only");
                            Some(true)
                        } else {
                            Some(false)
                        }
                    } else {
                        Some(true)
                    };
                    if let Err(e) = self.sync_all_enabled_configs_scheduled(dry, false, None).await {
                        debug!(error = %e, "periodic declarative policy config drift check error");
                    }
                    for (spec, _) in Self::builtin_bundles() {
                        if let Err(e) = self.sync_bundle_scheduled(&spec.id, dry).await {
                            debug!(bundle = %spec.id, error = %e, "periodic policy drift check error");
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::CatalogItem;
    use monarr_db::rusqlite::params;
    use monarr_scoring::{
        check_quality_profile_in_use, delete_custom_format_tx, delete_quality_profile_tx,
        evaluate_candidate_canonical, find_custom_format_by_trash_id,
        repair_canonical_scoring_rows, resolve_quality_profile_identifier,
        upsert_canonical_custom_format, upsert_canonical_quality_profile,
    };
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn recyclarr_import_is_atomic_idempotent_and_preserves_edits() {
        let db = Database::open_in_memory().unwrap();
        let engine = PolicySyncEngine::new(
            PolicySyncModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let input = "radarr:\n  films:\n    api_key: secret-ignored\n    quality_profiles: [{name: HD}]\nsonarr:\n  shows:\n    quality_profiles: [{name: HD}]";
        let broken = "radarr:\n  films:\n    include: [{template: unknown-fixture}]";
        assert!(
            !engine
                .import_recyclarr_yaml(broken, true)
                .await
                .unwrap()
                .preview_diff_ready
        );
        assert!(engine.import_recyclarr_yaml(broken, false).await.is_err());
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER interrupted_import BEFORE INSERT ON policy_sync_configs
                WHEN NEW.name='shows' BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(engine.import_recyclarr_yaml(input, false).await.is_err());
        assert!(list_policy_sync_configs(&db, None)
            .await
            .unwrap()
            .is_empty());
        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER interrupted_import")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let result = engine.import_recyclarr_yaml(input, false).await.unwrap();
        assert_eq!(result.changed_config_ids.len(), 2);
        assert!(engine
            .import_recyclarr_yaml(input, false)
            .await
            .unwrap()
            .changed_config_ids
            .is_empty());
        let mut local = result.imported_configs[1].clone();
        local.quality_profiles_json[0]["min_format_score"] = json!(1234);
        engine.upsert_policy_config(&local).await.unwrap();
        let changed = input.replace("HD", "UHD");
        assert!(engine.import_recyclarr_yaml(&changed, false).await.is_err());
        let rows = list_policy_sync_configs(&db, None).await.unwrap();
        assert!(rows
            .iter()
            .all(|r| r.quality_profiles_json[0]["name"] == "HD" && r.raw_yaml.is_none()));
        assert_eq!(
            rows.iter()
                .find(|r| r.id == local.id)
                .unwrap()
                .quality_profiles_json[0]["min_format_score"],
            1234
        );
    }

    #[tokio::test]
    async fn sqlite_0019_crud_repair_in_use_delete_and_canonical_eval_work() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("0019_crud.db")).unwrap();

        // Insert pre-0019 malformed legacy QP, raw TRaSH CF, and redundant kv_settings mirror
        let now_s = Utc::now().to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO quality_profiles (id, name, kind, source_app, profile_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    "radarr:7",
                    "Legacy Movies",
                    "movie",
                    "radarr",
                    json!({
                        "name": "Legacy Movies",
                        "min_score": 50,
                        "cutoff_score": 1000,
                        "allowed_resolutions": ["r1080p"],
                        "custom_formats": []
                    })
                    .to_string(),
                    now_s,
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO quality_profiles (id, name, kind, source_app, profile_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    "radarr:8",
                    "Backup Movies",
                    "movie",
                    "radarr",
                    serde_json::to_string(&ArrQualityProfile::preset("Backup Movies", MediaKind::Movie))
                        .unwrap(),
                    now_s,
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO custom_formats (id, name, kind, include_when_renaming, specs_json, updated_at, trash_id, default_score, managed_by)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    "trash:movie:cf1",
                    "TrueHD ATMOS",
                    "movie",
                    1,
                    json!([{
                        "name": "TrueHD",
                        "implementation": "ReleaseTitleSpecification",
                        "negate": false,
                        "required": true,
                        "fields": { "value": "\\bTrueHD\\b.*\\bAtmos\\b" }
                    }])
                    .to_string(),
                    now_s,
                    "cf-trash-1",
                    500,
                    "trash",
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)",
                params!["policy_profile:Legacy Movies", "{}", now_s],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    "item-1",
                    "movie",
                    "Dune: Part Two",
                    2024,
                    "693134",
                    1,
                    "Legacy Movies",
                    "/movies/Dune",
                    "wanted",
                    "{}",
                    now_s,
                    now_s,
                ],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        let rep = repair_canonical_scoring_rows(&db).await.unwrap();
        assert!(!rep.skipped);
        assert_eq!(rep.repaired_profiles, 1);
        assert_eq!(rep.repaired_custom_formats, 1);
        assert_eq!(rep.pruned_legacy_kv, 1);
        // Second call is idempotent no-op
        assert!(repair_canonical_scoring_rows(&db).await.unwrap().skipped);

        // Identifier resolution works across id, compat id (radarr:7 -> 7), and name
        let by_compat = resolve_quality_profile_identifier(&db, MediaKind::Movie, "7")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_compat.name, "Legacy Movies");

        // Update profile with score for CF and evaluate canonically
        let mut prof = by_compat.clone();
        prof.profile
            .format_scores
            .insert("trash:movie:cf1".into(), 500);
        upsert_canonical_quality_profile(&db, &prof).await.unwrap();

        let item = CatalogItem {
            id: "item-1".into(),
            kind: MediaKind::Movie,
            title: "Dune: Part Two".into(),
            year: Some(2024),
            external_id: Some("693134".into()),
            monitored: true,
            quality_profile: "Legacy Movies".into(),
            root_path: "/movies/Dune".into(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let (dec, exp) = evaluate_candidate_canonical(
            &db,
            &item,
            "Dune.Part.Two.2024.1080p.BluRay.TrueHD.Atmos-FraMeSToR",
            15_000_000_000,
        )
        .await
        .unwrap();
        assert!(dec.approved);
        assert_eq!(dec.custom_format_score, 500);
        assert_eq!(exp.custom_format_score, 500);
        assert_eq!(exp.total_score, 500);

        // Delete CF scrubs format_scores from quality_profiles atomically
        assert!(
            find_custom_format_by_trash_id(&db, MediaKind::Movie, "cf-trash-1")
                .await
                .unwrap()
                .is_some()
        );
        let cf_del = delete_custom_format_tx(&db, "trash:movie:cf1")
            .await
            .unwrap();
        assert_eq!(cf_del.scrubbed_profiles, 1);
        let reloaded = resolve_quality_profile_identifier(&db, MediaKind::Movie, "radarr:7")
            .await
            .unwrap()
            .unwrap();
        assert!(!reloaded
            .profile
            .format_scores
            .contains_key("trash:movie:cf1"));

        // Safe delete guard blocks deletion without reassign_to, succeeds with reassign_to
        let usage = check_quality_profile_in_use(&db, "Legacy Movies", MediaKind::Movie)
            .await
            .unwrap();
        assert_eq!(usage.in_use_items, 1);
        assert!(delete_quality_profile_tx(&db, "radarr:7", None)
            .await
            .is_err());

        let deleted = delete_quality_profile_tx(&db, "radarr:7", Some("Backup Movies"))
            .await
            .unwrap();
        assert_eq!(deleted.reassigned_items, 1);
        assert_eq!(deleted.reassigned_to.as_deref(), Some("Backup Movies"));
    }

    #[tokio::test]
    async fn trash_guides_sync_dry_run_apply_304_and_scoped_prune_work() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let blob_fetches = Arc::new(AtomicUsize::new(0));
        let blob_fetches_srv = Arc::clone(&blob_fetches);
        // This server writes only after the client has started the tree request.
        // No sleeps or timing assumptions are needed to reproduce the race.
        let during_fetch = Arc::new(std::sync::Mutex::new(
            None::<(Database, CanonicalQualityProfileRow)>,
        ));
        let pending = Arc::clone(&during_fetch);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let fetches = Arc::clone(&blob_fetches_srv);
                let pending = Arc::clone(&pending);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let has_etag = req
                        .to_ascii_lowercase()
                        .contains("if-none-match: \"tree-etag-v1\"");

                    let (status, extra_hdr, body) = if path.starts_with("/git/trees/") {
                        let edit = pending.lock().unwrap().take();
                        if let Some((db, row)) = edit {
                            upsert_canonical_quality_profile(&db, &row).await.unwrap();
                        }
                        if has_etag {
                            (
                                "304 Not Modified",
                                "ETag: \"tree-etag-v1\"\r\n",
                                String::new(),
                            )
                        } else {
                            let tree = json!({
                                "sha": "deadbeef1234",
                                "tree": [
                                    { "path": "metadata.json", "sha": "sha-meta", "type": "blob", "size": 256 },
                                    { "path": "docs/json/radarr/cf/truehd-atmos.json", "sha": "sha-cf1", "type": "blob", "size": 512 },
                                    { "path": "docs/json/radarr/cf/lq.json", "sha": "sha-cf2", "type": "blob", "size": 512 },
                                    { "path": "docs/json/radarr/quality-size/movie.json", "sha": "sha-qd", "type": "blob", "size": 256 },
                                    { "path": "docs/json/radarr/naming/radarr-naming.json", "sha": "sha-nam", "type": "blob", "size": 256 }
                                ]
                            });
                            ("200 OK", "ETag: \"tree-etag-v1\"\r\n", tree.to_string())
                        }
                    } else {
                        fetches.fetch_add(1, AtomicOrdering::SeqCst);
                        let json_body = match path {
                            "/metadata.json" => json!({
                                "json_paths": {
                                    "radarr": {
                                        "custom_formats": ["docs/json/radarr/cf"],
                                        "qualities": ["docs/json/radarr/quality-size"],
                                        "naming": ["docs/json/radarr/naming"],
                                        "cf_groups": [],
                                        "quality_profiles": []
                                    },
                                    "sonarr": {}
                                }
                            })
                            .to_string(),
                            "/docs/json/radarr/cf/truehd-atmos.json" => json!({
                                "trash_id": "496f355514737f7d83bf7aa4d24f8169",
                                "name": "TrueHD ATMOS",
                                "includeCustomFormatWhenRenaming": true,
                                "trash_scores": { "default": 500 },
                                "specifications": [{
                                    "name": "TrueHD ATMOS",
                                    "implementation": "ReleaseTitleSpecification",
                                    "negate": false,
                                    "required": true,
                                    "fields": { "value": "\\bTrueHD\\b.*\\bAtmos\\b" }
                                }]
                            })
                            .to_string(),
                            "/docs/json/radarr/cf/lq.json" => json!({
                                "trash_id": "90a6f9a284dff5103f6346090e6280c8",
                                "name": "LQ",
                                "trash_scores": { "default": -10000 },
                                "specifications": [{
                                    "name": "CAM",
                                    "implementation": "ReleaseTitleSpecification",
                                    "fields": { "value": "\\bcam\\b" }
                                }]
                            })
                            .to_string(),
                            "/docs/json/radarr/quality-size/movie.json" => json!({
                                "qualities": [
                                    { "quality": "Bluray-1080p", "min": 5.0, "max": 100.0, "preferred": 90.0 },
                                    { "quality": "Remux-2160p", "min": 35.0, "max": null, "preferred": 1999.0 }
                                ]
                            })
                            .to_string(),
                            "/docs/json/radarr/naming/radarr-naming.json" => json!({
                                "folder": { "plex-tmdb": "{Movie CleanTitle} ({Release Year}) {tmdb-{TmdbId}}" },
                                "file": { "plex-tmdb": "{Movie CleanTitle} ({Release Year}) {tmdb-{TmdbId}} {[Custom Formats]}{[Quality Full]}{-Release Group}" }
                            })
                            .to_string(),
                            _ => "{}".to_string(),
                        };
                        ("200 OK", "", json_body)
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra_hdr}Connection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("trash_sync_e2e.db")).unwrap();

        // Seed a user-owned CF (must never be pruned) + an obsolete TRaSH CF (must be pruned)
        let user_cf = CanonicalCustomFormatRow {
            id: "cf:user:kept".into(),
            name: "User Custom Rule".into(),
            kind: MediaKind::Movie,
            include_when_renaming: false,
            specifications: CustomFormat::parse_specifications_canonical_or_arr(
                &json!([{
                    "name": "User",
                    "implementation": "ReleaseTitleSpecification",
                    "fields": { "value": "usercustom" }
                }]),
                MediaKind::Movie,
            )
            .unwrap(),
            trash_id: None,
            default_score: Some(100),
            managed_by: "user".into(),
            trash_scores: BTreeMap::new(),
            updated_at: Utc::now(),
        };
        upsert_canonical_custom_format(&db, &user_cf).await.unwrap();

        let obsolete_trash_cf = CanonicalCustomFormatRow {
            id: "trash:movie:obsolete-tid".into(),
            name: "Obsolete TRaSH CF".into(),
            kind: MediaKind::Movie,
            include_when_renaming: false,
            specifications: user_cf.specifications.clone(),
            trash_id: Some("obsolete-tid".into()),
            default_score: Some(50),
            managed_by: "trash".into(),
            trash_scores: BTreeMap::new(),
            updated_at: Utc::now(),
        };
        upsert_canonical_custom_format(&db, &obsolete_trash_cf)
            .await
            .unwrap();

        let engine = PolicySyncEngine::new(
            PolicySyncModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        )
        .with_upstream_base_url(format!("http://{addr}"))
        .with_http_client(reqwest::Client::builder().no_proxy().build().unwrap());

        let yaml = r#"
radarr:
  movies:
    delete_old_custom_formats: true
    replace_existing_custom_formats: true
    quality_definition:
      type: movie
      preferred_ratio: 0.5
    quality_profiles:
      - name: HD-720p First Movies
        reset_unmatched_scores:
          enabled: true
          except: ["User Custom Rule"]
        upgrade:
          allowed: true
          until_quality: Bluray-1080p
          until_score: 10000
    custom_formats:
      - trash_ids:
          - 496f355514737f7d83bf7aa4d24f8169
          - 90a6f9a284dff5103f6346090e6280c8
        assign_scores_to:
          - name: HD-720p First Movies
    media_naming:
      folder: plex-tmdb
      movie:
        rename: true
        standard: plex-tmdb
"#;
        let imp = engine.import_recyclarr_yaml(yaml, false).await.unwrap();
        let cfg_id = imp.imported_configs[0].id.clone();

        // 1. Dry-run computes full diff without mutating DB
        let dry = engine
            .sync_policy_config(&cfg_id, Some(true), false, None)
            .await
            .unwrap();
        assert!(dry.dry_run);
        assert!(!dry.applied);
        assert_eq!(dry.diff.added_custom_formats.len(), 2);
        assert_eq!(dry.diff.pruned_custom_formats.len(), 1);
        assert_eq!(dry.diff.pruned_custom_formats[0].name, "Obsolete TRaSH CF");
        assert!(!dry.diff.quality_profiles.is_empty());
        assert!(!dry.diff.quality_definitions.is_empty());
        assert!(!dry.diff.naming_changes.is_empty());
        assert!(find_custom_format_by_trash_id(
            &db,
            MediaKind::Movie,
            "496f355514737f7d83bf7aa4d24f8169"
        )
        .await
        .unwrap()
        .is_none());

        // 2. Live apply writes CFs, prunes ONLY obsolete TRaSH CF, sets QP scores, QDs, naming, and state
        let applied = engine
            .sync_policy_config(&cfg_id, Some(false), false, None)
            .await
            .unwrap();
        assert!(applied.applied);
        let stats = applied.stats.unwrap();
        assert_eq!(stats.upserted_custom_formats, 2);
        assert_eq!(stats.pruned_custom_formats, 1);
        assert_eq!(stats.upserted_quality_profiles, 1);
        assert!(stats.updated_naming_config);

        let all_cfs = list_canonical_custom_formats(&db, Some(MediaKind::Movie))
            .await
            .unwrap();
        assert!(all_cfs.iter().any(|c| c.id == "cf:user:kept"));
        assert!(!all_cfs.iter().any(|c| c.id == "trash:movie:obsolete-tid"));
        assert!(all_cfs
            .iter()
            .any(|c| c.trash_id.as_deref() == Some("496f355514737f7d83bf7aa4d24f8169")));

        let qp = resolve_quality_profile_identifier(&db, MediaKind::Movie, "HD-720p First Movies")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            qp.profile
                .format_scores
                .get("trash:movie:496f355514737f7d83bf7aa4d24f8169"),
            Some(&500)
        );
        assert_eq!(
            qp.profile
                .format_scores
                .get("trash:movie:90a6f9a284dff5103f6346090e6280c8"),
            Some(&-10000)
        );

        // Verify MB/min quality definition preferred_ratio=0.5 (5.0 + (100.0 - 5.0)*0.5 = 52.5)
        let qds = db.list_quality_definitions(MediaKind::Movie).await.unwrap();
        let bd1080 = qds
            .iter()
            .find(|d| d.quality_id == ArrQuality::Bluray1080p.radarr_id())
            .unwrap();
        assert!((bd1080.preferred_size - 52.5).abs() < 0.01);

        // 3. Follow-up sync uses ETag -> 304 Not Modified with ZERO blob fetches!
        let fetches_before = blob_fetches.load(AtomicOrdering::SeqCst);
        let follow = engine
            .sync_policy_config(&cfg_id, Some(true), false, None)
            .await
            .unwrap();
        assert!(follow.diff.not_modified);
        assert_eq!(blob_fetches.load(AtomicOrdering::SeqCst), fetches_before);

        // A force refresh cannot undo a local change to the live profile.
        let mut edited = qp;
        let key = "trash:movie:496f355514737f7d83bf7aa4d24f8169";
        // A live 304, a forced preview and a forced apply must all reject
        // an edit committed between the snapshot and the HTTP response.
        for (preview, force, score) in [(false, false, 779), (true, true, 780), (false, true, 781)]
        {
            if !preview && force {
                let _ = engine
                    .sync_policy_config(&cfg_id, Some(true), false, None)
                    .await
                    .unwrap();
            }
            edited.profile.format_scores.insert(key.into(), score);
            *during_fetch.lock().unwrap() = Some((db.clone(), edited.clone()));
            let error = engine
                .sync_policy_config(&cfg_id, Some(preview), force, None)
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("policy changed during sync"),
                "{error}"
            );
            assert!(during_fetch.lock().unwrap().is_none());
            let retained = resolve_quality_profile_identifier(&db, MediaKind::Movie, &edited.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(retained.profile.format_scores.get(key), Some(&score));
        }
        let manual_local_err = engine
            .sync_policy_config(&cfg_id, Some(false), true, None)
            .await
            .unwrap_err();
        assert!(
            manual_local_err.to_string().contains("changed locally"),
            "{manual_local_err}"
        );
        let error = engine
            .sync_policy_config_scheduled(&cfg_id, Some(false), true, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("local profile edits"), "{error}");
        let kept = resolve_quality_profile_identifier(&db, MediaKind::Movie, &edited.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.profile.format_scores.get(key), Some(&781));

        srv.abort();
    }

    #[tokio::test]
    async fn a_guide_profile_brings_its_formats_and_follows_later_changes() {
        let guide_version = Arc::new(AtomicUsize::new(1));
        let served = Arc::clone(&guide_version);
        let app = axum::Router::new().fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
                let version = served.load(AtomicOrdering::SeqCst);
                async move {
                    use axum::response::IntoResponse;
                    let etag = format!("\"v{version}\"");
                    if uri.path().starts_with("/git/trees/") {
                        if headers.get("if-none-match").is_some_and(|v| v == etag.as_str()) {
                            return (axum::http::StatusCode::NOT_MODIFIED, [("etag", etag)])
                                .into_response();
                        }
                        let blob = |path: &str| {
                            json!({ "path": path, "sha": format!("{path}-{version}"), "type": "blob", "size": 256 })
                        };
                        return (
                            [("etag", etag)],
                            axum::Json(json!({
                                "sha": format!("tree{version}"),
                                "tree": [blob("metadata.json"), blob("docs/json/cf/atmos.json"),
                                         blob("docs/json/cf/lq.json"), blob("docs/json/qp/hd.json")]
                            })),
                        )
                            .into_response();
                    }
                    let format = |id: &str, name: &str, score: i32| {
                        json!({
                            "trash_id": id, "name": name, "trash_scores": { "default": score },
                            "specifications": [{
                                "name": name, "implementation": "ReleaseTitleSpecification",
                                "fields": { "value": name }
                            }]
                        })
                    };
                    axum::Json(match uri.path() {
                        "/metadata.json" => json!({ "json_paths": { "sonarr": {}, "radarr": {
                            "custom_formats": ["docs/json/cf"], "quality_profiles": ["docs/json/qp"],
                            "qualities": [], "naming": [], "cf_groups": []
                        }}}),
                        "/docs/json/cf/atmos.json" => format("tid-atmos", "Atmos", 500),
                        "/docs/json/cf/lq.json" => format("tid-lq", "LQ", -10000),
                        _ => json!({
                            "trash_id": "guide-hd", "name": "HD Guide", "upgradeAllowed": true,
                            "cutoff": "Bluray-1080p", "minFormatScore": 10 * version,
                            "items": [
                                { "name": "Bluray-1080p", "allowed": true },
                                { "name": "HDTV-1080p", "allowed": true }
                            ],
                            "formatItems": { "Atmos": "tid-atmos" }
                        }),
                    })
                    .into_response()
                }
            },
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let db = Database::open_in_memory().unwrap();
        let engine = PolicySyncEngine::new(
            PolicySyncModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        )
        .with_upstream_base_url(format!("http://{addr}"))
        .with_http_client(reqwest::Client::builder().no_proxy().build().unwrap());
        let yaml = "radarr:
  guide:
    quality_profiles:
      - trash_id: guide-hd
  other:
    delete_old_custom_formats: true
    quality_profiles:
      - name: Mine
    custom_formats:
      - trash_ids: [tid-lq]
        assign_scores_to:
          - name: Mine
";
        let imported = engine.import_recyclarr_yaml(yaml, false).await.unwrap();
        let id_of = |name: &str| {
            let mut found = imported.imported_configs.iter();
            found.find(|c| c.name.contains(name)).unwrap().id.clone()
        };
        let (guide, other) = (id_of("guide"), id_of("other"));

        for version in [1, 2] {
            guide_version.store(version, AtomicOrdering::SeqCst);
            let sync =
                |dry_run: bool| engine.sync_policy_config(&guide, Some(dry_run), false, None);
            let preview = sync(true).await.unwrap();
            assert_eq!(preview.diff.quality_profiles.len(), 1, "version {version}");
            sync(false).await.unwrap();
            let profiles = list_canonical_quality_profiles(&db, Some(MediaKind::Movie))
                .await
                .unwrap();
            let profile = profiles
                .iter()
                .find(|p| p.trash_id.as_deref() == Some("guide-hd"))
                .unwrap();
            assert_eq!(profile.name, "HD Guide");
            assert_eq!(profile.profile.min_format_score, 10 * version as i32);
            let format = find_custom_format_by_trash_id(&db, MediaKind::Movie, "tid-atmos")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(profile.profile.format_scores.get(&format.id), Some(&500));
            assert!(sync(true).await.unwrap().diff.quality_profiles.is_empty());
        }

        // The other config cleans up old formats, but this one is still in use.
        let preview = engine
            .sync_policy_config(&other, Some(true), false, None)
            .await
            .unwrap();
        assert!(preview.diff.pruned_custom_formats.is_empty());
    }

    #[tokio::test]
    async fn unresolved_trash_reference_blocks_activation_and_scheduled_prune_stays_preview_only() {
        let db = Database::open_in_memory().unwrap();
        let engine = PolicySyncEngine::new(
            PolicySyncModuleConfig {
                source_repo: "builtin".into(),
                ..Default::default()
            },
            db.clone(),
            EventBus::default(),
        );

        let obsolete_trash_cf = CanonicalCustomFormatRow {
            id: "trash:movie:obsolete-builtin".into(),
            name: "Obsolete Builtin CF".into(),
            kind: MediaKind::Movie,
            include_when_renaming: false,
            specifications: CustomFormat::parse_specifications_canonical_or_arr(
                &json!([{
                    "name": "Rule",
                    "implementation": "ReleaseTitleSpecification",
                    "fields": { "value": "obsolete" }
                }]),
                MediaKind::Movie,
            )
            .unwrap(),
            trash_id: Some("obsolete-builtin".into()),
            default_score: Some(50),
            managed_by: "trash".into(),
            trash_scores: BTreeMap::new(),
            updated_at: Utc::now(),
        };
        upsert_canonical_custom_format(&db, &obsolete_trash_cf)
            .await
            .unwrap();

        // 1. Unresolved TRaSH custom format reference fails closed before writing any policy.
        let unresolved_yaml = r#"
radarr:
  unresolved_films:
    quality_profiles:
      - name: Unresolved Profile
    custom_formats:
      - trash_ids:
          - nonexistent-trash-id-9999
        assign_scores_to:
          - name: Unresolved Profile
"#;
        let unresolved_imp = engine
            .import_recyclarr_yaml(unresolved_yaml, false)
            .await
            .unwrap();
        let unresolved_id = unresolved_imp.imported_configs[0].id.clone();
        let err_preview = engine
            .sync_policy_config(&unresolved_id, Some(true), false, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err_preview, MonarrError::Policy(_))
                && err_preview
                    .to_string()
                    .contains("unresolved policy references"),
            "unexpected error: {err_preview}"
        );
        let err_sched = engine
            .sync_policy_config_scheduled(&unresolved_id, Some(false), false, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err_sched, MonarrError::Policy(_))
                && err_sched
                    .to_string()
                    .contains("unresolved policy references"),
            "unexpected error: {err_sched}"
        );
        assert!(list_canonical_quality_profiles(&db, Some(MediaKind::Movie))
            .await
            .unwrap()
            .is_empty());
        engine.delete_policy_config(&unresolved_id).await.unwrap();

        // 2. Scheduled/batch sync with delete_old_custom_formats=true forces dry_run=true
        //    even when dry_run=Some(false) is passed, never pruning without explicit confirmation.
        let prune_yaml = r#"
radarr:
  builtin_films:
    delete_old_custom_formats: true
    quality_profiles:
      - name: Builtin Films
    custom_formats:
      - trash_ids:
          - 496f355514737f7d83bf7aa4d24f8169
        assign_scores_to:
          - name: Builtin Films
"#;
        engine
            .import_recyclarr_yaml(prune_yaml, false)
            .await
            .unwrap();
        let reports = engine
            .sync_all_enabled_configs(Some(false), false, None)
            .await
            .unwrap();
        assert_eq!(reports.len(), 1);
        assert!(reports[0].dry_run);
        assert!(!reports[0].applied);
        assert_eq!(reports[0].diff.pruned_custom_formats.len(), 1);
        assert!(
            find_custom_format_by_trash_id(&db, MediaKind::Movie, "obsolete-builtin")
                .await
                .unwrap()
                .is_some(),
            "scheduled batch sync must not prune TRaSH CFs without explicit single-config apply"
        );
        assert!(list_canonical_quality_profiles(&db, Some(MediaKind::Movie))
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn w08_codex_sync_policy_config_rejects_changed_200_local_edits_and_displaced_previews() {
        struct LocalDenyWriteGate;
        impl ScheduledWriteGate for LocalDenyWriteGate {
            fn check_write_authority<'a>(
                &'a self,
                action: &'a str,
                _kind: Option<MediaKind>,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = monarr_core::Result<()>> + Send + 'a>,
            > {
                Box::pin(async move {
                    Err(MonarrError::Policy(format!(
                        "read-only mode active; '{action}' denied"
                    )))
                })
            }
        }

        let dir = tempdir().unwrap();

        // 1. Builtin sync_policy_config issues 64-hex pin tokens and enforces explicit review tokens.
        let builtin_db = Database::open(&dir.path().join("builtin_cfg_codex.db")).unwrap();
        let builtin_engine = PolicySyncEngine::new(
            PolicySyncModuleConfig {
                source_repo: "builtin".into(),
                ..Default::default()
            },
            builtin_db.clone(),
            EventBus::default(),
        );
        let builtin_yaml = r#"
radarr:
  builtin_reviewed:
    quality_definition:
      type: movie
      preferred_ratio: 0.5
    quality_profiles:
      - name: Builtin Reviewed Movies
    custom_formats:
      - trash_ids:
          - 496f355514737f7d83bf7aa4d24f8169
        assign_scores_to:
          - name: Builtin Reviewed Movies
    media_naming:
      folder: plex-tmdb
      movie:
        rename: true
        standard: plex-tmdb
"#;
        let b_imp = builtin_engine
            .import_recyclarr_yaml(builtin_yaml, false)
            .await
            .unwrap();
        let bcfg_id = b_imp.imported_configs[0].id.clone();
        let bp1 = builtin_engine
            .sync_policy_config(&bcfg_id, Some(true), false, None)
            .await
            .unwrap();
        assert!(monarr_scoring::is_hex64(bp1.review_id.as_deref().unwrap()));
        assert!(monarr_scoring::is_hex64(
            bp1.local_preview_revision.as_deref().unwrap()
        ));
        assert!(monarr_scoring::is_hex64(
            bp1.content_digest.as_deref().unwrap()
        ));
        let b_pin = builtin_db
            .get_policy_sync_pin(&format!("config:{bcfg_id}"))
            .await
            .unwrap()
            .expect("builtin preview must write policy_sync_pin");
        assert!(b_pin["applied_revision"].is_null());

        let b_missing = builtin_engine
            .sync_policy_config_reviewed(
                &bcfg_id,
                Some(false),
                false,
                None,
                PolicyReviewExpectation {
                    require_explicit_token: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(b_missing.to_string().contains("re-preview"), "{b_missing}");

        let b_applied = builtin_engine
            .sync_policy_config_reviewed(
                &bcfg_id,
                Some(false),
                false,
                None,
                PolicyReviewExpectation {
                    expected_review_id: bp1.review_id.clone(),
                    expected_preview_revision: bp1.local_preview_revision.clone(),
                    expected_content_digest: bp1.content_digest.clone(),
                    require_explicit_token: true,
                },
            )
            .await
            .unwrap();
        assert!(b_applied.applied);

        // 2. Remote HTTP TRaSH sync_policy_config: displaced T1 -> T2, changed 200 w/ identical ETag,
        //    intervening kv_settings/QD local edits, post-apply manual 304 guard, scheduled gate & reopen.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let v2_mode = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let v2_srv = Arc::clone(&v2_mode);
        let force_200 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let force_200_srv = Arc::clone(&force_200);
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let is_v2 = v2_srv.load(AtomicOrdering::SeqCst);
                let send_200 = force_200_srv.load(AtomicOrdering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let has_etag = req
                        .to_ascii_lowercase()
                        .contains("if-none-match: \"tree-etag-v1\"");
                    let (status, extra_hdr, body) = if path.starts_with("/git/trees/") {
                        if has_etag && !send_200 {
                            (
                                "304 Not Modified",
                                "ETag: \"tree-etag-v1\"\r\n",
                                String::new(),
                            )
                        } else {
                            let sha = if is_v2 {
                                "deadbeef5678"
                            } else {
                                "deadbeef1234"
                            };
                            let cf_sha = if is_v2 { "sha-cf1-v2" } else { "sha-cf1-v1" };
                            let tree = json!({
                                "sha": sha,
                                "tree": [
                                    { "path": "metadata.json", "sha": "sha-meta", "type": "blob", "size": 256 },
                                    { "path": "docs/json/radarr/cf/truehd-atmos.json", "sha": cf_sha, "type": "blob", "size": 512 },
                                    { "path": "docs/json/radarr/quality-size/movie.json", "sha": "sha-qd", "type": "blob", "size": 256 },
                                    { "path": "docs/json/radarr/naming/radarr-naming.json", "sha": "sha-nam", "type": "blob", "size": 256 }
                                ]
                            });
                            // Keep ETag identical across v1 -> v2 to prove digest detects upstream 200 drift.
                            ("200 OK", "ETag: \"tree-etag-v1\"\r\n", tree.to_string())
                        }
                    } else {
                        let json_body = match path {
                            "/metadata.json" => json!({
                                "json_paths": {
                                    "radarr": {
                                        "custom_formats": ["docs/json/radarr/cf"],
                                        "qualities": ["docs/json/radarr/quality-size"],
                                        "naming": ["docs/json/radarr/naming"],
                                        "cf_groups": [],
                                        "quality_profiles": []
                                    },
                                    "sonarr": {}
                                }
                            })
                            .to_string(),
                            "/docs/json/radarr/cf/truehd-atmos.json" => json!({
                                "trash_id": "496f355514737f7d83bf7aa4d24f8169",
                                "name": "TrueHD ATMOS",
                                "includeCustomFormatWhenRenaming": true,
                                "trash_scores": { "default": if is_v2 { 750 } else { 500 } },
                                "specifications": [{
                                    "name": "TrueHD ATMOS",
                                    "implementation": "ReleaseTitleSpecification",
                                    "negate": false,
                                    "required": true,
                                    "fields": { "value": "\\bTrueHD\\b.*\\bAtmos\\b" }
                                }]
                            })
                            .to_string(),
                            "/docs/json/radarr/quality-size/movie.json" => json!({
                                "qualities": [
                                    { "quality": "Bluray-1080p", "min": 5.0, "max": 100.0, "preferred": 90.0 }
                                ]
                            })
                            .to_string(),
                            "/docs/json/radarr/naming/radarr-naming.json" => json!({
                                "folder": { "plex-tmdb": "{Movie CleanTitle} ({Release Year}) {tmdb-{TmdbId}}" },
                                "file": { "plex-tmdb": "{Movie CleanTitle} ({Release Year}) {tmdb-{TmdbId}} {[Custom Formats]}{[Quality Full]}{-Release Group}" }
                            })
                            .to_string(),
                            _ => "{}".to_string(),
                        };
                        ("200 OK", "", json_body)
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra_hdr}Connection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let db_path = dir.path().join("recyclarr_cfg_codex.db");
        let db = Database::open(&db_path).unwrap();
        let no_proxy = reqwest::Client::builder().no_proxy().build().unwrap();
        let engine = PolicySyncEngine::new(
            PolicySyncModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        )
        .with_upstream_base_url(format!("http://{addr}"))
        .with_http_client(no_proxy.clone());
        let yaml = r#"
radarr:
  codex_movies:
    quality_definition:
      type: movie
      preferred_ratio: 0.5
    quality_profiles:
      - name: Codex 4K
    custom_formats:
      - trash_ids:
          - 496f355514737f7d83bf7aa4d24f8169
        assign_scores_to:
          - name: Codex 4K
    media_naming:
      folder: plex-tmdb
      movie:
        rename: true
        standard: plex-tmdb
"#;
        let imp = engine.import_recyclarr_yaml(yaml, false).await.unwrap();
        let cfg_id = imp.imported_configs[0].id.clone();
        let scope_key = format!("config:{cfg_id}");

        let t1 = engine
            .sync_policy_config(&cfg_id, Some(true), false, None)
            .await
            .unwrap();
        let t2 = engine
            .sync_policy_config(&cfg_id, Some(true), false, None)
            .await
            .unwrap();
        assert_ne!(t1.review_id, t2.review_id);

        let disp_err = engine
            .sync_policy_config_reviewed(
                &cfg_id,
                Some(false),
                false,
                None,
                PolicyReviewExpectation {
                    expected_review_id: t1.review_id.clone(),
                    expected_preview_revision: t1.local_preview_revision.clone(),
                    expected_content_digest: t1.content_digest.clone(),
                    require_explicit_token: true,
                },
            )
            .await
            .unwrap_err();
        assert!(
            disp_err.to_string().contains("replaced or stale"),
            "{disp_err}"
        );
        assert!(list_canonical_quality_profiles(&db, Some(MediaKind::Movie))
            .await
            .unwrap()
            .is_empty());

        // Upstream 200 drift (even with identical ETag) must fail for force=false and force=true
        // without overwriting the pin or DB!
        v2_mode.store(true, AtomicOrdering::SeqCst);
        force_200.store(true, AtomicOrdering::SeqCst);
        for force in [false, true] {
            let drift_err = engine
                .sync_policy_config_reviewed(
                    &cfg_id,
                    Some(false),
                    force,
                    None,
                    PolicyReviewExpectation {
                        expected_review_id: t2.review_id.clone(),
                        expected_preview_revision: t2.local_preview_revision.clone(),
                        expected_content_digest: t2.content_digest.clone(),
                        require_explicit_token: true,
                    },
                )
                .await
                .unwrap_err();
            assert!(
                drift_err
                    .to_string()
                    .contains("upstream policy content changed"),
                "force={force}: {drift_err}"
            );
            let pin = db
                .get_policy_sync_pin(&scope_key)
                .await
                .unwrap()
                .expect("pin preserved");
            assert_eq!(pin["snapshot_json"]["review_id"], json!(t2.review_id));
            assert!(pin["applied_revision"].is_null());
            assert!(list_canonical_quality_profiles(&db, Some(MediaKind::Movie))
                .await
                .unwrap()
                .is_empty());
        }

        // Re-preview v2, inject kv_settings policy_profile:* mutation -> reject as changed locally.
        let t3 = engine
            .sync_policy_config(&cfg_id, Some(true), true, None)
            .await
            .unwrap();
        force_200.store(false, AtomicOrdering::SeqCst);
        db.set_kv("policy_profile:movie:custom", &json!({ "override": 1 }))
            .await
            .unwrap();
        let kv_err = engine
            .sync_policy_config_reviewed(
                &cfg_id,
                Some(false),
                false,
                None,
                PolicyReviewExpectation {
                    expected_review_id: t3.review_id.clone(),
                    expected_preview_revision: t3.local_preview_revision.clone(),
                    expected_content_digest: t3.content_digest.clone(),
                    require_explicit_token: true,
                },
            )
            .await
            .unwrap_err();
        assert!(kv_err.to_string().contains("changed locally"), "{kv_err}");

        // Re-preview t4 and apply cleanly.
        let t4 = engine
            .sync_policy_config(&cfg_id, Some(true), false, None)
            .await
            .unwrap();
        let t4_app = engine
            .sync_policy_config_reviewed(
                &cfg_id,
                Some(false),
                false,
                None,
                PolicyReviewExpectation {
                    expected_review_id: t4.review_id.clone(),
                    expected_preview_revision: t4.local_preview_revision.clone(),
                    expected_content_digest: t4.content_digest.clone(),
                    require_explicit_token: true,
                },
            )
            .await
            .unwrap();
        assert!(t4_app.applied);

        // Post-apply manual apply (with no unapplied pin under 304) must reject!
        let stale_304_err = engine
            .sync_policy_config_reviewed(
                &cfg_id,
                Some(false),
                false,
                None,
                PolicyReviewExpectation {
                    expected_review_id: t4.review_id.clone(),
                    expected_preview_revision: t4.local_preview_revision.clone(),
                    expected_content_digest: t4.content_digest.clone(),
                    require_explicit_token: true,
                },
            )
            .await
            .unwrap_err();
        assert!(
            stale_304_err.to_string().contains("already applied")
                || stale_304_err.to_string().contains("re-preview")
                || stale_304_err.to_string().contains("replaced or stale"),
            "{stale_304_err}"
        );

        // Intervening QualityDefinition edit must also invalidate a pending preview t5.
        v2_mode.store(true, AtomicOrdering::SeqCst);
        let t5 = engine
            .sync_policy_config(&cfg_id, Some(true), false, None)
            .await
            .unwrap();
        let mut qd_edit = db
            .list_quality_definitions(MediaKind::Movie)
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        qd_edit.preferred_size += 3.0;
        db.upsert_quality_definition(&qd_edit).await.unwrap();
        let qd_err = engine
            .sync_policy_config_reviewed(
                &cfg_id,
                Some(false),
                false,
                None,
                PolicyReviewExpectation {
                    expected_review_id: t5.review_id.clone(),
                    expected_preview_revision: t5.local_preview_revision.clone(),
                    expected_content_digest: t5.content_digest.clone(),
                    require_explicit_token: true,
                },
            )
            .await
            .unwrap_err();
        assert!(qd_err.to_string().contains("changed locally"), "{qd_err}");

        // Re-preview t6 and apply, then test scheduled batch allow + ScheduledWriteGate deny.
        let t6 = engine
            .sync_policy_config(&cfg_id, Some(true), false, None)
            .await
            .unwrap();
        let t6_app = engine
            .sync_policy_config_reviewed(
                &cfg_id,
                Some(false),
                false,
                None,
                PolicyReviewExpectation {
                    expected_review_id: t6.review_id.clone(),
                    expected_preview_revision: t6.local_preview_revision.clone(),
                    expected_content_digest: t6.content_digest.clone(),
                    require_explicit_token: true,
                },
            )
            .await
            .unwrap();
        assert!(t6_app.applied);

        let gated = engine.clone().with_write_gate(Arc::new(LocalDenyWriteGate));
        let gated_err = gated
            .sync_all_enabled_configs_scheduled(Some(false), false, None)
            .await
            .unwrap_err();
        assert!(gated_err.to_string().contains("read-only"), "{gated_err}");
        let sched_ok = engine
            .sync_all_enabled_configs_scheduled(Some(false), false, None)
            .await
            .unwrap();
        assert_eq!(sched_ok.len(), 1);

        drop(engine);
        drop(gated);
        drop(db);

        let reopened = Database::open(&db_path).unwrap();
        let cfs = list_canonical_custom_formats(&reopened, Some(MediaKind::Movie))
            .await
            .unwrap();
        assert!(cfs
            .iter()
            .any(|c| c.trash_id.as_deref() == Some("496f355514737f7d83bf7aa4d24f8169")));
        let qp = resolve_quality_profile_identifier(&reopened, MediaKind::Movie, "Codex 4K")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            qp.profile
                .format_scores
                .get("trash:movie:496f355514737f7d83bf7aa4d24f8169"),
            Some(&750)
        );
        assert!(!reopened
            .list_quality_definitions(MediaKind::Movie)
            .await
            .unwrap()
            .is_empty());
        assert!(reopened
            .get_naming_config(MediaKind::Movie)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            reopened
                .get_kv("policy_profile:movie:custom")
                .await
                .unwrap(),
            Some(json!({ "override": 1 }))
        );
        let pin_reopen = reopened
            .get_policy_sync_pin(&scope_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pin_reopen["applied_revision"], json!("deadbeef5678"));
        assert_eq!(
            pin_reopen["local_preview_revision"],
            json!(t6.local_preview_revision)
        );
        assert_eq!(pin_reopen["applied_digest"], json!(t6.content_digest));
        assert_eq!(
            pin_reopen["snapshot_json"]["review_id"],
            json!(t6.review_id)
        );
        assert!(!reopened
            .list_policy_revision_history(&scope_key, 10)
            .await
            .unwrap()
            .is_empty());

        srv.abort();
    }

    #[test]
    fn as01_apply_yaml_qualities_handles_same_res_and_dvd_and_bottom_sort() {
        let mut prof = ArrQualityProfile::preset("Test", MediaKind::Movie);
        let spec_top = ParsedQualityProfileSpec {
            trash_id: None,
            name: "SameRes".into(),
            score_set: None,
            min_format_score: None,
            min_upgrade_format_score: None,
            reset_unmatched_scores: None,
            upgrade: None,
            quality_sort: None,
            qualities: vec![
                crate::policy::yaml_import::ParsedQualityEntry {
                    name: "Remux-1080p".into(),
                    enabled: Some(true),
                    qualities: vec![],
                },
                crate::policy::yaml_import::ParsedQualityEntry {
                    name: "Bluray-1080p".into(),
                    enabled: Some(true),
                    qualities: vec![],
                },
                crate::policy::yaml_import::ParsedQualityEntry {
                    name: "WEBDL-1080p".into(),
                    enabled: Some(true),
                    qualities: vec![],
                },
                crate::policy::yaml_import::ParsedQualityEntry {
                    name: "DVD".into(),
                    enabled: Some(false),
                    qualities: vec![],
                },
            ],
        };
        let mut changes = Vec::new();
        apply_yaml_qualities_to_profile(&mut prof, &spec_top, MediaKind::Movie, &mut changes);
        assert!(
            prof.get_index(ArrQuality::Remux1080p, false).index
                > prof.get_index(ArrQuality::Webdl1080p, false).index
        );
        assert!(
            prof.get_index(ArrQuality::Remux1080p, false).index
                > prof.get_index(ArrQuality::Dvd, false).index
        );

        let mut spec_bottom = spec_top;
        spec_bottom.quality_sort = Some("bottom".into());
        spec_bottom.qualities.reverse();
        apply_yaml_qualities_to_profile(&mut prof, &spec_bottom, MediaKind::Movie, &mut changes);
        assert!(
            prof.get_index(ArrQuality::Remux1080p, false).index
                > prof.get_index(ArrQuality::Dvd, false).index
        );
    }

    #[tokio::test]
    async fn as02_sync_bundle_does_not_negate_banned_negative_score_cfs() {
        let db = Database::open_in_memory().unwrap();
        let engine = PolicySyncEngine::new(
            PolicySyncModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let _preview = engine
            .sync_bundle("trash-uhd-remux", Some(true))
            .await
            .unwrap();
        let report = engine
            .sync_bundle("trash-uhd-remux", Some(false))
            .await
            .unwrap();
        assert!(!report.dry_run);
        let cfs = list_canonical_custom_formats(&db, Some(MediaKind::Movie))
            .await
            .unwrap();
        let cam_ban = cfs
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case("CAM/TS Ban"))
            .expect("CAM/TS Ban CF synced");
        assert!(
            cam_ban.specifications.iter().all(|s| !s.negate),
            "banned negative-score CF must use negate: false"
        );
    }
}
