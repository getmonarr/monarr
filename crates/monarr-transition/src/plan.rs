use crate::types::{
    AppCommandRunbook, DiscoveredApp, DiscoveryReport, DiscoverySource, HarvestedRemotePathMapping,
    ModuleId, NativeIndexerPlan, ProxySnippets, TopologyReport, TransitionArtifacts,
    TransitionPlan, TransitionPlanOptions, UpstreamAppKind,
};
use monarr_core::{RemotePathMapping, TransferBackendKind};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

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
        ModuleId::Usenet => "usenet",
        ModuleId::MediaTv => "media_tv",
        ModuleId::MediaMovies => "media_movies",
        ModuleId::MediaSubtitles => "media_subtitles",
        ModuleId::MediaFeeds => "media_feeds",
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
        for m in &app.recommended_modules {
            rec_modules.insert(*m);
        }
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

    let mut modules_obj = Map::new();
    for m in &recommended_modules {
        modules_obj.insert(module_config_key(*m).to_string(), Value::Bool(true));
    }

    // Build arr_sync entries (strictly secret-free; api_key stays "" and is hydrated from SecretVault)
    let mut arr_sync = Vec::new();
    for app in &discovery.apps {
        let Some(arr_kind) = app.kind.to_arr_app_kind() else {
            continue;
        };
        let Some(ref url) = app.url else {
            continue;
        };
        let full_url = if let Some(ref ub) = app.url_base {
            format!("{}{}", url.trim_end_matches('/'), ub)
        } else {
            url.clone()
        };
        arr_sync.push(json!({
            "id": app.id,
            "name": app.name,
            "kind": arr_kind,
            "url": full_url,
            "api_key": "",
            "enabled": true,
            "sync_indexers": matches!(
                app.kind,
                UpstreamAppKind::Prowlarr
                    | UpstreamAppKind::Sonarr
                    | UpstreamAppKind::Radarr
                    | UpstreamAppKind::Lidarr
                    | UpstreamAppKind::Readarr
                    | UpstreamAppKind::Chaptarr
                    | UpstreamAppKind::Whisparr
            ),
            "sync_library": matches!(
                app.kind,
                UpstreamAppKind::Sonarr
                    | UpstreamAppKind::Radarr
                    | UpstreamAppKind::Lidarr
                    | UpstreamAppKind::Readarr
                    | UpstreamAppKind::Chaptarr
                    | UpstreamAppKind::Whisparr
            ),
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
                &discovery.ecosystem.remote_path_mappings,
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
                            &discovery.ecosystem.remote_path_mappings,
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
            &discovery.ecosystem.remote_path_mappings,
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
    media_obj.insert("tv_automation_dry_run".into(), json!(true));
    media_obj.insert("movie_automation_dry_run".into(), json!(true));
    media_obj.insert("auto_import_on_complete".into(), json!(false));
    if let Some(r) = topology.resolved_tv_roots.first() {
        media_obj.insert("tv_root".into(), json!(r));
    }
    if let Some(r) = topology.resolved_movie_roots.first() {
        media_obj.insert("movie_root".into(), json!(r));
    }
    if let Some(r) = topology.resolved_music_roots.first() {
        media_obj.insert("music_root".into(), json!(r));
    }
    if let Some(r) = topology.resolved_book_roots.first() {
        media_obj.insert("book_root".into(), json!(r));
    }
    let mut disc_roots = Vec::new();
    for r in topology
        .resolved_tv_roots
        .iter()
        .chain(topology.resolved_movie_roots.iter())
        .chain(topology.resolved_music_roots.iter())
        .chain(topology.resolved_book_roots.iter())
    {
        if !disc_roots.contains(r) {
            disc_roots.push(r.clone());
        }
    }
    if !disc_roots.is_empty() {
        media_obj.insert("discovery_roots".into(), json!(disc_roots));
    }
    if !discovery.ecosystem.subtitle_languages.is_empty() {
        media_obj.insert(
            "subtitle_languages".into(),
            json!(discovery.ecosystem.subtitle_languages),
        );
    }

    // Plex config
    let mut patch_root = Map::new();
    patch_root.insert("modules".into(), Value::Object(modules_obj));
    if !arr_sync.is_empty() {
        patch_root.insert("arr_sync".into(), Value::Array(arr_sync));
    }
    patch_root.insert("clients".into(), Value::Object(clients_obj));
    patch_root.insert("media".into(), Value::Object(media_obj));
    patch_root.insert("guardian".into(), json!({ "dry_run": true }));

    if let Some(plex) = discovery
        .apps
        .iter()
        .find(|a| a.kind == UpstreamAppKind::Plex)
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

    if !discovery.ecosystem.usenet_servers.is_empty() {
        let servers: Vec<Value> = discovery
            .ecosystem
            .usenet_servers
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "host": s.host,
                    "port": s.port,
                    "use_tls": s.tls,
                    "username": s.username,
                    "password": null,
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

    if !discovery.ecosystem.irc_networks.is_empty() {
        let nets: Vec<Value> = discovery
            .ecosystem
            .irc_networks
            .iter()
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
                obj.insert("enabled".into(), json!(n.enabled));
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

    if !discovery.ecosystem.cross_seed_link_dirs.is_empty()
        || !discovery.ecosystem.cross_seed_data_dirs.is_empty()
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

    // Native indexer plans (deduplicated by URL + kind)
    let mut seen_idx = BTreeSet::new();
    let mut native_indexers = Vec::new();
    for hi in &discovery.ecosystem.indexers {
        if !seen_idx.insert((hi.kind.clone(), hi.url.clone())) {
            continue;
        }
        let interactive_reserve = hi.max_queries_per_hour.map(|q| (q / 5).max(10));
        native_indexers.push(NativeIndexerPlan {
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
        });
    }

    let artifacts = build_artifacts_with_options(
        discovery,
        topology,
        &recommended_modules,
        &shadow_config_patch,
        opts,
    );

    let mut summary_notes = vec![
        "Shadow mode keeps all upstream *arr apps untouched and keeps Monarr automations in dry_run / read_only / listen_only.".to_string(),
        format!(
            "Detected {} app(s), {} indexer(s), {} usenet server(s), {} IRC network(s); default transfer backend: {default_backend}.",
            discovery.apps.len(),
            native_indexers.len(),
            discovery.ecosystem.usenet_servers.len(),
            discovery.ecosystem.irc_networks.len()
        ),
    ];
    if !skipped_modules.is_empty() {
        let names: Vec<&str> = skipped_modules.iter().map(ModuleId::as_str).collect();
        summary_notes.push(format!(
            "Skipped uncompiled modules in this build profile: {}",
            names.join(", ")
        ));
    }
    if !topology.whitelist_checks.is_empty() {
        summary_notes.push(format!(
            "Pinned {} strict-whitelist tracker domain(s) to external client.",
            topology.whitelist_checks.len()
        ));
    }

    let livetv_plan = if !discovery.ecosystem.livetv_sources.is_empty()
        || !discovery.ecosystem.livetv_groups.is_empty()
        || !discovery.ecosystem.livetv_channels.is_empty()
        || !discovery.ecosystem.livetv_epg_sources.is_empty()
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
        default_backend: Some(default_backend),
        shadow_config_patch,
        native_indexers,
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
    let proxies = build_proxy_snippets_for_target(&format!("127.0.0.1:{bind_port}"));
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
    let target = upstream.trim();
    let target = if target.is_empty() {
        "127.0.0.1:8787"
    } else {
        target
    };
    let caddy = format!(
        "\
# Route legacy *arr clients (Overseerr/Seerr, Bazarr, Homarr, mobile apps) to Monarr compat shims
handle_path /sonarr* {{
    rewrite * /sonarr{{uri}}
    reverse_proxy {target}
}}
handle_path /radarr* {{
    rewrite * /radarr{{uri}}
    reverse_proxy {target}
}}
handle_path /qbit* {{
    rewrite * /qbit{{uri}}
    reverse_proxy {target}
}}"
    );

    let nginx = format!(
        "\
location /sonarr/ {{
    proxy_pass http://{target}/sonarr/;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
}}
location /radarr/ {{
    proxy_pass http://{target}/radarr/;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
}}
location /qbit/ {{
    proxy_pass http://{target}/qbit/;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
}}"
    );

    let traefik = format!(
        "\
http:
  routers:
    monarr-compat:
      rule: \"PathPrefix(`/sonarr`) || PathPrefix(`/radarr`) || PathPrefix(`/qbit`)\"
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

pub fn build_runbooks(apps: &[DiscoveredApp]) -> (Vec<AppCommandRunbook>, Vec<AppCommandRunbook>) {
    let mut stop_commands = Vec::new();
    let mut rollback_commands = Vec::new();
    for app in apps {
        let domain = match app.kind {
            UpstreamAppKind::Sonarr => "tv",
            UpstreamAppKind::Radarr => "movies",
            UpstreamAppKind::Lidarr => "music",
            UpstreamAppKind::Readarr | UpstreamAppKind::Chaptarr => "books",
            UpstreamAppKind::Bazarr => "subtitles",
            UpstreamAppKind::Prowlarr | UpstreamAppKind::Jackett => "indexers",
            UpstreamAppKind::Autobrr => "racer",
            UpstreamAppKind::CrossSeed => "crossseed",
            UpstreamAppKind::Overseerr | UpstreamAppKind::Jellyseerr | UpstreamAppKind::Seerr => {
                "requests"
            }
            UpstreamAppKind::Maintainerr => "retention",
            UpstreamAppKind::Dispatcharr => "live_tv",
            UpstreamAppKind::Qbittorrent
            | UpstreamAppKind::Transmission
            | UpstreamAppKind::Sabnzbd
            | UpstreamAppKind::Nzbget => "transfers",
            _ => "other",
        }
        .to_string();

        let (stop_cmd, start_cmd) =
            if let (Some(cf), Some(svc)) = (&app.compose_file, &app.compose_service) {
                (
                    format!("docker compose -f {} stop {}", cf.display(), svc),
                    format!("docker compose -f {} start {}", cf.display(), svc),
                )
            } else if let Some(cname) = &app.container_name {
                (
                    format!("docker stop {cname}"),
                    format!("docker start {cname}"),
                )
            } else if app.sources.contains(&DiscoverySource::UnraidTemplate) {
                (
                    format!("docker stop {}", app.name),
                    format!("docker start {}", app.name),
                )
            } else {
                (
                    format!(
                        "# Stop legacy {} service (e.g. `sudo systemctl disable --now {}`)",
                        app.name,
                        app.kind.as_str()
                    ),
                    format!(
                        "# Restart legacy {} service (e.g. `sudo systemctl enable --now {}`)",
                        app.name,
                        app.kind.as_str()
                    ),
                )
            };

        let rb = AppCommandRunbook {
            app_id: app.id.clone(),
            app_name: app.name.clone(),
            kind: app.kind,
            domain,
            stop_command: stop_cmd,
            start_command: start_cmd,
        };
        stop_commands.push(rb.clone());
        rollback_commands.push(rb);
    }
    (stop_commands, rollback_commands)
}

fn render_secret_free_toml_with_options(
    modules: &[ModuleId],
    topology: &TopologyReport,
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
        format!("bind_addr = \"{}\"", escape_toml(bind_addr)),
        "enable_ui = true".to_string(),
        "enable_mcp_http = true".to_string(),
        "auth_bypass_local_lan = true".to_string(),
        "# Set web.auth_token (e.g. from ${MONARR_AUTH_TOKEN}) and set allow_unauthenticated_non_loopback = false before WAN exposure".to_string(),
        "allow_unauthenticated_non_loopback = true".to_string(),
        String::new(),
        "[modules]".to_string(),
    ];
    for m in modules {
        lines.push(format!("{} = true", module_config_key(*m)));
    }
    lines.push(String::new());
    lines.push("[media]".to_string());
    if let Some(tv) = topology.resolved_tv_roots.first() {
        lines.push(format!(
            "tv_root = \"{}\"",
            escape_toml(&tv.to_string_lossy())
        ));
    }
    if let Some(mv) = topology.resolved_movie_roots.first() {
        lines.push(format!(
            "movie_root = \"{}\"",
            escape_toml(&mv.to_string_lossy())
        ));
    }
    if let Some(mu) = topology.resolved_music_roots.first() {
        lines.push(format!(
            "music_root = \"{}\"",
            escape_toml(&mu.to_string_lossy())
        ));
    }
    if let Some(bk) = topology.resolved_book_roots.first() {
        lines.push(format!(
            "book_root = \"{}\"",
            escape_toml(&bk.to_string_lossy())
        ));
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
                lines.push(
                    "# password hydrated from SecretVault (slot: usenet.<host>.password; placeholder: ${USENET_PASSWORD})"
                        .to_string(),
                );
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
            let id = item.get("id").and_then(Value::as_str).unwrap_or("arr");
            lines.push(String::new());
            lines.push("[[arr_sync]]".to_string());
            lines.push(format!("id = \"{}\"", escape_toml(id)));
            lines.push(format!(
                "name = \"{}\"",
                escape_toml(item.get("name").and_then(Value::as_str).unwrap_or("Arr"))
            ));
            lines.push(format!(
                "kind = \"{}\"",
                escape_toml(item.get("kind").and_then(Value::as_str).unwrap_or("sonarr"))
            ));
            lines.push(format!(
                "url = \"{}\"",
                escape_toml(item.get("url").and_then(Value::as_str).unwrap_or(""))
            ));
            lines.push(format!(
                "api_key = \"\" # Hydrated from SecretVault (slot: arr_sync.{id}.api_key; placeholder: ${{ARR_API_KEY}})"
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
        vols.push(format!("      - {flag}"));
    }
    format!(
        "services:\n  monarr:\n    image: ghcr.io/getmonarr/monarr:latest\n    container_name: monarr\n    restart: unless-stopped\n    ports:\n      - \"{web_port}:{web_port}\"\n    extra_hosts:\n      - \"host.docker.internal:host-gateway\"\n    environment:\n      - PUID=${{PUID:-1000}}\n      - PGID=${{PGID:-1000}}\n      - TZ=${{TZ:-UTC}}\n      - MONARR_DATA_DIR=/config\n      - MONARR_CONFIG=/config/monarr.toml\n      - MONARR_VAULT_KEY_FILE=${{MONARR_VAULT_KEY_FILE:-/config/vault.key}}\n      - MIMALLOC_PURGE_DELAY=0\n      - MIMALLOC_PURGE_DECOMMITS=1\n      - MIMALLOC_ARENA_EAGER_COMMIT=0\n      # Optional secret placeholders (stored encrypted in SecretVault once imported):\n      # - MONARR_AUTH_TOKEN=${{MONARR_AUTH_TOKEN:-}}\n      # Optional opt-in Docker discovery via read-only socket proxy (do not mount Docker socket directly):\n      # - DOCKER_HOST=tcp://docker-socket-proxy:2375\n    volumes:\n{}\n    healthcheck:\n      test: [\"CMD-SHELL\", \"(command -v curl >/dev/null 2>&1 && curl -fsS http://127.0.0.1:{web_port}/healthz >/dev/null) || wget -qO- http://127.0.0.1:{web_port}/healthz >/dev/null 2>&1 || exit 1\"]\n      interval: 30s\n      timeout: 5s\n      retries: 3",
        vols.join("\n")
    )
}

fn escape_toml(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
