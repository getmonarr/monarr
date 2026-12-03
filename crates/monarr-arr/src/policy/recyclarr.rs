use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::PolicySyncModuleConfig;
use monarr_core::{
    ArrModuleMeta, EventBus, MediaKind, Module, ModuleId, MonarrError, MonarrEvent,
    PolicyBundleSpec, PolicySyncProvider, Result,
};
use monarr_db::{CustomFormatRow, Database, PolicySyncStateRow, QualityProfileRow};
use monarr_scoring::{CustomFormatRule, QualityProfile};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

const TRASH_RAW_BASE: &str = "https://raw.githubusercontent.com/TRaSH-Guides/Guides/master";

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct PolicySyncDiff {
    pub added_custom_formats: Vec<String>,
    pub updated_custom_formats: Vec<String>,
    pub profile_created: bool,
    pub profile_updated: bool,
    pub upstream_etag: Option<String>,
    pub not_modified: bool,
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
    pub diff: Option<PolicySyncDiff>,
}

/// Policy & scoring-as-code sync engine (Recyclarr / Profilarr / Configarr).
/// Computes drift against SQLite `policy_bundles` & `policy_sync_state` (with optional
/// conditional `ETag`/`If-None-Match` upstream fetch) and, when `dry_run = false`,
/// activates live `QualityProfile` & `CustomFormat` rows in SQLite.
#[derive(Clone)]
pub struct PolicySyncEngine {
    cfg: Arc<RwLock<PolicySyncModuleConfig>>,
    db: Database,
    events: EventBus,
    http: reqwest::Client,
    upstream_base_url: Option<String>,
}

impl PolicySyncEngine {
    pub fn new(cfg: PolicySyncModuleConfig, db: Database, events: EventBus) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(10))
            .user_agent("monarr-recyclarr/1.0")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            events,
            http,
            upstream_base_url: None,
        }
    }

    pub fn with_upstream_base_url(mut self, base: String) -> Self {
        self.upstream_base_url = Some(base);
        self
    }

    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http = client;
        self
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

    pub async fn sync_bundle(
        &self,
        bundle_id: &str,
        dry_run: Option<bool>,
    ) -> Result<PolicySyncResult> {
        let cfg = self.current_cfg();
        let effective_dry_run = dry_run.unwrap_or(cfg.dry_run);
        let (mut spec, mut profile) = Self::builtin_bundles()
            .into_iter()
            .find(|(s, _)| s.id == bundle_id)
            .ok_or_else(|| {
                MonarrError::NotFound(format!("policy bundle '{bundle_id}' not found"))
            })?;

        let existing_bundles = self.db.list_policy_bundles().await?;
        let previous_revision = existing_bundles
            .iter()
            .find(|b| b.id == spec.id)
            .map(|b| b.revision.clone());

        let prev_sync_state = self.db.get_policy_sync_state(&spec.id).await?;
        let upstream = self
            .fetch_upstream_bundle(&cfg, &spec, prev_sync_state.as_ref().and_then(|s| s.etag.as_deref()))
            .await;

        let mut extra_specs: Vec<(String, bool, Value)> = Vec::new();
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
                extra_specs.push((cf.name.clone(), cf.include_when_renaming, cf.specs_json.clone()));
            }
        }
        spec.custom_format_count = profile.custom_formats.len();

        let existing_cfs = self.db.list_custom_formats(Some(spec.target_kind)).await?;
        let existing_profile = self
            .db
            .get_quality_profile_by_name(spec.target_kind, &spec.profile_name)
            .await?;

        let now = Utc::now();
        let mut diff = PolicySyncDiff {
            upstream_etag: upstream
                .as_ref()
                .and_then(|u| u.etag.clone())
                .or_else(|| prev_sync_state.as_ref().and_then(|s| s.etag.clone())),
            not_modified: upstream.as_ref().is_some_and(|u| u.not_modified),
            ..Default::default()
        };

        let mut cf_rows = Vec::with_capacity(profile.custom_formats.len());
        for rule in &profile.custom_formats {
            let slug = slugify_id(&rule.name);
            let cf_id = format!("trash:{}:{slug}", spec.target_kind.as_str());
            let extra = extra_specs.iter().find(|(n, _, _)| n.eq_ignore_ascii_case(&rule.name));
            let include_when_renaming = extra.map(|(_, r, _)| *r).unwrap_or(false);
            let specs_json = extra
                .map(|(_, _, sj)| sj.clone())
                .unwrap_or_else(|| {
                    json!([{
                        "name": rule.name,
                        "implementation": "ReleaseTitleSpecification",
                        "negate": rule.banned,
                        "required": rule.required,
                        "fields": { "value": rule.pattern, "score": rule.score }
                    }])
                });
            let row = CustomFormatRow {
                id: cf_id.clone(),
                name: rule.name.clone(),
                kind: spec.target_kind,
                include_when_renaming,
                specs_json,
                updated_at: now,
            };
            match existing_cfs
                .iter()
                .find(|c| c.id == cf_id || c.name.eq_ignore_ascii_case(&rule.name))
            {
                None => diff.added_custom_formats.push(rule.name.clone()),
                Some(prev) => {
                    if prev.specs_json != row.specs_json
                        || prev.include_when_renaming != row.include_when_renaming
                    {
                        diff.updated_custom_formats.push(rule.name.clone());
                    }
                }
            }
            cf_rows.push(row);
        }

        let profile_val =
            serde_json::to_value(&profile).map_err(|e| MonarrError::Internal(e.to_string()))?;
        let qp_id = existing_profile
            .as_ref()
            .map(|p| p.id.clone())
            .unwrap_or_else(|| format!("policy:{}:{}", spec.target_kind.as_str(), spec.profile_name));
        match existing_profile.as_ref() {
            None => diff.profile_created = true,
            Some(prev) if prev.profile_json != profile_val => diff.profile_updated = true,
            _ => {}
        }

        let diff_json =
            serde_json::to_value(&diff).map_err(|e| MonarrError::Internal(e.to_string()))?;

        if !effective_dry_run {
            for cf_row in &cf_rows {
                self.db.upsert_custom_format(cf_row).await?;
            }
            self.db
                .upsert_quality_profile(&QualityProfileRow {
                    id: qp_id,
                    name: spec.profile_name.clone(),
                    kind: spec.target_kind,
                    source_app: Some(spec.source.clone()),
                    profile_json: profile_val.clone(),
                    updated_at: now,
                })
                .await?;
            self.db.upsert_policy_bundle(&spec, &profile_val).await?;
            self.db
                .set_kv(
                    &format!("policy_profile:{}", spec.profile_name),
                    &profile_val,
                )
                .await?;
        }

        self.db
            .upsert_policy_sync_state(&PolicySyncStateRow {
                bundle_id: spec.id.clone(),
                etag: diff.upstream_etag.clone(),
                upstream_sha: upstream.as_ref().and_then(|u| u.sha.clone()),
                last_checked_at: now,
                last_applied_at: if effective_dry_run { None } else { Some(now) },
                last_diff_json: diff_json,
            })
            .await?;

        self.events.publish(MonarrEvent::PolicyBundleSynced {
            bundle_id: spec.id.clone(),
            dry_run: effective_dry_run,
            changes: diff.added_custom_formats.len() + diff.updated_custom_formats.len(),
            at: now,
        });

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
            diff: Some(diff),
        })
    }

    async fn fetch_upstream_bundle(
        &self,
        cfg: &PolicySyncModuleConfig,
        spec: &PolicyBundleSpec,
        prev_etag: Option<&str>,
    ) -> Option<UpstreamBundlePayload> {
        let url = if let Some(ref base) = self.upstream_base_url {
            format!("{}/{}.json", base.trim_end_matches('/'), spec.id)
        } else if cfg.source_repo.starts_with("http://") || cfg.source_repo.starts_with("https://")
        {
            format!("{}/{}.json", cfg.source_repo.trim_end_matches('/'), spec.id)
        } else if cfg.source_repo == "TRaSH-Guides" && spec.source == "TRaSH-Guides" {
            format!("{TRASH_RAW_BASE}/metadata.json")
        } else {
            return None;
        };

        let mut req = self.http.get(&url);
        if let Some(etag) = prev_etag.filter(|s| !s.is_empty()) {
            req = req.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                debug!(bundle = %spec.id, error = %e, "upstream policy fetch unavailable; falling back to preset");
                return None;
            }
        };
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Some(UpstreamBundlePayload {
                etag: etag.or_else(|| prev_etag.map(ToOwned::to_owned)),
                sha: None,
                revision: None,
                custom_formats: Vec::new(),
                not_modified: true,
            });
        }
        if !resp.status().is_success() {
            debug!(bundle = %spec.id, status = %resp.status(), "upstream policy returned non-2xx; using preset");
            return None;
        }
        let val: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                warn!(bundle = %spec.id, error = %e, "failed parsing upstream policy JSON");
                return None;
            }
        };
        Some(parse_upstream_payload(&val, etag))
    }
}

struct ParsedUpstreamCf {
    name: String,
    pattern: String,
    score: i32,
    include_when_renaming: bool,
    specs_json: Value,
}

struct UpstreamBundlePayload {
    etag: Option<String>,
    sha: Option<String>,
    revision: Option<String>,
    custom_formats: Vec<ParsedUpstreamCf>,
    not_modified: bool,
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
        let mut ticker = tokio::time::interval(Duration::from_secs(6 * 3600));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await; // skip immediate tick at boot
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let cur = self.current_cfg();
                    let dry = Some(!cur.auto_apply_drift || cur.dry_run);
                    for (spec, _) in Self::builtin_bundles() {
                        if let Err(e) = self.sync_bundle(&spec.id, dry).await {
                            debug!(bundle = %spec.id, error = %e, "periodic policy drift check error");
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
