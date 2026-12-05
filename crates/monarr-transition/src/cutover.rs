use crate::plan::{build_proxy_snippets, build_runbooks, module_config_key};
use crate::types::{
    CutoverDomain, CutoverPatchPlan, CutoverRequest, DiscoveryReport, ModuleId, UpstreamAppKind,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

/// Build a progressive, per-domain cutover patch and exact stop commands ONLY for
/// the upstream apps owned by the selected cutover domains.
pub fn build_cutover_patch(discovery: &DiscoveryReport, req: &CutoverRequest) -> CutoverPatchPlan {
    let domains: Vec<CutoverDomain> = if req.domains.is_empty() {
        infer_domains_from_discovery(discovery, req.enable_compat_shims)
    } else {
        req.domains.clone()
    };

    let mut patch = Map::new();
    let mut modules_obj = Map::new();
    let mut media_obj = Map::new();
    let mut arr_obj = Map::new();
    let mut web_obj = Map::new();
    let mut clients_obj = Map::new();
    let mut enable_modules: BTreeSet<ModuleId> = BTreeSet::new();
    let mut warnings = Vec::new();

    for domain in &domains {
        match domain {
            CutoverDomain::Tv => {
                enable_modules.insert(ModuleId::MediaTv);
                modules_obj.insert(module_config_key(ModuleId::MediaTv).into(), json!(true));
                media_obj.insert("tv_automation_enabled".into(), json!(true));
                media_obj.insert("tv_automation_dry_run".into(), json!(false));
                media_obj.insert("auto_import_on_complete".into(), json!(true));
            }
            CutoverDomain::Movies => {
                enable_modules.insert(ModuleId::MediaMovies);
                modules_obj.insert(module_config_key(ModuleId::MediaMovies).into(), json!(true));
                media_obj.insert("movie_automation_enabled".into(), json!(true));
                media_obj.insert("movie_automation_dry_run".into(), json!(false));
                media_obj.insert("auto_import_on_complete".into(), json!(true));
            }
            CutoverDomain::Music => {
                enable_modules.insert(ModuleId::MediaMusic);
                modules_obj.insert(module_config_key(ModuleId::MediaMusic).into(), json!(true));
            }
            CutoverDomain::Books => {
                enable_modules.insert(ModuleId::MediaBooks);
                modules_obj.insert(module_config_key(ModuleId::MediaBooks).into(), json!(true));
            }
            CutoverDomain::Subtitles => {
                enable_modules.insert(ModuleId::MediaSubtitles);
                modules_obj.insert(
                    module_config_key(ModuleId::MediaSubtitles).into(),
                    json!(true),
                );
            }
            CutoverDomain::Indexers => {
                enable_modules.insert(ModuleId::Indexers);
                modules_obj.insert(module_config_key(ModuleId::Indexers).into(), json!(true));
            }
            CutoverDomain::Racer => {
                enable_modules.insert(ModuleId::Racer);
                modules_obj.insert(module_config_key(ModuleId::Racer).into(), json!(true));
                patch.insert("racer".into(), json!({ "listen_only": false }));
            }
            CutoverDomain::CrossSeed => {
                enable_modules.insert(ModuleId::CrossSeed);
                modules_obj.insert(module_config_key(ModuleId::CrossSeed).into(), json!(true));
                patch.insert("crossseed".into(), json!({ "enabled_on_complete": true }));
            }
            CutoverDomain::Requests => {
                enable_modules.insert(ModuleId::Requests);
                modules_obj.insert(module_config_key(ModuleId::Requests).into(), json!(true));
                arr_obj.insert("requests".into(), json!({ "enabled": true }));
            }
            CutoverDomain::Retention => {
                enable_modules.insert(ModuleId::Retention);
                modules_obj.insert(module_config_key(ModuleId::Retention).into(), json!(true));
                arr_obj.insert(
                    "retention".into(),
                    json!({ "enabled": true, "dry_run": true }),
                );
            }
            CutoverDomain::Transfers => {
                enable_modules.insert(ModuleId::BtExternal);
                enable_modules.insert(ModuleId::Guardian);
                modules_obj.insert(module_config_key(ModuleId::BtExternal).into(), json!(true));
                modules_obj.insert(module_config_key(ModuleId::Guardian).into(), json!(true));
                if discovery
                    .apps
                    .iter()
                    .any(|a| a.kind == UpstreamAppKind::Qbittorrent)
                {
                    clients_obj.insert("qbittorrent".into(), json!({ "read_only": false }));
                }
                if discovery
                    .apps
                    .iter()
                    .any(|a| a.kind == UpstreamAppKind::Transmission)
                {
                    clients_obj.insert("transmission".into(), json!({ "read_only": false }));
                }
            }
            CutoverDomain::CompatShims => {
                if discovery
                    .apps
                    .iter()
                    .any(|a| a.kind == UpstreamAppKind::Sonarr)
                {
                    web_obj.insert("enable_sonarr_compat".into(), json!(true));
                }
                if discovery
                    .apps
                    .iter()
                    .any(|a| a.kind == UpstreamAppKind::Radarr)
                {
                    web_obj.insert("enable_radarr_compat".into(), json!(true));
                }
                if discovery
                    .apps
                    .iter()
                    .any(|a| a.kind == UpstreamAppKind::Qbittorrent)
                {
                    web_obj.insert("enable_qbit_compat".into(), json!(true));
                }
            }
            CutoverDomain::Plex => {
                enable_modules.insert(ModuleId::Plex);
                modules_obj.insert(module_config_key(ModuleId::Plex).into(), json!(true));
                patch.insert("plex".into(), json!({ "enabled": true }));
            }
            CutoverDomain::LiveTv => {
                enable_modules.insert(ModuleId::LiveTv);
                modules_obj.insert(module_config_key(ModuleId::LiveTv).into(), json!(true));
                patch.insert("live_tv".into(), json!({ "enabled": true }));
            }
        }
    }

    if req.enable_compat_shims && !domains.contains(&CutoverDomain::CompatShims) {
        if domains.contains(&CutoverDomain::Tv) {
            web_obj.insert("enable_sonarr_compat".into(), json!(true));
        }
        if domains.contains(&CutoverDomain::Movies) {
            web_obj.insert("enable_radarr_compat".into(), json!(true));
        }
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
    if !clients_obj.is_empty() {
        patch.insert("clients".into(), Value::Object(clients_obj));
    }

    let domain_strs: BTreeSet<&'static str> = domains.iter().map(CutoverDomain::as_str).collect();
    let (all_stops, _) = build_runbooks(&discovery.apps);
    let stop_commands: Vec<_> = all_stops
        .into_iter()
        .filter(|rb| domain_strs.contains(rb.domain.as_str()))
        .collect();

    if !stop_commands.is_empty() {
        warnings.push(
            "Stop legacy *arr services immediately after applying cutover to prevent split-brain dual-grabbing (Monarr never mutates upstream apps automatically)."
                .into(),
        );
    }

    CutoverPatchPlan {
        domains,
        config_patch: Value::Object(patch),
        enable_modules: enable_modules.into_iter().collect(),
        stop_commands,
        proxy_snippets: build_proxy_snippets(),
        warnings,
    }
}

fn infer_domains_from_discovery(
    discovery: &DiscoveryReport,
    include_compat: bool,
) -> Vec<CutoverDomain> {
    let mut set = BTreeSet::new();
    for app in &discovery.apps {
        match app.kind {
            UpstreamAppKind::Sonarr => {
                set.insert(CutoverDomain::Tv);
            }
            UpstreamAppKind::Radarr => {
                set.insert(CutoverDomain::Movies);
            }
            UpstreamAppKind::Lidarr => {
                set.insert(CutoverDomain::Music);
            }
            UpstreamAppKind::Readarr | UpstreamAppKind::Chaptarr => {
                set.insert(CutoverDomain::Books);
            }
            UpstreamAppKind::Bazarr => {
                set.insert(CutoverDomain::Subtitles);
            }
            UpstreamAppKind::Prowlarr | UpstreamAppKind::Jackett => {
                set.insert(CutoverDomain::Indexers);
            }
            UpstreamAppKind::Autobrr => {
                set.insert(CutoverDomain::Racer);
            }
            UpstreamAppKind::CrossSeed => {
                set.insert(CutoverDomain::CrossSeed);
            }
            UpstreamAppKind::Overseerr | UpstreamAppKind::Jellyseerr | UpstreamAppKind::Seerr => {
                set.insert(CutoverDomain::Requests);
            }
            UpstreamAppKind::Maintainerr => {
                set.insert(CutoverDomain::Retention);
            }
            UpstreamAppKind::Plex => {
                set.insert(CutoverDomain::Plex);
            }
            UpstreamAppKind::Dispatcharr => {
                set.insert(CutoverDomain::LiveTv);
            }
            UpstreamAppKind::Qbittorrent | UpstreamAppKind::Transmission => {
                set.insert(CutoverDomain::Transfers);
            }
            _ => {}
        }
    }
    if include_compat && (set.contains(&CutoverDomain::Tv) || set.contains(&CutoverDomain::Movies))
    {
        set.insert(CutoverDomain::CompatShims);
    }
    // Preserve deterministic order matching CutoverDomain::ALL
    CutoverDomain::ALL
        .iter()
        .copied()
        .filter(|d| set.contains(d))
        .collect()
}
