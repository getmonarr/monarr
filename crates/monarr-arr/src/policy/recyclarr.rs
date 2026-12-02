use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::PolicySyncModuleConfig;
use monarr_core::{
    ArrModuleMeta, EventBus, MediaKind, Module, ModuleId, MonarrError, MonarrEvent,
    PolicyBundleSpec, PolicySyncProvider, Result,
};
use monarr_db::Database;
use monarr_scoring::QualityProfile;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tracing::debug;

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
}

/// Policy & scoring-as-code sync engine (Recyclarr / Profilarr / Configarr).
/// Computes drift against SQLite `policy_bundles` and, when `dry_run = false`,
/// activates live `QualityProfile` scoring in `kv_settings` (`policy_profile:<name>`).
#[derive(Clone)]
pub struct PolicySyncEngine {
    cfg: PolicySyncModuleConfig,
    db: Database,
    events: EventBus,
}

impl PolicySyncEngine {
    pub fn new(cfg: PolicySyncModuleConfig, db: Database, events: EventBus) -> Self {
        Self { cfg, db, events }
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
        let effective_dry_run = dry_run.unwrap_or(self.cfg.dry_run);
        let (spec, profile) = Self::builtin_bundles()
            .into_iter()
            .find(|(s, _)| s.id == bundle_id)
            .ok_or_else(|| {
                MonarrError::NotFound(format!("policy bundle '{bundle_id}' not found"))
            })?;

        let existing = self.db.list_policy_bundles().await?;
        let previous_revision = existing
            .iter()
            .find(|b| b.id == spec.id)
            .map(|b| b.revision.clone());

        let profile_val =
            serde_json::to_value(&profile).map_err(|e| MonarrError::Internal(e.to_string()))?;

        if !effective_dry_run {
            self.db.upsert_policy_bundle(&spec, &profile_val).await?;
            self.db
                .set_kv(
                    &format!("policy_profile:{}", spec.profile_name),
                    &profile_val,
                )
                .await?;
        }

        self.events.publish(MonarrEvent::PolicyBundleSynced {
            bundle_id: spec.id.clone(),
            dry_run: effective_dry_run,
            changes: spec.custom_format_count,
            at: Utc::now(),
        });

        let drift_summary = match &previous_revision {
            Some(prev) if prev == &spec.revision => {
                format!("up to date at revision {}", spec.revision)
            }
            Some(prev) => format!("drift: {prev} -> {}", spec.revision),
            None => format!(
                "unsynced -> {} ({} custom formats)",
                spec.revision, spec.custom_format_count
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
        })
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
        debug!(source = %self.cfg.source_repo, dry_run = self.cfg.dry_run, "policy sync module active");
        cancel.cancelled().await;
        Ok(())
    }
}
