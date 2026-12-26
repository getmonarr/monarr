use chrono::{SecondsFormat, Utc};
use monarr_core::{MediaKind, MonarrError, PostProcessJobKind, Result};
use monarr_db::rusqlite::{params, Connection, OptionalExtension};
#[cfg(test)]
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path};
use std::time::Duration;

const RECIPE_VERSION: u32 = 1;
const OUTPUT_MANIFEST_VERSION: u32 = 1;
const MIN_STEPS: usize = 2;
const MAX_STEPS: usize = 16;
const RECIPE_KEY: &str = "recipe";
const RECIPE_STATE_KEY: &str = "_recipe_state";
pub(super) const PROVENANCE_KEY: &str = "_p09_provenance";
pub(super) const RESULT_OUTPUT_MANIFEST_KEY: &str = "output_manifest";
const DEPENDENCY_DEFER_SECS: u64 = 5;
const MAX_DEPENDENCY_DEPTH: usize = 32;

fn default_output_manifest_version() -> u32 {
    OUTPUT_MANIFEST_VERSION
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostProcessStage {
    Extract,
    Import,
    Probe,
    Subtitle,
    Transcode,
    Integrity,
    Collections,
    Feeds,
    SwarmIngest,
}

impl PostProcessStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Extract => "extract",
            Self::Import => "import",
            Self::Probe => "probe",
            Self::Subtitle => "subtitle",
            Self::Transcode => "transcode",
            Self::Integrity => "integrity",
            Self::Collections => "collections",
            Self::Feeds => "feeds",
            Self::SwarmIngest => "swarm_ingest",
        }
    }

    /// Enforce canonical P09 stage ordering (`extract -> import -> probe -> subtitle/transcode/integrity`),
    /// while permitting a post-transcode re-probe (`Probe` depending on `Transcode`) and post-transcode
    /// subtitle/integrity revalidation. `SwarmIngest` depends strictly on `Import` or `Probe`
    /// (and defaults OFF unless explicitly enabled by `SwarmIngestPolicy`).
    pub fn can_depend_on(self, prerequisite: Self) -> bool {
        match self {
            Self::Extract => matches!(prerequisite, Self::Extract),
            Self::Import => matches!(prerequisite, Self::Extract | Self::Import),
            Self::Probe => matches!(
                prerequisite,
                Self::Extract | Self::Import | Self::Probe | Self::Transcode
            ),
            Self::Subtitle => matches!(
                prerequisite,
                Self::Extract
                    | Self::Import
                    | Self::Probe
                    | Self::Transcode
                    | Self::Integrity
                    | Self::Subtitle
            ),
            Self::Transcode => matches!(
                prerequisite,
                Self::Extract | Self::Import | Self::Probe | Self::Integrity | Self::Transcode
            ),
            Self::Integrity => matches!(
                prerequisite,
                Self::Extract | Self::Import | Self::Probe | Self::Transcode | Self::Integrity
            ),
            Self::Collections | Self::Feeds => true,
            Self::SwarmIngest => matches!(prerequisite, Self::Import | Self::Probe),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputManifestEntry {
    pub slot: String,
    pub relative_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_file_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputManifest {
    #[serde(default = "default_output_manifest_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<OutputManifestEntry>,
}

impl Default for OutputManifest {
    fn default() -> Self {
        Self {
            version: OUTPUT_MANIFEST_VERSION,
            manifest_digest: None,
            outputs: Vec::new(),
        }
    }
}

fn is_safe_relative_manifest_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.contains('\\')
    {
        return false;
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return false;
            }
        }
    }
    has_normal
}

impl OutputManifest {
    pub fn validate(&self) -> Result<()> {
        if self.version != OUTPUT_MANIFEST_VERSION {
            return Err(MonarrError::Parse(format!(
                "unsupported output_manifest version: {}",
                self.version
            )));
        }
        if let Some(ref digest) = self.manifest_digest {
            if digest.trim().is_empty() {
                return Err(MonarrError::Policy(
                    "output_manifest.manifest_digest cannot be empty".into(),
                ));
            }
        }
        let mut seen_slots = HashSet::with_capacity(self.outputs.len());
        for entry in &self.outputs {
            let slot = entry.slot.trim();
            if slot.is_empty() {
                return Err(MonarrError::Policy(
                    "output_manifest entry slot cannot be empty".into(),
                ));
            }
            if !seen_slots.insert(slot) {
                return Err(MonarrError::Policy(format!(
                    "duplicate output_manifest slot '{slot}'"
                )));
            }
            if !is_safe_relative_manifest_path(&entry.relative_path) {
                return Err(MonarrError::Policy(format!(
                    "invalid output_manifest relative_path '{}'",
                    entry.relative_path
                )));
            }
            if let Some(ref sha) = entry.sha256 {
                if sha.trim().is_empty() {
                    return Err(MonarrError::Policy(
                        "output_manifest entry sha256 cannot be empty".into(),
                    ));
                }
            }
            if let Some(ref mf_id) = entry.media_file_id {
                if mf_id.trim().is_empty() {
                    return Err(MonarrError::Policy(
                        "output_manifest entry media_file_id cannot be empty".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageProvenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_manifest_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_capability: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<PostProcessStage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on_job_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_manifest: Option<OutputManifest>,
}

impl StageProvenance {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_effect_id(mut self, effect_id: impl Into<String>) -> Self {
        self.effect_id = Some(effect_id.into());
        self
    }

    pub fn with_policy_revision(mut self, policy_revision: impl Into<String>) -> Self {
        self.policy_revision = Some(policy_revision.into());
        self
    }

    pub fn with_input_manifest_digest(mut self, digest: impl Into<String>) -> Self {
        self.input_manifest_digest = Some(digest.into());
        self
    }

    pub fn with_target_slot(mut self, target_slot: impl Into<String>) -> Self {
        self.target_slot = Some(target_slot.into());
        self
    }

    pub fn with_worker_capability(mut self, worker_capability: impl Into<String>) -> Self {
        self.worker_capability = Some(worker_capability.into());
        self
    }

    pub fn with_lease_revision(mut self, lease_revision: u64) -> Self {
        self.lease_revision = Some(lease_revision);
        self
    }

    pub fn with_stage(mut self, stage: PostProcessStage) -> Self {
        self.stage = Some(stage);
        self
    }

    pub fn with_depends_on<I, S>(mut self, job_ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.depends_on_job_ids = job_ids.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_output_manifest(mut self, manifest: OutputManifest) -> Self {
        self.output_manifest = Some(manifest);
        self
    }

    pub fn validate(&self) -> Result<()> {
        for (field, val) in [
            ("effect_id", self.effect_id.as_deref()),
            ("policy_revision", self.policy_revision.as_deref()),
            (
                "input_manifest_digest",
                self.input_manifest_digest.as_deref(),
            ),
            ("target_slot", self.target_slot.as_deref()),
            ("worker_capability", self.worker_capability.as_deref()),
        ] {
            if let Some(s) = val {
                if s.trim().is_empty() {
                    return Err(MonarrError::Policy(format!(
                        "stage provenance '{field}' cannot be empty"
                    )));
                }
            }
        }
        let mut seen_deps = HashSet::with_capacity(self.depends_on_job_ids.len());
        for dep in &self.depends_on_job_ids {
            let trimmed = dep.trim();
            if trimmed.is_empty() || trimmed != dep {
                return Err(MonarrError::Policy(
                    "stage provenance depends_on_job_ids entries must be non-empty without surrounding whitespace".into(),
                ));
            }
            if !seen_deps.insert(trimmed) {
                return Err(MonarrError::Policy(format!(
                    "duplicate prerequisite job id '{trimmed}' in depends_on_job_ids"
                )));
            }
        }
        if let Some(ref manifest) = self.output_manifest {
            manifest.validate()?;
        }
        Ok(())
    }

    fn validate_for_job(
        &self,
        job_id: &str,
        module_id: &str,
        job_kind: &PostProcessJobKind,
    ) -> Result<()> {
        self.validate()?;
        if self.depends_on_job_ids.iter().any(|dep| dep == job_id) {
            return Err(MonarrError::Policy(format!(
                "postprocess job '{job_id}' cannot depend on itself"
            )));
        }
        if let Some(stage) = self.stage {
            validate_stage_for_job(stage, module_id, job_kind)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecipeModuleScope {
    Subtitles,
    Transcode,
    Integrity,
    Collections,
    Feeds,
    Swarm,
}

impl RecipeModuleScope {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "subtitles" | "media-subtitles" | "media_subtitles" => Some(Self::Subtitles),
            "transcode" => Some(Self::Transcode),
            "integrity" => Some(Self::Integrity),
            "collections" => Some(Self::Collections),
            "feeds" | "media_feeds" | "media-feeds" => Some(Self::Feeds),
            "swarm" | "monarr_swarm" | "monarr-swarm" | "mycelium" => Some(Self::Swarm),
            _ => None,
        }
    }

    fn supports_job_kind(self, kind: &PostProcessJobKind) -> bool {
        match self {
            Self::Subtitles => matches!(
                kind,
                PostProcessJobKind::SubtitleSync | PostProcessJobKind::SubtitleFetch
            ),
            Self::Transcode => matches!(kind, PostProcessJobKind::Transcode),
            Self::Integrity => matches!(kind, PostProcessJobKind::IntegrityCheck),
            Self::Collections => matches!(
                kind,
                PostProcessJobKind::KometaCollectionSync | PostProcessJobKind::KometaOverlayRender
            ),
            Self::Feeds => matches!(
                kind,
                PostProcessJobKind::FeedArtworkFetch
                    | PostProcessJobKind::FeedMediainfoProbe
                    | PostProcessJobKind::FeedNfoWrite
                    | PostProcessJobKind::RssEnclosureDownload
            ),
            Self::Swarm => matches!(kind, PostProcessJobKind::SwarmIngest),
        }
    }
}

fn validate_stage_for_job(
    stage: PostProcessStage,
    module_id: &str,
    job_kind: &PostProcessJobKind,
) -> Result<()> {
    let parsed_kind = super::parse_job_kind(job_kind.as_str());
    let scope = RecipeModuleScope::parse(module_id);
    let valid = match stage {
        PostProcessStage::Subtitle => {
            scope == Some(RecipeModuleScope::Subtitles)
                && matches!(
                    parsed_kind,
                    PostProcessJobKind::SubtitleFetch
                        | PostProcessJobKind::SubtitleSync
                        | PostProcessJobKind::SubtitleUpgradeSweep
                )
        }
        PostProcessStage::Transcode => {
            scope == Some(RecipeModuleScope::Transcode)
                && matches!(parsed_kind, PostProcessJobKind::Transcode)
        }
        PostProcessStage::Integrity => {
            scope == Some(RecipeModuleScope::Integrity)
                && matches!(parsed_kind, PostProcessJobKind::IntegrityCheck)
        }
        PostProcessStage::Collections => {
            scope == Some(RecipeModuleScope::Collections)
                && matches!(
                    parsed_kind,
                    PostProcessJobKind::KometaCollectionSync
                        | PostProcessJobKind::KometaOverlayRender
                        | PostProcessJobKind::Custom(_)
                )
        }
        PostProcessStage::Feeds => {
            scope == Some(RecipeModuleScope::Feeds)
                && matches!(
                    parsed_kind,
                    PostProcessJobKind::FeedArtworkFetch
                        | PostProcessJobKind::FeedMediainfoProbe
                        | PostProcessJobKind::FeedNfoWrite
                        | PostProcessJobKind::RssEnclosureDownload
                )
        }
        PostProcessStage::SwarmIngest => {
            scope == Some(RecipeModuleScope::Swarm)
                && matches!(parsed_kind, PostProcessJobKind::SwarmIngest)
        }
        PostProcessStage::Extract | PostProcessStage::Import => !matches!(
            parsed_kind,
            PostProcessJobKind::SubtitleFetch
                | PostProcessJobKind::SubtitleSync
                | PostProcessJobKind::SubtitleUpgradeSweep
                | PostProcessJobKind::Transcode
                | PostProcessJobKind::IntegrityCheck
                | PostProcessJobKind::KometaCollectionSync
                | PostProcessJobKind::KometaOverlayRender
                | PostProcessJobKind::SwarmIngest
        ),
        PostProcessStage::Probe => !matches!(
            parsed_kind,
            PostProcessJobKind::SubtitleFetch
                | PostProcessJobKind::SubtitleSync
                | PostProcessJobKind::SubtitleUpgradeSweep
                | PostProcessJobKind::Transcode
                | PostProcessJobKind::KometaCollectionSync
                | PostProcessJobKind::KometaOverlayRender
                | PostProcessJobKind::SwarmIngest
        ),
    };
    if !valid {
        return Err(MonarrError::Policy(format!(
            "stage '{}' is incompatible with module '{}' and job_kind '{}'",
            stage.as_str(),
            module_id,
            job_kind.as_str()
        )));
    }
    Ok(())
}

pub(super) fn parse_provenance(detail_json: &Value) -> Result<Option<StageProvenance>> {
    let Some(val) = detail_json.get(PROVENANCE_KEY) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let parsed: StageProvenance = serde_json::from_value(val.clone())
        .map_err(|e| MonarrError::Parse(format!("invalid {PROVENANCE_KEY}: {e}")))?;
    parsed.validate()?;
    Ok(Some(parsed))
}

pub(super) fn normalize_sha256_digest(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex_part = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .unwrap_or(trimmed);
    if hex_part.len() == 64 && hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex_part.to_ascii_lowercase())
    } else {
        None
    }
}

pub(super) fn extract_expected_input_digest(detail_json: &Value) -> Option<String> {
    detail_json
        .get(PROVENANCE_KEY)
        .and_then(|v| v.get("input_manifest_digest"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            detail_json
                .get(RECIPE_STATE_KEY)
                .and_then(|v| v.get("source_sha256"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
}

pub(super) fn validate_output_manifest_value(val: &Value) -> Result<OutputManifest> {
    let manifest: OutputManifest = serde_json::from_value(val.clone())
        .map_err(|e| MonarrError::Parse(format!("invalid {RESULT_OUTPUT_MANIFEST_KEY}: {e}")))?;
    manifest.validate()?;
    Ok(manifest)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum RecipeMediaKind {
    Tv,
    Movie,
    ChannelFeed,
}

impl RecipeMediaKind {
    fn matches(self, actual: MediaKind) -> bool {
        matches!(
            (self, actual),
            (Self::Tv, MediaKind::Tv)
                | (Self::Movie, MediaKind::Movie)
                | (Self::ChannelFeed, MediaKind::ChannelFeed)
        )
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum RecipeStep {
    MinBytes {
        id: String,
        bytes: u64,
        after: Vec<String>,
    },
    MaxBytes {
        id: String,
        bytes: u64,
        after: Vec<String>,
    },
    MediaKind {
        id: String,
        kind: RecipeMediaKind,
        after: Vec<String>,
    },
    Dispatch {
        id: String,
        after: Vec<String>,
    },
}

impl RecipeStep {
    fn id(&self) -> &str {
        match self {
            Self::MinBytes { id, .. }
            | Self::MaxBytes { id, .. }
            | Self::MediaKind { id, .. }
            | Self::Dispatch { id, .. } => id,
        }
    }

    fn after(&self) -> &[String] {
        match self {
            Self::MinBytes { after, .. }
            | Self::MaxBytes { after, .. }
            | Self::MediaKind { after, .. }
            | Self::Dispatch { after, .. } => after,
        }
    }

    fn is_dispatch(&self) -> bool {
        matches!(self, Self::Dispatch { .. })
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RecipeSpec {
    version: u32,
    steps: Vec<RecipeStep>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum StepOutcome {
    Passed,
    Failed,
    Skipped,
    Claimed,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StepState {
    id: String,
    outcome: StepOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RecipeState {
    version: u32,
    source_sha256: String,
    steps: Vec<StepState>,
}

fn is_valid_step_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

fn has_non_empty_id(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|s| !s.is_empty())
}

fn parse_and_validate_recipe(raw: &Value) -> Result<RecipeSpec> {
    let spec: RecipeSpec = serde_json::from_value(raw.clone())
        .map_err(|e| MonarrError::Parse(format!("invalid recipe: {e}")))?;

    if spec.version != RECIPE_VERSION {
        return Err(MonarrError::Parse(format!(
            "unsupported recipe version: {}",
            spec.version
        )));
    }
    if !(MIN_STEPS..=MAX_STEPS).contains(&spec.steps.len()) {
        return Err(MonarrError::Parse(format!(
            "recipe must contain between {MIN_STEPS} and {MAX_STEPS} steps"
        )));
    }

    let last_idx = spec.steps.len() - 1;
    let mut index_by_id: HashMap<&str, usize> = HashMap::with_capacity(spec.steps.len());

    for (idx, step) in spec.steps.iter().enumerate() {
        let id = step.id();
        if !is_valid_step_id(id) {
            return Err(MonarrError::Parse(format!("invalid recipe step id: {id}")));
        }
        if index_by_id.contains_key(id) {
            return Err(MonarrError::Parse(format!(
                "duplicate recipe step id: {id}"
            )));
        }
        if idx < last_idx && step.is_dispatch() {
            return Err(MonarrError::Parse(
                "dispatch step must be the final step in recipe".into(),
            ));
        }
        if idx == last_idx && !step.is_dispatch() {
            return Err(MonarrError::Parse(
                "final step in recipe must be dispatch".into(),
            ));
        }

        let mut seen_deps: HashSet<&str> = HashSet::with_capacity(step.after().len());
        for dep in step.after() {
            if !seen_deps.insert(dep.as_str()) {
                return Err(MonarrError::Parse(format!(
                    "duplicate dependency '{dep}' in step '{id}'"
                )));
            }
            if !index_by_id.contains_key(dep.as_str()) {
                return Err(MonarrError::Parse(format!(
                    "step '{id}' references non-prior or unknown step '{dep}'"
                )));
            }
        }

        index_by_id.insert(id, idx);
    }

    // Every step must feed the final dispatch step (no orphan branches).
    let mut reachable = vec![false; spec.steps.len()];
    reachable[last_idx] = true;
    for idx in (0..spec.steps.len()).rev() {
        if !reachable[idx] {
            continue;
        }
        for dep in spec.steps[idx].after() {
            if let Some(&dep_idx) = index_by_id.get(dep.as_str()) {
                reachable[dep_idx] = true;
            }
        }
    }
    if reachable.iter().any(|seen| !*seen) {
        return Err(MonarrError::Parse(
            "recipe contains orphan steps that do not feed dispatch".into(),
        ));
    }

    Ok(spec)
}

fn has_claimed_state_value(state_val: &Value) -> bool {
    if let Ok(parsed) = serde_json::from_value::<RecipeState>(state_val.clone()) {
        return parsed
            .steps
            .iter()
            .any(|step| step.outcome == StepOutcome::Claimed);
    }
    state_val
        .get("steps")
        .and_then(Value::as_array)
        .is_some_and(|steps| {
            steps.iter().any(|step| {
                step.get("outcome")
                    .and_then(Value::as_str)
                    .is_some_and(|o| o.eq_ignore_ascii_case("claimed"))
            })
        })
}

fn detail_has_claimed_state(detail_json: &Value) -> bool {
    detail_json
        .get(RECIPE_STATE_KEY)
        .is_some_and(has_claimed_state_value)
}

fn evaluate_recipe(
    spec: &RecipeSpec,
    source_sha256: String,
    file_bytes: u64,
    actual_kind: MediaKind,
) -> (RecipeState, bool) {
    let mut outcomes: HashMap<&str, StepOutcome> = HashMap::with_capacity(spec.steps.len());
    let mut step_states = Vec::with_capacity(spec.steps.len());
    let mut dispatch_claimed = false;

    for step in &spec.steps {
        let deps_passed = step
            .after()
            .iter()
            .all(|dep| outcomes.get(dep.as_str()) == Some(&StepOutcome::Passed));

        let outcome = if !deps_passed {
            StepOutcome::Skipped
        } else {
            match step {
                RecipeStep::MinBytes { bytes, .. } => {
                    if file_bytes >= *bytes {
                        StepOutcome::Passed
                    } else {
                        StepOutcome::Failed
                    }
                }
                RecipeStep::MaxBytes { bytes, .. } => {
                    if file_bytes <= *bytes {
                        StepOutcome::Passed
                    } else {
                        StepOutcome::Failed
                    }
                }
                RecipeStep::MediaKind { kind, .. } => {
                    if kind.matches(actual_kind) {
                        StepOutcome::Passed
                    } else {
                        StepOutcome::Failed
                    }
                }
                RecipeStep::Dispatch { .. } => {
                    dispatch_claimed = true;
                    StepOutcome::Claimed
                }
            }
        };

        outcomes.insert(step.id(), outcome);
        step_states.push(StepState {
            id: step.id().to_string(),
            outcome,
        });
    }

    let state = RecipeState {
        version: RECIPE_VERSION,
        source_sha256,
        steps: step_states,
    };
    (state, dispatch_claimed)
}

fn validate_enqueue_scope(spec: &super::EnqueuePostprocessJob) -> Result<()> {
    let Some(scope) = RecipeModuleScope::parse(&spec.module_id) else {
        return Err(MonarrError::Policy(format!(
            "recipes are not supported for module '{}'",
            spec.module_id
        )));
    };
    let parsed_kind = super::parse_job_kind(spec.job_kind.as_str());
    if !scope.supports_job_kind(&parsed_kind) {
        return Err(MonarrError::Policy(format!(
            "recipes are not supported for module '{}' and job_kind '{}'",
            spec.module_id,
            spec.job_kind.as_str()
        )));
    }
    if !has_non_empty_id(spec.catalog_item_id.as_deref())
        || !has_non_empty_id(spec.media_file_id.as_deref())
    {
        return Err(MonarrError::Policy(
            "recipe jobs require both catalog_item_id and media_file_id".into(),
        ));
    }
    Ok(())
}

pub(super) fn validate_enqueue(spec: &super::EnqueuePostprocessJob) -> Result<()> {
    let Some(obj) = spec.detail_json.as_object() else {
        return Ok(());
    };
    if obj.contains_key(RECIPE_STATE_KEY) {
        return Err(MonarrError::Policy(
            "detail_json._recipe_state is reserved".into(),
        ));
    }
    for key in ["ffmpeg_bin", "ffprobe_bin", "media_roots"] {
        if obj.contains_key(key) {
            return Err(MonarrError::Policy(format!(
                "detail_json.{key} override is forbidden"
            )));
        }
    }
    if let Some(prov) = parse_provenance(&spec.detail_json)? {
        prov.validate_for_job(&spec.id, &spec.module_id, &spec.job_kind)?;
    }
    let Some(recipe_val) = obj.get(RECIPE_KEY) else {
        return Ok(());
    };
    validate_enqueue_scope(spec)?;
    parse_and_validate_recipe(recipe_val)?;
    Ok(())
}

pub(super) fn validate_enqueue_dependencies(
    conn: &Connection,
    spec: &super::EnqueuePostprocessJob,
) -> Result<()> {
    let Some(prov) = parse_provenance(&spec.detail_json)? else {
        return Ok(());
    };
    if prov.depends_on_job_ids.is_empty() {
        return Ok(());
    }

    let mut queue: VecDeque<(String, usize)> = prov
        .depends_on_job_ids
        .iter()
        .map(|id| (id.clone(), 1))
        .collect();
    let mut visited: HashSet<String> = HashSet::new();

    while let Some((dep_id, depth)) = queue.pop_front() {
        if dep_id == spec.id {
            return Err(MonarrError::Policy(format!(
                "circular stage dependency involving postprocess job '{}'",
                spec.id
            )));
        }
        if !visited.insert(dep_id.clone()) {
            continue;
        }
        let dep_detail_s: Option<String> = conn
            .query_row(
                "SELECT detail_json FROM postprocess_jobs WHERE id = ?1",
                params![dep_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let Some(dep_detail_s) = dep_detail_s else {
            continue;
        };
        let Ok(dep_detail) = serde_json::from_str::<Value>(&dep_detail_s) else {
            continue;
        };
        let Some(dep_prov) = parse_provenance(&dep_detail)? else {
            continue;
        };
        if depth == 1 {
            if let (Some(cur_stage), Some(dep_stage)) = (prov.stage, dep_prov.stage) {
                if !cur_stage.can_depend_on(dep_stage) {
                    return Err(MonarrError::Policy(format!(
                        "invalid stage ordering: '{}' cannot depend on '{}'",
                        cur_stage.as_str(),
                        dep_stage.as_str()
                    )));
                }
            }
        }
        if depth < MAX_DEPENDENCY_DEPTH {
            for next_id in dep_prov.depends_on_job_ids {
                if next_id == spec.id {
                    return Err(MonarrError::Policy(format!(
                        "circular stage dependency involving postprocess job '{}'",
                        spec.id
                    )));
                }
                queue.push_back((next_id, depth + 1));
            }
        }
    }
    Ok(())
}

pub(super) enum PreflightOutcome {
    Proceed {
        verified_source_sha256: Option<String>,
    },
    Defer {
        reason: String,
        retry_after: Duration,
    },
    Block {
        reason: String,
    },
}

fn check_dependencies_conn(
    conn: &Connection,
    job_id: &str,
    prov: &StageProvenance,
) -> Result<Option<PreflightOutcome>> {
    if prov.depends_on_job_ids.is_empty() {
        return Ok(None);
    }

    let mut queue: VecDeque<(String, usize)> = prov
        .depends_on_job_ids
        .iter()
        .map(|id| (id.clone(), 1))
        .collect();
    let mut visited: HashSet<String> = HashSet::new();
    let mut deferred_reasons: Vec<String> = Vec::new();

    while let Some((dep_id, depth)) = queue.pop_front() {
        if dep_id == job_id {
            return Ok(Some(PreflightOutcome::Block {
                reason: format!("circular stage dependency involving job '{job_id}'"),
            }));
        }
        if !visited.insert(dep_id.clone()) {
            continue;
        }
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT status, detail_json FROM postprocess_jobs WHERE id = ?1",
                params![dep_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let Some((raw_status, dep_detail_s)) = row else {
            return Ok(Some(PreflightOutcome::Block {
                reason: format!("missing prerequisite postprocess job '{dep_id}'"),
            }));
        };
        let dep_prov = serde_json::from_str::<Value>(&dep_detail_s)
            .ok()
            .and_then(|v| parse_provenance(&v).ok().flatten());

        if depth == 1 {
            if let (Some(cur_stage), Some(dep_stage)) =
                (prov.stage, dep_prov.as_ref().and_then(|p| p.stage))
            {
                if !cur_stage.can_depend_on(dep_stage) {
                    return Ok(Some(PreflightOutcome::Block {
                        reason: format!(
                            "invalid stage ordering: '{}' cannot depend on '{}'",
                            cur_stage.as_str(),
                            dep_stage.as_str()
                        ),
                    }));
                }
            }
            match super::PostProcessJobStatus::parse(&raw_status) {
                super::PostProcessJobStatus::Succeeded => {}
                super::PostProcessJobStatus::Planned
                | super::PostProcessJobStatus::Queued
                | super::PostProcessJobStatus::Running
                | super::PostProcessJobStatus::RetryWait => {
                    deferred_reasons.push(format!(
                        "waiting on prerequisite job '{dep_id}' (status={raw_status})"
                    ));
                }
                super::PostProcessJobStatus::DeadLetter
                | super::PostProcessJobStatus::Blocked
                | super::PostProcessJobStatus::Cancelled => {
                    return Ok(Some(PreflightOutcome::Block {
                        reason: format!(
                            "prerequisite job '{dep_id}' terminated with status '{raw_status}'"
                        ),
                    }));
                }
            }
        }

        if let Some(dp) = dep_prov {
            if depth >= MAX_DEPENDENCY_DEPTH && !dp.depends_on_job_ids.is_empty() {
                return Ok(Some(PreflightOutcome::Block {
                    reason: format!("stage dependency chain exceeds {MAX_DEPENDENCY_DEPTH} hops"),
                }));
            }
            for next_id in dp.depends_on_job_ids {
                if next_id == job_id {
                    return Ok(Some(PreflightOutcome::Block {
                        reason: format!("circular stage dependency involving job '{job_id}'"),
                    }));
                }
                queue.push_back((next_id, depth + 1));
            }
        }
    }

    if !deferred_reasons.is_empty() {
        return Ok(Some(PreflightOutcome::Defer {
            reason: deferred_reasons.join("; "),
            retry_after: Duration::from_secs(DEPENDENCY_DEFER_SECS),
        }));
    }

    Ok(None)
}

async fn verify_non_recipe_input_digest(
    ctx: &super::JobContext,
    job: &super::PostProcessJobRecord,
    raw_digest: &str,
) -> Result<PreflightOutcome> {
    let Some(expected_hex) = normalize_sha256_digest(raw_digest) else {
        return Ok(PreflightOutcome::Block {
            reason: "invalid input_manifest_digest format for media_file_id".into(),
        });
    };
    let Some(media_file_id) = job
        .media_file_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(PreflightOutcome::Proceed {
            verified_source_sha256: None,
        });
    };
    let Some((verified_file, revision)) =
        ctx.db.verified_media_file_revision(media_file_id).await?
    else {
        return Ok(PreflightOutcome::Block {
            reason: "media file revision unavailable for input_manifest_digest check".into(),
        });
    };
    if let Some(cat_id) = job
        .catalog_item_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if verified_file.catalog_item_id != cat_id {
            return Ok(PreflightOutcome::Block {
                reason: "media file catalog item mismatch for input_manifest_digest check".into(),
            });
        }
    }
    if revision.sha256() != expected_hex {
        return Ok(PreflightOutcome::Block {
            reason: "input_manifest_digest does not match active media_file_revisions".into(),
        });
    }
    Ok(PreflightOutcome::Proceed {
        verified_source_sha256: Some(expected_hex),
    })
}

pub(super) async fn preflight(
    ctx: &super::JobContext,
    job: &super::PostProcessJobRecord,
) -> Result<PreflightOutcome> {
    if ctx.cancel.is_cancelled() || !ctx.is_module_enabled() {
        return Err(MonarrError::Policy(
            "module disabled or cancelled before recipe preflight".into(),
        ));
    }

    let Some(detail_obj) = job.detail_json.as_object() else {
        return Ok(PreflightOutcome::Proceed {
            verified_source_sha256: None,
        });
    };

    let provenance = match parse_provenance(&job.detail_json) {
        Ok(p) => p,
        Err(e) => {
            return Ok(PreflightOutcome::Block {
                reason: e.to_string(),
            });
        }
    };

    if let Some(ref prov) = provenance {
        if let Err(e) = prov.validate_for_job(&job.id, &job.module_id, &job.parsed_kind()) {
            return Ok(PreflightOutcome::Block {
                reason: e.to_string(),
            });
        }
        let job_id_q = job.id.clone();
        let prov_q = prov.clone();
        let dep_decision = ctx
            .db
            .with_conn(move |conn| check_dependencies_conn(conn, &job_id_q, &prov_q))
            .await?;
        if let Some(outcome) = dep_decision {
            return Ok(outcome);
        }
    }

    if let Some(existing_state) = detail_obj.get(RECIPE_STATE_KEY) {
        if has_claimed_state_value(existing_state) {
            return Ok(PreflightOutcome::Block {
                reason: "recipe already claimed by another attempt".into(),
            });
        }
        let parsed_state: RecipeState = serde_json::from_value(existing_state.clone())
            .map_err(|e| MonarrError::Policy(format!("invalid _recipe_state: {e}")))?;
        if parsed_state.version != RECIPE_VERSION {
            return Err(MonarrError::Policy(
                "unsupported _recipe_state version".into(),
            ));
        }
    }

    let Some(recipe_val) = detail_obj.get(RECIPE_KEY) else {
        if let Some(digest) = provenance
            .as_ref()
            .and_then(|p| p.input_manifest_digest.as_deref())
        {
            return verify_non_recipe_input_digest(ctx, job, digest).await;
        }
        return Ok(PreflightOutcome::Proceed {
            verified_source_sha256: None,
        });
    };

    if job.dry_run {
        return Ok(PreflightOutcome::Block {
            reason: "cannot execute dry-run recipe job".into(),
        });
    }

    let Some(scope) = RecipeModuleScope::parse(&job.module_id) else {
        return Err(MonarrError::Policy(format!(
            "recipe job outside supported module scope '{}'",
            job.module_id
        )));
    };
    if !scope.supports_job_kind(&job.parsed_kind()) {
        return Err(MonarrError::Policy(format!(
            "recipe job_kind '{}' unsupported for module '{}'",
            job.job_kind, job.module_id
        )));
    }

    let Some(catalog_item_id) = job
        .catalog_item_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return Err(MonarrError::Policy(
            "recipe job missing catalog_item_id".into(),
        ));
    };
    let Some(media_file_id) = job
        .media_file_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return Err(MonarrError::Policy(
            "recipe job missing media_file_id".into(),
        ));
    };

    let spec = parse_and_validate_recipe(recipe_val)?;

    let Some((verified_file, revision)) =
        ctx.db.verified_media_file_revision(&media_file_id).await?
    else {
        return Ok(PreflightOutcome::Block {
            reason: "media file revision unavailable before recipe evaluation".into(),
        });
    };
    if verified_file.catalog_item_id != catalog_item_id {
        return Ok(PreflightOutcome::Block {
            reason: "media file catalog item mismatch".into(),
        });
    }

    let cat_id_q = catalog_item_id.clone();
    let mf_id_q = media_file_id.clone();
    let meta = ctx
        .db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT c.kind, r.sha256, lower(hex(r.sha256))
                 FROM media_files f
                 JOIN catalog_items c ON c.id = f.catalog_item_id
                 JOIN media_file_revisions r ON r.media_file_id = f.id
                 WHERE f.id = ?1 AND f.catalog_item_id = ?2
                   AND f.superseded = 0 AND NOT monarr_restricted_kind(c.kind)",
                params![mf_id_q, cat_id_q],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

    let Some((raw_kind, captured_sha256, captured_sha256_hex)) = meta else {
        return Ok(PreflightOutcome::Block {
            reason: "media file revision missing or restricted".into(),
        });
    };
    let Some(actual_kind) = MediaKind::parse(&raw_kind)
        .filter(|k| matches!(k, MediaKind::Tv | MediaKind::Movie | MediaKind::ChannelFeed))
    else {
        return Ok(PreflightOutcome::Block {
            reason: "unsupported catalog media_kind for recipe".into(),
        });
    };

    revision.check_current(&verified_file)?;
    let source_sha256 = revision.sha256();
    if source_sha256 != captured_sha256_hex {
        return Ok(PreflightOutcome::Block {
            reason: "on-disk media revision does not match database sha256".into(),
        });
    }

    if let Some(expected_digest) = provenance
        .as_ref()
        .and_then(|p| p.input_manifest_digest.as_deref())
    {
        if normalize_sha256_digest(expected_digest).as_deref() != Some(source_sha256.as_str()) {
            return Ok(PreflightOutcome::Block {
                reason: "input_manifest_digest mismatch before recipe evaluation".into(),
            });
        }
    }

    let (state, dispatch_claimed) = evaluate_recipe(
        &spec,
        source_sha256.clone(),
        verified_file.size_bytes,
        actual_kind,
    );
    let state_val = serde_json::to_value(&state)
        .map_err(|e| MonarrError::Internal(format!("serialize _recipe_state failed: {e}")))?;

    let mut updated_map: Map<String, Value> = detail_obj.clone();
    updated_map.insert(RECIPE_STATE_KEY.to_string(), state_val);
    let updated_detail_s = serde_json::to_string(&Value::Object(updated_map))
        .map_err(|e| MonarrError::Internal(format!("serialize detail_json failed: {e}")))?;

    let job_id = job.id.clone();
    let lease_owner = ctx.lease_owner.clone();
    let expected_module_id = job.module_id.clone();
    let expected_job_kind = job.job_kind.clone();
    let original_detail_json = job.detail_json.clone();

    ctx.install_in_claim(move |tx| {
        let rev_match: Option<(String, Vec<u8>)> = tx
            .query_row(
                "SELECT c.kind, r.sha256
                 FROM media_files f
                 JOIN catalog_items c ON c.id = f.catalog_item_id
                 JOIN media_file_revisions r ON r.media_file_id = f.id
                 WHERE f.id = ?1 AND f.catalog_item_id = ?2
                   AND f.superseded = 0 AND NOT monarr_restricted_kind(c.kind)",
                params![media_file_id, catalog_item_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let Some((current_raw_kind, current_sha256)) = rev_match else {
            return Err(MonarrError::Policy(
                "media file revision unavailable during recipe persist".into(),
            ));
        };
        if current_sha256 != captured_sha256
            || MediaKind::parse(&current_raw_kind) != Some(actual_kind)
        {
            return Err(MonarrError::Policy(
                "media file revision changed during recipe persist".into(),
            ));
        }

        type ClaimedJobRow = (String, Option<String>, Option<String>, String, String);
        let job_row: Option<ClaimedJobRow> = tx
            .query_row(
                "SELECT module_id, catalog_item_id, media_file_id, job_kind, detail_json
                 FROM postprocess_jobs
                 WHERE id = ?1 AND status = 'running' AND lease_owner = ?2 AND dry_run = 0
                   AND julianday(lease_expires_at) > julianday('now')",
                params![job_id, lease_owner],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let Some((row_mod, row_cat, row_mf, row_kind, row_detail_s)) = job_row else {
            return Err(MonarrError::Policy("postprocess job lost its claim".into()));
        };

        if row_mod != expected_module_id
            || RecipeModuleScope::parse(&row_mod) != Some(scope)
            || row_cat.as_deref() != Some(catalog_item_id.as_str())
            || row_mf.as_deref() != Some(media_file_id.as_str())
            || row_kind != expected_job_kind
            || !scope.supports_job_kind(&super::parse_job_kind(&row_kind))
        {
            return Err(MonarrError::Policy(
                "postprocess job target mutated before recipe persist".into(),
            ));
        }

        let current_detail: Value = serde_json::from_str(&row_detail_s)
            .map_err(|e| MonarrError::Policy(format!("invalid persisted detail_json: {e}")))?;
        if detail_has_claimed_state(&current_detail) {
            return Err(MonarrError::Policy(
                "recipe already claimed by another attempt".into(),
            ));
        }
        if current_detail != original_detail_json {
            return Err(MonarrError::Policy(
                "job payload mutated before recipe persist".into(),
            ));
        }

        let now_s = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        let changed = tx
            .execute(
                "UPDATE postprocess_jobs
                 SET detail_json = ?2, updated_at = ?3
                 WHERE id = ?1 AND lease_owner = ?4 AND status = 'running'",
                params![job_id, updated_detail_s, now_s, lease_owner],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if changed != 1 {
            return Err(MonarrError::Policy(
                "failed to persist _recipe_state under claim".into(),
            ));
        }
        Ok(())
    })
    .await?;

    if dispatch_claimed {
        Ok(PreflightOutcome::Proceed {
            verified_source_sha256: Some(source_sha256),
        })
    } else {
        Ok(PreflightOutcome::Block {
            reason: "recipe preflight blocked execution".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_recipe_json() -> Value {
        json!({
            "version": 1,
            "steps": [
                {"id": "min", "op": "min_bytes", "bytes": 10, "after": []},
                {"id": "max", "op": "max_bytes", "bytes": 5000, "after": []},
                {"id": "kind", "op": "media_kind", "kind": "tv", "after": ["min"]},
                {"id": "run", "op": "dispatch", "after": ["max", "kind"]}
            ]
        })
    }

    fn base_enqueue_spec() -> super::super::EnqueuePostprocessJob {
        let mut spec = super::super::EnqueuePostprocessJob::new(
            "job-recipe-1",
            "subtitles",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        spec.catalog_item_id = Some("cat-1".to_string());
        spec.media_file_id = Some("mf-1".to_string());
        spec
    }

    #[test]
    fn validate_enqueue_allows_non_recipe_and_rejects_reserved_state() {
        let mut non_recipe = super::super::EnqueuePostprocessJob::new(
            "job-plain",
            "collections",
            PostProcessJobKind::KometaCollectionSync,
            false,
        );
        assert!(validate_enqueue(&non_recipe).is_ok());

        non_recipe.detail_json = json!({"_recipe_state": {"version": 1}});
        assert!(validate_enqueue(&non_recipe).is_err());

        let mut with_both = base_enqueue_spec();
        with_both.detail_json = json!({
            "recipe": sample_recipe_json(),
            "_recipe_state": {"version": 1, "source_sha256": "abc", "steps": []}
        });
        assert!(validate_enqueue(&with_both).is_err());
    }

    #[test]
    fn validate_enqueue_enforces_scope_and_required_ids() {
        let mut wrong_mod = base_enqueue_spec();
        wrong_mod.module_id = "transcode".to_string();
        wrong_mod.detail_json = json!({"recipe": sample_recipe_json()});
        assert!(validate_enqueue(&wrong_mod).is_err());

        let mut wrong_kind = base_enqueue_spec();
        wrong_kind.job_kind = PostProcessJobKind::SubtitleUpgradeSweep;
        wrong_kind.detail_json = json!({"recipe": sample_recipe_json()});
        assert!(validate_enqueue(&wrong_kind).is_err());

        let mut missing_cat = base_enqueue_spec();
        missing_cat.catalog_item_id = None;
        missing_cat.detail_json = json!({"recipe": sample_recipe_json()});
        assert!(validate_enqueue(&missing_cat).is_err());

        let mut missing_mf = base_enqueue_spec();
        missing_mf.media_file_id = Some("  ".to_string());
        missing_mf.detail_json = json!({"recipe": sample_recipe_json()});
        assert!(validate_enqueue(&missing_mf).is_err());

        let mut valid_fetch = base_enqueue_spec();
        valid_fetch.job_kind = PostProcessJobKind::SubtitleFetch;
        valid_fetch.detail_json = json!({"recipe": sample_recipe_json()});
        assert!(validate_enqueue(&valid_fetch).is_ok());
    }

    #[test]
    fn validate_enqueue_rejects_invalid_dags_and_unknown_fields() {
        let invalid_cases = vec![
            json!({
                "version": 2,
                "steps": [
                    {"id": "min", "op": "min_bytes", "bytes": 10, "after": []},
                    {"id": "run", "op": "dispatch", "after": ["min"]}
                ]
            }),
            json!({
                "version": 1,
                "extra": true,
                "steps": [
                    {"id": "min", "op": "min_bytes", "bytes": 10, "after": []},
                    {"id": "run", "op": "dispatch", "after": ["min"]}
                ]
            }),
            json!({
                "version": 1,
                "steps": [
                    {"id": "run", "op": "dispatch", "after": []}
                ]
            }),
            json!({
                "version": 1,
                "steps": [
                    {"id": "BadId", "op": "min_bytes", "bytes": 10, "after": []},
                    {"id": "run", "op": "dispatch", "after": ["BadId"]}
                ]
            }),
            json!({
                "version": 1,
                "steps": [
                    {"id": "dup", "op": "min_bytes", "bytes": 10, "after": []},
                    {"id": "dup", "op": "max_bytes", "bytes": 5000, "after": []},
                    {"id": "run", "op": "dispatch", "after": ["dup"]}
                ]
            }),
            json!({
                "version": 1,
                "steps": [
                    {"id": "a", "op": "min_bytes", "bytes": 10, "after": ["b"]},
                    {"id": "b", "op": "max_bytes", "bytes": 5000, "after": []},
                    {"id": "run", "op": "dispatch", "after": ["a", "b"]}
                ]
            }),
            json!({
                "version": 1,
                "steps": [
                    {"id": "a", "op": "min_bytes", "bytes": 10, "after": []},
                    {"id": "run", "op": "dispatch", "after": ["a", "a"]}
                ]
            }),
            json!({
                "version": 1,
                "steps": [
                    {"id": "min", "op": "min_bytes", "bytes": 10, "after": []},
                    {"id": "orphan", "op": "max_bytes", "bytes": 5000, "after": []},
                    {"id": "run", "op": "dispatch", "after": ["min"]}
                ]
            }),
            json!({
                "version": 1,
                "steps": [
                    {"id": "min", "op": "min_bytes", "bytes": 10, "after": []},
                    {"id": "run", "op": "dispatch", "after": ["min"], "cmd": "sh"}
                ]
            }),
            json!({
                "version": 1,
                "steps": [
                    {"id": "kind", "op": "media_kind", "kind": "adult", "after": []},
                    {"id": "run", "op": "dispatch", "after": ["kind"]}
                ]
            }),
        ];

        for recipe in invalid_cases {
            let mut spec = base_enqueue_spec();
            spec.detail_json = json!({"recipe": recipe});
            assert!(validate_enqueue(&spec).is_err());
        }
    }

    #[test]
    fn evaluate_recipe_runs_independent_branches_and_blocks_dependents() {
        let spec = parse_and_validate_recipe(&sample_recipe_json()).expect("valid recipe");
        let sha = "deadbeef".to_string();

        let (pass_state, pass_claimed) = evaluate_recipe(&spec, sha.clone(), 100, MediaKind::Tv);
        assert!(pass_claimed);
        assert_eq!(
            pass_state.steps,
            vec![
                StepState {
                    id: "min".into(),
                    outcome: StepOutcome::Passed
                },
                StepState {
                    id: "max".into(),
                    outcome: StepOutcome::Passed
                },
                StepState {
                    id: "kind".into(),
                    outcome: StepOutcome::Passed
                },
                StepState {
                    id: "run".into(),
                    outcome: StepOutcome::Claimed
                },
            ]
        );

        // min fails -> kind (dependent on min) is skipped, max (independent) still runs & passes, run is skipped.
        let (fail_min_state, fail_min_claimed) = evaluate_recipe(&spec, sha, 5, MediaKind::Tv);
        assert!(!fail_min_claimed);
        assert_eq!(
            fail_min_state.steps,
            vec![
                StepState {
                    id: "min".into(),
                    outcome: StepOutcome::Failed
                },
                StepState {
                    id: "max".into(),
                    outcome: StepOutcome::Passed
                },
                StepState {
                    id: "kind".into(),
                    outcome: StepOutcome::Skipped
                },
                StepState {
                    id: "run".into(),
                    outcome: StepOutcome::Skipped
                },
            ]
        );
    }

    #[test]
    fn has_claimed_state_protects_prior_claim_even_if_payload_mutated() {
        let detail = json!({
            "recipe": {"mutated": true},
            "_recipe_state": {
                "version": 1,
                "source_sha256": "different_sha",
                "steps": [
                    {"id": "min", "outcome": "passed"},
                    {"id": "run", "outcome": "claimed"}
                ]
            }
        });
        assert!(detail_has_claimed_state(&detail));
    }

    #[tokio::test]
    async fn preflight_records_media_file_revision_sha256_in_recipe_state() -> Result<()> {
        struct NoopSubtitleHandler;

        #[super::super::async_trait]
        impl super::super::PostProcessJobHandler for NoopSubtitleHandler {
            fn module_id(&self) -> &'static str {
                "subtitles"
            }

            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_sync"]
            }

            async fn execute(
                &self,
                _ctx: &super::super::JobContext,
                _job: &super::super::PostProcessJobRecord,
            ) -> super::super::JobOutcome {
                super::super::JobOutcome::Succeeded {
                    result_json: json!({"dispatched": true}),
                }
            }
        }

        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("recipe_rev_proof.db"))?;
        let path = dir.path().join("episode.mkv");
        std::fs::write(&path, b"actual media file bytes for revision proof")?;

        let now = Utc::now();
        let item = monarr_core::CatalogItem {
            id: "tv-rev-1".into(),
            kind: MediaKind::Tv,
            title: "Title tv-rev-1".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let file = monarr_db::MediaFileEntry::discovered(
            "tv-rev-1",
            path.clone(),
            &std::fs::metadata(&path)?,
        );
        db.register_discovered_media(&[item], vec![file.clone()])
            .await?;
        let expected_sha256 = Database::capture_media_revision(&file).await?.sha256();

        let worker = super::super::PostProcessWorker::new(
            db.clone(),
            super::super::PostProcessWorkerConfig::default(),
            super::super::SharedAdmissionController::detect(),
            super::super::ContainerMemoryBudget::from_cgroup_limit(None),
        );
        worker.register_handler(std::sync::Arc::new(NoopSubtitleHandler));

        let mut spec = base_enqueue_spec();
        spec.id = "job-recipe-rev-proof".into();
        spec.catalog_item_id = Some("tv-rev-1".into());
        spec.media_file_id = Some(file.id.clone());
        spec.detail_json = json!({ "recipe": sample_recipe_json() });
        worker.enqueue(&spec).await?;

        let cancel = super::super::CancellationToken::new();
        assert!(worker.process_once(&cancel).await?);

        let job = super::super::get_postprocess_job(&db, "job-recipe-rev-proof")
            .await?
            .expect("recipe job exists");
        assert_eq!(
            job.detail_json["_recipe_state"]["source_sha256"].as_str(),
            Some(expected_sha256.as_str())
        );
        Ok(())
    }

    #[test]
    fn validate_enqueue_supports_generalized_modules_and_rejects_cross_module_mismatches() {
        let valid_cases = [
            ("subtitles", PostProcessJobKind::SubtitleSync),
            ("subtitles", PostProcessJobKind::SubtitleFetch),
            ("transcode", PostProcessJobKind::Transcode),
            (
                "transcode",
                PostProcessJobKind::Custom("media_transcode".into()),
            ),
            ("integrity", PostProcessJobKind::IntegrityCheck),
            (
                "integrity",
                PostProcessJobKind::Custom("media_audit".into()),
            ),
            ("collections", PostProcessJobKind::KometaCollectionSync),
            ("collections", PostProcessJobKind::KometaOverlayRender),
            ("feeds", PostProcessJobKind::FeedArtworkFetch),
            ("feeds", PostProcessJobKind::FeedMediainfoProbe),
            ("media_feeds", PostProcessJobKind::FeedNfoWrite),
            ("media_feeds", PostProcessJobKind::RssEnclosureDownload),
        ];

        for (idx, (module_id, kind)) in valid_cases.into_iter().enumerate() {
            let mut spec = super::super::EnqueuePostprocessJob::new(
                format!("job-valid-{idx}"),
                module_id,
                kind,
                false,
            );
            spec.catalog_item_id = Some("cat-1".into());
            spec.media_file_id = Some("mf-1".into());
            spec.detail_json = json!({ "recipe": sample_recipe_json() });
            assert!(
                validate_enqueue(&spec).is_ok(),
                "expected valid scope for {module_id}"
            );
        }

        let invalid_cases = [
            ("transcode", PostProcessJobKind::IntegrityCheck),
            ("integrity", PostProcessJobKind::Transcode),
            ("collections", PostProcessJobKind::FeedArtworkFetch),
            ("feeds", PostProcessJobKind::KometaCollectionSync),
            ("subtitles", PostProcessJobKind::Transcode),
            ("usenet", PostProcessJobKind::Transcode),
        ];
        for (idx, (module_id, kind)) in invalid_cases.into_iter().enumerate() {
            let mut spec = super::super::EnqueuePostprocessJob::new(
                format!("job-bad-{idx}"),
                module_id,
                kind,
                false,
            );
            spec.catalog_item_id = Some("cat-1".into());
            spec.media_file_id = Some("mf-1".into());
            spec.detail_json = json!({ "recipe": sample_recipe_json() });
            assert!(
                validate_enqueue(&spec).is_err(),
                "expected cross-module mismatch rejection for {module_id}"
            );
        }
    }

    #[test]
    fn stage_provenance_and_output_manifest_validation_rejects_bad_inputs() {
        let valid_manifest = OutputManifest {
            version: 1,
            manifest_digest: Some("sha256:0123456789abcdef".into()),
            outputs: vec![OutputManifestEntry {
                slot: "main".into(),
                relative_path: "Season 01/Episode 01.mkv".into(),
                sha256: Some("a".repeat(64)),
                size_bytes: Some(1024),
                media_file_id: Some("mf-1".into()),
            }],
        };
        let prov = StageProvenance::new()
            .with_effect_id("eff-1")
            .with_policy_revision("pol-rev-1")
            .with_input_manifest_digest("b".repeat(64))
            .with_target_slot("slot-1")
            .with_worker_capability("ffmpeg_hevc")
            .with_lease_revision(3)
            .with_stage(PostProcessStage::Transcode)
            .with_depends_on(["job-probe-1"])
            .with_output_manifest(valid_manifest);
        assert!(prov.validate().is_ok());

        // Self-dependency rejected.
        assert!(prov
            .validate_for_job("job-probe-1", "transcode", &PostProcessJobKind::Transcode)
            .is_err());

        // Stage incompatible with module/job_kind rejected.
        let bad_stage = StageProvenance::new().with_stage(PostProcessStage::Subtitle);
        assert!(bad_stage
            .validate_for_job("job-x", "transcode", &PostProcessJobKind::Transcode)
            .is_err());

        // Traversal in output_manifest rejected.
        let bad_manifest = OutputManifest {
            version: 1,
            manifest_digest: None,
            outputs: vec![OutputManifestEntry {
                slot: "main".into(),
                relative_path: "../escape.mkv".into(),
                sha256: None,
                size_bytes: None,
                media_file_id: None,
            }],
        };
        assert!(bad_manifest.validate().is_err());

        // Duplicate dependency rejected.
        let dup_dep = StageProvenance::new().with_depends_on(["a", "a"]);
        assert!(dup_dep.validate().is_err());
    }

    #[test]
    fn swarm_ingest_stage_depends_strictly_on_import_or_probe() {
        assert!(PostProcessStage::SwarmIngest.can_depend_on(PostProcessStage::Import));
        assert!(PostProcessStage::SwarmIngest.can_depend_on(PostProcessStage::Probe));
        assert!(!PostProcessStage::SwarmIngest.can_depend_on(PostProcessStage::Extract));
        assert!(!PostProcessStage::SwarmIngest.can_depend_on(PostProcessStage::Transcode));
        assert!(!PostProcessStage::SwarmIngest.can_depend_on(PostProcessStage::Subtitle));
        assert!(!PostProcessStage::SwarmIngest.can_depend_on(PostProcessStage::Integrity));
        assert!(!PostProcessStage::SwarmIngest.can_depend_on(PostProcessStage::Collections));
        assert!(!PostProcessStage::SwarmIngest.can_depend_on(PostProcessStage::Feeds));
        assert!(!PostProcessStage::SwarmIngest.can_depend_on(PostProcessStage::SwarmIngest));

        let valid = StageProvenance::new().with_stage(PostProcessStage::SwarmIngest);
        assert!(valid
            .validate_for_job("job-sw-1", "swarm", &PostProcessJobKind::SwarmIngest)
            .is_ok());
        assert!(valid
            .validate_for_job("job-sw-2", "monarr-swarm", &PostProcessJobKind::SwarmIngest)
            .is_ok());
        assert!(valid
            .validate_for_job("job-sw-3", "transcode", &PostProcessJobKind::SwarmIngest)
            .is_err());
        assert!(valid
            .validate_for_job("job-sw-4", "swarm", &PostProcessJobKind::Transcode)
            .is_err());
        let bad_import = StageProvenance::new().with_stage(PostProcessStage::Import);
        assert!(bad_import
            .validate_for_job("job-sw-5", "swarm", &PostProcessJobKind::SwarmIngest)
            .is_err());
    }
}
