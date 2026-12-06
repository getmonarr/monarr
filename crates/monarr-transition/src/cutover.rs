use crate::plan::{
    build_proxy_snippets, build_runbooks, module_config_key, preferred_default_backend,
};
use crate::types::{
    CutoverDomain, CutoverOptions, CutoverPatchPlan, CutoverRequest, DiscoveryReport, ModuleId,
    UpstreamAppKind,
};
use monarr_core::TransferBackendKind;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Build a progressive, per-domain cutover patch and exact stop commands ONLY for
/// the upstream apps owned by the selected cutover domains.
pub fn build_cutover_patch(discovery: &DiscoveryReport, req: &CutoverRequest) -> CutoverPatchPlan {
    build_cutover_patch_with_options(discovery, req, &CutoverOptions::default())
}

/// Build a progressive, per-domain cutover patch aware of compiled binary feature flags
/// (e.g. `nas-mediacenter` without `bt-native`).
pub fn build_cutover_patch_with_options(
    discovery: &DiscoveryReport,
    req: &CutoverRequest,
    opts: &CutoverOptions,
) -> CutoverPatchPlan {
    let domains: Vec<CutoverDomain> = if req.domains.is_empty() {
        infer_domains_from_discovery(discovery, req.enable_compat_shims)
    } else {
        req.domains.clone()
    };

    let bt_native_compiled = opts.bt_native_compiled
        && opts
            .compiled_modules
            .as_ref()
            .is_none_or(|m| m.contains(&ModuleId::BtNative));
    let default_backend = preferred_default_backend(discovery, bt_native_compiled);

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
                warnings.push(
                    "cutover domain 'music' (Lidarr) has no active Monarr module and was skipped"
                        .to_string(),
                );
            }
            CutoverDomain::Books => {
                warnings.push(
                    "cutover domain 'books' (Readarr/Chaptarr) has no active Monarr module and was skipped"
                        .to_string(),
                );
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
                if !bt_native_compiled {
                    clients_obj.insert("default_backend".into(), json!(default_backend));
                }
                let has_qbit_url = discovery
                    .apps
                    .iter()
                    .any(|a| a.kind == UpstreamAppKind::Qbittorrent && a.url.is_some())
                    || discovery
                        .ecosystem
                        .download_clients
                        .iter()
                        .any(|d| d.kind == UpstreamAppKind::Qbittorrent && !d.url.is_empty());
                if has_qbit_url {
                    clients_obj.insert("qbittorrent".into(), json!({ "read_only": false }));
                }
                let has_tr_url = discovery
                    .apps
                    .iter()
                    .any(|a| a.kind == UpstreamAppKind::Transmission && a.url.is_some())
                    || discovery
                        .ecosystem
                        .download_clients
                        .iter()
                        .any(|d| d.kind == UpstreamAppKind::Transmission && !d.url.is_empty());
                if has_tr_url {
                    clients_obj.insert("transmission".into(), json!({ "read_only": false }));
                }
                // Preserve strict-whitelist tracker routes during Transfers cutover
                let ext_backend = if has_qbit_url || !has_tr_url {
                    TransferBackendKind::Qbittorrent
                } else {
                    TransferBackendKind::Transmission
                };
                let mut routes: BTreeMap<String, TransferBackendKind> = BTreeMap::new();
                for idx in &discovery.ecosystem.indexers {
                    if !idx.strict_whitelist {
                        continue;
                    }
                    let dom_low = idx
                        .tracker_domain
                        .as_deref()
                        .map(|d| d.trim().trim_end_matches('.').to_ascii_lowercase());
                    if idx.kind == "btn_json_rpc"
                        || idx.preset_id.as_deref() == Some("btn")
                        || dom_low.as_deref().is_some_and(|d| {
                            d == "broadcasthe.net"
                                || d.ends_with(".broadcasthe.net")
                                || d == "landof.tv"
                                || d.ends_with(".landof.tv")
                        })
                    {
                        routes.insert("broadcasthe.net".into(), ext_backend);
                        routes.insert("landof.tv".into(), ext_backend);
                    } else if idx.kind == "ptp"
                        || idx.preset_id.as_deref() == Some("ptp")
                        || dom_low.as_deref().is_some_and(|d| {
                            d == "passthepopcorn.me" || d.ends_with(".passthepopcorn.me")
                        })
                    {
                        routes.insert("passthepopcorn.me".into(), ext_backend);
                    } else if let Some(d) = dom_low {
                        routes.insert(d, ext_backend);
                    }
                }
                if !routes.is_empty() {
                    clients_obj.insert("tracker_routes".into(), json!(routes));
                }
                if req.migrate_non_whitelist_transfers && !bt_native_compiled {
                    warnings.push(
                        "Non-whitelist transfer migration to native_bt skipped because 'bt-native' is not compiled in this build; external BitTorrent client remains active."
                            .into(),
                    );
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

    let mut skipped_modules = Vec::new();
    if let Some(ref compiled) = opts.compiled_modules {
        enable_modules.retain(|m| {
            if compiled.contains(m) {
                true
            } else {
                modules_obj.remove(module_config_key(*m));
                skipped_modules.push(*m);
                false
            }
        });
    } else if !bt_native_compiled && enable_modules.remove(&ModuleId::BtNative) {
        modules_obj.remove(module_config_key(ModuleId::BtNative));
        skipped_modules.push(ModuleId::BtNative);
    }
    if !skipped_modules.is_empty() {
        let names: Vec<&str> = skipped_modules.iter().map(ModuleId::as_str).collect();
        warnings.push(format!(
            "Skipped enabling uncompiled modules in this build profile: {}",
            names.join(", ")
        ));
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
        skipped_modules,
        default_backend: Some(default_backend),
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
