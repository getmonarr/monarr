//! Independent writer fence, canonical protected-resource graph, and durability contracts.
//!
//! Neither a local module toggle (`ModuleDescriptor.enabled`) nor an aggregate readiness
//! score (`ParityScorecard.overall_score`) proves exclusivity over an external scheduler.
//! Before granting successor write authority, callers must prove disjoint resource
//! ownership by `(instance, canonical_root, category, effect)` and supply fresh,
//! verifiable evidence from an independent observer that the former writer cannot write.

use crate::topology::ownership_keys;
use crate::types::{
    CutoverDomain, CutoverPatchPlan, CutoverReadiness, DiscoveredApp, DiscoveryReport,
    MonarrLiveSnapshot, ParityScorecard, TopologyReport, TransitionPlan, UpstreamAppKind,
};
use chrono::{DateTime, Duration, Utc};
use monarr_core::{ModuleDescriptor, ModuleId, TransferBackendKind};
use monarr_db::video_migration::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Durable `kv_settings` key holding the transition writer-fence journal & authority lease.
pub const WRITER_FENCE_JOURNAL_KV_KEY: &str = "transition:writer_fence_journal";

/// Default maximum age (seconds) for an independent observer fence attestation.
pub const DEFAULT_MAX_FENCE_AGE_SECONDS: i64 = 300;

/// Built-in local `*arr` quiescence verifier observer identity, kind, and method.
pub const LOCAL_QUIESCENCE_OBSERVER_ID: &str = "monarr-local-quiescence-verifier";
pub const LOCAL_QUIESCENCE_OBSERVER_KIND: &str = "local_arr_quiescence";
pub const LOCAL_QUIESCENCE_VERIFICATION_METHOD: &str = "local_arr_quiescence_probe";

/// Default background refresh cadence (seconds) for off-path local `*arr` quiescence monitoring.
pub const DEFAULT_LOCAL_QUIESCENCE_REFRESH_SECONDS: i64 = 300;

/// Return true when `(observer_id, observer_kind)` identifies Monarr's built-in local `*arr`
/// quiescence verifier rather than an external HTTP/hook referee.
pub fn is_local_quiescence_observer(observer_id: &str, observer_kind: &str) -> bool {
    observer_id.trim() == LOCAL_QUIESCENCE_OBSERVER_ID
        && observer_kind.trim() == LOCAL_QUIESCENCE_OBSERVER_KIND
}

/// Specific write or side-effect capability exercised on a protected resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceEffect {
    CatalogWrite,
    MediaImport,
    TorrentDispatch,
    UsenetDispatch,
    RetentionDelete,
    SubtitleWrite,
    HookTrigger,
    SchedulerTick,
    CompatProxyWrite,
    LiveTvGuideWrite,
}

impl ResourceEffect {
    pub fn is_mutating_library_or_queue(self) -> bool {
        matches!(
            self,
            Self::CatalogWrite
                | Self::MediaImport
                | Self::TorrentDispatch
                | Self::UsenetDispatch
                | Self::RetentionDelete
                | Self::SubtitleWrite
                | Self::HookTrigger
                | Self::SchedulerTick
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceSourceKind {
    PrimaryApp,
    RootFolder,
    DownloadClient,
    ExternalScheduler,
    Hook,
    CompatShim,
    ManagedTarget,
}

/// Canonical protected resource tuple: `(instance, canonical_root, category, effect)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProtectedResourceId {
    pub instance: String,
    pub canonical_root: String,
    pub category: String,
    pub effect: ResourceEffect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedResourceClaim {
    pub resource: ProtectedResourceId,
    pub app_id: String,
    pub source_kind: ResourceSourceKind,
    pub domain: Option<CutoverDomain>,
    pub writer_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_root: Option<String>,
    pub exclusive_required: bool,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceConflictKind {
    OverlappingWritePath,
    ActiveExternalScheduler,
    UnresolvedHook,
    RetainedExternalClient,
    SharedCategoryCollision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceConflict {
    pub kind: ResourceConflictKind,
    pub app_id: String,
    pub domain: Option<CutoverDomain>,
    pub resource: ProtectedResourceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicting_resource: Option<ProtectedResourceId>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProtectedResourceGraph {
    pub claims: Vec<ProtectedResourceClaim>,
    pub conflicts: Vec<ResourceConflict>,
    #[serde(default)]
    pub external_schedulers: Vec<ExternalSchedulerClaim>,
    #[serde(default)]
    pub external_hooks: Vec<ExternalHookClaim>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalSchedulerClaim {
    pub scheduler_id: String,
    pub source_app_id: String,
    pub canonical_root: String,
    pub category: String,
    pub schedule_spec: String,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalHookClaim {
    pub hook_id: String,
    pub source_app_id: String,
    pub implementation: String,
    pub target_ref: String,
    pub canonical_root: String,
    pub category: String,
    pub triggers: Vec<String>,
    pub mutating: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriterRuntimeState {
    Stopped,
    Quiesced,
    Active,
    Restarting,
    Unverifiable,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ExternalHighWaterMark {
    pub observed_at: DateTime<Utc>,
    #[serde(default)]
    pub writer_marks: BTreeMap<String, Value>,
    #[serde(default)]
    pub mark_digest: String,
}

impl ExternalHighWaterMark {
    pub fn with_digest(mut self) -> Self {
        let canonical = json!({ "writer_marks": &self.writer_marks });
        self.mark_digest = sha256_hex(canonical.to_string().as_bytes());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedWriterStatus {
    pub writer_id: String,
    pub app_id: String,
    pub state: WriterRuntimeState,
    pub cannot_write: bool,
    pub process_stopped: bool,
    pub schedule_disabled: bool,
    pub queue_quiesced: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub high_water_mark: BTreeMap<String, Value>,
    pub observed_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Independent observer attestation submitted to prove the former scheduler cannot write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FenceEvidenceInput {
    pub observer_id: String,
    pub observer_kind: String,
    pub observed_at: DateTime<Utc>,
    #[serde(default)]
    pub max_age_seconds: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_plan_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_generation: Option<u64>,
    #[serde(default)]
    pub writer_statuses: Vec<ObservedWriterStatus>,
    #[serde(default)]
    pub external_high_water_mark: ExternalHighWaterMark,
    #[serde(default)]
    pub evidence_digest: String,
}

impl FenceEvidenceInput {
    /// Compute deterministic canonical digest covering observer identity, time, and writer proofs.
    pub fn compute_canonical_digest(&self) -> String {
        let payload = json!({
            "observer_id": self.observer_id.trim(),
            "observer_kind": self.observer_kind.trim(),
            "observed_at": self.observed_at.to_rfc3339(),
            "max_age_seconds": self.max_age_seconds,
            "expected_plan_digest": &self.expected_plan_digest,
            "expected_generation": self.expected_generation,
            "writer_statuses": &self.writer_statuses,
            "external_high_water_mark": &self.external_high_water_mark.writer_marks,
            "external_high_water_mark_observed_at": self.external_high_water_mark.observed_at.to_rfc3339(),
        });
        sha256_hex(payload.to_string().as_bytes())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedFenceRecord {
    pub observer_id: String,
    pub observer_kind: String,
    pub observed_at: DateTime<Utc>,
    pub verified_at: DateTime<Utc>,
    pub verification_method: String,
    pub evidence_digest: String,
    pub all_former_writers_stopped: bool,
    pub writer_statuses: Vec<ObservedWriterStatus>,
}

impl ObservedFenceRecord {
    pub fn is_local_quiescence(&self) -> bool {
        is_local_quiescence_observer(&self.observer_id, &self.observer_kind)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriterOwnershipState {
    FormerActive,
    FencedVerified,
    SuccessorActive,
    UnresolvedHoldBothStopped,
    RolledBackHeld,
}

impl WriterOwnershipState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FormerActive => "former_active",
            Self::FencedVerified => "fenced_verified",
            Self::SuccessorActive => "successor_active",
            Self::UnresolvedHoldBothStopped => "unresolved_hold_both_stopped",
            Self::RolledBackHeld => "rolled_back_held",
        }
    }
}

/// Fingerprints used to detect stale fence/authority evidence across config, mount,
/// owner, schedule, or plan changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FenceFingerprints {
    pub config_digest: String,
    pub mount_digest: String,
    pub owner_digest: String,
    pub schedule_digest: String,
    pub plan_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ExpectedPriorValues {
    pub runtime_overlay: Option<Value>,
    pub config_digest: String,
    pub active_modules: Vec<ModuleId>,
    pub default_backend: Option<TransferBackendKind>,
    #[serde(default)]
    pub tracker_routes: BTreeMap<String, TransferBackendKind>,
    pub tv_automation_enabled: bool,
    pub tv_automation_dry_run: bool,
    pub movie_automation_enabled: bool,
    pub movie_automation_dry_run: bool,
    pub enable_sonarr_compat: bool,
    pub enable_radarr_compat: bool,
    pub racer_listen_only: bool,
    pub guardian_dry_run: bool,
    pub crossseed_enabled_on_complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Planned,
    InProgress,
    Succeeded,
    Blocked,
    Failed,
    Compensated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepOutcome {
    pub step_name: String,
    pub phase: String,
    pub generation: u64,
    pub status: StepStatus,
    pub detail: String,
    pub recorded_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadbackVerification {
    pub operation: String,
    pub verified_at: DateTime<Utc>,
    pub modules_matched: bool,
    pub routes_matched: bool,
    pub overlay_matched: bool,
    pub unrelated_preserved: bool,
    #[serde(default)]
    pub active_modules: Vec<ModuleId>,
    pub default_backend: Option<TransferBackendKind>,
    #[serde(default)]
    pub tracker_routes: BTreeMap<String, TransferBackendKind>,
    pub enable_sonarr_compat: bool,
    pub enable_radarr_compat: bool,
    #[serde(default)]
    pub mismatches: Vec<String>,
}

impl ReadbackVerification {
    pub fn passed(&self) -> bool {
        self.modules_matched
            && self.routes_matched
            && self.overlay_matched
            && self.unrelated_preserved
            && self.mismatches.is_empty()
    }
}

/// Durable journal persisted atomically under `transition:writer_fence_journal`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriterFenceJournal {
    pub session_id: String,
    pub generation: u64,
    pub ownership_state: WriterOwnershipState,
    pub intended_owner: String,
    pub actor: String,
    pub plan_digest: String,
    pub expected_prior_values: ExpectedPriorValues,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_fence: Option<ObservedFenceRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_high_water_mark: Option<ExternalHighWaterMark>,
    pub invalidation_fingerprints: FenceFingerprints,
    #[serde(default)]
    pub protected_resources: Vec<ProtectedResourceClaim>,
    #[serde(default)]
    pub step_outcomes: Vec<StepOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_readback: Option<ReadbackVerification>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalidation_reason: Option<String>,
    pub updated_at: DateTime<Utc>,
}

impl WriterFenceJournal {
    pub fn is_local_quiescence_fence(&self) -> bool {
        self.observed_fence
            .as_ref()
            .is_some_and(ObservedFenceRecord::is_local_quiescence)
    }
}

pub struct ExclusivityCheckInput<'a> {
    pub discovery: &'a DiscoveryReport,
    pub topology: &'a TopologyReport,
    pub cut_plan: &'a CutoverPatchPlan,
    pub modules: &'a [ModuleDescriptor],
    pub scorecard: &'a ParityScorecard,
    pub live_snapshot: &'a MonarrLiveSnapshot,
    pub fence_evidence: Option<&'a FenceEvidenceInput>,
    pub previous_fingerprints: Option<&'a FenceFingerprints>,
    pub current_fingerprints: &'a FenceFingerprints,
    pub expected_generation: Option<u64>,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExclusivityVerdict {
    pub allowed: bool,
    pub ownership_state: WriterOwnershipState,
    pub must_hold_both_stopped: bool,
    pub blockers: Vec<String>,
    pub plan_digest: String,
    pub protected_resources: Vec<ProtectedResourceClaim>,
    pub conflicts: Vec<ResourceConflict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_fence: Option<ObservedFenceRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_high_water_mark: Option<ExternalHighWaterMark>,
    /// True when local module enablement or parity readiness is high, demonstrating that
    /// toggles and scores alone were explicitly rejected as insufficient proof of exclusivity.
    pub local_signals_insufficient: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FencedCutoverPlan {
    pub cut_plan: CutoverPatchPlan,
    pub verdict: ExclusivityVerdict,
}

/// Normalize a host/container path into its canonical string key for resource identity.
pub fn normalize_canonical_root(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        return String::new();
    }
    let keys = ownership_keys(path);
    // `ownership_keys` stores [lexical, canonical_or_deepest_ancestor]. Prefer resolved symlink/canonical form.
    let best = keys.last().unwrap_or(&keys[0]);
    let s = best.to_string_lossy();
    if s == "/" {
        "/".to_string()
    } else {
        s.trim_end_matches('/').to_string()
    }
}

/// Return true if two paths share an identical, ancestor/descendant, or symlink-aliased path.
pub fn canonical_paths_overlap(a: &Path, b: &Path) -> bool {
    if a.as_os_str().is_empty() || b.as_os_str().is_empty() {
        return false;
    }
    let ka = ownership_keys(a);
    let kb = ownership_keys(b);
    ka.iter()
        .any(|pa| kb.iter().any(|pb| pa.starts_with(pb) || pb.starts_with(pa)))
}

fn norm_id(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

fn norm_category(raw: Option<&str>, domain: Option<CutoverDomain>) -> String {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| {
            domain
                .map(|d| d.as_str().to_string())
                .unwrap_or_else(|| "*".to_string())
        })
}

fn primary_effect_for_kind(kind: UpstreamAppKind) -> ResourceEffect {
    match kind {
        UpstreamAppKind::Sonarr
        | UpstreamAppKind::Radarr
        | UpstreamAppKind::Lidarr
        | UpstreamAppKind::Readarr
        | UpstreamAppKind::Chaptarr
        | UpstreamAppKind::Whisparr
        | UpstreamAppKind::Kapowarr => ResourceEffect::MediaImport,
        UpstreamAppKind::Bazarr => ResourceEffect::SubtitleWrite,
        UpstreamAppKind::Maintainerr => ResourceEffect::RetentionDelete,
        UpstreamAppKind::CrossSeed
        | UpstreamAppKind::Autobrr
        | UpstreamAppKind::Qbittorrent
        | UpstreamAppKind::Transmission => ResourceEffect::TorrentDispatch,
        UpstreamAppKind::Sabnzbd | UpstreamAppKind::Nzbget => ResourceEffect::UsenetDispatch,
        UpstreamAppKind::Dispatcharr => ResourceEffect::LiveTvGuideWrite,
        _ => ResourceEffect::CatalogWrite,
    }
}

fn resolve_app_root(
    discovery: &DiscoveryReport,
    app: &DiscoveredApp,
    root: &Path,
    topology: &TopologyReport,
) -> PathBuf {
    let mounts: &[crate::types::MountMapping] = if !app.mounts.is_empty() {
        &app.mounts
    } else {
        &topology.merged_mounts
    };
    let translated = crate::topology::translate_container_path(
        root,
        mounts,
        &discovery.ecosystem.remote_path_mappings,
    );
    let keys = ownership_keys(&translated);
    keys.into_iter().last().unwrap_or(translated)
}

fn extract_external_schedulers(
    discovery: &DiscoveryReport,
    app: &DiscoveredApp,
    topology: &TopologyReport,
) -> Vec<ExternalSchedulerClaim> {
    let mut out = Vec::new();
    let default_cat = norm_category(None, app.kind.cutover_domain());
    let default_root = app
        .root_folders
        .first()
        .map(|p| normalize_canonical_root(&resolve_app_root(discovery, app, p, topology)))
        .unwrap_or_else(|| "<rpc>".to_string());

    if let Some(entries) = app
        .metadata
        .get("external_schedulers")
        .and_then(Value::as_array)
    {
        for (idx, item) in entries.iter().enumerate() {
            let id = item
                .get("id")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{}:sched-{}", app.id, idx));
            let active = item.get("active").and_then(Value::as_bool).unwrap_or(true);
            let root = item
                .get("root")
                .or_else(|| item.get("canonical_root"))
                .and_then(Value::as_str)
                .map(|s| normalize_canonical_root(Path::new(s)))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| default_root.clone());
            let category = item
                .get("category")
                .and_then(Value::as_str)
                .map(|s| norm_category(Some(s), app.kind.cutover_domain()))
                .unwrap_or_else(|| default_cat.clone());
            let schedule_spec = item
                .get("schedule")
                .or_else(|| item.get("interval"))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_else(|| "periodic".to_string());
            out.push(ExternalSchedulerClaim {
                scheduler_id: id,
                source_app_id: app.id.clone(),
                canonical_root: root,
                category,
                schedule_spec,
                active,
            });
        }
    }
    out
}

fn extract_external_hooks(
    discovery: &DiscoveryReport,
    app: &DiscoveredApp,
    topology: &TopologyReport,
) -> Vec<ExternalHookClaim> {
    let mut out = Vec::new();
    let default_cat = norm_category(None, app.kind.cutover_domain());
    let default_root = app
        .root_folders
        .first()
        .map(|p| normalize_canonical_root(&resolve_app_root(discovery, app, p, topology)))
        .unwrap_or_else(|| "<rpc>".to_string());

    if let Some(entries) = app.metadata.get("external_hooks").and_then(Value::as_array) {
        for (idx, item) in entries.iter().enumerate() {
            let imp = item
                .get("implementation")
                .or_else(|| item.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("Hook")
                .to_string();
            let hook_id = item
                .get("name")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{}:hook-{}", app.id, idx));
            let target_ref = item
                .get("target")
                .or_else(|| item.get("path"))
                .or_else(|| item.get("url"))
                .and_then(Value::as_str)
                .map(crate::harvesters::scrub_url_secrets)
                .unwrap_or_else(|| "external".to_string());
            let root = item
                .get("root")
                .and_then(Value::as_str)
                .map(|s| normalize_canonical_root(Path::new(s)))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| default_root.clone());
            let category = item
                .get("category")
                .and_then(Value::as_str)
                .map(|s| norm_category(Some(s), app.kind.cutover_domain()))
                .unwrap_or_else(|| default_cat.clone());
            let triggers: Vec<String> = item
                .get("triggers")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let enabled = item.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let mutating = item
                .get("mutating")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    let low = imp.to_ascii_lowercase();
                    low.contains("script") || low.contains("webhook") || low.contains("autorun")
                });
            out.push(ExternalHookClaim {
                hook_id,
                source_app_id: app.id.clone(),
                implementation: imp,
                target_ref,
                canonical_root: root,
                category,
                triggers,
                mutating,
                enabled,
            });
        }
    }

    for notif in &discovery.ecosystem.notifications {
        if notif.source_app_id != app.id || !notif.enabled {
            continue;
        }
        let low = notif.implementation.to_ascii_lowercase();
        let is_mutating_hook =
            low.contains("customscript") || low.contains("script") || low.contains("autorun");
        if is_mutating_hook
            && !out
                .iter()
                .any(|h| h.source_app_id == app.id && h.hook_id == notif.name)
        {
            out.push(ExternalHookClaim {
                hook_id: notif.name.clone(),
                source_app_id: app.id.clone(),
                implementation: notif.implementation.clone(),
                target_ref: notif.implementation.clone(),
                canonical_root: default_root.clone(),
                category: default_cat.clone(),
                triggers: vec!["external_notification_script".into()],
                mutating: true,
                enabled: true,
            });
        }
    }
    out
}

/// Build canonical protected-resource claims `(instance, canonical_root, category, effect)`
/// and detect overlapping paths, active external schedulers, mutating hooks, and clients.
pub fn collect_protected_resources(
    discovery: &DiscoveryReport,
    topology: &TopologyReport,
) -> ProtectedResourceGraph {
    let mut graph = ProtectedResourceGraph::default();
    let mut seen_claims = BTreeSet::new();
    let mut push_claim = |claim: ProtectedResourceClaim| {
        if seen_claims.insert((
            claim.resource.clone(),
            claim.app_id.clone(),
            claim.source_kind,
        )) {
            graph.claims.push(claim);
        }
    };

    for app in &discovery.apps {
        let domain = app.kind.cutover_domain();
        let instance = norm_id(&app.id);
        let default_category = norm_category(None, domain);
        let primary_effect = primary_effect_for_kind(app.kind);
        let writer_ref = app
            .url
            .as_deref()
            .map(crate::harvesters::scrub_url_secrets)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| app.id.clone());

        if app.root_folders.is_empty() {
            push_claim(ProtectedResourceClaim {
                resource: ProtectedResourceId {
                    instance: instance.clone(),
                    canonical_root: "<rpc>".to_string(),
                    category: default_category.clone(),
                    effect: primary_effect,
                },
                app_id: app.id.clone(),
                source_kind: ResourceSourceKind::PrimaryApp,
                domain,
                writer_ref: writer_ref.clone(),
                raw_root: None,
                exclusive_required: app.kind.disposition() == "candidate",
                notes: vec![],
            });
        }

        for rf in &app.root_folders {
            let resolved = resolve_app_root(discovery, app, rf, topology);
            let canon = normalize_canonical_root(&resolved);
            if canon.is_empty() {
                continue;
            }
            push_claim(ProtectedResourceClaim {
                resource: ProtectedResourceId {
                    instance: instance.clone(),
                    canonical_root: canon.clone(),
                    category: default_category.clone(),
                    effect: primary_effect,
                },
                app_id: app.id.clone(),
                source_kind: ResourceSourceKind::RootFolder,
                domain,
                writer_ref: writer_ref.clone(),
                raw_root: Some(rf.to_string_lossy().to_string()),
                exclusive_required: app.kind.disposition() == "candidate",
                notes: vec![],
            });
            if matches!(app.kind, UpstreamAppKind::Sonarr | UpstreamAppKind::Radarr) {
                push_claim(ProtectedResourceClaim {
                    resource: ProtectedResourceId {
                        instance: instance.clone(),
                        canonical_root: canon,
                        category: default_category.clone(),
                        effect: ResourceEffect::CatalogWrite,
                    },
                    app_id: app.id.clone(),
                    source_kind: ResourceSourceKind::PrimaryApp,
                    domain,
                    writer_ref: writer_ref.clone(),
                    raw_root: Some(rf.to_string_lossy().to_string()),
                    exclusive_required: true,
                    notes: vec![],
                });
            }
        }

        // CrossSeed explicitly separates linkDirs (writes/hardlinks) from outputDir.
        if app.kind == UpstreamAppKind::CrossSeed {
            for key in ["link_dirs", "output_dir"] {
                if let Some(vals) = app.metadata.get(key) {
                    let paths: Vec<&str> = match vals {
                        Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
                        Value::String(s) => vec![s.as_str()],
                        _ => vec![],
                    };
                    for p in paths {
                        let resolved = resolve_app_root(discovery, app, Path::new(p), topology);
                        let canon = normalize_canonical_root(&resolved);
                        if !canon.is_empty() {
                            push_claim(ProtectedResourceClaim {
                                resource: ProtectedResourceId {
                                    instance: instance.clone(),
                                    canonical_root: canon,
                                    category: "cross-seed".into(),
                                    effect: if key == "output_dir" {
                                        ResourceEffect::TorrentDispatch
                                    } else {
                                        ResourceEffect::MediaImport
                                    },
                                },
                                app_id: app.id.clone(),
                                source_kind: ResourceSourceKind::RootFolder,
                                domain,
                                writer_ref: writer_ref.clone(),
                                raw_root: Some(p.to_string()),
                                exclusive_required: true,
                                notes: vec![],
                            });
                        }
                    }
                }
            }
        }

        // Download dirs on torrent/usenet clients themselves claim TorrentDispatch / UsenetDispatch.
        if matches!(
            app.kind,
            UpstreamAppKind::Qbittorrent
                | UpstreamAppKind::Transmission
                | UpstreamAppKind::Sabnzbd
                | UpstreamAppKind::Nzbget
        ) {
            for dd in &app.download_dirs {
                let resolved = resolve_app_root(discovery, app, dd, topology);
                let canon = normalize_canonical_root(&resolved);
                if !canon.is_empty() {
                    push_claim(ProtectedResourceClaim {
                        resource: ProtectedResourceId {
                            instance: instance.clone(),
                            canonical_root: canon,
                            category: norm_category(None, domain),
                            effect: primary_effect,
                        },
                        app_id: app.id.clone(),
                        source_kind: ResourceSourceKind::DownloadClient,
                        domain,
                        writer_ref: writer_ref.clone(),
                        raw_root: Some(dd.to_string_lossy().to_string()),
                        exclusive_required: false,
                        notes: vec![],
                    });
                }
            }
        }

        for sched in extract_external_schedulers(discovery, app, topology) {
            if sched.active {
                let res = ProtectedResourceId {
                    instance: norm_id(&sched.scheduler_id),
                    canonical_root: sched.canonical_root.clone(),
                    category: sched.category.clone(),
                    effect: ResourceEffect::SchedulerTick,
                };
                push_claim(ProtectedResourceClaim {
                    resource: res.clone(),
                    app_id: app.id.clone(),
                    source_kind: ResourceSourceKind::ExternalScheduler,
                    domain,
                    writer_ref: sched.schedule_spec.clone(),
                    raw_root: None,
                    exclusive_required: true,
                    notes: vec![format!("active external scheduler {}", sched.scheduler_id)],
                });
                graph.conflicts.push(ResourceConflict {
                    kind: ResourceConflictKind::ActiveExternalScheduler,
                    app_id: app.id.clone(),
                    domain,
                    resource: res,
                    conflicting_resource: None,
                    reason: format!(
                        "active external scheduler '{}' ({}) targets protected resource",
                        sched.scheduler_id, sched.schedule_spec
                    ),
                });
            }
            graph.external_schedulers.push(sched);
        }

        for hook in extract_external_hooks(discovery, app, topology) {
            if hook.enabled && hook.mutating {
                let res = ProtectedResourceId {
                    instance: norm_id(&hook.hook_id),
                    canonical_root: hook.canonical_root.clone(),
                    category: hook.category.clone(),
                    effect: ResourceEffect::HookTrigger,
                };
                push_claim(ProtectedResourceClaim {
                    resource: res.clone(),
                    app_id: app.id.clone(),
                    source_kind: ResourceSourceKind::Hook,
                    domain,
                    writer_ref: hook.target_ref.clone(),
                    raw_root: None,
                    exclusive_required: true,
                    notes: hook.triggers.clone(),
                });
                graph.conflicts.push(ResourceConflict {
                    kind: ResourceConflictKind::UnresolvedHook,
                    app_id: app.id.clone(),
                    domain,
                    resource: res,
                    conflicting_resource: None,
                    reason: format!(
                        "active external hook '{}' ({}) can still trigger external writes",
                        hook.hook_id, hook.implementation
                    ),
                });
            }
            graph.external_hooks.push(hook);
        }
    }

    // Download clients referenced by Servarr/apps.
    for dc in &discovery.ecosystem.download_clients {
        let app = discovery.apps.iter().find(|a| a.id == dc.source_app_id);
        let domain = app.and_then(|a| a.kind.cutover_domain());
        let effect = if matches!(dc.kind, UpstreamAppKind::Sabnzbd | UpstreamAppKind::Nzbget) {
            ResourceEffect::UsenetDispatch
        } else {
            ResourceEffect::TorrentDispatch
        };
        let root = app
            .and_then(|a| {
                a.root_folders
                    .first()
                    .map(|p| normalize_canonical_root(&resolve_app_root(discovery, a, p, topology)))
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| crate::harvesters::scrub_url_secrets(&dc.url));
        push_claim(ProtectedResourceClaim {
            resource: ProtectedResourceId {
                instance: format!("{}->{}", norm_id(&dc.source_app_id), norm_id(&dc.name)),
                canonical_root: root,
                category: norm_category(dc.category.as_deref(), domain),
                effect,
            },
            app_id: dc.source_app_id.clone(),
            source_kind: ResourceSourceKind::DownloadClient,
            domain,
            writer_ref: crate::harvesters::scrub_url_secrets(&dc.url),
            raw_root: None,
            exclusive_required: false,
            notes: vec![],
        });
    }

    // Preserved unsupported/historical download clients cannot be safely auto-fenced.
    for app in &discovery.apps {
        let domain = app.kind.cutover_domain();
        for p in &discovery.ecosystem.preserved_download_clients {
            if !p.unresolved_for(app) {
                continue;
            }
            let engine_label = format!("{:?}", p.engine).to_ascii_lowercase();
            let res = ProtectedResourceId {
                instance: format!("preserved:{}:{}", engine_label, norm_id(&p.source_ref)),
                canonical_root: app
                    .root_folders
                    .first()
                    .map(|rf| {
                        normalize_canonical_root(&resolve_app_root(discovery, app, rf, topology))
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "<client>".to_string()),
                category: norm_category(None, domain),
                effect: ResourceEffect::TorrentDispatch,
            };
            push_claim(ProtectedResourceClaim {
                resource: res.clone(),
                app_id: app.id.clone(),
                source_kind: ResourceSourceKind::DownloadClient,
                domain,
                writer_ref: p.source_ref.clone(),
                raw_root: None,
                exclusive_required: true,
                notes: vec!["preserved unsupported download client".into()],
            });
            graph.conflicts.push(ResourceConflict {
                kind: ResourceConflictKind::RetainedExternalClient,
                app_id: app.id.clone(),
                domain,
                resource: res,
                conflicting_resource: None,
                reason: format!(
                    "unsupported download client ({}) retains authority for {}",
                    engine_label, app.id
                ),
            });
        }
    }

    // Detect overlapping write paths across distinct app_ids on write/import/delete/hook effects.
    let write_claims: Vec<usize> = graph
        .claims
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            c.exclusive_required
                && c.source_kind != ResourceSourceKind::ExternalScheduler
                && c.source_kind != ResourceSourceKind::Hook
                && !c.resource.canonical_root.is_empty()
                && !c.resource.canonical_root.starts_with('<')
                && c.resource.effect.is_mutating_library_or_queue()
        })
        .map(|(idx, _)| idx)
        .collect();

    for (pos, &i) in write_claims.iter().enumerate() {
        for &j in &write_claims[pos + 1..] {
            let a = &graph.claims[i];
            let b = &graph.claims[j];
            if a.app_id == b.app_id {
                continue;
            }
            let same_effect_or_incompatible = a.resource.effect == b.resource.effect
                || matches!(
                    (a.resource.effect, b.resource.effect),
                    (ResourceEffect::RetentionDelete, ResourceEffect::MediaImport)
                        | (ResourceEffect::MediaImport, ResourceEffect::RetentionDelete)
                        | (ResourceEffect::CatalogWrite, ResourceEffect::MediaImport)
                        | (ResourceEffect::MediaImport, ResourceEffect::CatalogWrite)
                )
                || discovery.apps.iter().any(|app| {
                    (app.id == a.app_id || app.id == b.app_id)
                        && app.kind == UpstreamAppKind::Whisparr
                });
            if !same_effect_or_incompatible {
                continue;
            }
            let pa = Path::new(&a.resource.canonical_root);
            let pb = Path::new(&b.resource.canonical_root);
            if canonical_paths_overlap(pa, pb) {
                let reason = format!(
                    "overlapping protected root '{}' ({:?}) collides with '{}' on {}",
                    a.resource.canonical_root,
                    a.resource.effect,
                    b.app_id,
                    b.resource.canonical_root
                );
                graph.conflicts.push(ResourceConflict {
                    kind: ResourceConflictKind::OverlappingWritePath,
                    app_id: a.app_id.clone(),
                    domain: a.domain,
                    resource: a.resource.clone(),
                    conflicting_resource: Some(b.resource.clone()),
                    reason: reason.clone(),
                });
                graph.conflicts.push(ResourceConflict {
                    kind: ResourceConflictKind::OverlappingWritePath,
                    app_id: b.app_id.clone(),
                    domain: b.domain,
                    resource: b.resource.clone(),
                    conflicting_resource: Some(a.resource.clone()),
                    reason: format!(
                        "overlapping protected root '{}' ({:?}) collides with '{}' on {}",
                        b.resource.canonical_root,
                        b.resource.effect,
                        a.app_id,
                        a.resource.canonical_root
                    ),
                });
            }
        }
    }

    // Detect shared download client category collisions across candidate instances with same client endpoint.
    let dc_claims: Vec<usize> = graph
        .claims
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            c.source_kind == ResourceSourceKind::DownloadClient
                && !c.writer_ref.is_empty()
                && !c.resource.category.is_empty()
                && c.resource.category != "*"
                && c.resource.category != "transfers"
        })
        .map(|(idx, _)| idx)
        .collect();
    for (pos, &i) in dc_claims.iter().enumerate() {
        for &j in &dc_claims[pos + 1..] {
            let a = &graph.claims[i];
            let b = &graph.claims[j];
            if a.app_id == b.app_id {
                continue;
            }
            if a.writer_ref == b.writer_ref
                && a.resource.category == b.resource.category
                && a.resource.effect == b.resource.effect
            {
                let reason = format!(
                    "shared download client '{}' category '{}' collides between '{}' and '{}'",
                    a.writer_ref, a.resource.category, a.app_id, b.app_id
                );
                graph.conflicts.push(ResourceConflict {
                    kind: ResourceConflictKind::SharedCategoryCollision,
                    app_id: a.app_id.clone(),
                    domain: a.domain,
                    resource: a.resource.clone(),
                    conflicting_resource: Some(b.resource.clone()),
                    reason: reason.clone(),
                });
                graph.conflicts.push(ResourceConflict {
                    kind: ResourceConflictKind::SharedCategoryCollision,
                    app_id: b.app_id.clone(),
                    domain: b.domain,
                    resource: b.resource.clone(),
                    conflicting_resource: Some(a.resource.clone()),
                    reason,
                });
            }
        }
    }

    graph
}

/// Deterministic SHA-256 digest of a cutover plan and its protected resources.
pub fn compute_plan_digest(
    cut_plan: &CutoverPatchPlan,
    transition_plan: Option<&TransitionPlan>,
    graph: &ProtectedResourceGraph,
) -> String {
    let payload = json!({
        "domains": &cut_plan.domains,
        "config_patch": &cut_plan.config_patch,
        "enable_modules": &cut_plan.enable_modules,
        "default_backend": &cut_plan.default_backend,
        "protected_resources": &graph.claims,
        "transition_plan_modules": transition_plan.map(|p| &p.recommended_modules),
        "transition_shadow_patch": transition_plan.map(|p| &p.shadow_config_patch),
    });
    sha256_hex(payload.to_string().as_bytes())
}

/// Compute fingerprints over config, canonical mounts/roots, owner mapping, schedules/hooks, and plan.
#[allow(clippy::too_many_arguments)]
pub fn compute_fence_fingerprints(
    authority_config_json: &Value,
    discovery: &DiscoveryReport,
    topology: &TopologyReport,
    target_roots: &[(String, &Path)],
    intended_owner: &str,
    generation: u64,
    graph: &ProtectedResourceGraph,
    plan_digest: &str,
) -> FenceFingerprints {
    let mut mounts: Vec<(String, String, bool)> = Vec::new();
    for (label, path) in target_roots {
        let canon = normalize_canonical_root(path);
        mounts.push((format!("target:{label}"), canon, path.is_dir()));
    }
    for app in &discovery.apps {
        for rf in &app.root_folders {
            let resolved = resolve_app_root(discovery, app, rf, topology);
            mounts.push((
                format!("app:{}:root", app.id),
                normalize_canonical_root(&resolved),
                resolved.exists(),
            ));
        }
        for m in &app.mounts {
            mounts.push((
                format!("app:{}:mount:{}", app.id, m.container_path.display()),
                normalize_canonical_root(&m.host_path),
                m.read_only,
            ));
        }
    }
    mounts.sort();

    let mut owner_claims: Vec<&ProtectedResourceClaim> = graph.claims.iter().collect();
    owner_claims.sort_by(|a, b| a.resource.cmp(&b.resource).then(a.app_id.cmp(&b.app_id)));

    let mut sched_entries: Vec<Value> = Vec::new();
    for s in &graph.external_schedulers {
        sched_entries.push(json!({
            "kind": "scheduler",
            "id": &s.scheduler_id,
            "app_id": &s.source_app_id,
            "root": &s.canonical_root,
            "category": &s.category,
            "spec": &s.schedule_spec,
            "active": s.active,
        }));
    }
    for h in &graph.external_hooks {
        sched_entries.push(json!({
            "kind": "hook",
            "id": &h.hook_id,
            "app_id": &h.source_app_id,
            "root": &h.canonical_root,
            "category": &h.category,
            "enabled": h.enabled,
            "mutating": h.mutating,
            "triggers": &h.triggers,
        }));
    }
    for app in &discovery.apps {
        if let Some(tasks) = app.metadata.get("scheduled_tasks") {
            sched_entries.push(json!({
                "kind": "app_tasks",
                "app_id": &app.id,
                "tasks": tasks,
            }));
        }
    }
    sched_entries.sort_by_key(|v| {
        (
            v.get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            v.get("app_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            v.get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        )
    });

    let owner_payload = json!({
        "intended_owner": intended_owner,
        "generation": generation,
        "claims": owner_claims,
    });
    let sched_payload = json!({
        "entries": sched_entries,
        "media_automation": authority_config_json.get("media"),
        "racer": authority_config_json.get("racer"),
        "crossseed": authority_config_json.get("crossseed"),
        "guardian": authority_config_json.get("guardian"),
        "subtitles": authority_config_json.get("subtitles"),
    });

    FenceFingerprints {
        config_digest: sha256_hex(authority_config_json.to_string().as_bytes()),
        mount_digest: sha256_hex(json!(mounts).to_string().as_bytes()),
        owner_digest: sha256_hex(owner_payload.to_string().as_bytes()),
        schedule_digest: sha256_hex(sched_payload.to_string().as_bytes()),
        plan_digest: plan_digest.to_string(),
    }
}

#[derive(Debug, Clone)]
pub struct FenceValidationContext<'a> {
    pub expected_plan_digest: &'a str,
    pub expected_generation: u64,
    pub required_writer_ids: &'a BTreeSet<String>,
    pub committed_fence: Option<&'a ObservedFenceRecord>,
    pub committed_high_water_mark: Option<&'a ExternalHighWaterMark>,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct FenceEvidenceValidation {
    pub valid: bool,
    pub all_former_writers_stopped: bool,
    pub active_or_restarting_former: bool,
    pub unverifiable_former: bool,
    pub must_hold_both_stopped: bool,
    pub blockers: Vec<String>,
    pub observed_fence: ObservedFenceRecord,
    pub normalized_high_water_mark: ExternalHighWaterMark,
}

impl FenceEvidenceValidation {
    pub fn into_result(
        self,
    ) -> std::result::Result<(ObservedFenceRecord, ExternalHighWaterMark), String> {
        if self.valid && self.blockers.is_empty() {
            Ok((self.observed_fence, self.normalized_high_water_mark))
        } else {
            Err(self.blockers.join("; "))
        }
    }
}

fn is_non_independent_observer_label(label: &str) -> bool {
    matches!(
        label.trim().to_ascii_lowercase().as_str(),
        "monarr" | "self" | "successor" | "scorecard" | "module_toggle"
    )
}

fn check_timestamp_window(
    label: &str,
    ts: DateTime<Utc>,
    now: DateTime<Utc>,
    max_age: i64,
    blockers: &mut Vec<String>,
) -> bool {
    let age_secs = (now - ts).num_seconds();
    if age_secs > max_age {
        blockers.push(format!("{label} is stale ({age_secs}s > {max_age}s)"));
        return false;
    }
    if ts - now > Duration::seconds(60) {
        blockers.push(format!("{label} timestamp is too far in the future"));
        return false;
    }
    true
}

/// Resolve all protected writer IDs in scope for a requested cutover domain slice.
pub fn required_writer_ids_for_cutover(
    discovery: &DiscoveryReport,
    graph: &ProtectedResourceGraph,
    domains: &[CutoverDomain],
) -> BTreeSet<String> {
    let requested_domains: BTreeSet<CutoverDomain> = domains.iter().copied().collect();
    let mut ids = BTreeSet::new();
    let mut scoped_app_ids = BTreeSet::new();
    for app in &discovery.apps {
        if app
            .kind
            .cutover_domain()
            .is_some_and(|d| requested_domains.contains(&d))
        {
            let trimmed = app.id.trim();
            if !trimmed.is_empty() {
                scoped_app_ids.insert(trimmed.to_string());
                ids.insert(trimmed.to_string());
            }
        }
    }
    for claim in &graph.claims {
        if claim.domain.is_some_and(|d| requested_domains.contains(&d))
            || scoped_app_ids.contains(claim.app_id.trim())
        {
            let trimmed = claim.app_id.trim();
            if !trimmed.is_empty() {
                ids.insert(trimmed.to_string());
            }
        }
    }
    ids
}

/// Resolve the full former-writer ID set required for revalidation from persisted claims & fence statuses.
pub fn required_writer_ids_for_journal(journal: &WriterFenceJournal) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for claim in &journal.protected_resources {
        let trimmed = claim.app_id.trim();
        if !trimmed.is_empty() {
            ids.insert(trimmed.to_string());
        }
    }
    if let Some(recorded) = journal.observed_fence.as_ref() {
        for st in &recorded.writer_statuses {
            if !st.writer_id.trim().is_empty() {
                ids.insert(st.writer_id.trim().to_string());
            }
            if !st.app_id.trim().is_empty() {
                ids.insert(st.app_id.trim().to_string());
            }
        }
    }
    ids
}

fn push_unverifiable(
    unverifiable_former: &mut bool,
    must_hold_both_stopped: &mut bool,
    blockers: &mut Vec<String>,
    msg: impl Into<String>,
) {
    *unverifiable_former = true;
    *must_hold_both_stopped = true;
    blockers.push(msg.into());
}

/// Shared fail-closed validator used identically at initial cutover, HTTP/hook observer
/// acquisition, startup revalidation, status checks, and pre-write authority gates.
pub fn validate_fence_observer_evidence(
    ev: &FenceEvidenceInput,
    ctx: &FenceValidationContext<'_>,
) -> FenceEvidenceValidation {
    let mut blockers = Vec::new();
    let mut active_or_restarting_former = false;
    let mut unverifiable_former = false;
    let mut must_hold_both_stopped = false;

    let obs_id = ev.observer_id.trim();
    let obs_kind = ev.observer_kind.trim();
    let is_local_quiescence = is_local_quiescence_observer(obs_id, obs_kind);
    let partial_local_quiescence = !is_local_quiescence
        && (obs_id == LOCAL_QUIESCENCE_OBSERVER_ID || obs_kind == LOCAL_QUIESCENCE_OBSERVER_KIND);
    if obs_id.is_empty()
        || obs_kind.is_empty()
        || partial_local_quiescence
        || is_non_independent_observer_label(obs_id)
        || is_non_independent_observer_label(obs_kind)
    {
        push_unverifiable(
            &mut unverifiable_former,
            &mut must_hold_both_stopped,
            &mut blockers,
            "fence observer identity and kind must be non-empty and independent from successor scheduler state",
        );
    }

    if let Some(committed) = ctx.committed_fence {
        if obs_id != committed.observer_id.trim() || obs_kind != committed.observer_kind.trim() {
            push_unverifiable(
                &mut unverifiable_former,
                &mut must_hold_both_stopped,
                &mut blockers,
                format!(
                    "observer identity changed (expected '{}:{}', got '{}:{}')",
                    committed.observer_id.trim(),
                    committed.observer_kind.trim(),
                    obs_id,
                    obs_kind
                ),
            );
        }
        if !committed.all_former_writers_stopped {
            push_unverifiable(
                &mut unverifiable_former,
                &mut must_hold_both_stopped,
                &mut blockers,
                "persisted fence record did not prove all former writers stopped",
            );
        }
    }

    let expected_plan = ctx.expected_plan_digest.trim();
    if expected_plan.is_empty() {
        push_unverifiable(
            &mut unverifiable_former,
            &mut must_hold_both_stopped,
            &mut blockers,
            "expected plan digest is missing for fence verification",
        );
    } else {
        match ev.expected_plan_digest.as_deref().map(str::trim) {
            None => push_unverifiable(
                &mut unverifiable_former,
                &mut must_hold_both_stopped,
                &mut blockers,
                "observer fence evidence is missing expected_plan_digest",
            ),
            Some(actual) if actual != expected_plan => push_unverifiable(
                &mut unverifiable_former,
                &mut must_hold_both_stopped,
                &mut blockers,
                "observer fence evidence was issued for a different plan digest",
            ),
            Some(_) => {}
        }
    }

    if ctx.expected_generation == 0 {
        push_unverifiable(
            &mut unverifiable_former,
            &mut must_hold_both_stopped,
            &mut blockers,
            "expected cutover generation must be at least 1",
        );
    } else {
        match ev.expected_generation {
            None => push_unverifiable(
                &mut unverifiable_former,
                &mut must_hold_both_stopped,
                &mut blockers,
                "observer fence evidence is missing expected_generation",
            ),
            Some(actual) if actual != ctx.expected_generation => push_unverifiable(
                &mut unverifiable_former,
                &mut must_hold_both_stopped,
                &mut blockers,
                format!(
                    "observer fence generation {actual} does not match expected generation {}",
                    ctx.expected_generation
                ),
            ),
            Some(_) => {}
        }
    }

    let ev_digest = ev.evidence_digest.trim();
    if ev_digest.is_empty() {
        push_unverifiable(
            &mut unverifiable_former,
            &mut must_hold_both_stopped,
            &mut blockers,
            "observer evidence digest is missing",
        );
    } else if ev_digest != ev.compute_canonical_digest() {
        push_unverifiable(
            &mut unverifiable_former,
            &mut must_hold_both_stopped,
            &mut blockers,
            "observer evidence digest verification failed",
        );
    }

    if ev.max_age_seconds.is_some_and(|m| m <= 0) {
        push_unverifiable(
            &mut unverifiable_former,
            &mut must_hold_both_stopped,
            &mut blockers,
            "observer fence max_age_seconds must be positive",
        );
    }
    // Untrusted evidence must never widen the verifier-owned freshness SLA beyond DEFAULT_MAX_FENCE_AGE_SECONDS.
    let max_age = ev
        .max_age_seconds
        .unwrap_or(DEFAULT_MAX_FENCE_AGE_SECONDS)
        .clamp(1, DEFAULT_MAX_FENCE_AGE_SECONDS);
    if !check_timestamp_window(
        "observer fence evidence",
        ev.observed_at,
        ctx.now,
        max_age,
        &mut blockers,
    ) {
        unverifiable_former = true;
        must_hold_both_stopped = true;
    }

    let mut all_stopped = true;
    if ctx.required_writer_ids.is_empty() {
        all_stopped = false;
        push_unverifiable(
            &mut unverifiable_former,
            &mut must_hold_both_stopped,
            &mut blockers,
            "required protected former-writer set is empty",
        );
    }
    if ev.writer_statuses.is_empty() {
        all_stopped = false;
        push_unverifiable(
            &mut unverifiable_former,
            &mut must_hold_both_stopped,
            &mut blockers,
            "observer fence evidence reported empty writer_statuses",
        );
    }

    let mut seen_writer_hwm: BTreeMap<&str, Value> = BTreeMap::new();
    for st in &ev.writer_statuses {
        let label = if st.writer_id.trim().is_empty() {
            &st.app_id
        } else {
            &st.writer_id
        };
        if !check_timestamp_window(
            &format!("writer '{label}' status"),
            st.observed_at,
            ctx.now,
            max_age,
            &mut blockers,
        ) {
            all_stopped = false;
            unverifiable_former = true;
            must_hold_both_stopped = true;
        }
        match st.state {
            WriterRuntimeState::Stopped => {
                if !st.cannot_write
                    || !st.process_stopped
                    || !st.schedule_disabled
                    || !st.queue_quiesced
                {
                    all_stopped = false;
                    active_or_restarting_former = true;
                    must_hold_both_stopped = true;
                    blockers.push(format!(
                        "former writer '{}' reported stopped but has not proven cannot_write + process_stopped + schedule_disabled + queue_quiesced",
                        st.writer_id
                    ));
                }
            }
            WriterRuntimeState::Quiesced => {
                if !st.cannot_write || !st.schedule_disabled || !st.queue_quiesced {
                    all_stopped = false;
                    active_or_restarting_former = true;
                    must_hold_both_stopped = true;
                    blockers.push(format!(
                        "former writer '{}' reported quiesced but has not proven cannot_write + schedule_disabled + queue_quiesced",
                        st.writer_id
                    ));
                }
            }
            WriterRuntimeState::Active => {
                all_stopped = false;
                active_or_restarting_former = true;
                blockers.push(format!(
                    "former writer '{}' is still active and can write",
                    st.writer_id
                ));
            }
            WriterRuntimeState::Restarting => {
                all_stopped = false;
                active_or_restarting_former = true;
                must_hold_both_stopped = true;
                blockers.push(format!(
                    "former writer '{}' is restarting; cutover blocked until stopped and quiesced",
                    st.writer_id
                ));
            }
            WriterRuntimeState::Unverifiable | WriterRuntimeState::Unknown => {
                all_stopped = false;
                push_unverifiable(
                    &mut unverifiable_former,
                    &mut must_hold_both_stopped,
                    &mut blockers,
                    format!(
                        "former writer '{}' state is {:?}; holding both writers stopped",
                        st.writer_id, st.state
                    ),
                );
            }
        }
        if !st.writer_id.trim().is_empty() {
            let st_val = json!(&st.high_water_mark);
            if let Some(prev) = seen_writer_hwm.insert(st.writer_id.trim(), st_val.clone()) {
                if prev != st_val {
                    all_stopped = false;
                    push_unverifiable(
                        &mut unverifiable_former,
                        &mut must_hold_both_stopped,
                        &mut blockers,
                        format!(
                            "contradictory writer high-water marks reported for '{}'",
                            st.writer_id
                        ),
                    );
                }
            }
        }
    }

    for req_id in ctx.required_writer_ids {
        let covered = ev
            .writer_statuses
            .iter()
            .any(|w| w.app_id.trim() == req_id || w.writer_id.trim() == req_id);
        if !covered {
            all_stopped = false;
            push_unverifiable(
                &mut unverifiable_former,
                &mut must_hold_both_stopped,
                &mut blockers,
                format!("no independent fence observation for former writer '{req_id}'"),
            );
        }
    }

    if !ev.external_high_water_mark.mark_digest.trim().is_empty() {
        let canonical = json!({ "writer_marks": &ev.external_high_water_mark.writer_marks });
        let expected_mark_digest = sha256_hex(canonical.to_string().as_bytes());
        if ev.external_high_water_mark.mark_digest.trim() != expected_mark_digest {
            push_unverifiable(
                &mut unverifiable_former,
                &mut must_hold_both_stopped,
                &mut blockers,
                "external high-water mark digest verification failed",
            );
        }
    }
    if (!ev.external_high_water_mark.mark_digest.trim().is_empty()
        || !ev.external_high_water_mark.writer_marks.is_empty())
        && !check_timestamp_window(
            "external high-water mark",
            ev.external_high_water_mark.observed_at,
            ctx.now,
            max_age,
            &mut blockers,
        )
    {
        unverifiable_former = true;
        must_hold_both_stopped = true;
    }

    for st in &ev.writer_statuses {
        if st.high_water_mark.is_empty() {
            continue;
        }
        let st_hwm_val = json!(&st.high_water_mark);
        if let Some(mark) = ev.external_high_water_mark.writer_marks.get(&st.writer_id) {
            if mark != &st_hwm_val {
                push_unverifiable(
                    &mut unverifiable_former,
                    &mut must_hold_both_stopped,
                    &mut blockers,
                    format!(
                        "contradictory external high-water mark for writer '{}'",
                        st.writer_id
                    ),
                );
            }
        }
        if st.app_id != st.writer_id {
            if let Some(mark) = ev.external_high_water_mark.writer_marks.get(&st.app_id) {
                if mark != &st_hwm_val {
                    push_unverifiable(
                        &mut unverifiable_former,
                        &mut must_hold_both_stopped,
                        &mut blockers,
                        format!(
                            "contradictory external high-water mark for app '{}'",
                            st.app_id
                        ),
                    );
                }
            }
        }
    }

    let mut normalized_hwm = ev.external_high_water_mark.clone();
    for st in &ev.writer_statuses {
        if !st.high_water_mark.is_empty()
            && !normalized_hwm.writer_marks.contains_key(&st.writer_id)
        {
            normalized_hwm
                .writer_marks
                .insert(st.writer_id.clone(), json!(st.high_water_mark));
        }
    }
    if normalized_hwm.observed_at.timestamp() == 0 && !normalized_hwm.writer_marks.is_empty() {
        normalized_hwm.observed_at = ev.observed_at;
    }
    normalized_hwm = normalized_hwm.with_digest();

    if let Some(committed) = ctx.committed_fence {
        for prev_st in &committed.writer_statuses {
            let matching = ev
                .writer_statuses
                .iter()
                .find(|w| w.writer_id.trim() == prev_st.writer_id.trim())
                .or_else(|| {
                    ev.writer_statuses
                        .iter()
                        .find(|w| w.app_id.trim() == prev_st.app_id.trim())
                });
            match matching {
                None => push_unverifiable(
                    &mut unverifiable_former,
                    &mut must_hold_both_stopped,
                    &mut blockers,
                    format!(
                        "committed former writer '{}' missing from live observer status",
                        prev_st.writer_id
                    ),
                ),
                Some(live_st) if live_st.high_water_mark != prev_st.high_water_mark => {
                    push_unverifiable(
                        &mut unverifiable_former,
                        &mut must_hold_both_stopped,
                        &mut blockers,
                        format!(
                            "external writer activity changed high-water mark for '{}'",
                            prev_st.writer_id
                        ),
                    )
                }
                Some(_) => {}
            }
        }

        match ctx.committed_high_water_mark {
            None => push_unverifiable(
                &mut unverifiable_former,
                &mut must_hold_both_stopped,
                &mut blockers,
                "persisted external high-water mark is missing",
            ),
            Some(committed_hwm) => {
                for (key, committed_val) in &committed_hwm.writer_marks {
                    if key == "monarr_snapshot_at_cutover" {
                        continue;
                    }
                    match normalized_hwm.writer_marks.get(key) {
                        None => push_unverifiable(
                            &mut unverifiable_former,
                            &mut must_hold_both_stopped,
                            &mut blockers,
                            format!("committed external writer high-water mark '{key}' is missing"),
                        ),
                        Some(live_val) if live_val != committed_val => push_unverifiable(
                            &mut unverifiable_former,
                            &mut must_hold_both_stopped,
                            &mut blockers,
                            format!("external writer high-water mark changed for '{key}'"),
                        ),
                        Some(_) => {}
                    }
                }
                for key in normalized_hwm.writer_marks.keys() {
                    if key == "monarr_snapshot_at_cutover"
                        || !committed_hwm.writer_marks.contains_key(key)
                    {
                        push_unverifiable(
                            &mut unverifiable_former,
                            &mut must_hold_both_stopped,
                            &mut blockers,
                            format!("unexpected new external writer activity detected for '{key}'"),
                        );
                    }
                }
            }
        }
    }

    let valid = blockers.is_empty() && all_stopped;
    let verification_method = if is_local_quiescence {
        LOCAL_QUIESCENCE_VERIFICATION_METHOD.to_string()
    } else {
        "independent_observer_attestation".to_string()
    };
    let observed_fence = ObservedFenceRecord {
        observer_id: ev.observer_id.clone(),
        observer_kind: ev.observer_kind.clone(),
        observed_at: ev.observed_at,
        verified_at: ctx.now,
        verification_method,
        evidence_digest: ev.evidence_digest.clone(),
        all_former_writers_stopped: valid,
        writer_statuses: ev.writer_statuses.clone(),
    };

    FenceEvidenceValidation {
        valid,
        all_former_writers_stopped: all_stopped,
        active_or_restarting_former,
        unverifiable_former,
        must_hold_both_stopped,
        blockers,
        observed_fence,
        normalized_high_water_mark: normalized_hwm,
    }
}

/// Evaluate strict cutover exclusivity.
///
/// Even if `modules` shows every module enabled (`enabled == true`) and `scorecard`
/// reports 100 (`CutoverReadiness::Ready`), this function denies authority unless
/// protected resources are conflict-free AND independent observer evidence proves every
/// former writer in scope cannot write.
pub fn evaluate_cutover_exclusivity(input: &ExclusivityCheckInput<'_>) -> ExclusivityVerdict {
    let graph = collect_protected_resources(input.discovery, input.topology);
    let plan_digest = input.current_fingerprints.plan_digest.clone();
    let requested_domains: BTreeSet<CutoverDomain> =
        input.cut_plan.domains.iter().copied().collect();

    let compat_sonarr = requested_domains.contains(&CutoverDomain::CompatShims)
        && input
            .cut_plan
            .config_patch
            .pointer("/web/enable_sonarr_compat")
            .and_then(Value::as_bool)
            == Some(true);
    let compat_radarr = requested_domains.contains(&CutoverDomain::CompatShims)
        && input
            .cut_plan
            .config_patch
            .pointer("/web/enable_radarr_compat")
            .and_then(Value::as_bool)
            == Some(true);
    let scoped_apps: Vec<&DiscoveredApp> = input
        .discovery
        .apps
        .iter()
        .filter(|app| {
            app.kind
                .cutover_domain()
                .is_some_and(|d| requested_domains.contains(&d))
                || (compat_sonarr && app.kind == UpstreamAppKind::Sonarr)
                || (compat_radarr && app.kind == UpstreamAppKind::Radarr)
        })
        .collect();
    let scoped_app_ids: BTreeSet<&str> = scoped_apps.iter().map(|a| a.id.as_str()).collect();
    let scoped_resources: Vec<ProtectedResourceClaim> = graph
        .claims
        .iter()
        .filter(|c| {
            c.domain.is_some_and(|d| requested_domains.contains(&d))
                || scoped_app_ids.contains(c.app_id.as_str())
        })
        .cloned()
        .collect();
    let scoped_conflicts: Vec<ResourceConflict> = graph
        .conflicts
        .iter()
        .filter(|c| {
            c.domain.is_some_and(|d| requested_domains.contains(&d))
                || scoped_app_ids.contains(c.app_id.as_str())
        })
        .cloned()
        .collect();
    let required_writer_ids =
        required_writer_ids_for_cutover(input.discovery, &graph, &input.cut_plan.domains);

    let any_module_enabled = input.cut_plan.enable_modules.iter().any(|m| {
        input
            .modules
            .iter()
            .any(|desc| desc.id == *m && desc.enabled)
    });
    let high_score = input.scorecard.overall_score >= 90
        || matches!(
            input.scorecard.readiness,
            CutoverReadiness::Ready | CutoverReadiness::ReadyWithWarnings
        );
    let local_signals_insufficient = any_module_enabled || high_score;

    let mut blockers = Vec::new();
    let mut must_hold_both_stopped = false;

    if requested_domains.is_empty() || scoped_apps.is_empty() || scoped_resources.is_empty() {
        blockers
            .push("no protected resource scope resolved for requested cutover domains".to_string());
    }

    for conflict in &scoped_conflicts {
        blockers.push(conflict.reason.clone());
    }

    let mut observed_fence: Option<ObservedFenceRecord> = None;
    let mut external_hwm: Option<ExternalHighWaterMark> = None;
    let mut active_or_restarting_former = false;
    let mut unverifiable_former = false;

    if let Some(prev_fp) = input.previous_fingerprints {
        let mut stale_reasons = Vec::new();
        if prev_fp.config_digest != input.current_fingerprints.config_digest {
            stale_reasons.push("config changed");
        }
        if prev_fp.mount_digest != input.current_fingerprints.mount_digest {
            stale_reasons.push("mounts or canonical roots changed");
        }
        if prev_fp.owner_digest != input.current_fingerprints.owner_digest {
            stale_reasons.push("intended owner or resource claims changed");
        }
        if prev_fp.schedule_digest != input.current_fingerprints.schedule_digest {
            stale_reasons.push("schedule, hooks, or automation cadence changed");
        }
        if prev_fp.plan_digest != input.current_fingerprints.plan_digest {
            stale_reasons.push("plan digest changed");
        }
        if !stale_reasons.is_empty() {
            unverifiable_former = true;
            must_hold_both_stopped = true;
            blockers.push(format!(
                "stale writer fence evidence invalidated ({}); re-verify independent fence with both writers stopped",
                stale_reasons.join(", ")
            ));
        }
    }

    let expected_generation = input.expected_generation.unwrap_or(0);
    if expected_generation == 0 {
        unverifiable_former = true;
        must_hold_both_stopped = true;
        blockers.push("expected cutover generation is missing for fence verification".to_string());
    }

    match input.fence_evidence {
        None => {
            unverifiable_former = true;
            must_hold_both_stopped = true;
            blockers.push(
                "independent observer evidence that former writer cannot write is missing; module toggle or readiness score alone cannot prove exclusivity".to_string(),
            );
        }
        Some(ev) => {
            let validation = validate_fence_observer_evidence(
                ev,
                &FenceValidationContext {
                    expected_plan_digest: &plan_digest,
                    expected_generation,
                    required_writer_ids: &required_writer_ids,
                    committed_fence: None,
                    committed_high_water_mark: None,
                    now: input.now,
                },
            );
            active_or_restarting_former |= validation.active_or_restarting_former;
            unverifiable_former |= validation.unverifiable_former;
            must_hold_both_stopped |= validation.must_hold_both_stopped;
            blockers.extend(validation.blockers);
            external_hwm = Some(validation.normalized_high_water_mark);
            observed_fence = Some(validation.observed_fence);
        }
    }

    // Also include live snapshot watermark floor if non-zero (never used to bypass fence).
    if let Some(hwm) = external_hwm.as_mut() {
        hwm.writer_marks
            .entry("monarr_snapshot_at_cutover".into())
            .or_insert_with(|| {
                json!({
                    "catalog_items": input.live_snapshot.catalog_items,
                    "tv_items": input.live_snapshot.tv_items,
                    "movie_items": input.live_snapshot.movie_items,
                    "transfers_total": input.live_snapshot.transfers_total,
                })
            });
        *hwm = std::mem::take(hwm).with_digest();
    }

    let allowed = blockers.is_empty();
    let ownership_state = if allowed {
        WriterOwnershipState::FencedVerified
    } else if unverifiable_former || must_hold_both_stopped {
        WriterOwnershipState::UnresolvedHoldBothStopped
    } else if active_or_restarting_former {
        WriterOwnershipState::FormerActive
    } else {
        WriterOwnershipState::UnresolvedHoldBothStopped
    };

    ExclusivityVerdict {
        allowed,
        ownership_state,
        must_hold_both_stopped: !allowed
            && (ownership_state == WriterOwnershipState::UnresolvedHoldBothStopped),
        blockers,
        plan_digest,
        protected_resources: scoped_resources,
        conflicts: scoped_conflicts,
        observed_fence,
        external_high_water_mark: external_hwm,
        local_signals_insufficient,
    }
}

/// Verify session, active state, fingerprints, and persisted fence/HWM presence without calling live observer.
pub fn revalidate_journal_static_checks(
    journal: &WriterFenceJournal,
    current_fingerprints: &FenceFingerprints,
    expected_session_id: Option<&str>,
) -> std::result::Result<(), String> {
    if let Some(sess_id) = expected_session_id {
        if journal.session_id != sess_id {
            return Err(format!(
                "writer fence session mismatch (expected {}, persisted {})",
                sess_id, journal.session_id
            ));
        }
    }
    if journal.ownership_state != WriterOwnershipState::SuccessorActive {
        return Err(format!(
            "writer authority is not active (state={}); holding both writers stopped",
            journal.ownership_state.as_str()
        ));
    }
    if let Some(reason) = journal.invalidation_reason.as_deref() {
        return Err(format!(
            "writer fence already invalidated ({reason}); both writers remain stopped"
        ));
    }

    let prev = &journal.invalidation_fingerprints;
    if prev.mount_digest != current_fingerprints.mount_digest {
        return Err(
            "writer fence invalidated: mount or canonical root changed since authority grant"
                .to_string(),
        );
    }
    if prev.config_digest != current_fingerprints.config_digest {
        return Err(
            "writer fence invalidated: configuration changed since authority grant".to_string(),
        );
    }
    if prev.owner_digest != current_fingerprints.owner_digest {
        return Err(
            "writer fence invalidated: intended owner or protected resources changed since authority grant"
                .to_string(),
        );
    }
    if prev.schedule_digest != current_fingerprints.schedule_digest {
        return Err(
            "writer fence invalidated: schedule, hooks, or external writer cadence changed since authority grant"
                .to_string(),
        );
    }
    if prev.plan_digest != current_fingerprints.plan_digest {
        return Err(
            "writer fence invalidated: cutover plan digest changed since authority grant"
                .to_string(),
        );
    }

    let Some(recorded) = journal.observed_fence.as_ref() else {
        return Err(
            "writer fence invalidated: persisted independent observer fence record is missing"
                .to_string(),
        );
    };
    if !recorded.all_former_writers_stopped {
        return Err(
            "writer fence invalidated: persisted fence did not prove all former writers stopped"
                .to_string(),
        );
    }
    if journal.external_high_water_mark.is_none() {
        return Err(
            "writer fence invalidated: persisted external high-water mark is missing".to_string(),
        );
    }
    Ok(())
}

/// Revalidate persisted authority & fingerprints after restart or immediately before a write.
pub fn revalidate_journal_for_write(
    journal: &WriterFenceJournal,
    current_fingerprints: &FenceFingerprints,
    expected_session_id: Option<&str>,
    live_observer: Option<&FenceEvidenceInput>,
    now: DateTime<Utc>,
) -> std::result::Result<(), String> {
    revalidate_journal_static_checks(journal, current_fingerprints, expected_session_id)?;

    let recorded = journal
        .observed_fence
        .as_ref()
        .ok_or_else(|| "writer fence invalidated: persisted fence record is missing".to_string())?;
    let committed_hwm = journal.external_high_water_mark.as_ref().ok_or_else(|| {
        "writer fence invalidated: persisted external high-water mark is missing".to_string()
    })?;

    let required_writer_ids = required_writer_ids_for_journal(journal);
    let Some(ev) = live_observer else {
        if recorded.is_local_quiescence() {
            // Local *arr quiescence fencing validates synchronously against the cached/persisted
            // journal & fingerprints with zero HTTP calls on the hot write path, and remains valid
            // past 300s while periodic off-path background probes monitor for split-brain drift.
            if required_writer_ids.is_empty() {
                return Err(
                    "writer fence invalidated: required protected former-writer set is empty"
                        .to_string(),
                );
            }
            for req_id in &required_writer_ids {
                let Some(st) = recorded
                    .writer_statuses
                    .iter()
                    .find(|w| w.app_id.trim() == req_id || w.writer_id.trim() == req_id)
                else {
                    return Err(format!(
                        "writer fence invalidated: missing persisted local quiescence status for former writer '{req_id}'"
                    ));
                };
                let state_ok = match st.state {
                    WriterRuntimeState::Stopped => {
                        st.cannot_write
                            && st.process_stopped
                            && st.schedule_disabled
                            && st.queue_quiesced
                    }
                    WriterRuntimeState::Quiesced => {
                        st.cannot_write && st.schedule_disabled && st.queue_quiesced
                    }
                    _ => false,
                };
                if !state_ok {
                    return Err(format!(
                        "writer fence invalidated: former writer '{req_id}' is not quiesced ({:?})",
                        st.state
                    ));
                }
            }
            return Ok(());
        }
        return Err(
            "writer fence invalidated: live independent observer evidence is required before writes"
                .to_string(),
        );
    };
    let validation = validate_fence_observer_evidence(
        ev,
        &FenceValidationContext {
            expected_plan_digest: &journal.plan_digest,
            expected_generation: journal.generation,
            required_writer_ids: &required_writer_ids,
            committed_fence: Some(recorded),
            committed_high_water_mark: Some(committed_hwm),
            now,
        },
    );
    validation
        .into_result()
        .map(|_| ())
        .map_err(|reason| format!("writer fence invalidated: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AuthHarvestStatus, DiscoverySource, ParityBadge, ParityDimension};

    #[cfg(unix)]
    #[test]
    fn canonical_resource_graph_detects_symlink_overlap_hooks_and_schedulers() {
        let tmp = tempfile::tempdir().unwrap();
        let real_tv = tmp.path().join("media/tv");
        std::fs::create_dir_all(&real_tv).unwrap();
        let alias_tv = tmp.path().join("alias_tv");
        std::os::unix::fs::symlink(&real_tv, &alias_tv).unwrap();

        let sonarr_a: DiscoveredApp = serde_json::from_value(json!({
            "id": "sonarr-a",
            "kind": "sonarr",
            "name": "Sonarr A",
            "family": "core_arr",
            "sources": [DiscoverySource::LocalFilesystem],
            "url": "http://127.0.0.1:8989",
            "reachable": true,
            "mounts": [],
            "root_folders": [&real_tv],
            "download_dirs": [],
            "vault_slots": [],
            "auth_status": AuthHarvestStatus::HarvestedFromConfig,
            "notes": [],
            "metadata": {
                "db_series_count": 3,
                "external_hooks": [{
                    "name": "post-import",
                    "implementation": "CustomScript",
                    "path": "/scripts/rename.sh",
                    "enabled": true,
                    "mutating": true,
                    "triggers": ["OnDownload", "OnRename"]
                }],
                "external_schedulers": [{
                    "id": "cron-sonarr-sync",
                    "schedule": "*/5 * * * *",
                    "active": true
                }]
            }
        }))
        .unwrap();
        let sonarr_b: DiscoveredApp = serde_json::from_value(json!({
            "id": "sonarr-b",
            "kind": "sonarr",
            "name": "Sonarr B",
            "family": "core_arr",
            "sources": [DiscoverySource::LocalFilesystem],
            "url": "http://127.0.0.1:8990",
            "reachable": true,
            "mounts": [],
            "root_folders": [&alias_tv],
            "download_dirs": [],
            "vault_slots": [],
            "auth_status": AuthHarvestStatus::HarvestedFromConfig,
            "notes": [],
            "metadata": { "db_series_count": 2 }
        }))
        .unwrap();

        let report = DiscoveryReport {
            discovered_at: Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![sonarr_a, sonarr_b],
            ecosystem: Default::default(),
            secrets_sealed_count: 0,
            unresolved_secrets: vec![],
            warnings: vec![],
        };
        let graph = collect_protected_resources(&report, &TopologyReport::default());
        assert!(graph
            .conflicts
            .iter()
            .any(|c| c.kind == ResourceConflictKind::OverlappingWritePath));
        assert!(graph
            .conflicts
            .iter()
            .any(|c| c.kind == ResourceConflictKind::ActiveExternalScheduler));
        assert!(graph
            .conflicts
            .iter()
            .any(|c| c.kind == ResourceConflictKind::UnresolvedHook));
    }

    #[test]
    fn module_toggle_and_perfect_scorecard_alone_cannot_grant_exclusivity() {
        let sonarr: DiscoveredApp = serde_json::from_value(json!({
            "id": "sonarr",
            "kind": "sonarr",
            "name": "Sonarr",
            "family": "core_arr",
            "sources": [DiscoverySource::LocalFilesystem],
            "url": "http://127.0.0.1:8989",
            "reachable": true,
            "mounts": [],
            "root_folders": ["/synthetic/tv"],
            "download_dirs": [],
            "vault_slots": [],
            "auth_status": AuthHarvestStatus::HarvestedFromConfig,
            "notes": [],
            "metadata": { "db_series_count": 5 }
        }))
        .unwrap();
        let report = DiscoveryReport {
            discovered_at: Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![sonarr],
            ecosystem: Default::default(),
            secrets_sealed_count: 0,
            unresolved_secrets: vec![],
            warnings: vec![],
        };
        let cut_plan = crate::cutover::build_cutover_patch(
            &report,
            &crate::types::CutoverRequest {
                domains: vec![CutoverDomain::Tv],
                enable_compat_shims: true,
                migrate_non_whitelist_transfers: false,
                dry_run: false,
            },
        );
        let enabled_mod = ModuleDescriptor {
            id: ModuleId::MediaTv,
            display_name: "media_tv".into(),
            description: String::new(),
            compiled: true,
            enabled: true,
            state: monarr_core::ModuleState::Running,
            last_error: None,
        };
        let perfect_scorecard = ParityScorecard {
            evaluated_at: Utc::now(),
            overall_score: 100,
            readiness: CutoverReadiness::Ready,
            dimensions: vec![ParityDimension {
                key: "instance_evidence".into(),
                label: "Instance Evidence".into(),
                badge: ParityBadge::Pass,
                score: 100,
                upstream_count: 1,
                monarr_count: 1,
                detail: "ok".into(),
            }],
            unresolved_secrets: vec![],
            blockers: vec![],
            warnings: vec![],
        };
        let graph = collect_protected_resources(&report, &TopologyReport::default());
        let plan_digest = compute_plan_digest(&cut_plan, None, &graph);
        let fp = compute_fence_fingerprints(
            &json!({"modules": {"media_tv": true}}),
            &report,
            &TopologyReport::default(),
            &[],
            "monarr:tv",
            1,
            &graph,
            &plan_digest,
        );

        let verdict = evaluate_cutover_exclusivity(&ExclusivityCheckInput {
            discovery: &report,
            topology: &TopologyReport::default(),
            cut_plan: &cut_plan,
            modules: &[enabled_mod],
            scorecard: &perfect_scorecard,
            live_snapshot: &MonarrLiveSnapshot::default(),
            fence_evidence: None,
            previous_fingerprints: None,
            current_fingerprints: &fp,
            expected_generation: Some(1),
            now: Utc::now(),
        });
        assert!(!verdict.allowed);
        assert!(verdict.local_signals_insufficient);
        assert!(verdict.must_hold_both_stopped);
        assert_eq!(
            verdict.ownership_state,
            WriterOwnershipState::UnresolvedHoldBothStopped
        );
    }

    #[test]
    fn active_restarting_or_unverifiable_writer_blocks_and_revalidation_invalidates_on_drift() {
        let sonarr: DiscoveredApp = serde_json::from_value(json!({
            "id": "sonarr",
            "kind": "sonarr",
            "name": "Sonarr",
            "family": "core_arr",
            "sources": [DiscoverySource::LocalFilesystem],
            "url": "http://127.0.0.1:8989",
            "reachable": false,
            "mounts": [],
            "root_folders": ["/synthetic/tv"],
            "download_dirs": [],
            "vault_slots": [],
            "auth_status": AuthHarvestStatus::HarvestedFromConfig,
            "notes": [],
            "metadata": { "db_series_count": 5 }
        }))
        .unwrap();
        let report = DiscoveryReport {
            discovered_at: Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![sonarr],
            ecosystem: Default::default(),
            secrets_sealed_count: 0,
            unresolved_secrets: vec![],
            warnings: vec![],
        };
        let cut_plan = crate::cutover::build_cutover_patch(
            &report,
            &crate::types::CutoverRequest {
                domains: vec![CutoverDomain::Tv],
                enable_compat_shims: true,
                migrate_non_whitelist_transfers: false,
                dry_run: false,
            },
        );
        let graph = collect_protected_resources(&report, &TopologyReport::default());
        let plan_digest = compute_plan_digest(&cut_plan, None, &graph);
        let base_cfg =
            json!({"modules": {"media_tv": true}, "media": {"tv_automation_dry_run": false}});
        let fp = compute_fence_fingerprints(
            &base_cfg,
            &report,
            &TopologyReport::default(),
            &[],
            "monarr:tv",
            1,
            &graph,
            &plan_digest,
        );
        let now = Utc::now();
        let scorecard = ParityScorecard {
            evaluated_at: now,
            overall_score: 100,
            readiness: CutoverReadiness::Ready,
            dimensions: vec![],
            unresolved_secrets: vec![],
            blockers: vec![],
            warnings: vec![],
        };

        for bad_state in [
            WriterRuntimeState::Active,
            WriterRuntimeState::Restarting,
            WriterRuntimeState::Unverifiable,
            WriterRuntimeState::Unknown,
        ] {
            let mut ev = FenceEvidenceInput {
                observer_id: "ext-observer-1".into(),
                observer_kind: "external_supervisor".into(),
                observed_at: now,
                max_age_seconds: Some(300),
                expected_plan_digest: Some(plan_digest.clone()),
                expected_generation: Some(1),
                writer_statuses: vec![ObservedWriterStatus {
                    writer_id: "sonarr".into(),
                    app_id: "sonarr".into(),
                    state: bad_state,
                    cannot_write: bad_state == WriterRuntimeState::Stopped,
                    process_stopped: bad_state == WriterRuntimeState::Stopped,
                    schedule_disabled: true,
                    queue_quiesced: true,
                    pid: None,
                    endpoint: Some("http://127.0.0.1:8989".into()),
                    high_water_mark: BTreeMap::from([("series".into(), json!(5))]),
                    observed_at: now,
                    detail: None,
                }],
                external_high_water_mark: ExternalHighWaterMark::default(),
                evidence_digest: String::new(),
            };
            ev.evidence_digest = ev.compute_canonical_digest();
            let verdict = evaluate_cutover_exclusivity(&ExclusivityCheckInput {
                discovery: &report,
                topology: &TopologyReport::default(),
                cut_plan: &cut_plan,
                modules: &[],
                scorecard: &scorecard,
                live_snapshot: &MonarrLiveSnapshot::default(),
                fence_evidence: Some(&ev),
                previous_fingerprints: None,
                current_fingerprints: &fp,
                expected_generation: Some(1),
                now,
            });
            assert!(
                !verdict.allowed,
                "state {bad_state:?} must block switch: {verdict:?}"
            );
        }

        // Valid stopped evidence grants FencedVerified, and subsequent drift invalidates journal.
        let mut good_ev = FenceEvidenceInput {
            observer_id: "ext-observer-1".into(),
            observer_kind: "external_supervisor".into(),
            observed_at: now,
            max_age_seconds: Some(300),
            expected_plan_digest: Some(plan_digest.clone()),
            expected_generation: Some(1),
            writer_statuses: vec![ObservedWriterStatus {
                writer_id: "sonarr".into(),
                app_id: "sonarr".into(),
                state: WriterRuntimeState::Stopped,
                cannot_write: true,
                process_stopped: true,
                schedule_disabled: true,
                queue_quiesced: true,
                pid: None,
                endpoint: Some("http://127.0.0.1:8989".into()),
                high_water_mark: BTreeMap::from([("series".into(), json!(5))]),
                observed_at: now,
                detail: Some("stopped cleanly".into()),
            }],
            external_high_water_mark: ExternalHighWaterMark::default(),
            evidence_digest: String::new(),
        };
        good_ev.evidence_digest = good_ev.compute_canonical_digest();
        let verdict = evaluate_cutover_exclusivity(&ExclusivityCheckInput {
            discovery: &report,
            topology: &TopologyReport::default(),
            cut_plan: &cut_plan,
            modules: &[],
            scorecard: &scorecard,
            live_snapshot: &MonarrLiveSnapshot::default(),
            fence_evidence: Some(&good_ev),
            previous_fingerprints: None,
            current_fingerprints: &fp,
            expected_generation: Some(1),
            now,
        });
        assert!(verdict.allowed, "{verdict:?}");
        assert_eq!(
            verdict.ownership_state,
            WriterOwnershipState::FencedVerified
        );

        let journal = WriterFenceJournal {
            session_id: "sess-1".into(),
            generation: 1,
            ownership_state: WriterOwnershipState::SuccessorActive,
            intended_owner: "monarr:tv".into(),
            actor: "operator".into(),
            plan_digest: plan_digest.clone(),
            expected_prior_values: ExpectedPriorValues::default(),
            observed_fence: verdict.observed_fence.clone(),
            external_high_water_mark: verdict.external_high_water_mark.clone(),
            invalidation_fingerprints: fp.clone(),
            protected_resources: verdict.protected_resources.clone(),
            step_outcomes: vec![],
            last_readback: None,
            invalidation_reason: None,
            updated_at: now,
        };
        assert!(
            revalidate_journal_for_write(&journal, &fp, Some("sess-1"), Some(&good_ev), now)
                .is_ok()
        );

        for (label, drifted_fp) in [
            (
                "config",
                FenceFingerprints {
                    config_digest: "drifted".into(),
                    ..fp.clone()
                },
            ),
            (
                "mount",
                FenceFingerprints {
                    mount_digest: "drifted".into(),
                    ..fp.clone()
                },
            ),
            (
                "owner",
                FenceFingerprints {
                    owner_digest: "drifted".into(),
                    ..fp.clone()
                },
            ),
            (
                "schedule",
                FenceFingerprints {
                    schedule_digest: "drifted".into(),
                    ..fp.clone()
                },
            ),
        ] {
            let err =
                revalidate_journal_for_write(&journal, &drifted_fp, Some("sess-1"), None, now)
                    .expect_err("drift must invalidate");
            assert!(
                err.contains("invalidated"),
                "expected invalidation message for {label}, got {err}"
            );
        }

        // No 300s None fallback: missing live_observer must fail closed even at age=0s.
        let missing_err = revalidate_journal_for_write(&journal, &fp, Some("sess-1"), None, now)
            .expect_err("missing live observer must fail closed immediately");
        assert!(missing_err.contains("live independent observer"));
    }

    #[test]
    fn shared_validator_rejects_missing_binding_forged_digest_future_skew_gaps_and_hwm_drift() {
        let sonarr: DiscoveredApp = serde_json::from_value(json!({
            "id": "sonarr",
            "kind": "sonarr",
            "name": "Sonarr",
            "family": "core_arr",
            "sources": [DiscoverySource::LocalFilesystem],
            "url": "http://127.0.0.1:8989",
            "reachable": false,
            "mounts": [],
            "root_folders": ["/synthetic/tv"],
            "download_dirs": [],
            "vault_slots": [],
            "auth_status": AuthHarvestStatus::HarvestedFromConfig,
            "notes": [],
            "metadata": { "db_series_count": 5 }
        }))
        .unwrap();
        let radarr: DiscoveredApp = serde_json::from_value(json!({
            "id": "radarr",
            "kind": "radarr",
            "name": "Radarr",
            "family": "core_arr",
            "sources": [DiscoverySource::LocalFilesystem],
            "url": "http://127.0.0.1:7878",
            "reachable": false,
            "mounts": [],
            "root_folders": ["/synthetic/movies"],
            "download_dirs": [],
            "vault_slots": [],
            "auth_status": AuthHarvestStatus::HarvestedFromConfig,
            "notes": [],
            "metadata": { "db_movies_count": 3 }
        }))
        .unwrap();
        let report = DiscoveryReport {
            discovered_at: Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![sonarr, radarr],
            ecosystem: Default::default(),
            secrets_sealed_count: 0,
            unresolved_secrets: vec![],
            warnings: vec![],
        };
        let cut_plan = crate::cutover::build_cutover_patch(
            &report,
            &crate::types::CutoverRequest {
                domains: vec![CutoverDomain::Tv, CutoverDomain::Movies],
                enable_compat_shims: true,
                migrate_non_whitelist_transfers: false,
                dry_run: false,
            },
        );
        assert!(cut_plan.domains.contains(&CutoverDomain::Tv));
        assert!(cut_plan.domains.contains(&CutoverDomain::Movies));
        let graph = collect_protected_resources(&report, &TopologyReport::default());
        let plan_digest = compute_plan_digest(&cut_plan, None, &graph);
        let cfg = json!({"modules": {"media_tv": true, "media_movies": true}});
        let fp = compute_fence_fingerprints(
            &cfg,
            &report,
            &TopologyReport::default(),
            &[],
            "monarr:movies,tv",
            1,
            &graph,
            &plan_digest,
        );
        let now = Utc::now();
        let scorecard = ParityScorecard {
            evaluated_at: now,
            overall_score: 100,
            readiness: CutoverReadiness::Ready,
            dimensions: vec![],
            unresolved_secrets: vec![],
            blockers: vec![],
            warnings: vec![],
        };

        let mk_status = |id: &str, seq: u64, obs_at: DateTime<Utc>| ObservedWriterStatus {
            writer_id: id.into(),
            app_id: id.into(),
            state: WriterRuntimeState::Stopped,
            cannot_write: true,
            process_stopped: true,
            schedule_disabled: true,
            queue_quiesced: true,
            pid: None,
            endpoint: None,
            high_water_mark: BTreeMap::from([("seq".into(), json!(seq))]),
            observed_at: obs_at,
            detail: None,
        };
        let base_ev = |statuses: Vec<ObservedWriterStatus>| {
            let mut ev = FenceEvidenceInput {
                observer_id: "ext-supervisor".into(),
                observer_kind: "cgroup_observer".into(),
                observed_at: now,
                max_age_seconds: Some(300),
                expected_plan_digest: Some(plan_digest.clone()),
                expected_generation: Some(1),
                writer_statuses: statuses,
                external_high_water_mark: ExternalHighWaterMark {
                    observed_at: now,
                    writer_marks: BTreeMap::from([
                        ("sonarr".into(), json!({ "seq": 5 })),
                        ("radarr".into(), json!({ "seq": 3 })),
                    ]),
                    mark_digest: String::new(),
                }
                .with_digest(),
                evidence_digest: String::new(),
            };
            ev.evidence_digest = ev.compute_canonical_digest();
            ev
        };

        let valid_ev = base_ev(vec![
            mk_status("sonarr", 5, now),
            mk_status("radarr", 3, now),
        ]);
        let cut_ok = evaluate_cutover_exclusivity(&ExclusivityCheckInput {
            discovery: &report,
            topology: &TopologyReport::default(),
            cut_plan: &cut_plan,
            modules: &[],
            scorecard: &scorecard,
            live_snapshot: &MonarrLiveSnapshot::default(),
            fence_evidence: Some(&valid_ev),
            previous_fingerprints: None,
            current_fingerprints: &fp,
            expected_generation: Some(1),
            now,
        });
        assert!(cut_ok.allowed, "{cut_ok:?}");

        // Initial cutover must reject missing plan_digest, missing generation, empty digest,
        // omitted writer, empty writer_statuses, future skew, bad mark_digest, and HWM contradiction.
        let mut missing_plan = valid_ev.clone();
        missing_plan.expected_plan_digest = None;
        missing_plan.evidence_digest = missing_plan.compute_canonical_digest();

        let mut missing_gen = valid_ev.clone();
        missing_gen.expected_generation = None;
        missing_gen.evidence_digest = missing_gen.compute_canonical_digest();

        let mut empty_digest = valid_ev.clone();
        empty_digest.evidence_digest.clear();

        let mut omitted_writer = base_ev(vec![mk_status("sonarr", 5, now)]);
        omitted_writer
            .external_high_water_mark
            .writer_marks
            .remove("radarr");
        omitted_writer.external_high_water_mark =
            omitted_writer.external_high_water_mark.with_digest();
        omitted_writer.evidence_digest = omitted_writer.compute_canonical_digest();

        let empty_writers = base_ev(vec![]);

        let mut future_writer = base_ev(vec![
            mk_status("sonarr", 5, now),
            mk_status("radarr", 3, now + Duration::seconds(120)),
        ]);
        future_writer.evidence_digest = future_writer.compute_canonical_digest();

        let mut hwm_contradiction = valid_ev.clone();
        hwm_contradiction
            .external_high_water_mark
            .writer_marks
            .insert("radarr".into(), json!({ "seq": 99 }));
        hwm_contradiction.external_high_water_mark =
            hwm_contradiction.external_high_water_mark.with_digest();
        hwm_contradiction.evidence_digest = hwm_contradiction.compute_canonical_digest();

        let mut bad_mark_digest = valid_ev.clone();
        bad_mark_digest.external_high_water_mark.mark_digest = "tampered".into();
        bad_mark_digest.evidence_digest = bad_mark_digest.compute_canonical_digest();

        for (label, bad_ev) in [
            ("missing_plan", missing_plan),
            ("missing_gen", missing_gen),
            ("empty_digest", empty_digest),
            ("omitted_writer", omitted_writer),
            ("empty_writers", empty_writers),
            ("future_writer", future_writer),
            ("hwm_contradiction", hwm_contradiction),
            ("bad_mark_digest", bad_mark_digest),
        ] {
            let v = evaluate_cutover_exclusivity(&ExclusivityCheckInput {
                discovery: &report,
                topology: &TopologyReport::default(),
                cut_plan: &cut_plan,
                modules: &[],
                scorecard: &scorecard,
                live_snapshot: &MonarrLiveSnapshot::default(),
                fence_evidence: Some(&bad_ev),
                previous_fingerprints: None,
                current_fingerprints: &fp,
                expected_generation: Some(1),
                now,
            });
            assert!(!v.allowed, "{label} must block cutover");
        }

        // Revalidation must additionally reject observer identity swap, generation/plan mismatch,
        // future envelope timestamp, changed writer HWM, and unexpected new external activity.
        let journal = WriterFenceJournal {
            session_id: "sess-multi".into(),
            generation: 1,
            ownership_state: WriterOwnershipState::SuccessorActive,
            intended_owner: "monarr:movies,tv".into(),
            actor: "operator".into(),
            plan_digest: plan_digest.clone(),
            expected_prior_values: ExpectedPriorValues::default(),
            observed_fence: cut_ok.observed_fence.clone(),
            external_high_water_mark: cut_ok.external_high_water_mark.clone(),
            invalidation_fingerprints: fp.clone(),
            protected_resources: cut_ok.protected_resources.clone(),
            step_outcomes: vec![],
            last_readback: None,
            invalidation_reason: None,
            updated_at: now,
        };
        assert!(revalidate_journal_for_write(
            &journal,
            &fp,
            Some("sess-multi"),
            Some(&valid_ev),
            now
        )
        .is_ok());

        let mut swapped_obs = valid_ev.clone();
        swapped_obs.observer_id = "other-observer".into();
        swapped_obs.evidence_digest = swapped_obs.compute_canonical_digest();

        let mut wrong_gen = valid_ev.clone();
        wrong_gen.expected_generation = Some(2);
        wrong_gen.evidence_digest = wrong_gen.compute_canonical_digest();

        let mut wrong_plan = valid_ev.clone();
        wrong_plan.expected_plan_digest = Some("other-plan".into());
        wrong_plan.evidence_digest = wrong_plan.compute_canonical_digest();

        let mut future_env = valid_ev.clone();
        future_env.observed_at = now + Duration::seconds(120);
        future_env.evidence_digest = future_env.compute_canonical_digest();

        let mut hwm_bumped = base_ev(vec![
            mk_status("sonarr", 5, now),
            mk_status("radarr", 4, now),
        ]);
        hwm_bumped
            .external_high_water_mark
            .writer_marks
            .insert("radarr".into(), json!({ "seq": 4 }));
        hwm_bumped.external_high_water_mark = hwm_bumped.external_high_water_mark.with_digest();
        hwm_bumped.evidence_digest = hwm_bumped.compute_canonical_digest();

        let mut unexpected_writer = valid_ev.clone();
        unexpected_writer
            .external_high_water_mark
            .writer_marks
            .insert("rogue-cron".into(), json!({ "seq": 1 }));
        unexpected_writer.external_high_water_mark =
            unexpected_writer.external_high_water_mark.with_digest();
        unexpected_writer.evidence_digest = unexpected_writer.compute_canonical_digest();

        for (label, bad_ev) in [
            ("swapped_obs", swapped_obs),
            ("wrong_gen", wrong_gen),
            ("wrong_plan", wrong_plan),
            ("future_env", future_env),
            ("hwm_bumped", hwm_bumped),
            ("unexpected_writer", unexpected_writer),
        ] {
            let err =
                revalidate_journal_for_write(&journal, &fp, Some("sess-multi"), Some(&bad_ev), now)
                    .expect_err(&format!("{label} must fail revalidation"));
            assert!(err.contains("invalidated"), "{label}: {err}");
        }
    }

    #[test]
    fn w20_observer_fence_expiry_and_generation_handoff_fail_closed_across_boundaries() {
        let sonarr: DiscoveredApp = serde_json::from_value(json!({
            "id": "sonarr",
            "kind": "sonarr",
            "name": "Sonarr",
            "family": "core_arr",
            "sources": [DiscoverySource::LocalFilesystem],
            "url": "http://127.0.0.1:8989",
            "reachable": false,
            "mounts": [],
            "root_folders": ["/synthetic/w20/tv"],
            "download_dirs": [],
            "vault_slots": [],
            "auth_status": AuthHarvestStatus::HarvestedFromConfig,
            "notes": [],
            "metadata": { "db_series_count": 4 }
        }))
        .unwrap();
        let report = DiscoveryReport {
            discovered_at: Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![sonarr],
            ecosystem: Default::default(),
            secrets_sealed_count: 0,
            unresolved_secrets: vec![],
            warnings: vec![],
        };
        let cut_plan = crate::cutover::build_cutover_patch(
            &report,
            &crate::types::CutoverRequest {
                domains: vec![CutoverDomain::Tv],
                enable_compat_shims: true,
                migrate_non_whitelist_transfers: false,
                dry_run: false,
            },
        );
        let graph = collect_protected_resources(&report, &TopologyReport::default());
        let plan_digest = compute_plan_digest(&cut_plan, None, &graph);
        let cfg = json!({"modules": {"media_tv": true}});
        let fp = compute_fence_fingerprints(
            &cfg,
            &report,
            &TopologyReport::default(),
            &[],
            "monarr:tv",
            1,
            &graph,
            &plan_digest,
        );
        let t0 = Utc::now();
        let scorecard = ParityScorecard {
            evaluated_at: t0,
            overall_score: 100,
            readiness: CutoverReadiness::Ready,
            dimensions: vec![],
            unresolved_secrets: vec![],
            blockers: vec![],
            warnings: vec![],
        };

        let build_ev = |env_ts: DateTime<Utc>, writer_ts: DateTime<Utc>, gen: u64| {
            let mut ev = FenceEvidenceInput {
                observer_id: "w20-ext-observer".into(),
                observer_kind: "cgroup_observer".into(),
                observed_at: env_ts,
                max_age_seconds: Some(60),
                expected_plan_digest: Some(plan_digest.clone()),
                expected_generation: Some(gen),
                writer_statuses: vec![ObservedWriterStatus {
                    writer_id: "sonarr".into(),
                    app_id: "sonarr".into(),
                    state: WriterRuntimeState::Stopped,
                    cannot_write: true,
                    process_stopped: true,
                    schedule_disabled: true,
                    queue_quiesced: true,
                    pid: None,
                    endpoint: None,
                    high_water_mark: BTreeMap::from([("seq".into(), json!(4))]),
                    observed_at: writer_ts,
                    detail: Some("quiesced".into()),
                }],
                external_high_water_mark: ExternalHighWaterMark {
                    observed_at: env_ts,
                    writer_marks: BTreeMap::from([("sonarr".into(), json!({ "seq": 4 }))]),
                    mark_digest: String::new(),
                }
                .with_digest(),
                evidence_digest: String::new(),
            };
            ev.evidence_digest = ev.compute_canonical_digest();
            ev
        };

        let fresh_ev = build_ev(t0, t0, 1);
        let verdict = evaluate_cutover_exclusivity(&ExclusivityCheckInput {
            discovery: &report,
            topology: &TopologyReport::default(),
            cut_plan: &cut_plan,
            modules: &[],
            scorecard: &scorecard,
            live_snapshot: &MonarrLiveSnapshot::default(),
            fence_evidence: Some(&fresh_ev),
            previous_fingerprints: None,
            current_fingerprints: &fp,
            expected_generation: Some(1),
            now: t0,
        });
        assert!(verdict.allowed, "{verdict:?}");
        assert_eq!(
            verdict.ownership_state,
            WriterOwnershipState::FencedVerified
        );

        let mut journal = WriterFenceJournal {
            session_id: "w20-sess".into(),
            generation: 1,
            ownership_state: WriterOwnershipState::SuccessorActive,
            intended_owner: "monarr:tv".into(),
            actor: "w20-op".into(),
            plan_digest: plan_digest.clone(),
            expected_prior_values: ExpectedPriorValues::default(),
            observed_fence: verdict.observed_fence.clone(),
            external_high_water_mark: verdict.external_high_water_mark.clone(),
            invalidation_fingerprints: fp.clone(),
            protected_resources: verdict.protected_resources.clone(),
            step_outcomes: vec![],
            last_readback: None,
            invalidation_reason: None,
            updated_at: t0,
        };

        // Inside TTL (59s <= 60s): revalidation passes.
        assert!(revalidate_journal_for_write(
            &journal,
            &fp,
            Some("w20-sess"),
            Some(&fresh_ev),
            t0 + Duration::seconds(59)
        )
        .is_ok());

        // Past TTL (61s > 60s): envelope fence expiry fails closed.
        let expired_err = revalidate_journal_for_write(
            &journal,
            &fp,
            Some("w20-sess"),
            Some(&fresh_ev),
            t0 + Duration::seconds(61),
        )
        .expect_err("expired fence envelope must fail closed");
        assert!(expired_err.contains("stale"), "{expired_err}");

        // Refreshed envelope with expired per-writer observation must ALSO fail closed.
        let stale_writer_ev = build_ev(t0 + Duration::seconds(61), t0, 1);
        let stale_writer_err = revalidate_journal_for_write(
            &journal,
            &fp,
            Some("w20-sess"),
            Some(&stale_writer_ev),
            t0 + Duration::seconds(61),
        )
        .expect_err("expired per-writer status must fail closed even with fresh envelope");
        assert!(stale_writer_err.contains("stale"), "{stale_writer_err}");

        // Non-active ownership states (pre-fence, mid-drain FencedVerified, hold, rolled back) fail closed.
        for inactive_state in [
            WriterOwnershipState::FormerActive,
            WriterOwnershipState::FencedVerified,
            WriterOwnershipState::UnresolvedHoldBothStopped,
            WriterOwnershipState::RolledBackHeld,
        ] {
            journal.ownership_state = inactive_state;
            let state_err =
                revalidate_journal_for_write(&journal, &fp, Some("w20-sess"), Some(&fresh_ev), t0)
                    .expect_err("non-SuccessorActive journal must refuse writes");
            assert!(
                state_err.contains("not active"),
                "{inactive_state:?}: {state_err}"
            );
        }

        // Generation handoff: after rollback bumps generation to 2, stale gen-1 proof is rejected.
        journal.generation = 2;
        journal.ownership_state = WriterOwnershipState::SuccessorActive;
        let stale_gen_err =
            revalidate_journal_for_write(&journal, &fp, Some("w20-sess"), Some(&fresh_ev), t0)
                .expect_err("stale generation-1 proof must fail against generation-2 journal");
        assert!(stale_gen_err.contains("generation"), "{stale_gen_err}");
    }

    #[test]
    fn wave_a_fence_digest_binds_max_age_and_caps_freshness_window() {
        let now = Utc::now();
        let old = now - Duration::seconds(600);
        let mut ev = FenceEvidenceInput {
            observer_id: "obs".into(),
            observer_kind: "systemd".into(),
            observed_at: old,
            max_age_seconds: Some(300),
            expected_plan_digest: Some("plan-1".into()),
            expected_generation: Some(1),
            writer_statuses: vec![ObservedWriterStatus {
                writer_id: "sonarr".into(),
                app_id: "sonarr".into(),
                state: WriterRuntimeState::Stopped,
                cannot_write: true,
                process_stopped: true,
                schedule_disabled: true,
                queue_quiesced: true,
                pid: None,
                endpoint: None,
                high_water_mark: BTreeMap::new(),
                observed_at: old,
                detail: None,
            }],
            external_high_water_mark: ExternalHighWaterMark {
                observed_at: old,
                writer_marks: BTreeMap::new(),
                mark_digest: String::new(),
            },
            evidence_digest: String::new(),
        };
        ev.evidence_digest = ev.compute_canonical_digest();
        // Mutating max_age_seconds must break the digest.
        let mut tampered = ev.clone();
        tampered.max_age_seconds = Some(3600);
        assert_ne!(
            tampered.evidence_digest,
            tampered.compute_canonical_digest()
        );
        // Even re-signed with 3600s, verifier clamps max_age to DEFAULT_MAX_FENCE_AGE_SECONDS (300s).
        tampered.evidence_digest = tampered.compute_canonical_digest();
        let required_writers = BTreeSet::from(["sonarr".to_string()]);
        let ctx = FenceValidationContext {
            expected_plan_digest: "plan-1",
            expected_generation: 1,
            required_writer_ids: &required_writers,
            committed_fence: None,
            committed_high_water_mark: None,
            now,
        };
        let res = validate_fence_observer_evidence(&tampered, &ctx);
        assert!(!res.valid);
        assert!(res.must_hold_both_stopped);
        assert!(
            res.blockers.iter().any(|b| b.contains("stale")),
            "{:?}",
            res.blockers
        );
    }

    #[test]
    fn local_quiescence_fence_supports_stopped_and_api_quiesced_survives_past_300s_and_catches_split_brain(
    ) {
        let sonarr: DiscoveredApp = serde_json::from_value(json!({
            "id": "sonarr",
            "kind": "sonarr",
            "name": "Sonarr",
            "family": "core_arr",
            "sources": [DiscoverySource::DockerSocket],
            "url": "http://127.0.0.1:8989",
            "reachable": true,
            "container_running": true,
            "mounts": [],
            "root_folders": ["/synthetic/local-q/tv"],
            "download_dirs": [],
            "vault_slots": ["web.sonarr_compat_api_key"],
            "auth_status": AuthHarvestStatus::HarvestedFromConfig,
            "notes": [],
            "metadata": { "db_series_count": 12 }
        }))
        .unwrap();
        let report = DiscoveryReport {
            discovered_at: Utc::now(),
            docker_available: true,
            docker_error: None,
            apps: vec![sonarr],
            ecosystem: Default::default(),
            secrets_sealed_count: 1,
            unresolved_secrets: vec![],
            warnings: vec![],
        };
        let cut_plan = crate::cutover::build_cutover_patch(
            &report,
            &crate::types::CutoverRequest {
                domains: vec![CutoverDomain::Tv],
                enable_compat_shims: true,
                migrate_non_whitelist_transfers: false,
                dry_run: false,
            },
        );
        assert_eq!(cut_plan.domains, vec![CutoverDomain::Tv]);
        let graph = collect_protected_resources(&report, &TopologyReport::default());
        assert!(
            graph.conflicts.is_empty(),
            "discovery-time container_running must not poison static resource conflicts: {:?}",
            graph.conflicts
        );
        let plan_digest = compute_plan_digest(&cut_plan, None, &graph);
        let cfg = json!({"modules": {"media_tv": true}});
        let fp = compute_fence_fingerprints(
            &cfg,
            &report,
            &TopologyReport::default(),
            &[],
            "monarr:tv",
            1,
            &graph,
            &plan_digest,
        );
        let t0 = Utc::now();
        let scorecard = ParityScorecard {
            evaluated_at: t0,
            overall_score: 100,
            readiness: CutoverReadiness::Ready,
            dimensions: vec![],
            unresolved_secrets: vec![],
            blockers: vec![],
            warnings: vec![],
        };

        let mk_local_ev = |state: WriterRuntimeState, cannot_write: bool, ts: DateTime<Utc>| {
            let hwm_map = BTreeMap::from([
                ("kind".into(), json!("sonarr")),
                ("db_series_count".into(), json!(12)),
                ("root_folders_count".into(), json!(1)),
            ]);
            let mut ev = FenceEvidenceInput {
                observer_id: LOCAL_QUIESCENCE_OBSERVER_ID.into(),
                observer_kind: LOCAL_QUIESCENCE_OBSERVER_KIND.into(),
                observed_at: ts,
                max_age_seconds: Some(300),
                expected_plan_digest: Some(plan_digest.clone()),
                expected_generation: Some(1),
                writer_statuses: vec![ObservedWriterStatus {
                    writer_id: "sonarr".into(),
                    app_id: "sonarr".into(),
                    state,
                    cannot_write,
                    process_stopped: state == WriterRuntimeState::Stopped,
                    schedule_disabled: cannot_write,
                    queue_quiesced: cannot_write,
                    pid: None,
                    endpoint: Some("http://127.0.0.1:8989".into()),
                    high_water_mark: hwm_map.clone(),
                    observed_at: ts,
                    detail: Some("local quiescence check".into()),
                }],
                external_high_water_mark: ExternalHighWaterMark {
                    observed_at: ts,
                    writer_marks: BTreeMap::from([("sonarr".into(), json!(hwm_map))]),
                    mark_digest: String::new(),
                }
                .with_digest(),
                evidence_digest: String::new(),
            };
            ev.evidence_digest = ev.compute_canonical_digest();
            ev
        };

        // Partial or self observer identities remain rejected.
        for (bad_id, bad_kind) in [
            ("monarr", LOCAL_QUIESCENCE_OBSERVER_KIND),
            (LOCAL_QUIESCENCE_OBSERVER_ID, "self"),
            (LOCAL_QUIESCENCE_OBSERVER_ID, "wrong_kind"),
        ] {
            let mut bad_ev = mk_local_ev(WriterRuntimeState::Stopped, true, t0);
            bad_ev.observer_id = bad_id.into();
            bad_ev.observer_kind = bad_kind.into();
            bad_ev.evidence_digest = bad_ev.compute_canonical_digest();
            let v = evaluate_cutover_exclusivity(&ExclusivityCheckInput {
                discovery: &report,
                topology: &TopologyReport::default(),
                cut_plan: &cut_plan,
                modules: &[],
                scorecard: &scorecard,
                live_snapshot: &MonarrLiveSnapshot::default(),
                fence_evidence: Some(&bad_ev),
                previous_fingerprints: None,
                current_fingerprints: &fp,
                expected_generation: Some(1),
                now: t0,
            });
            assert!(!v.allowed, "({bad_id}, {bad_kind}) must be rejected");
        }

        // Both API-Quiesced (process running, cannot_write=true) and Stopped modes grant FencedVerified.
        for valid_state in [WriterRuntimeState::Quiesced, WriterRuntimeState::Stopped] {
            let ev = mk_local_ev(valid_state, true, t0);
            let verdict = evaluate_cutover_exclusivity(&ExclusivityCheckInput {
                discovery: &report,
                topology: &TopologyReport::default(),
                cut_plan: &cut_plan,
                modules: &[],
                scorecard: &scorecard,
                live_snapshot: &MonarrLiveSnapshot::default(),
                fence_evidence: Some(&ev),
                previous_fingerprints: None,
                current_fingerprints: &fp,
                expected_generation: Some(1),
                now: t0,
            });
            assert!(verdict.allowed, "{valid_state:?}: {verdict:?}");
            assert_eq!(
                verdict
                    .observed_fence
                    .as_ref()
                    .unwrap()
                    .verification_method
                    .as_str(),
                LOCAL_QUIESCENCE_VERIFICATION_METHOD
            );

            let journal = WriterFenceJournal {
                session_id: "local-q-sess".into(),
                generation: 1,
                ownership_state: WriterOwnershipState::SuccessorActive,
                intended_owner: "monarr:tv".into(),
                actor: "operator".into(),
                plan_digest: plan_digest.clone(),
                expected_prior_values: ExpectedPriorValues::default(),
                observed_fence: verdict.observed_fence.clone(),
                external_high_water_mark: verdict.external_high_water_mark.clone(),
                invalidation_fingerprints: fp.clone(),
                protected_resources: verdict.protected_resources.clone(),
                step_outcomes: vec![],
                last_readback: None,
                invalidation_reason: None,
                updated_at: t0,
            };
            assert!(journal.is_local_quiescence_fence());

            // Cached hot-write revalidation (live_observer = None) performs zero network calls
            // and stays valid well past 300s (10 min, 2 hours, 7 days).
            for advance in [
                Duration::seconds(600),
                Duration::hours(2),
                Duration::days(7),
            ] {
                assert!(
                    revalidate_journal_for_write(
                        &journal,
                        &fp,
                        Some("local-q-sess"),
                        None,
                        t0 + advance
                    )
                    .is_ok(),
                    "local quiescence fence must remain valid past 300s ({advance:?})"
                );
            }

            // Periodic background refresh transitioning Quiesced -> Stopped remains valid.
            let t_refresh = t0 + Duration::hours(1);
            let stopped_refresh = mk_local_ev(WriterRuntimeState::Stopped, true, t_refresh);
            assert!(revalidate_journal_for_write(
                &journal,
                &fp,
                Some("local-q-sess"),
                Some(&stopped_refresh),
                t_refresh
            )
            .is_ok());

            // Split-brain detection: retired *arr coming back online Active fails closed!
            let split_brain_ev = mk_local_ev(WriterRuntimeState::Active, false, t_refresh);
            let err = revalidate_journal_for_write(
                &journal,
                &fp,
                Some("local-q-sess"),
                Some(&split_brain_ev),
                t_refresh,
            )
            .expect_err("split-brain active former writer must invalidate fence");
            assert!(err.contains("active"), "{err}");
        }
    }
}
