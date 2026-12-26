use crate::types::{
    AppCommandRunbook, DiscoveredApp, DiscoveryReport, HarvestedRemotePathMapping, ModuleId,
    NativeIndexerPlan, ProxySnippets, TopologyReport, TransitionArtifacts, TransitionPlan,
    TransitionPlanOptions, UpstreamAppKind,
};
use monarr_core::{RemotePathMapping, TransferBackendKind};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

const RETIRED_USENET_DOWNLOADER_NO_PROVIDER_WARNING: &str = "Retired Usenet downloader(s) (SABnzbd/NZBGet) were detected without native NNTP provider settings; no legacy downloader client or credentials were migrated. Add native [[usenet.servers]] NNTP provider settings and enable [modules].usenet manually if Usenet downloads are needed.";

/// Choose the safe default BitTorrent/transfer backend based on discovered clients.
pub fn preferred_default_backend(discovery: &DiscoveryReport) -> TransferBackendKind {
    let has_qbit = discovery
        .apps
        .iter()
        .any(|a| a.kind == UpstreamAppKind::Qbittorrent)
        || discovery
            .ecosystem
            .download_clients
            .iter()
            .any(|d| d.kind == UpstreamAppKind::Qbittorrent);
    if has_qbit {
        return TransferBackendKind::Qbittorrent;
    }
    let has_tr = discovery
        .apps
        .iter()
        .any(|a| a.kind == UpstreamAppKind::Transmission)
        || discovery
            .ecosystem
            .download_clients
            .iter()
            .any(|d| d.kind == UpstreamAppKind::Transmission);
    if has_tr {
        return TransferBackendKind::Transmission;
    }
    if !discovery.ecosystem.usenet_servers.is_empty() {
        return TransferBackendKind::Usenet;
    }
    TransferBackendKind::Qbittorrent
}

fn extract_host_lc(raw_url: &str) -> Option<String> {
    url::Url::parse(raw_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.trim().to_ascii_lowercase()))
        .filter(|h| !h.is_empty())
}

/// Match harvested Sonarr/Radarr `remote_path_mappings` to a discovered qBittorrent instance
/// by URL host, app id, or container name (or unconditionally when only a single qBit instance exists
/// and the mapping host refers to a local/qbit alias).
fn qbit_path_mappings_for_instance(
    qbit_url: &str,
    qbit_id: &str,
    container_name: Option<&str>,
    single_qbit: bool,
    harvested: &[HarvestedRemotePathMapping],
) -> Vec<RemotePathMapping> {
    let url_host = extract_host_lc(qbit_url);
    let id_lc = qbit_id.trim().to_ascii_lowercase();
    let cname_lc = container_name.map(|s| s.trim().to_ascii_lowercase());
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut out = Vec::new();
    for m in harvested {
        let mh = m.host.trim().to_ascii_lowercase();
        let host_matches = url_host.as_deref() == Some(mh.as_str())
            || (!id_lc.is_empty() && mh == id_lc)
            || cname_lc
                .as_deref()
                .is_some_and(|c| !c.is_empty() && mh == c)
            || (single_qbit
                && (mh.is_empty()
                    || mh.contains("qbit")
                    || matches!(mh.as_str(), "localhost" | "127.0.0.1" | "::1")));
        if !host_matches {
            continue;
        }
        let remote = m.remote_path.to_string_lossy().trim().to_string();
        let local = m.local_path.to_string_lossy().trim().to_string();
        if remote.is_empty() || local.is_empty() || remote == local {
            continue;
        }
        if seen.insert((remote.clone(), local.clone())) {
            out.push(RemotePathMapping {
                remote_prefix: remote,
                local_prefix: local,
            });
        }
    }
    out
}

pub fn module_config_key(id: ModuleId) -> &'static str {
    match id {
        ModuleId::Indexers => "indexers",
        ModuleId::BtExternal => "bt_external",
        ModuleId::Swarm => "swarm",
        ModuleId::Usenet => "usenet",
        ModuleId::MediaTv => "media_tv",
        ModuleId::MediaMovies => "media_movies",
        ModuleId::MediaSubtitles => "media_subtitles",
        ModuleId::MediaFeeds => "media_feeds",
        ModuleId::MediaMusic => "music_catalog",
        ModuleId::MediaBooks => "book_catalog",
        ModuleId::MediaIllustrated => "illustrated_catalog",
        ModuleId::CrossSeed => "crossseed",
        ModuleId::Guardian => "guardian",
        ModuleId::Racer => "racer",
        ModuleId::Transcode => "transcode",
        ModuleId::Integrity => "integrity",
        ModuleId::Collections => "collections",
        ModuleId::PolicySync => "policy_sync",
        ModuleId::Requests => "requests",
        ModuleId::Retention => "retention",
        ModuleId::Notifications => "notifications",
        ModuleId::LiveTv => "live_tv",
        ModuleId::Horizon => "horizon",
        ModuleId::MediaServer => "mediaserver",
        ModuleId::Plex => "plex",
        ModuleId::Web => "web",
        ModuleId::Mcp => "mcp",
    }
}

pub fn build_transition_plan(
    discovery: &DiscoveryReport,
    topology: &TopologyReport,
) -> TransitionPlan {
    build_transition_plan_with_options(discovery, topology, &TransitionPlanOptions::default())
}

pub fn build_transition_plan_with_options(
    discovery: &DiscoveryReport,
    topology: &TopologyReport,
    opts: &TransitionPlanOptions,
) -> TransitionPlan {
    let mut rec_modules: BTreeSet<ModuleId> = BTreeSet::new();
    rec_modules.insert(ModuleId::Web);
    rec_modules.insert(ModuleId::Mcp);
    for app in &discovery.apps {
        for m in app.kind.recommended_modules() {
            rec_modules.insert(*m);
        }
    }
    if discovery.ecosystem.download_clients.iter().any(|d| {
        matches!(
            d.kind,
            UpstreamAppKind::Qbittorrent | UpstreamAppKind::Transmission
        )
    }) {
        rec_modules.insert(ModuleId::BtExternal);
    }
    if !discovery.ecosystem.indexers.is_empty() {
        rec_modules.insert(ModuleId::Indexers);
    }
    if !discovery.ecosystem.usenet_servers.is_empty() {
        rec_modules.insert(ModuleId::Usenet);
    }
    if !discovery.ecosystem.irc_networks.is_empty() {
        rec_modules.insert(ModuleId::Racer);
    }
    if !discovery.ecosystem.retention_rules.is_empty() {
        rec_modules.insert(ModuleId::Retention);
    }
    if !discovery.ecosystem.livetv_sources.is_empty()
        || !discovery.ecosystem.livetv_channels.is_empty()
        || !discovery.ecosystem.livetv_epg_sources.is_empty()
    {
        rec_modules.insert(ModuleId::LiveTv);
    }

    let mut skipped_modules = Vec::new();
    let recommended_modules: Vec<ModuleId> = if let Some(ref compiled) = opts.compiled_modules {
        let mut kept = Vec::new();
        for m in rec_modules {
            if compiled.contains(&m) {
                kept.push(m);
            } else {
                skipped_modules.push(m);
            }
        }
        kept
    } else {
        rec_modules.into_iter().collect()
    };

    let supports = |id| recommended_modules.contains(&id);
    // Runtime shadow sync must never turn on disabled modules. The separate
    // export describes a new installation and includes the proposed switches.

    // Build arr_sync entries (strictly secret-free; api_key stays "" and is hydrated from SecretVault)
    let mut arr_sync = Vec::new();
    for app in &discovery.apps {
        if !app
            .kind
            .recommended_modules()
            .iter()
            .any(|id| supports(*id))
        {
            continue;
        }
        if matches!(app.kind, UpstreamAppKind::Sonarr | UpstreamAppKind::Radarr) {
            continue;
        }
        let Some(arr_kind) = app.kind.to_arr_app_kind() else {
            continue;
        };
        let Some(ref url) = app.url else {
            continue;
        };
        let full_url = crate::eligibility::join_url_base(url, app.url_base.as_deref());
        arr_sync.push(json!({
            "id": app.id,
            "name": app.name,
            "kind": arr_kind,
            "url": full_url,
            "api_key": "",
            "enabled": true,
            "sync_indexers": supports(ModuleId::Indexers) && app.kind == UpstreamAppKind::Prowlarr,
            "sync_library": false,
        }));
    }

    // Build clients patch (read_only = true in shadow mode; strict-whitelist trackers pinned to external client)
    let mut tracker_routes: BTreeMap<String, TransferBackendKind> = BTreeMap::new();
    for wl in &topology.whitelist_checks {
        if wl.strict_whitelist {
            tracker_routes.insert(wl.domain.clone(), wl.forced_backend);
        }
    }
    if let Some(&btn_backend) = tracker_routes
        .get("broadcasthe.net")
        .or_else(|| tracker_routes.get("landof.tv"))
    {
        tracker_routes
            .entry("broadcasthe.net".to_string())
            .or_insert(btn_backend);
        tracker_routes
            .entry("landof.tv".to_string())
            .or_insert(btn_backend);
    }

    let default_backend = preferred_default_backend(discovery);
    let mut clients_obj = Map::new();
    clients_obj.insert("default_backend".into(), json!(default_backend));
    clients_obj.insert("tracker_routes".into(), json!(tracker_routes));

    let qbit_remote_mappings: Vec<HarvestedRemotePathMapping> = discovery
        .ecosystem
        .remote_path_mappings
        .iter()
        .filter(|rm| !crate::topology::is_retired_downloader_remote_mapping(rm, &discovery.apps))
        .cloned()
        .collect();
    let qb_apps: Vec<&DiscoveredApp> = discovery
        .apps
        .iter()
        .filter(|a| a.kind == UpstreamAppKind::Qbittorrent && a.url.is_some())
        .collect();
    let single_qbit = qb_apps.len() <= 1;
    if let Some(primary_qb) = qb_apps.first() {
        if let Some(ref url) = primary_qb.url {
            let mappings = qbit_path_mappings_for_instance(
                url,
                &primary_qb.id,
                primary_qb.container_name.as_deref(),
                single_qbit,
                &qbit_remote_mappings,
            );
            clients_obj.insert(
                "qbittorrent".into(),
                json!({
                    "id": primary_qb.id,
                    "url": url,
                    "username": primary_qb.username.clone().unwrap_or_else(|| "admin".into()),
                    "password": "",
                    "read_only": true,
                    "allowed_write_categories": [],
                    "path_mappings": mappings,
                }),
            );
        }
        if qb_apps.len() > 1 {
            let extras: Vec<Value> = qb_apps[1..]
                .iter()
                .filter_map(|qb| {
                    qb.url.as_ref().map(|u| {
                        let mappings = qbit_path_mappings_for_instance(
                            u,
                            &qb.id,
                            qb.container_name.as_deref(),
                            false,
                            &qbit_remote_mappings,
                        );
                        json!({
                            "id": qb.id,
                            "url": u,
                            "username": qb.username.clone().unwrap_or_else(|| "admin".into()),
                            "password": "",
                            "read_only": true,
                            "allowed_write_categories": [],
                            "path_mappings": mappings,
                        })
                    })
                })
                .collect();
            if !extras.is_empty() {
                clients_obj.insert("qbittorrent_instances".into(), Value::Array(extras));
            }
        }
    } else if let Some(dc) = discovery
        .ecosystem
        .download_clients
        .iter()
        .find(|d| d.kind == UpstreamAppKind::Qbittorrent)
    {
        let mappings = qbit_path_mappings_for_instance(
            &dc.url,
            "qbittorrent",
            None,
            true,
            &qbit_remote_mappings,
        );
        clients_obj.insert(
            "qbittorrent".into(),
            json!({
                "id": "qbittorrent",
                "url": dc.url,
                "username": dc.username.clone().unwrap_or_else(|| "admin".into()),
                "password": "",
                "read_only": true,
                "allowed_write_categories": [],
                "path_mappings": mappings,
            }),
        );
    }

    if let Some(tr) = discovery
        .apps
        .iter()
        .find(|a| a.kind == UpstreamAppKind::Transmission && a.url.is_some())
    {
        if let Some(ref url) = tr.url {
            clients_obj.insert(
                "transmission".into(),
                json!({
                    "url": url,
                    "username": tr.username.clone(),
                    "password": null,
                    "read_only": true,
                }),
            );
        }
    } else if let Some(dc) = discovery
        .ecosystem
        .download_clients
        .iter()
        .find(|d| d.kind == UpstreamAppKind::Transmission)
    {
        clients_obj.insert(
            "transmission".into(),
            json!({
                "url": dc.url,
                "username": dc.username.clone(),
                "password": null,
                "read_only": true,
            }),
        );
    }

    // Build media patch (all automations start dry_run = true in shadow mode)
    let mut media_obj = Map::new();
    let mut disc_roots = Vec::new();
    for (module, prefix, roots) in [
        (ModuleId::MediaTv, "tv", &topology.resolved_tv_roots),
        (
            ModuleId::MediaMovies,
            "movie",
            &topology.resolved_movie_roots,
        ),
    ] {
        if !supports(module) {
            continue;
        }
        media_obj.insert(format!("{prefix}_automation_dry_run"), json!(true));
        media_obj.insert("auto_import_on_complete".into(), json!(false));
        if let Some(root) = roots.first() {
            media_obj.insert(format!("{prefix}_root"), json!(root));
        }
        for r in roots {
            if !disc_roots.contains(r) {
                disc_roots.push(r.clone());
            }
        }
    }
    if !disc_roots.is_empty() {
        media_obj.insert("discovery_roots".into(), json!(disc_roots));
    }
    if supports(ModuleId::MediaSubtitles) && !discovery.ecosystem.subtitle_languages.is_empty() {
        media_obj.insert(
            "subtitle_languages".into(),
            json!(discovery.ecosystem.subtitle_languages),
        );
    }
    // Plex config
    let mut patch_root = Map::new();
    if !arr_sync.is_empty() {
        patch_root.insert("arr_sync".into(), Value::Array(arr_sync));
    }
    if supports(ModuleId::BtExternal)
        || (supports(ModuleId::Usenet) && default_backend == TransferBackendKind::Usenet)
    {
        patch_root.insert("clients".into(), Value::Object(clients_obj));
    }
    if !media_obj.is_empty() {
        patch_root.insert("media".into(), Value::Object(media_obj));
    }
    if supports(ModuleId::Guardian) {
        patch_root.insert("guardian".into(), json!({ "dry_run": true }));
    }

    if let Some(plex) = discovery
        .apps
        .iter()
        .find(|a| a.kind == UpstreamAppKind::Plex && supports(ModuleId::Plex))
    {
        if let Some(ref url) = plex.url {
            patch_root.insert(
                "plex".into(),
                json!({
                    "enabled": true,
                    "url": url,
                }),
            );
        }
    }

    if supports(ModuleId::Usenet) && !discovery.ecosystem.usenet_servers.is_empty() {
        let servers: Vec<Value> = discovery
            .ecosystem
            .usenet_servers
            .iter()
            .map(|s| {
                let password_slot = s
                    .password_slot
                    .as_deref()
                    .map(str::trim)
                    .filter(|key| !key.is_empty())
                    .map(|key| {
                        if key.starts_with("${secret:") && key.ends_with('}') {
                            key.to_string()
                        } else {
                            format!("${{secret:{key}}}")
                        }
                    });
                json!({
                    "name": s.name,
                    "host": s.host,
                    "port": s.port,
                    "use_tls": s.tls,
                    "username": s.username,
                    "password": password_slot,
                    "connections": s.connections,
                    "priority": u8::try_from(s.priority.clamp(0, 255)).unwrap_or(0),
                })
            })
            .collect();
        let mut usenet_obj = Map::new();
        usenet_obj.insert("servers".into(), Value::Array(servers));
        if let Some(dl) = topology.resolved_download_roots.first() {
            usenet_obj.insert("download_dir".into(), json!(dl));
        }
        patch_root.insert("usenet".into(), Value::Object(usenet_obj));
    }

    // Monarr connects to every network in its settings, so one that is switched off stays out.
    let mut irc_networks = discovery
        .ecosystem
        .irc_networks
        .iter()
        .filter(|n| n.enabled)
        .peekable();
    if supports(ModuleId::Racer) && irc_networks.peek().is_some() {
        let nets: Vec<Value> = irc_networks
            .map(|n| {
                let mut obj = Map::new();
                obj.insert("name".into(), json!(n.name));
                obj.insert("server".into(), json!(n.server));
                obj.insert("port".into(), json!(n.port));
                obj.insert("use_tls".into(), json!(n.tls));
                obj.insert("nick".into(), json!(n.nick));
                if let Some(ref su) = n.sasl_username {
                    obj.insert("sasl_username".into(), json!(su));
                }
                obj.insert("channels".into(), json!(n.channels));
                Value::Object(obj)
            })
            .collect();
        patch_root.insert(
            "racer".into(),
            json!({
                "listen_only": true,
                "irc_networks": nets,
            }),
        );
    }

    if supports(ModuleId::CrossSeed)
        && (!discovery.ecosystem.cross_seed_link_dirs.is_empty()
            || !discovery.ecosystem.cross_seed_data_dirs.is_empty())
    {
        let mut cs_obj = Map::new();
        if let Some(link_dir) = discovery.ecosystem.cross_seed_link_dirs.first() {
            cs_obj.insert("link_dir".into(), json!(link_dir));
        }
        if !discovery.ecosystem.cross_seed_data_dirs.is_empty() {
            cs_obj.insert(
                "data_dirs".into(),
                json!(discovery.ecosystem.cross_seed_data_dirs),
            );
        }
        cs_obj.insert("enabled_on_complete".into(), json!(false));
        cs_obj.insert("dry_run".into(), json!(true));
        patch_root.insert("crossseed".into(), Value::Object(cs_obj));
    }

    let shadow_config_patch = Value::Object(patch_root);

    // Native indexer plans (deduplicated by URL + kind, preferring enabled entries)
    let mut seen_idx: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut native_indexers: Vec<NativeIndexerPlan> = Vec::new();
    for hi in discovery
        .ecosystem
        .indexers
        .iter()
        .filter(|_| supports(ModuleId::Indexers))
    {
        let key = (hi.kind.clone(), hi.url.clone());
        let interactive_reserve = hi.max_queries_per_hour.map(|q| (q / 5).max(10));
        let candidate = NativeIndexerPlan {
            id: hi.id.clone(),
            name: hi.name.clone(),
            preset_id: hi.preset_id.clone(),
            kind: hi.kind.clone(),
            url: hi.url.clone(),
            enabled: hi.enabled,
            priority: hi.priority,
            categories: hi.categories.clone(),
            requests_per_minute: if hi.strict_whitelist { 10 } else { 30 },
            burst: if hi.strict_whitelist { 2 } else { 5 },
            max_queries_per_hour: hi.max_queries_per_hour,
            interactive_reserve,
            hunt_enabled: !hi.strict_whitelist,
            privacy: hi.privacy.clone(),
            api_key_slot: hi.api_key_slot.clone(),
            api_user_slot: hi.api_user_slot.clone(),
            passkey_slot: hi.passkey_slot.clone(),
            cookie_slot: hi.cookie_slot.clone(),
            extra_params: hi.extra_params.clone(),
        };
        if let Some(&existing_pos) = seen_idx.get(&key) {
            if candidate.enabled && !native_indexers[existing_pos].enabled {
                native_indexers[existing_pos] = candidate;
            }
            continue;
        }
        seen_idx.insert(key, native_indexers.len());
        native_indexers.push(candidate);
    }

    let artifacts = build_artifacts_with_options(
        discovery,
        topology,
        &recommended_modules,
        &shadow_config_patch,
        opts,
    );

    let has_backend = supports(ModuleId::BtExternal)
        || (supports(ModuleId::Usenet) && default_backend == TransferBackendKind::Usenet);
    let backend_label = if has_backend {
        default_backend.to_string()
    } else {
        "none".into()
    };
    let preserved = &discovery.ecosystem.preserved_download_clients;
    let mut summary_notes = vec![
        "Shadow mode keeps all upstream *arr apps untouched and keeps Monarr automations in dry_run / read_only / listen_only.".to_string(),
        format!(
            "Detected {} app(s), {} indexer(s), {} usenet server(s) and {} IRC network(s). Default transfer backend is {backend_label}.",
            discovery.apps.len(),
            native_indexers.len(),
            discovery.ecosystem.usenet_servers.len(),
            discovery.ecosystem.irc_networks.len()
        ),
    ];
    let mut held = 0;
    let mut paused = 0;
    let mut ambiguous = 0;
    let mut pause_requests = 0;
    for entry in preserved {
        use crate::types::ClientEvidence;
        let (state, uncertain) = match entry.evidence {
            ClientEvidence::OfflineSnapshot {
                observed_state,
                ambiguous_identity,
                ..
            } => (observed_state, ambiguous_identity),
            ClientEvidence::CompactStateV1 {
                observed_state,
                start_paused_after_metadata,
                ambiguous_identity,
            } => {
                pause_requests += usize::from(start_paused_after_metadata);
                (Some(observed_state), ambiguous_identity)
            }
            _ => continue,
        };
        held += 1;
        paused += usize::from(state == Some(monarr_core::TransferState::Paused));
        ambiguous += usize::from(uncertain);
    }
    if held > 0 {
        summary_notes.push(format!(
            "Monarr holds {held} historical Monarr BT job records for read-only review. The exports show {paused} paused and {ambiguous} with ambiguous identity. Keep original exports for reconciliation. Live state is unknown."
        ));
        if pause_requests > 0 {
            summary_notes.push(format!(
                "Requests to pause after metadata total {pause_requests}. Only observed pauses count toward the paused total."
            ));
        }
    }
    if preserved.len() > held {
        summary_notes.push(format!(
            "{} download client records remain disabled in Monarr for read-only review. Keep existing services and original exports in place.",
            preserved.len() - held
        ));
    }
    if !skipped_modules.is_empty() {
        let names: Vec<&str> = skipped_modules.iter().map(ModuleId::as_str).collect();
        summary_notes.push(format!(
            "Skipped uncompiled modules in this build profile: {}",
            names.join(", ")
        ));
    }
    if supports(ModuleId::BtExternal) && !topology.whitelist_checks.is_empty() {
        summary_notes.push(format!(
            "Pinned {} strict-whitelist tracker domain(s) to external client.",
            topology.whitelist_checks.len()
        ));
    }
    let has_retired_usenet_downloader = discovery
        .apps
        .iter()
        .any(|a| matches!(a.kind, UpstreamAppKind::Sabnzbd | UpstreamAppKind::Nzbget))
        || discovery
            .ecosystem
            .download_clients
            .iter()
            .any(|d| matches!(d.kind, UpstreamAppKind::Sabnzbd | UpstreamAppKind::Nzbget));
    if has_retired_usenet_downloader && discovery.ecosystem.usenet_servers.is_empty() {
        summary_notes.push(RETIRED_USENET_DOWNLOADER_NO_PROVIDER_WARNING.to_string());
    }

    let livetv_plan = if supports(ModuleId::LiveTv)
        && (!discovery.ecosystem.livetv_sources.is_empty()
            || !discovery.ecosystem.livetv_groups.is_empty()
            || !discovery.ecosystem.livetv_channels.is_empty()
            || !discovery.ecosystem.livetv_epg_sources.is_empty())
    {
        Some(crate::types::LiveTvTransitionPlan {
            sources: discovery.ecosystem.livetv_sources.clone(),
            groups: discovery.ecosystem.livetv_groups.clone(),
            channels: discovery.ecosystem.livetv_channels.clone(),
            epg_sources: discovery.ecosystem.livetv_epg_sources.clone(),
        })
    } else {
        None
    };

    TransitionPlan {
        recommended_modules,
        skipped_modules,
        default_backend: has_backend.then_some(default_backend),
        shadow_config_patch,
        native_indexers,
        preserved_download_clients: preserved.clone(),
        livetv_plan,
        artifacts,
        summary_notes,
    }
}

pub fn build_artifacts(
    discovery: &DiscoveryReport,
    topology: &TopologyReport,
    modules: &[ModuleId],
    shadow_patch: &Value,
) -> TransitionArtifacts {
    build_artifacts_with_options(
        discovery,
        topology,
        modules,
        shadow_patch,
        &TransitionPlanOptions::default(),
    )
}

pub fn build_artifacts_with_options(
    discovery: &DiscoveryReport,
    topology: &TopologyReport,
    modules: &[ModuleId],
    shadow_patch: &Value,
    opts: &TransitionPlanOptions,
) -> TransitionArtifacts {
    let bind_addr = opts
        .bind_addr
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("0.0.0.0:8787");
    let bind_port = bind_addr
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .unwrap_or(8787);
    let monarr_toml = render_secret_free_toml_with_options(modules, topology, shadow_patch, opts);
    let docker_compose_yml = render_docker_compose_with_port(topology, bind_port);
    let graph = crate::fence::collect_protected_resources(discovery, topology);
    let eligible = |kind: UpstreamAppKind, module| {
        modules.contains(&ModuleId::Web)
            && modules.contains(&module)
            && discovery.apps.iter().any(|app| {
                app.kind == kind
                    && crate::eligibility::instance_blockers_with_graph(discovery, app, &graph)
                        .is_empty()
            })
    };
    let proxies = catalog_proxy_snippets(
        &format!("127.0.0.1:{bind_port}"),
        eligible(UpstreamAppKind::Sonarr, ModuleId::MediaTv),
        eligible(UpstreamAppKind::Radarr, ModuleId::MediaMovies),
    );
    let (stop_commands, rollback_commands) = build_runbooks(&discovery.apps);

    TransitionArtifacts {
        monarr_toml,
        docker_compose_yml,
        caddy_snippet: proxies.caddy,
        nginx_snippet: proxies.nginx,
        traefik_snippet: proxies.traefik,
        stop_commands,
        rollback_commands,
    }
}

pub fn build_proxy_snippets() -> ProxySnippets {
    build_proxy_snippets_for_target("127.0.0.1:8787")
}

pub fn build_proxy_snippets_for_target(upstream: &str) -> ProxySnippets {
    render_routes(upstream, &["sonarr", "radarr", "qbit"])
}

/// Render only the catalog routes in an effective patch. In particular, a TV
/// activation never redirects torrent clients or a separately managed Radarr.
pub fn catalog_proxy_snippets(upstream: &str, tv: bool, movies: bool) -> ProxySnippets {
    let mut routes = Vec::new();
    if tv {
        routes.push("sonarr");
    }
    if movies {
        routes.push("radarr");
    }
    render_routes(upstream, &routes)
}

fn render_routes(upstream: &str, routes: &[&str]) -> ProxySnippets {
    if routes.is_empty() {
        return ProxySnippets {
            caddy: String::new(),
            nginx: String::new(),
            traefik: String::new(),
        };
    }
    let raw_target = upstream.trim();
    let target = if !raw_target.is_empty() && is_safe_proxy_upstream(raw_target) {
        raw_target
    } else {
        "127.0.0.1:8787"
    };
    let caddy = routes
        .iter()
        .map(|route| {
            format!(
                "handle_path /{route}* {{
    rewrite * /{route}{{uri}}
    reverse_proxy {target}
}}"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let nginx = routes
        .iter()
        .map(|route| {
            format!(
                "location /{route}/ {{
    proxy_pass http://{target}/{route}/;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
}}"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let rule = routes
        .iter()
        .map(|route| format!("PathPrefix(`/{route}`)"))
        .collect::<Vec<_>>()
        .join(" || ");
    let traefik = format!(
        "\
http:
  routers:
    monarr-compat:
      rule: \"{rule}\"
      service: monarr
  services:
    monarr:
      loadBalancer:
        servers:
          - url: \"http://{target}\""
    );

    ProxySnippets {
        caddy,
        nginx,
        traefik,
    }
}

/// Discovery contains no proof of a writer fence, consumer migration or
/// completed handback. Neither stop nor restart commands are justified.
pub fn build_runbooks(_apps: &[DiscoveredApp]) -> (Vec<AppCommandRunbook>, Vec<AppCommandRunbook>) {
    (Vec::new(), Vec::new())
}

fn render_secret_free_toml_with_options(
    modules: &[ModuleId],
    _topology: &TopologyReport,
    shadow_patch: &Value,
    opts: &TransitionPlanOptions,
) -> String {
    let data_dir = if opts.container_mode == Some(false) {
        "./monarr-data"
    } else {
        "/config"
    };
    let bind_addr = opts
        .bind_addr
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("0.0.0.0:8787");

    let mut lines = vec![
        "# Generated by Monarr Transition Service (strictly secret-free; all credentials live in AES-256-GCM SecretVault)".to_string(),
        "# Keep MONARR_VAULT_KEY_FILE=/config/vault.key (or writable data_dir/.vault.key) persistent across restarts.".to_string(),
        String::new(),
        "[general]".to_string(),
        "instance_name = \"monarr\"".to_string(),
        format!(
            "data_dir = \"{}\" # Container volume target; use \"./monarr-data\" for native host runs",
            escape_toml(data_dir)
        ),
        String::new(),
        "[web]".to_string(),
        format!("bind_addr = {}", toml_string(bind_addr)),
        "enable_ui = true".to_string(),
        "enable_mcp_http = false".to_string(),
        "auth_token = \"${MONARR_AUTH_TOKEN}\"".to_string(),
        "auth_bypass_local_lan = false".to_string(),
        "# Keep allow_unauthenticated_non_loopback = false and supply MONARR_AUTH_TOKEN in your environment or SecretVault.".to_string(),
        "allow_unauthenticated_non_loopback = false".to_string(),
        String::new(),
        "[modules]".to_string(),
    ];
    for m in ModuleId::ALL {
        lines.push(format!(
            "{} = {}",
            module_config_key(*m),
            modules.contains(m) && *m != ModuleId::Usenet
        ));
    }
    lines.push(String::new());
    lines.push("[media]".to_string());
    for key in ["tv_root", "movie_root"] {
        if let Some(root) = shadow_patch["media"][key].as_str() {
            lines.push(format!("{key} = \"{}\"", escape_toml(root)));
        }
    }
    if let Some(roots) = shadow_patch
        .pointer("/media/discovery_roots")
        .and_then(Value::as_array)
    {
        let items: Vec<String> = roots
            .iter()
            .filter_map(Value::as_str)
            .map(|s| format!("\"{}\"", escape_toml(s)))
            .collect();
        if !items.is_empty() {
            lines.push(format!("discovery_roots = [{}]", items.join(", ")));
        }
    }
    if let Some(langs) = shadow_patch
        .pointer("/media/subtitle_languages")
        .and_then(Value::as_array)
    {
        let items: Vec<String> = langs
            .iter()
            .filter_map(Value::as_str)
            .map(|s| format!("\"{}\"", escape_toml(s)))
            .collect();
        if !items.is_empty() {
            lines.push(format!("subtitle_languages = [{}]", items.join(", ")));
        }
    }
    lines.push("tv_automation_dry_run = true".to_string());
    lines.push("movie_automation_dry_run = true".to_string());
    lines.push("auto_import_on_complete = false".to_string());

    lines.push(String::new());
    lines.push("[guardian]".to_string());
    lines.push("dry_run = true".to_string());

    if let Some(clients) = shadow_patch.get("clients").and_then(Value::as_object) {
        lines.push(String::new());
        lines.push("[clients]".to_string());
        if let Some(def_be) = clients.get("default_backend").and_then(Value::as_str) {
            lines.push(format!("default_backend = \"{}\"", escape_toml(def_be)));
        }
        if let Some(routes) = clients.get("tracker_routes").and_then(Value::as_object) {
            if !routes.is_empty() {
                lines.push(String::new());
                lines.push("[clients.tracker_routes]".to_string());
                for (k, v) in routes {
                    lines.push(format!(
                        "\"{}\" = \"{}\"",
                        escape_toml(k),
                        escape_toml(v.as_str().unwrap_or("qbittorrent"))
                    ));
                }
            }
        }
        if let Some(qb) = clients.get("qbittorrent").and_then(Value::as_object) {
            lines.push(String::new());
            lines.push("[clients.qbittorrent]".to_string());
            if let Some(id) = qb.get("id").and_then(Value::as_str) {
                lines.push(format!("id = \"{}\"", escape_toml(id)));
            }
            if let Some(url) = qb.get("url").and_then(Value::as_str) {
                lines.push(format!("url = \"{}\"", escape_toml(url)));
            }
            if let Some(user) = qb.get("username").and_then(Value::as_str) {
                lines.push(format!("username = \"{}\"", escape_toml(user)));
            }
            lines.push(
                "password = \"\" # Hydrated from SecretVault (slot: clients.qbittorrent.password; placeholder: ${QBIT_PASSWORD})"
                    .to_string(),
            );
            lines.push("read_only = true".to_string());
            lines.push("allowed_write_categories = []".to_string());
            if let Some(pms) = qb.get("path_mappings").and_then(Value::as_array) {
                for pm in pms.iter().filter_map(Value::as_object) {
                    if let (Some(rem), Some(loc)) = (
                        pm.get("remote_prefix").and_then(Value::as_str),
                        pm.get("local_prefix").and_then(Value::as_str),
                    ) {
                        lines.push("[[clients.qbittorrent.path_mappings]]".to_string());
                        lines.push(format!("remote_prefix = \"{}\"", escape_toml(rem)));
                        lines.push(format!("local_prefix = \"{}\"", escape_toml(loc)));
                    }
                }
            }
        }
        if let Some(qbs) = clients
            .get("qbittorrent_instances")
            .and_then(Value::as_array)
        {
            for qb in qbs.iter().filter_map(Value::as_object) {
                lines.push(String::new());
                lines.push("[[clients.qbittorrent_instances]]".to_string());
                if let Some(id) = qb.get("id").and_then(Value::as_str) {
                    lines.push(format!("id = \"{}\"", escape_toml(id)));
                }
                if let Some(url) = qb.get("url").and_then(Value::as_str) {
                    lines.push(format!("url = \"{}\"", escape_toml(url)));
                }
                if let Some(user) = qb.get("username").and_then(Value::as_str) {
                    lines.push(format!("username = \"{}\"", escape_toml(user)));
                }
                lines.push(
                    "password = \"\" # Hydrated from SecretVault (placeholder: ${QBIT_INSTANCE_PASSWORD})"
                        .to_string(),
                );
                lines.push("read_only = true".to_string());
                if let Some(pms) = qb.get("path_mappings").and_then(Value::as_array) {
                    for pm in pms.iter().filter_map(Value::as_object) {
                        if let (Some(rem), Some(loc)) = (
                            pm.get("remote_prefix").and_then(Value::as_str),
                            pm.get("local_prefix").and_then(Value::as_str),
                        ) {
                            lines.push(
                                "[[clients.qbittorrent_instances.path_mappings]]".to_string(),
                            );
                            lines.push(format!("remote_prefix = \"{}\"", escape_toml(rem)));
                            lines.push(format!("local_prefix = \"{}\"", escape_toml(loc)));
                        }
                    }
                }
            }
        }
        if let Some(tr) = clients.get("transmission").and_then(Value::as_object) {
            lines.push(String::new());
            lines.push("[clients.transmission]".to_string());
            if let Some(url) = tr.get("url").and_then(Value::as_str) {
                lines.push(format!("url = \"{}\"", escape_toml(url)));
            }
            if let Some(user) = tr.get("username").and_then(Value::as_str) {
                lines.push(format!("username = \"{}\"", escape_toml(user)));
            }
            lines.push(
                "# password hydrated from SecretVault (slot: clients.transmission.password; placeholder: ${TRANSMISSION_PASSWORD})"
                    .to_string(),
            );
            lines.push("read_only = true".to_string());
        }
    }

    if let Some(plex) = shadow_patch.get("plex").and_then(Value::as_object) {
        lines.push(String::new());
        lines.push("[plex]".to_string());
        lines.push(format!(
            "enabled = {}",
            plex.get("enabled").and_then(Value::as_bool).unwrap_or(true)
        ));
        if let Some(url) = plex.get("url").and_then(Value::as_str) {
            lines.push(format!("url = \"{}\"", escape_toml(url)));
        }
        lines.push(
            "# token hydrated from SecretVault (slot: plex.token; placeholder: ${PLEX_TOKEN})"
                .to_string(),
        );
    }

    if let Some(usenet) = shadow_patch.get("usenet").and_then(Value::as_object) {
        lines.push(String::new());
        lines.push("[usenet]".to_string());
        if let Some(dl) = usenet.get("download_dir").and_then(Value::as_str) {
            lines.push(format!("download_dir = \"{}\"", escape_toml(dl)));
        }
        if let Some(srvs) = usenet.get("servers").and_then(Value::as_array) {
            for s in srvs.iter().filter_map(Value::as_object) {
                lines.push(String::new());
                lines.push("[[usenet.servers]]".to_string());
                if let Some(n) = s.get("name").and_then(Value::as_str) {
                    lines.push(format!("name = \"{}\"", escape_toml(n)));
                }
                if let Some(h) = s.get("host").and_then(Value::as_str) {
                    lines.push(format!("host = \"{}\"", escape_toml(h)));
                }
                if let Some(p) = s.get("port").and_then(Value::as_u64) {
                    lines.push(format!("port = {p}"));
                }
                if let Some(tls) = s.get("use_tls").and_then(Value::as_bool) {
                    lines.push(format!("use_tls = {tls}"));
                }
                if let Some(u) = s.get("username").and_then(Value::as_str) {
                    lines.push(format!("username = \"{}\"", escape_toml(u)));
                }
                if let Some(reference) = s
                    .get("password")
                    .or_else(|| s.get("password_slot"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                {
                    lines.push(format!("password = {}", toml_string(reference)));
                }
                if let Some(c) = s.get("connections").and_then(Value::as_u64) {
                    lines.push(format!("connections = {c}"));
                }
                if let Some(prio) = s.get("priority").and_then(Value::as_u64) {
                    lines.push(format!("priority = {prio}"));
                }
            }
        }
    }

    if let Some(racer) = shadow_patch.get("racer").and_then(Value::as_object) {
        lines.push(String::new());
        lines.push("[racer]".to_string());
        lines.push(format!(
            "listen_only = {}",
            racer
                .get("listen_only")
                .and_then(Value::as_bool)
                .unwrap_or(true)
        ));
        if let Some(nets) = racer.get("irc_networks").and_then(Value::as_array) {
            for n in nets.iter().filter_map(Value::as_object) {
                lines.push(String::new());
                lines.push("[[racer.irc_networks]]".to_string());
                if let Some(name) = n.get("name").and_then(Value::as_str) {
                    lines.push(format!("name = \"{}\"", escape_toml(name)));
                }
                if let Some(srv) = n.get("server").and_then(Value::as_str) {
                    lines.push(format!("server = \"{}\"", escape_toml(srv)));
                }
                if let Some(port) = n.get("port").and_then(Value::as_u64) {
                    lines.push(format!("port = {port}"));
                }
                if let Some(tls) = n.get("use_tls").and_then(Value::as_bool) {
                    lines.push(format!("use_tls = {tls}"));
                }
                if let Some(nick) = n.get("nick").and_then(Value::as_str) {
                    lines.push(format!("nick = \"{}\"", escape_toml(nick)));
                }
                if let Some(su) = n.get("sasl_username").and_then(Value::as_str) {
                    lines.push(format!("sasl_username = \"{}\"", escape_toml(su)));
                }
                if let Some(chans) = n.get("channels").and_then(Value::as_array) {
                    let ch_items: Vec<String> = chans
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|c| format!("\"{}\"", escape_toml(c)))
                        .collect();
                    lines.push(format!("channels = [{}]", ch_items.join(", ")));
                }
                lines.push(
                    "# nickserv_password / sasl_password hydrated from SecretVault (placeholder: ${IRC_AUTH_PASSWORD})"
                        .to_string(),
                );
            }
        }
    }

    if let Some(cs) = shadow_patch.get("crossseed").and_then(Value::as_object) {
        lines.push(String::new());
        lines.push("[crossseed]".to_string());
        lines.push("enabled_on_complete = false".to_string());
        lines.push("dry_run = true".to_string());
        if let Some(ld) = cs.get("link_dir").and_then(Value::as_str) {
            lines.push(format!("link_dir = \"{}\"", escape_toml(ld)));
        }
        if let Some(dds) = cs.get("data_dirs").and_then(Value::as_array) {
            let items: Vec<String> = dds
                .iter()
                .filter_map(Value::as_str)
                .map(|s| format!("\"{}\"", escape_toml(s)))
                .collect();
            if !items.is_empty() {
                lines.push(format!("data_dirs = [{}]", items.join(", ")));
            }
        }
    }

    if let Some(arr) = shadow_patch.get("arr_sync").and_then(Value::as_array) {
        for item in arr {
            let kind = item
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("prowlarr");
            if matches!(
                kind.to_ascii_lowercase().as_str(),
                "sonarr" | "radarr" | "sabnzbd" | "nzbget"
            ) {
                continue;
            }
            let id = item.get("id").and_then(Value::as_str).unwrap_or("arr");
            lines.push(String::new());
            lines.push("[[arr_sync]]".to_string());
            lines.push(format!("id = \"{}\"", escape_toml(id)));
            lines.push(format!(
                "name = \"{}\"",
                escape_toml(item.get("name").and_then(Value::as_str).unwrap_or("Arr"))
            ));
            lines.push(format!("kind = \"{}\"", escape_toml(kind)));
            lines.push(format!(
                "url = \"{}\"",
                escape_toml(item.get("url").and_then(Value::as_str).unwrap_or(""))
            ));
            lines.push(format!(
                "api_key = \"\" # Hydrated from SecretVault (slot: arr_sync.{}.api_key; placeholder: ${{ARR_API_KEY}})",
                sanitize_comment(id)
            ));
            if let Some(si) = item.get("sync_indexers").and_then(Value::as_bool) {
                lines.push(format!("sync_indexers = {si}"));
            }
            if let Some(sl) = item.get("sync_library").and_then(Value::as_bool) {
                lines.push(format!("sync_library = {sl}"));
            }
        }
    }

    lines.join("\n")
}

fn render_docker_compose_with_port(topology: &TopologyReport, web_port: u16) -> String {
    let mut vols = vec!["      - ./monarr-data:/config".to_string()];
    for flag in &topology.docker_volume_flags {
        let escaped = serde_json::to_string(flag).unwrap_or_else(|_| "\"\"".to_string());
        vols.push(format!("      - {escaped}"));
    }
    format!(
        "services:\n  monarr:\n    image: ghcr.io/getmonarr/monarr:latest\n    container_name: monarr\n    restart: unless-stopped\n    ports:\n      - \"{web_port}:{web_port}\"\n    extra_hosts:\n      - \"host.docker.internal:host-gateway\"\n    environment:\n      - PUID=${{PUID:-1000}}\n      - PGID=${{PGID:-1000}}\n      - TZ=${{TZ:-UTC}}\n      - MONARR_DATA_DIR=/config\n      - MONARR_CONFIG=/config/monarr.toml\n      - MONARR_VAULT_KEY_FILE=${{MONARR_VAULT_KEY_FILE:-/config/vault.key}}\n      - MIMALLOC_PURGE_DELAY=0\n      - MIMALLOC_PURGE_DECOMMITS=1\n      - MIMALLOC_ARENA_EAGER_COMMIT=0\n      # Optional secret placeholders (stored encrypted in SecretVault once imported):\n      # - MONARR_AUTH_TOKEN=${{MONARR_AUTH_TOKEN:-}}\n      # Optional opt-in Docker discovery via read-only socket proxy (do not mount Docker socket directly):\n      # - DOCKER_HOST=tcp://docker-socket-proxy:2375\n    volumes:\n{}\n    healthcheck:\n      test: [\"CMD-SHELL\", \"(command -v curl >/dev/null 2>&1 && curl -fsS http://127.0.0.1:{web_port}/healthz >/dev/null) || wget -qO- http://127.0.0.1:{web_port}/healthz >/dev/null 2>&1 || exit 1\"]\n      interval: 30s\n      timeout: 5s\n      retries: 3",
        vols.join("\n")
    )
}

fn toml_string(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// Escape text for a double-quoted TOML string.
fn escape_toml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' | '"' => out.extend(['\\', c]),
            c if c.is_ascii_control() => out.push_str(&format!("\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

fn sanitize_comment(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && *c != '\r' && *c != '\n')
        .collect()
}

fn is_safe_proxy_upstream(raw: &str) -> bool {
    // Require strict host:port or [ipv6]:port without whitespace, controls, or proxy delimiters.
    let Some((host, port_str)) = raw.rsplit_once(':') else {
        return false;
    };
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if port_str.parse::<u16>().is_err() {
        return false;
    }
    if host.is_empty() {
        return false;
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return inner.parse::<std::net::Ipv6Addr>().is_ok();
    }
    host.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exported_toml_keeps_windows_paths_and_quotes() {
        for raw in [r"D:\TV\new", r#"a "b" 'c'"#, "tab\there\u{7f}", "Séries"] {
            let doc: toml::Value =
                toml::from_str(&format!("v = \"{}\"", escape_toml(raw))).expect(raw);
            assert_eq!(doc["v"].as_str(), Some(raw));
        }
    }

    #[test]
    fn docker_compose_and_toml_use_hardened_image_auth_env_and_no_default_docker_sock() {
        let topo = TopologyReport::default();
        let compose = render_docker_compose_with_port(&topo, 8787);
        assert!(
            !compose.contains("docker.sock:ro") && !compose.contains("/var/run/docker.sock"),
            "default docker-compose.yml must not mount docker.sock:\n{compose}"
        );
        assert!(
            compose.contains("DOCKER_HOST"),
            "docker-compose.yml should include opt-in DOCKER_HOST proxy guidance:\n{compose}"
        );
        assert!(
            compose.contains("image: ghcr.io/getmonarr/monarr:latest"),
            "docker-compose.yml must reference ghcr.io/getmonarr/monarr:latest:\n{compose}"
        );
        assert!(
            !compose.contains("ghcr.io/monarr/monarr:latest"),
            "stale image org ghcr.io/monarr/monarr:latest must not appear"
        );
        assert!(
            compose.contains("MONARR_AUTH_TOKEN"),
            "docker-compose.yml must align auth env var to MONARR_AUTH_TOKEN:\n{compose}"
        );
        assert!(
            !compose.contains("MONARR_WEB_AUTH_TOKEN"),
            "stale MONARR_WEB_AUTH_TOKEN must not appear in compose"
        );

        let toml = render_secret_free_toml_with_options(
            &[ModuleId::Web],
            &topo,
            &Value::Object(Default::default()),
            &TransitionPlanOptions::default(),
        );
        assert!(
            toml.contains("MONARR_AUTH_TOKEN"),
            "generated monarr.toml comment must reference MONARR_AUTH_TOKEN:\n{toml}"
        );
        assert!(
            !toml.contains("MONARR_WEB_AUTH_TOKEN"),
            "stale MONARR_WEB_AUTH_TOKEN must not appear in monarr.toml"
        );
    }

    #[test]
    fn module_config_key_maps_books_and_illustrated_and_keeps_them_disabled_in_plan() {
        assert_eq!(module_config_key(ModuleId::MediaBooks), "book_catalog");
        assert_eq!(
            module_config_key(ModuleId::MediaIllustrated),
            "illustrated_catalog"
        );

        let toml = render_secret_free_toml_with_options(
            &[ModuleId::Web],
            &TopologyReport::default(),
            &Value::Object(Default::default()),
            &TransitionPlanOptions::default(),
        );
        assert!(toml.contains("book_catalog = false"), "{toml}");
        assert!(toml.contains("illustrated_catalog = false"), "{toml}");
    }

    #[test]
    fn plan_omits_usenet_queues_and_sonarr_radarr_arr_sync_while_preserving_native_nntp_and_mappings(
    ) {
        use crate::types::{
            AppFamily, AuthHarvestStatus, DiscoveredApp, DiscoverySource, HarvestedEcosystemData,
            HarvestedUsenetServer, TrackerWhitelistCheck,
        };
        use std::path::PathBuf;

        let make_app =
            |id: &str, kind: UpstreamAppKind, url: &str, vault_slots: Vec<&str>| DiscoveredApp {
                id: id.into(),
                kind,
                name: kind.display_name().into(),
                family: kind.family(),
                sources: vec![DiscoverySource::LocalFilesystem],
                url: Some(url.into()),
                candidate_urls: Vec::new(),
                url_base: None,
                port: Some(kind.default_port()),
                reachable: false,
                container_id: None,
                container_name: None,
                container_image: None,
                container_running: None,
                compose_file: None,
                compose_service: None,
                unraid_template: None,
                config_dir: None,
                config_file: None,
                db_file: None,
                mounts: Vec::new(),
                root_folders: Vec::new(),
                download_dirs: Vec::new(),
                username: None,
                vault_slots: vault_slots.into_iter().map(String::from).collect(),
                auth_status: AuthHarvestStatus::HarvestedFromConfig,
                recommended_modules: kind.recommended_modules().to_vec(),
                notes: Vec::new(),
                metadata: BTreeMap::new(),
            };

        let mut sonarr = make_app(
            "sonarr",
            UpstreamAppKind::Sonarr,
            "http://127.0.0.1:8989",
            vec!["arr_sync.sonarr.api_key"],
        );
        sonarr.root_folders.push(PathBuf::from("/media/tv"));
        sonarr.metadata.insert("db_series_count".into(), json!(3));

        let mut radarr = make_app(
            "radarr",
            UpstreamAppKind::Radarr,
            "http://127.0.0.1:7878",
            vec!["arr_sync.radarr.api_key"],
        );
        radarr.root_folders.push(PathBuf::from("/media/movies"));
        radarr.metadata.insert("db_movies_count".into(), json!(5));

        let prowlarr = make_app(
            "prowlarr",
            UpstreamAppKind::Prowlarr,
            "http://127.0.0.1:9696",
            vec!["arr_sync.prowlarr.api_key"],
        );
        let sab = make_app(
            "sabnzbd",
            UpstreamAppKind::Sabnzbd,
            "http://127.0.0.1:8081",
            vec!["arr_sync.sabnzbd.api_key"],
        );
        let nzbget = make_app(
            "nzbget",
            UpstreamAppKind::Nzbget,
            "http://127.0.0.1:6789",
            vec!["clients.nzbget.password"],
        );
        let qbit = DiscoveredApp {
            family: AppFamily::DownloadClients,
            username: Some("admin".into()),
            ..make_app(
                "qbittorrent",
                UpstreamAppKind::Qbittorrent,
                "http://127.0.0.1:8080",
                vec!["clients.qbittorrent.password"],
            )
        };

        let discovery = DiscoveryReport {
            discovered_at: chrono::Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![sonarr, radarr, prowlarr, sab, nzbget, qbit],
            ecosystem: HarvestedEcosystemData {
                usenet_servers: vec![
                    HarvestedUsenetServer {
                        source_app_id: "sabnzbd".into(),
                        name: "news.example.com".into(),
                        host: "news.example.com".into(),
                        port: 563,
                        tls: true,
                        username: Some("nzbuser".into()),
                        connections: 20,
                        priority: 0,
                        retention_days: Some(3000),
                        password_slot: Some("usenet.news_primary.password".into()),
                    },
                    HarvestedUsenetServer {
                        source_app_id: "nzbget".into(),
                        name: "backup.example.net".into(),
                        host: "backup.example.net".into(),
                        port: 119,
                        tls: false,
                        username: None,
                        connections: 10,
                        priority: 5,
                        retention_days: Some(1500),
                        password_slot: Some("usenet.news_backup.password".into()),
                    },
                ],
                remote_path_mappings: vec![HarvestedRemotePathMapping {
                    source_app_id: "sonarr".into(),
                    host: "127.0.0.1".into(),
                    remote_path: PathBuf::from("/downloads"),
                    local_path: PathBuf::from("/data/downloads"),
                }],
                ..Default::default()
            },
            secrets_sealed_count: 4,
            unresolved_secrets: Vec::new(),
            warnings: Vec::new(),
        };

        let mut topology = TopologyReport::default();
        topology.resolved_tv_roots.push(PathBuf::from("/media/tv"));
        topology
            .resolved_movie_roots
            .push(PathBuf::from("/media/movies"));
        topology
            .resolved_download_roots
            .push(PathBuf::from("/data/downloads"));
        topology.whitelist_checks.push(TrackerWhitelistCheck {
            domain: "broadcasthe.net".into(),
            indexer_name: "BTN".into(),
            strict_whitelist: true,
            forced_backend: TransferBackendKind::Qbittorrent,
            reason: "strict whitelist".into(),
        });

        let plan = build_transition_plan(&discovery, &topology);
        let replay = build_transition_plan(&discovery, &topology);
        assert_eq!(replay.shadow_config_patch, plan.shadow_config_patch);
        assert_eq!(replay.artifacts.monarr_toml, plan.artifacts.monarr_toml);
        assert_eq!(replay.summary_notes, plan.summary_notes);
        assert_eq!(replay.default_backend, plan.default_backend);
        assert_eq!(replay.recommended_modules, plan.recommended_modules);

        assert!(plan.shadow_config_patch.pointer("/usenet/queues").is_none());
        assert!(plan
            .shadow_config_patch
            .pointer("/clients/sabnzbd")
            .is_none());
        assert!(plan
            .shadow_config_patch
            .pointer("/clients/nzbget")
            .is_none());
        assert!(!plan
            .summary_notes
            .iter()
            .any(|n| n == RETIRED_USENET_DOWNLOADER_NO_PROVIDER_WARNING));
        assert!(plan.artifacts.stop_commands.is_empty());
        assert!(plan.artifacts.rollback_commands.is_empty());
        assert!(plan.recommended_modules.contains(&ModuleId::MediaTv));
        assert!(plan.recommended_modules.contains(&ModuleId::MediaMovies));
        assert!(plan.recommended_modules.contains(&ModuleId::Usenet));

        let arr_sync = plan.shadow_config_patch["arr_sync"]
            .as_array()
            .expect("prowlarr arr_sync preserved");
        assert_eq!(arr_sync.len(), 1);
        assert_eq!(arr_sync[0]["kind"], "prowlarr");

        assert!(!plan.artifacts.monarr_toml.contains("sabnzbd"));
        assert!(!plan.artifacts.monarr_toml.contains("nzbget"));
        assert!(!plan
            .artifacts
            .monarr_toml
            .contains("arr_sync.sabnzbd.api_key"));
        assert!(!plan
            .artifacts
            .monarr_toml
            .contains("clients.nzbget.password"));

        let parsed: monarr_core::MonarrConfig =
            toml::from_str(&plan.artifacts.monarr_toml).expect("valid generated monarr.toml");
        assert!(parsed.usenet.queues.is_empty());
        assert!(!parsed.modules.usenet);
        assert_eq!(parsed.usenet.servers.len(), 2);
        assert_eq!(parsed.usenet.servers[0].host, "news.example.com");
        assert_eq!(parsed.usenet.servers[0].port, 563);
        assert!(parsed.usenet.servers[0].use_tls);
        assert_eq!(
            parsed.usenet.servers[0].username.as_deref(),
            Some("nzbuser")
        );
        assert_eq!(parsed.usenet.servers[0].connections, 20);
        assert_eq!(parsed.usenet.servers[0].priority, 0);
        assert_eq!(
            parsed.usenet.servers[0]
                .password
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("${secret:usenet.news_primary.password}")
        );
        assert_eq!(parsed.usenet.servers[1].host, "backup.example.net");
        assert_eq!(parsed.usenet.servers[1].port, 119);
        assert!(!parsed.usenet.servers[1].use_tls);
        assert_eq!(parsed.usenet.servers[1].username, None);
        assert_eq!(parsed.usenet.servers[1].connections, 10);
        assert_eq!(parsed.usenet.servers[1].priority, 5);
        assert_eq!(
            parsed.usenet.servers[1]
                .password
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("${secret:usenet.news_backup.password}")
        );
        assert_eq!(parsed.usenet.download_dir, PathBuf::from("/data/downloads"));
        assert_eq!(parsed.arr_sync.len(), 1);
        assert_eq!(
            parsed.arr_sync[0].kind,
            monarr_core::config::ArrAppKind::Prowlarr
        );
        assert!(parsed.modules.media_tv && parsed.modules.media_movies);
        assert_eq!(
            parsed.clients.default_backend,
            TransferBackendKind::Qbittorrent
        );
        assert_eq!(
            parsed.clients.tracker_routes.get("broadcasthe.net"),
            Some(&TransferBackendKind::Qbittorrent)
        );
        let qbit_cfg = parsed.clients.qbittorrent.as_ref().expect("qbit preserved");
        assert_eq!(qbit_cfg.path_mappings.len(), 1);
        assert!(plan.artifacts.caddy_snippet.contains("/sonarr"));
        assert!(plan.artifacts.caddy_snippet.contains("/radarr"));

        // Even if a raw shadow patch contains usenet.queues or sonarr/radarr arr_sync, TOML export strips them.
        let raw_shadow = json!({
            "usenet": {
                "download_dir": "/data/downloads",
                "queues": [{
                    "id": "sabnzbd",
                    "driver": "sabnzbd",
                    "url": "http://127.0.0.1:8081",
                    "api_key": "${secret:arr_sync.sabnzbd.api_key}"
                }]
            },
            "arr_sync": [
                {"id": "sonarr", "name": "Sonarr", "kind": "sonarr", "url": "http://127.0.0.1:8989"},
                {"id": "radarr", "name": "Radarr", "kind": "radarr", "url": "http://127.0.0.1:7878"},
                {"id": "prowlarr", "name": "Prowlarr", "kind": "prowlarr", "url": "http://127.0.0.1:9696"}
            ]
        });
        let raw_toml = render_secret_free_toml_with_options(
            &[ModuleId::Web, ModuleId::Usenet, ModuleId::Indexers],
            &topology,
            &raw_shadow,
            &TransitionPlanOptions::default(),
        );
        assert!(!raw_toml.contains("[[usenet.queues]]"), "{raw_toml}");
        assert!(!raw_toml.contains("kind = \"sonarr\""), "{raw_toml}");
        assert!(!raw_toml.contains("kind = \"radarr\""), "{raw_toml}");
        assert!(raw_toml.contains("kind = \"prowlarr\""), "{raw_toml}");
    }

    #[test]
    fn plan_warns_when_retired_usenet_downloader_lacks_native_provider_even_with_torrent() {
        use crate::types::{
            AppFamily, AuthHarvestStatus, DiscoveredApp, DiscoverySource, HarvestedDownloadClient,
            HarvestedEcosystemData,
        };
        use std::path::PathBuf;

        let make_app =
            |id: &str, kind: UpstreamAppKind, url: &str, vault_slots: Vec<&str>| DiscoveredApp {
                id: id.into(),
                kind,
                name: kind.display_name().into(),
                family: kind.family(),
                sources: vec![DiscoverySource::LocalFilesystem],
                url: Some(url.into()),
                candidate_urls: Vec::new(),
                url_base: None,
                port: Some(kind.default_port()),
                reachable: false,
                container_id: None,
                container_name: None,
                container_image: None,
                container_running: None,
                compose_file: None,
                compose_service: None,
                unraid_template: None,
                config_dir: None,
                config_file: None,
                db_file: None,
                mounts: Vec::new(),
                root_folders: Vec::new(),
                download_dirs: Vec::new(),
                username: None,
                vault_slots: vault_slots.into_iter().map(String::from).collect(),
                auth_status: AuthHarvestStatus::HarvestedFromConfig,
                recommended_modules: kind.recommended_modules().to_vec(),
                notes: Vec::new(),
                metadata: BTreeMap::new(),
            };

        let sab = make_app(
            "sabnzbd",
            UpstreamAppKind::Sabnzbd,
            "http://127.0.0.1:8081",
            vec!["arr_sync.sabnzbd.api_key"],
        );
        let nzbget = make_app(
            "nzbget",
            UpstreamAppKind::Nzbget,
            "http://127.0.0.1:6789",
            vec!["clients.nzbget.password"],
        );
        let qbit = DiscoveredApp {
            family: AppFamily::DownloadClients,
            username: Some("admin".into()),
            ..make_app(
                "qbittorrent",
                UpstreamAppKind::Qbittorrent,
                "http://127.0.0.1:8080",
                vec!["clients.qbittorrent.password"],
            )
        };

        let discovery = DiscoveryReport {
            discovered_at: chrono::Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![sab, nzbget, qbit],
            ecosystem: HarvestedEcosystemData {
                download_clients: vec![HarvestedDownloadClient {
                    source_app_id: "sonarr".into(),
                    kind: UpstreamAppKind::Sabnzbd,
                    name: "SABnzbd".into(),
                    url: "http://127.0.0.1:8081".into(),
                    username: Some("sabuser".into()),
                    category: Some("tv".into()),
                    password_slot: Some("clients.sabnzbd.password".into()),
                    api_key_slot: Some("arr_sync.sabnzbd.api_key".into()),
                }],
                ..Default::default()
            },
            secrets_sealed_count: 3,
            unresolved_secrets: Vec::new(),
            warnings: Vec::new(),
        };

        let mut topology = TopologyReport::default();
        topology
            .resolved_download_roots
            .push(PathBuf::from("/data/downloads"));

        let plan_a = build_transition_plan(&discovery, &topology);
        let plan_b = build_transition_plan(&discovery, &topology);
        assert_eq!(plan_a.shadow_config_patch, plan_b.shadow_config_patch);
        assert_eq!(plan_a.artifacts.monarr_toml, plan_b.artifacts.monarr_toml);
        assert_eq!(plan_a.summary_notes, plan_b.summary_notes);
        assert_eq!(plan_a.default_backend, plan_b.default_backend);

        let warning = plan_a
            .summary_notes
            .iter()
            .find(|n| n.as_str() == RETIRED_USENET_DOWNLOADER_NO_PROVIDER_WARNING)
            .expect("missing-provider summary warning emitted even when torrent is available");
        assert!(!warning.contains("127.0.0.1"));
        assert!(!warning.contains("8081"));
        assert!(!warning.contains("6789"));
        assert!(!warning.contains("sabuser"));
        assert!(!warning.contains("arr_sync"));

        assert!(plan_a.shadow_config_patch.get("usenet").is_none());
        assert!(plan_a
            .shadow_config_patch
            .pointer("/clients/sabnzbd")
            .is_none());
        assert!(plan_a
            .shadow_config_patch
            .pointer("/clients/nzbget")
            .is_none());
        assert!(plan_a.shadow_config_patch.get("arr_sync").is_none());
        assert!(!plan_a.artifacts.monarr_toml.contains("sabnzbd"));
        assert!(!plan_a.artifacts.monarr_toml.contains("nzbget"));
        assert!(!plan_a.artifacts.monarr_toml.contains("sabuser"));
        assert!(plan_a.artifacts.stop_commands.is_empty());
        assert!(plan_a.artifacts.rollback_commands.is_empty());

        let parsed: monarr_core::MonarrConfig =
            toml::from_str(&plan_a.artifacts.monarr_toml).expect("valid generated monarr.toml");
        assert!(!parsed.modules.usenet);
        assert!(parsed.usenet.servers.is_empty());
        assert!(parsed.usenet.queues.is_empty());
        assert_eq!(
            parsed.clients.default_backend,
            TransferBackendKind::Qbittorrent
        );
        assert!(parsed.clients.qbittorrent.is_some());
    }

    #[test]
    fn plan_filters_retired_downloader_mappings_across_qbit_instances_preserving_loopback_media_and_explicit_qbit(
    ) {
        use crate::types::{
            AppFamily, AuthHarvestStatus, DiscoveredApp, DiscoverySource, HarvestedEcosystemData,
        };
        use std::path::PathBuf;

        let make_app = |id: &str, kind: UpstreamAppKind, url: &str| DiscoveredApp {
            id: id.into(),
            kind,
            name: id.into(),
            family: kind.family(),
            sources: vec![DiscoverySource::LocalFilesystem],
            url: Some(url.into()),
            candidate_urls: Vec::new(),
            url_base: None,
            port: Some(kind.default_port()),
            reachable: false,
            container_id: None,
            container_name: None,
            container_image: None,
            container_running: None,
            compose_file: None,
            compose_service: None,
            unraid_template: None,
            config_dir: None,
            config_file: None,
            db_file: None,
            mounts: Vec::new(),
            root_folders: Vec::new(),
            download_dirs: Vec::new(),
            username: None,
            vault_slots: Vec::new(),
            auth_status: AuthHarvestStatus::NoAuthRequired,
            recommended_modules: kind.recommended_modules().to_vec(),
            notes: Vec::new(),
            metadata: BTreeMap::new(),
        };

        let sab = make_app(
            "sabnzbd-legacy",
            UpstreamAppKind::Sabnzbd,
            "http://127.0.0.1:8081",
        );
        let nzb = make_app(
            "nzbget-legacy",
            UpstreamAppKind::Nzbget,
            "http://127.0.0.1:6789",
        );
        let sonarr = make_app("sonarr", UpstreamAppKind::Sonarr, "http://127.0.0.1:8989");
        let mut qbit_primary = make_app(
            "qbittorrent",
            UpstreamAppKind::Qbittorrent,
            "http://127.0.0.1:8080",
        );
        qbit_primary.family = AppFamily::DownloadClients;
        let mut qbit_extra = make_app(
            "qbit-extra",
            UpstreamAppKind::Qbittorrent,
            "http://qbit-extra.lan:8082",
        );
        qbit_extra.family = AppFamily::DownloadClients;

        let discovery = DiscoveryReport {
            discovered_at: chrono::Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![sab, nzb, sonarr, qbit_primary, qbit_extra],
            ecosystem: HarvestedEcosystemData {
                remote_path_mappings: vec![
                    // Explicit retired (unscoped, loopback, spoofed qbit, and retired host alias)
                    HarvestedRemotePathMapping {
                        source_app_id: "sabnzbd-legacy".into(),
                        host: String::new(),
                        remote_path: PathBuf::from("/sab/unscoped"),
                        local_path: PathBuf::from("/data/sab_unscoped"),
                    },
                    HarvestedRemotePathMapping {
                        source_app_id: "sabnzbd-legacy".into(),
                        host: "127.0.0.1".into(),
                        remote_path: PathBuf::from("/sab/loopback"),
                        local_path: PathBuf::from("/data/sab_loopback"),
                    },
                    HarvestedRemotePathMapping {
                        source_app_id: "nzbget-legacy".into(),
                        host: "qbittorrent".into(),
                        remote_path: PathBuf::from("/nzb/spoofed_primary"),
                        local_path: PathBuf::from("/data/nzb_spoofed_primary"),
                    },
                    HarvestedRemotePathMapping {
                        source_app_id: "nzbget".into(),
                        host: "qbit-extra.lan".into(),
                        remote_path: PathBuf::from("/nzb/spoofed_extra"),
                        local_path: PathBuf::from("/data/nzb_spoofed_extra"),
                    },
                    HarvestedRemotePathMapping {
                        source_app_id: "sonarr".into(),
                        host: "sabnzbd-legacy".into(),
                        remote_path: PathBuf::from("/sab/alias"),
                        local_path: PathBuf::from("/data/sab_alias"),
                    },
                    // Mixed source_app_id collision: retired row and valid media-app row on 127.0.0.1
                    HarvestedRemotePathMapping {
                        source_app_id: "sonarr".into(),
                        host: "127.0.0.1".into(),
                        remote_path: PathBuf::from("/downloads/tv"),
                        local_path: PathBuf::from("/data/tv"),
                    },
                    // Valid explicit qbit mappings for primary and extra instances
                    HarvestedRemotePathMapping {
                        source_app_id: "qbittorrent".into(),
                        host: "qbittorrent".into(),
                        remote_path: PathBuf::from("/downloads/explicit_primary"),
                        local_path: PathBuf::from("/data/explicit_primary"),
                    },
                    HarvestedRemotePathMapping {
                        source_app_id: "qbit-extra".into(),
                        host: "qbit-extra.lan".into(),
                        remote_path: PathBuf::from("/downloads/explicit_extra"),
                        local_path: PathBuf::from("/data/explicit_extra"),
                    },
                ],
                ..Default::default()
            },
            secrets_sealed_count: 0,
            unresolved_secrets: Vec::new(),
            warnings: Vec::new(),
        };

        let plan = build_transition_plan(&discovery, &TopologyReport::default());
        for forbidden in [
            "/sab/unscoped",
            "/sab/loopback",
            "/nzb/spoofed_primary",
            "/nzb/spoofed_extra",
            "/sab/alias",
        ] {
            assert!(
                !plan.artifacts.monarr_toml.contains(forbidden),
                "retired mapping leaked into monarr.toml: {forbidden}"
            );
        }

        let parsed: monarr_core::MonarrConfig =
            toml::from_str(&plan.artifacts.monarr_toml).expect("valid generated monarr.toml");
        let primary_cfg = parsed
            .clients
            .qbittorrent
            .as_ref()
            .expect("primary qbit preserved");
        assert_eq!(
            primary_cfg.path_mappings,
            vec![
                RemotePathMapping {
                    remote_prefix: "/downloads/tv".into(),
                    local_prefix: "/data/tv".into(),
                },
                RemotePathMapping {
                    remote_prefix: "/downloads/explicit_primary".into(),
                    local_prefix: "/data/explicit_primary".into(),
                },
            ]
        );
        assert_eq!(parsed.clients.qbittorrent_instances.len(), 1);
        assert_eq!(
            parsed.clients.qbittorrent_instances[0].path_mappings,
            vec![RemotePathMapping {
                remote_prefix: "/downloads/explicit_extra".into(),
                local_prefix: "/data/explicit_extra".into(),
            }]
        );
    }

    #[test]
    fn plan_filters_retired_mappings_and_shared_hostname_ambiguity_in_download_clients_fallback() {
        use crate::types::{
            AuthHarvestStatus, DiscoveredApp, DiscoverySource, HarvestedDownloadClient,
            HarvestedEcosystemData,
        };
        use std::path::PathBuf;

        let make_app = |id: &str, kind: UpstreamAppKind, url: &str| DiscoveredApp {
            id: id.into(),
            kind,
            name: id.into(),
            family: kind.family(),
            sources: vec![DiscoverySource::LocalFilesystem],
            url: Some(url.into()),
            candidate_urls: Vec::new(),
            url_base: None,
            port: Some(kind.default_port()),
            reachable: false,
            container_id: None,
            container_name: None,
            container_image: None,
            container_running: None,
            compose_file: None,
            compose_service: None,
            unraid_template: None,
            config_dir: None,
            config_file: None,
            db_file: None,
            mounts: Vec::new(),
            root_folders: Vec::new(),
            download_dirs: Vec::new(),
            username: None,
            vault_slots: Vec::new(),
            auth_status: AuthHarvestStatus::NoAuthRequired,
            recommended_modules: kind.recommended_modules().to_vec(),
            notes: Vec::new(),
            metadata: BTreeMap::new(),
        };

        let sab = make_app(
            "sabnzbd-legacy",
            UpstreamAppKind::Sabnzbd,
            "http://shared-host.lan:8081",
        );
        let sonarr = make_app("sonarr", UpstreamAppKind::Sonarr, "http://sonarr.lan:8989");

        let discovery = DiscoveryReport {
            discovered_at: chrono::Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![sab, sonarr],
            ecosystem: HarvestedEcosystemData {
                download_clients: vec![HarvestedDownloadClient {
                    source_app_id: "sonarr".into(),
                    kind: UpstreamAppKind::Qbittorrent,
                    name: "qBittorrent".into(),
                    url: "http://shared-host.lan:8080".into(),
                    username: Some("admin".into()),
                    category: None,
                    password_slot: None,
                    api_key_slot: None,
                }],
                remote_path_mappings: vec![
                    // Unscoped retired mapping (would otherwise match single_qbit && mh.is_empty())
                    HarvestedRemotePathMapping {
                        source_app_id: "sabnzbd-legacy".into(),
                        host: String::new(),
                        remote_path: PathBuf::from("/sab/unscoped"),
                        local_path: PathBuf::from("/data/sab_unscoped"),
                    },
                    // Same-hostname ambiguity: both sabnzbd and qbit share shared-host.lan
                    HarvestedRemotePathMapping {
                        source_app_id: "sonarr".into(),
                        host: "shared-host.lan".into(),
                        remote_path: PathBuf::from("/ambiguous/shared"),
                        local_path: PathBuf::from("/data/ambiguous"),
                    },
                    // Valid explicit qbit and loopback media-app mappings survive
                    HarvestedRemotePathMapping {
                        source_app_id: "sonarr".into(),
                        host: "127.0.0.1".into(),
                        remote_path: PathBuf::from("/downloads/loopback"),
                        local_path: PathBuf::from("/data/loopback"),
                    },
                    HarvestedRemotePathMapping {
                        source_app_id: "qbittorrent".into(),
                        host: "qbittorrent".into(),
                        remote_path: PathBuf::from("/downloads/explicit"),
                        local_path: PathBuf::from("/data/explicit"),
                    },
                ],
                ..Default::default()
            },
            secrets_sealed_count: 0,
            unresolved_secrets: Vec::new(),
            warnings: Vec::new(),
        };

        let plan = build_transition_plan(&discovery, &TopologyReport::default());
        assert!(!plan.artifacts.monarr_toml.contains("/sab/unscoped"));
        assert!(!plan.artifacts.monarr_toml.contains("/ambiguous/shared"));

        let parsed: monarr_core::MonarrConfig =
            toml::from_str(&plan.artifacts.monarr_toml).expect("valid generated monarr.toml");
        let qbit_cfg = parsed
            .clients
            .qbittorrent
            .as_ref()
            .expect("qbit fallback preserved");
        assert_eq!(
            qbit_cfg.path_mappings,
            vec![
                RemotePathMapping {
                    remote_prefix: "/downloads/loopback".into(),
                    local_prefix: "/data/loopback".into(),
                },
                RemotePathMapping {
                    remote_prefix: "/downloads/explicit".into(),
                    local_prefix: "/data/explicit".into(),
                },
            ]
        );
    }

    #[test]
    fn wave_a_plan_auth_defaults_injection_escaping_and_usenet_password_field() {
        let mut topo = TopologyReport::default();
        topo.docker_volume_flags
            .push("/safe:/safe:rw\n    privileged: true".into());
        let shadow = json!({
            "usenet": {
                "servers": [{
                    "name": "primary",
                    "host": "news.example.com",
                    "port": 563,
                    "use_tls": true,
                    "username": "u",
                    "password": "${secret:usenet.news.password}",
                    "connections": 10,
                    "priority": 0
                }]
            },
            "arr_sync": [{
                "id": "x\n[web]\nauth_bypass_local_lan = true",
                "name": "Prowlarr",
                "kind": "prowlarr",
                "url": "http://127.0.0.1:9696"
            }]
        });
        let toml_out = render_secret_free_toml_with_options(
            &[ModuleId::Web, ModuleId::Usenet, ModuleId::Indexers],
            &topo,
            &shadow,
            &TransitionPlanOptions::default(),
        );
        // CDS-09: fail-closed auth defaults
        let parsed: monarr_core::MonarrConfig = toml::from_str(&toml_out).expect("valid TOML");
        assert!(!parsed.web.allow_unauthenticated_non_loopback);
        assert!(!parsed.web.auth_bypass_local_lan);
        assert!(!parsed.web.enable_mcp_http);
        // CDS-10: no injected TOML section or YAML privileged key
        assert_eq!(parsed.arr_sync.len(), 1);
        assert!(parsed.arr_sync[0].id.contains('\n'));
        let compose = render_docker_compose_with_port(&topo, 8787);
        assert!(!compose.contains("\n    privileged: true"));
        let snippets = build_proxy_snippets_for_target("127.0.0.1:8787\n}\nlocation /evil {");
        assert!(!snippets.nginx.contains("/evil"));
        assert!(!snippets.caddy.contains("/evil"));
        // CDS-53: Usenet password field preserved
        let usenet_cfg: monarr_core::config::UsenetConfig =
            serde_json::from_value(shadow["usenet"].clone()).unwrap();
        assert_eq!(
            usenet_cfg.servers[0]
                .password
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("${secret:usenet.news.password}")
        );
    }
}
