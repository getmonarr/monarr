use super::*;
use crate::cutover::{build_cutover_patch, build_cutover_patch_with_options};
use crate::parity::compute_parity_scorecard;
use crate::plan::{build_transition_plan, build_transition_plan_with_options};
use crate::types::{
    AuthHarvestStatus, CutoverOptions, CutoverReadiness, CutoverRequest, MonarrLiveSnapshot,
    TopologyReport, TransitionPlanOptions,
};
use chrono::Duration;
use monarr_core::ModuleState;
use std::path::PathBuf;

fn app_of(kind: Kind, id: &str) -> DiscoveredApp {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "kind": kind,
        "name": id,
        "family": kind.family(),
        "url": "http://127.0.0.1:9999",
        "reachable": true,
        "sources": [],
        "mounts": [],
        "root_folders": [],
        "download_dirs": [],
        "vault_slots": [],
        "auth_status": AuthHarvestStatus::HarvestedFromConfig,
        "notes": []
    }))
    .expect("valid synthetic DiscoveredApp")
}

fn valid_sonarr(id: &str) -> DiscoveredApp {
    let mut app = app_of(Kind::Sonarr, id);
    app.metadata
        .insert("db_series_count".into(), serde_json::json!(3));
    app.root_folders.push(PathBuf::from("/synthetic/tv"));
    app
}

fn report_with(apps: Vec<DiscoveredApp>) -> DiscoveryReport {
    DiscoveryReport {
        discovered_at: Utc::now(),
        docker_available: false,
        docker_error: None,
        apps,
        ecosystem: Default::default(),
        secrets_sealed_count: 0,
        unresolved_secrets: vec![],
        warnings: vec![],
    }
}

fn media_tv_module(enabled: bool) -> ModuleDescriptor {
    ModuleDescriptor {
        id: ModuleId::MediaTv,
        display_name: "tv".into(),
        description: String::new(),
        compiled: true,
        enabled,
        state: if enabled {
            ModuleState::Running
        } else {
            ModuleState::Disabled
        },
        last_error: None,
    }
}

fn assert_all_callers_held(report: &DiscoveryReport, domain: Domain, expected_blocker: &str) {
    assert_all_callers_held_with_cutover_warning(
        report,
        domain,
        expected_blocker,
        expected_blocker,
    );
}

fn assert_all_callers_held_with_cutover_warning(
    report: &DiscoveryReport,
    domain: Domain,
    expected_blocker: &str,
    expected_cutover_warning: &str,
) {
    assert!(!report.apps.is_empty());
    for app in &report.apps {
        let reasons = instance_blockers(report, app);
        assert!(
            reasons.iter().any(|r| r.contains(expected_blocker)),
            "expected blocker {expected_blocker:?} for {}, got {reasons:?}",
            app.id
        );
    }

    let req = CutoverRequest {
        domains: vec![domain],
        ..Default::default()
    };
    let cut = build_cutover_patch(report, &req);
    assert!(cut.domains.is_empty(), "expected no domains: {cut:?}");
    assert!(
        cut.stop_commands.is_empty(),
        "expected no stop commands: {cut:?}"
    );
    assert_eq!(cut.config_patch, serde_json::json!({}));
    assert!(
        cut.proxy_snippets.caddy.is_empty()
            && cut.proxy_snippets.nginx.is_empty()
            && cut.proxy_snippets.traefik.is_empty()
    );
    assert!(
        cut.warnings
            .iter()
            .any(|w| w.contains(expected_cutover_warning)),
        "expected warning {expected_cutover_warning:?}, got {:?}",
        cut.warnings
    );

    let plan = build_transition_plan(report, &TopologyReport::default());
    assert!(plan.artifacts.stop_commands.is_empty());
    assert!(plan.artifacts.rollback_commands.is_empty());
    assert!(
        plan.artifacts.caddy_snippet.is_empty()
            && plan.artifacts.nginx_snippet.is_empty()
            && plan.artifacts.traefik_snippet.is_empty()
    );

    let scorecard = compute_parity_scorecard(
        report,
        &TopologyReport::default(),
        &MonarrLiveSnapshot::default(),
    );
    assert_eq!(scorecard.readiness, CutoverReadiness::Blocked);
    let dim = scorecard
        .dimensions
        .iter()
        .find(|d| d.key == "instance_evidence")
        .expect("instance_evidence dimension");
    assert_eq!(dim.monarr_count, 0);
    assert!(
        scorecard
            .blockers
            .iter()
            .any(|b| b.contains(expected_blocker)),
        "expected scorecard blocker {expected_blocker:?}, got {:?}",
        scorecard.blockers
    );

    let caps = instance_capabilities(report, &[media_tv_module(true)], &MonarrConfig::default());
    assert_eq!(caps.len(), report.apps.len());
    for cap in caps {
        assert!(!cap.verified);
        assert!(
            cap.blockers.iter().any(|b| b.contains(expected_blocker)),
            "expected capability blocker {expected_blocker:?}, got {:?}",
            cap.blockers
        );
    }
}

#[test]
fn duplicate_instance_ids_across_same_kind_owners_hold_all_callers() {
    let dup_sonarr = report_with(vec![valid_sonarr("sonarr"), valid_sonarr("sonarr")]);
    assert_all_callers_held(
        &dup_sonarr,
        Domain::Tv,
        "multiple instances need an instance-scoped plan",
    );

    let dup_qbit = report_with(vec![
        app_of(Kind::Qbittorrent, "qbittorrent"),
        app_of(Kind::Qbittorrent, "qbittorrent"),
    ]);
    assert_all_callers_held(
        &dup_qbit,
        Domain::Transfers,
        "external service remains required by the adapter",
    );
}

#[test]
fn missing_dependency_holds_patch_and_capabilities_fail_closed() {
    let base = report_with(vec![valid_sonarr("sonarr")]);

    // Missing MediaTv compiled module blocks Tv cutover and transition plan snippets.
    let tv_req = CutoverRequest {
        domains: vec![Domain::Tv],
        ..Default::default()
    };
    let missing_tv = build_cutover_patch_with_options(
        &base,
        &tv_req,
        &CutoverOptions {
            compiled_modules: Some(vec![ModuleId::Web]),
        },
    );
    assert!(missing_tv.domains.is_empty() && missing_tv.stop_commands.is_empty());
    assert_eq!(missing_tv.config_patch, serde_json::json!({}));
    assert_eq!(missing_tv.skipped_modules, vec![ModuleId::MediaTv]);
    assert!(missing_tv
        .warnings
        .iter()
        .any(|w| w.contains("absent from this build")));

    // Missing Web module blocks CompatShims even when MediaTv is compiled.
    let compat_req = CutoverRequest {
        domains: vec![Domain::CompatShims],
        ..Default::default()
    };
    let missing_web = build_cutover_patch_with_options(
        &base,
        &compat_req,
        &CutoverOptions {
            compiled_modules: Some(vec![ModuleId::MediaTv]),
        },
    );
    assert!(missing_web.domains.is_empty() && missing_web.stop_commands.is_empty());
    assert_eq!(missing_web.config_patch, serde_json::json!({}));
    assert!(missing_web.skipped_modules.contains(&ModuleId::Web));
    assert!(missing_web
        .warnings
        .iter()
        .any(|w| w.contains("No eligible catalog and web module")));

    let plan = build_transition_plan_with_options(
        &base,
        &TopologyReport::default(),
        &TransitionPlanOptions {
            compiled_modules: Some(vec![ModuleId::Web]),
            ..Default::default()
        },
    );
    assert!(plan.skipped_modules.contains(&ModuleId::MediaTv));
    assert!(plan.artifacts.stop_commands.is_empty());
    assert!(plan.artifacts.rollback_commands.is_empty());
    assert!(plan.artifacts.caddy_snippet.is_empty());

    // Missing compiled module + missing configured source in instance_capabilities.
    let caps = instance_capabilities(&base, &[], &MonarrConfig::default());
    assert_eq!(caps.len(), 1);
    assert!(!caps[0].compiled && !caps[0].enabled && !caps[0].configured && !caps[0].verified);
    assert!(caps[0]
        .blockers
        .iter()
        .any(|b| b == "required module missing from this build"));
    assert!(caps[0]
        .blockers
        .iter()
        .any(|b| b == "no matching configured source"));

    // Missing library root dependency on Sonarr.
    let mut no_root = valid_sonarr("sonarr");
    no_root.root_folders.clear();
    assert_all_callers_held(
        &report_with(vec![no_root]),
        Domain::Tv,
        "library root is missing",
    );
}

#[test]
fn stale_session_recommended_modules_and_aged_discovery_never_grant_eligibility() {
    // Stale persisted session recommended_modules on an unsupported kind must be ignored.
    let mut stale_whisparr = app_of(Kind::Whisparr, "whisparr");
    stale_whisparr.recommended_modules = vec![ModuleId::MediaTv];
    let stale_unsupported_report = report_with(vec![stale_whisparr]);
    assert_all_callers_held_with_cutover_warning(
        &stale_unsupported_report,
        Domain::Tv,
        "no supported cutover domain",
        "Skipped tv because no matching source was discovered",
    );
    let caps = instance_capabilities(
        &stale_unsupported_report,
        &[media_tv_module(true)],
        &MonarrConfig::default(),
    );
    assert!(caps[0].dependencies.is_empty());
    assert!(!caps[0].compiled && !caps[0].enabled && !caps[0].verified);

    // Stale persisted session recommended_modules on Sonarr cannot override Kind::recommended_modules.
    let mut stale_sonarr = valid_sonarr("sonarr");
    stale_sonarr.recommended_modules = vec![ModuleId::Web];
    let mut aged_report = report_with(vec![stale_sonarr]);
    aged_report.discovered_at = Utc::now() - Duration::days(7);

    let aged_caps = instance_capabilities(
        &aged_report,
        &[media_tv_module(true)],
        &MonarrConfig::default(),
    );
    assert_eq!(aged_caps[0].dependencies, vec!["media-tv"]);
    assert_eq!(aged_caps[0].observed_at, aged_report.discovered_at);
    assert!(aged_caps[0].age_seconds >= 7 * 86_400);
    assert!(!aged_caps[0].verified);
    assert!(aged_caps[0]
        .blockers
        .iter()
        .any(|b| b == "downstream consumers and retirement remain unverified"));
}

#[test]
fn unsupported_kind_distinguishes_instance_and_parity_blocker_from_cutover_warning() {
    let mut stale_kapowarr = app_of(Kind::Kapowarr, "kapowarr");
    stale_kapowarr.recommended_modules = vec![ModuleId::MediaTv];
    let report = report_with(vec![stale_kapowarr]);

    let blockers = instance_blockers(&report, &report.apps[0]);
    assert!(
        blockers
            .iter()
            .any(|b| b.contains("no supported cutover domain")),
        "expected instance blocker, got {blockers:?}"
    );

    let scorecard = compute_parity_scorecard(
        &report,
        &TopologyReport::default(),
        &MonarrLiveSnapshot::default(),
    );
    assert_eq!(scorecard.readiness, CutoverReadiness::Blocked);
    let dim = scorecard
        .dimensions
        .iter()
        .find(|d| d.key == "instance_evidence")
        .expect("instance_evidence dimension");
    assert_eq!(dim.monarr_count, 0);
    assert!(
        scorecard
            .blockers
            .iter()
            .any(|b| b.contains("no supported cutover domain")),
        "expected parity blocker, got {:?}",
        scorecard.blockers
    );

    let targeted_tv = build_cutover_patch(
        &report,
        &CutoverRequest {
            domains: vec![Domain::Tv],
            ..Default::default()
        },
    );
    assert!(targeted_tv.domains.is_empty());
    assert!(targeted_tv.stop_commands.is_empty());
    assert!(
        targeted_tv
            .warnings
            .iter()
            .any(|w| w.contains("Skipped tv because no matching source was discovered")),
        "expected missing-source warning, got {:?}",
        targeted_tv.warnings
    );
    assert!(
        !targeted_tv
            .warnings
            .iter()
            .any(|w| w.contains("no supported cutover domain")),
        "unexpected instance blocker in cutover warnings: {:?}",
        targeted_tv.warnings
    );

    let default_req = build_cutover_patch(&report, &CutoverRequest::default());
    assert!(default_req.domains.is_empty());
    assert!(default_req.stop_commands.is_empty());
    assert!(
        default_req
            .warnings
            .iter()
            .any(|w| w.contains("No eligible local changes in this selection")),
        "expected empty-selection warning, got {:?}",
        default_req.warnings
    );
    assert!(
        !default_req
            .warnings
            .iter()
            .any(|w| w.contains("no supported cutover domain")),
        "unexpected instance blocker in default cutover warnings: {:?}",
        default_req.warnings
    );
}
