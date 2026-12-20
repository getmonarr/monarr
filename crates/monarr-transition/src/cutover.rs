use crate::eligibility::instance_blockers;
use crate::fence::{
    collect_protected_resources, compute_plan_digest, evaluate_cutover_exclusivity,
    ExclusivityCheckInput, FenceEvidenceInput, FenceFingerprints, FencedCutoverPlan,
};
use crate::plan::{catalog_proxy_snippets, module_config_key};
use crate::types::{
    CutoverDomain, CutoverOptions, CutoverPatchPlan, CutoverRequest, DiscoveryReport, ModuleId,
    MonarrLiveSnapshot, ParityScorecard, TopologyReport, TransitionPlan,
};
use chrono::Utc;
use monarr_core::ModuleDescriptor;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

/// Plan local settings only. Discovered services have no retirement evidence.
pub fn build_cutover_patch(discovery: &DiscoveryReport, req: &CutoverRequest) -> CutoverPatchPlan {
    build_cutover_patch_with_options(discovery, req, &CutoverOptions::default())
}

/// Plan a fenced cutover by combining protected-resource patch planning, exclusivity
/// evaluation over `(instance, canonical_root, category, effect)`, and independent
/// observer fence verification.
#[allow(clippy::too_many_arguments)]
pub fn build_fenced_cutover_plan(
    discovery: &DiscoveryReport,
    topology: &TopologyReport,
    transition_plan: Option<&TransitionPlan>,
    req: &CutoverRequest,
    opts: &CutoverOptions,
    modules: &[ModuleDescriptor],
    scorecard: &ParityScorecard,
    live_snapshot: &MonarrLiveSnapshot,
    fence_evidence: Option<&FenceEvidenceInput>,
    previous_fingerprints: Option<&FenceFingerprints>,
    current_fingerprints: &FenceFingerprints,
    expected_generation: Option<u64>,
) -> FencedCutoverPlan {
    let mut cut_plan = build_cutover_patch_with_options(discovery, req, opts);
    let graph = collect_protected_resources(discovery, topology);
    let plan_digest = compute_plan_digest(&cut_plan, transition_plan, &graph);
    let mut fps = current_fingerprints.clone();
    if fps.plan_digest.is_empty() {
        fps.plan_digest = plan_digest;
    }
    let verdict = evaluate_cutover_exclusivity(&ExclusivityCheckInput {
        discovery,
        topology,
        cut_plan: &cut_plan,
        modules,
        scorecard,
        live_snapshot,
        fence_evidence,
        previous_fingerprints,
        current_fingerprints: &fps,
        expected_generation,
        now: Utc::now(),
    });
    if !verdict.allowed {
        for blocker in &verdict.blockers {
            if !cut_plan.warnings.contains(blocker) {
                cut_plan.warnings.push(blocker.clone());
            }
        }
    }
    FencedCutoverPlan { cut_plan, verdict }
}

fn required_module(domain: CutoverDomain) -> Option<ModuleId> {
    use CutoverDomain::*;
    Some(match domain {
        Tv => ModuleId::MediaTv,
        Movies => ModuleId::MediaMovies,
        Music | Books | Transfers => return None,
        Subtitles => ModuleId::MediaSubtitles,
        Indexers => ModuleId::Indexers,
        Racer => ModuleId::Racer,
        CrossSeed => ModuleId::CrossSeed,
        Requests => ModuleId::Requests,
        Retention => ModuleId::Retention,
        CompatShims => ModuleId::Web,
        Plex => ModuleId::Plex,
        LiveTv => ModuleId::LiveTv,
    })
}

pub fn build_cutover_patch_with_options(
    discovery: &DiscoveryReport,
    req: &CutoverRequest,
    opts: &CutoverOptions,
) -> CutoverPatchPlan {
    let available = |m: ModuleId| {
        opts.compiled_modules
            .as_ref()
            .is_none_or(|ids| ids.contains(&m))
    };
    let mut requested: BTreeSet<_> = req.domains.iter().copied().collect();
    if requested.is_empty() {
        requested.extend(
            discovery
                .apps
                .iter()
                .filter_map(|a| a.kind.cutover_domain()),
        );
    }
    let mut domains = Vec::new();
    let mut skipped = BTreeSet::new();
    let mut warnings = Vec::new();
    let mut compat = Vec::new();
    for domain in requested.iter().copied() {
        let name = domain.as_str();
        if let Some(module) = required_module(domain) {
            if !available(module) {
                skipped.insert(module);
                warnings.push(format!(
                    "Skipped {name} because {} is absent from this build",
                    module.as_str()
                ));
                continue;
            }
        }
        if domain == CutoverDomain::CompatShims {
            continue;
        }
        let mut instances = discovery
            .apps
            .iter()
            .filter(|a| a.kind.cutover_domain() == Some(domain))
            .peekable();
        if instances.peek().is_none() {
            warnings.push(format!(
                "Skipped {name} because no matching source was discovered"
            ));
            continue;
        }
        let mut eligible = true;
        for app in instances {
            for reason in instance_blockers(discovery, app) {
                warnings.push(format!("Skipped {name} for {} because {reason}", app.id));
                eligible = false;
            }
        }
        if eligible {
            domains.push(domain);
        }
    }
    let explicit_compat = requested.contains(&CutoverDomain::CompatShims);
    if explicit_compat || req.enable_compat_shims {
        for family in [CutoverDomain::Tv, CutoverDomain::Movies] {
            let scoped = domains.contains(&family)
                || (explicit_compat
                    && requested.len() == 1
                    && discovery.apps.iter().any(|a| {
                        a.kind.cutover_domain() == Some(family)
                            && instance_blockers(discovery, a).is_empty()
                    }));
            if !scoped {
                continue;
            }
            for m in [
                ModuleId::Web,
                required_module(family).expect("catalog module"),
            ] {
                if !available(m) {
                    skipped.insert(m);
                }
            }
            if available(ModuleId::Web) && required_module(family).is_some_and(available) {
                compat.push(family);
            }
        }
        if !compat.is_empty() && explicit_compat {
            domains.push(CutoverDomain::CompatShims);
        } else if compat.is_empty() && explicit_compat {
            warnings.push("No eligible catalog and web module for compatibility routes".into());
        }
    }
    if domains.is_empty() {
        warnings.push("No eligible local changes in this selection".into());
    }
    warnings.push("Keep upstream services in place until consumer and handback checks pass".into());
    let mut patch = Map::new();
    let mut modules_obj = Map::new();
    let mut media_obj = Map::new();
    let mut arr_obj = Map::new();
    let mut web_obj = Map::new();
    let mut enable_modules: BTreeSet<ModuleId> = BTreeSet::new();

    for &domain in &domains {
        if let Some(id) = required_module(domain) {
            enable_modules.insert(id);
            modules_obj.insert(module_config_key(id).into(), json!(true));
        }
        match domain {
            CutoverDomain::Tv | CutoverDomain::Movies => {
                let prefix = if domain == CutoverDomain::Tv {
                    "tv"
                } else {
                    "movie"
                };
                media_obj.insert(format!("{prefix}_automation_enabled"), json!(true));
                media_obj.insert(format!("{prefix}_automation_dry_run"), json!(false));
                // auto_import_on_complete is global and cannot be granted by one domain.
            }
            CutoverDomain::Racer => {
                patch.insert("racer".into(), json!({ "listen_only": false }));
            }
            CutoverDomain::CrossSeed => {
                patch.insert(
                    "crossseed".into(),
                    json!({ "enabled_on_complete": true, "dry_run": false }),
                );
            }
            CutoverDomain::Retention => {
                arr_obj.insert("retention".into(), json!({ "dry_run": true }));
            }
            _ => {}
        }
    }
    if compat.contains(&CutoverDomain::Tv) {
        web_obj.insert("enable_sonarr_compat".into(), json!(true));
    }
    if compat.contains(&CutoverDomain::Movies) {
        web_obj.insert("enable_radarr_compat".into(), json!(true));
    }
    if !modules_obj.is_empty() {
        patch.insert("modules".into(), Value::Object(modules_obj));
    }
    if !media_obj.is_empty() {
        patch.insert("media".into(), Value::Object(media_obj));
    }
    if !arr_obj.is_empty() {
        patch.insert("arr".into(), Value::Object(arr_obj));
    }
    if !web_obj.is_empty() {
        patch.insert("web".into(), Value::Object(web_obj));
    }

    CutoverPatchPlan {
        domains,
        config_patch: Value::Object(patch),
        enable_modules: enable_modules.into_iter().collect(),
        skipped_modules: skipped.into_iter().collect(),
        default_backend: None,
        stop_commands: Vec::new(),
        proxy_snippets: catalog_proxy_snippets(
            "",
            compat.contains(&CutoverDomain::Tv),
            compat.contains(&CutoverDomain::Movies),
        ),
        warnings,
    }
}
