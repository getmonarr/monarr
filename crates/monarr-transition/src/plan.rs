use crate::types::{
    AppCommandRunbook, DiscoveredApp, DiscoveryReport, DiscoverySource, ModuleId,
    NativeIndexerPlan, ProxySnippets, TopologyReport, TransitionArtifacts, TransitionPlan,
    UpstreamAppKind,
};
use monarr_core::TransferBackendKind;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub fn module_config_key(id: ModuleId) -> &'static str {
    match id {
        ModuleId::Indexers => "indexers",
        ModuleId::BtNative => "bt_native",
        ModuleId::BtExternal => "bt_external",
        ModuleId::Usenet => "usenet",
        ModuleId::MediaTv => "media_tv",
        ModuleId::MediaMovies => "media_movies",
        ModuleId::MediaMusic => "media_music",
        ModuleId::MediaBooks => "media_books",
        ModuleId::MediaSubtitles => "media_subtitles",
        ModuleId::MediaComics => "media_comics",
        ModuleId::MediaManga => "media_manga",
        ModuleId::MediaAdult => "media_adult",
        ModuleId::MediaFeeds => "media_feeds",
        ModuleId::Hunter => "hunter",
        ModuleId::CrossSeed => "crossseed",
        ModuleId::Guardian => "guardian",
        ModuleId::Racer => "racer",
        ModuleId::Unpack => "unpack",
        ModuleId::Maker => "maker",
        ModuleId::Transcode => "transcode",
        ModuleId::Integrity => "integrity",
        ModuleId::Collections => "collections",
        ModuleId::PolicySync => "policy_sync",
        ModuleId::Requests => "requests",
        ModuleId::Retention => "retention",
        ModuleId::Telemetry => "telemetry",
        ModuleId::Notifications => "notifications",
        ModuleId::Invites => "invites",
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

    let recommended_modules: Vec<ModuleId> = rec_modules.iter().copied().collect();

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

    // Build clients patch (read_only = true in shadow mode; strict-whitelist trackers pinned to qBittorrent)
    let mut tracker_routes: BTreeMap<String, TransferBackendKind> = BTreeMap::new();
    for wl in &topology.whitelist_checks {
        if wl.strict_whitelist {
            tracker_routes.insert(wl.domain.clone(), TransferBackendKind::Qbittorrent);
        }
    }

    let mut clients_obj = Map::new();
    clients_obj.insert("default_backend".into(), json!("native_bt"));
    clients_obj.insert("tracker_routes".into(), json!(tracker_routes));

    if let Some(qb) = discovery
        .apps
        .iter()
        .find(|a| a.kind == UpstreamAppKind::Qbittorrent)
    {
        if let Some(ref url) = qb.url {
            clients_obj.insert(
                "qbittorrent".into(),
                json!({
                    "id": "qbittorrent",
                    "url": url,
                    "username": qb.username.clone().unwrap_or_else(|| "admin".into()),
                    "password": "",
                    "read_only": true,
                    "allowed_write_categories": [],
                }),
            );
        }
    } else if let Some(dc) = discovery
        .ecosystem
        .download_clients
        .iter()
        .find(|d| d.kind == UpstreamAppKind::Qbittorrent)
    {
        clients_obj.insert(
            "qbittorrent".into(),
            json!({
                "id": "qbittorrent",
                "url": dc.url,
                "username": dc.username.clone().unwrap_or_else(|| "admin".into()),
                "password": "",
                "read_only": true,
                "allowed_write_categories": [],
            }),
        );
    }

    if let Some(tr) = discovery
        .apps
        .iter()
        .find(|a| a.kind == UpstreamAppKind::Transmission)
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
                json!({
                    "name": n.name,
                    "server": n.server,
                    "port": n.port,
                    "use_tls": n.tls,
                    "nick": n.nick,
                    "channels": n.channels,
                    "enabled": n.enabled,
                })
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

    if let Some(link_dir) = discovery.ecosystem.cross_seed_link_dirs.first() {
        patch_root.insert(
            "crossseed".into(),
            json!({
                "link_dir": link_dir,
            }),
        );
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

    let artifacts = build_artifacts(
        discovery,
        topology,
        &recommended_modules,
        &shadow_config_patch,
    );

    let mut summary_notes = vec![
        format!(
            "Shadow mode keeps all upstream *arr apps untouched and keeps Monarr automations in dry_run / read_only / listen_only."
        ),
        format!(
            "Detected {} app(s), {} indexer(s), {} usenet server(s), {} IRC network(s).",
            discovery.apps.len(),
            native_indexers.len(),
            discovery.ecosystem.usenet_servers.len(),
            discovery.ecosystem.irc_networks.len()
        ),
    ];
    if !topology.whitelist_checks.is_empty() {
        summary_notes.push(format!(
            "Pinned {} strict-whitelist tracker(s) to external qBittorrent.",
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
    let monarr_toml = render_secret_free_toml(modules, topology, shadow_patch);
    let docker_compose_yml = render_docker_compose(topology);
    let proxies = build_proxy_snippets();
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
    let caddy = "\
# Route legacy *arr clients (Overseerr/Seerr, Bazarr, Homarr, mobile apps) to Monarr compat shims\n\
handle_path /sonarr* {\n\
    rewrite * /sonarr{uri}\n\
    reverse_proxy 127.0.0.1:8787\n\
}\n\
handle_path /radarr* {\n\
    rewrite * /radarr{uri}\n\
    reverse_proxy 127.0.0.1:8787\n\
}\n\
handle_path /qbit* {\n\
    rewrite * /qbit{uri}\n\
    reverse_proxy 127.0.0.1:8787\n\
}"
    .to_string();

    let nginx = "\
location /sonarr/ {\n\
    proxy_pass http://127.0.0.1:8787/sonarr/;\n\
    proxy_set_header Host $host;\n\
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;\n\
}\n\
location /radarr/ {\n\
    proxy_pass http://127.0.0.1:8787/radarr/;\n\
    proxy_set_header Host $host;\n\
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;\n\
}\n\
location /qbit/ {\n\
    proxy_pass http://127.0.0.1:8787/qbit/;\n\
    proxy_set_header Host $host;\n\
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;\n\
}"
    .to_string();

    let traefik = "\
http:\n\
  routers:\n\
    monarr-compat:\n\
      rule: \"PathPrefix(`/sonarr`) || PathPrefix(`/radarr`) || PathPrefix(`/qbit`)\"\n\
      service: monarr\n\
  services:\n\
    monarr:\n\
      loadBalancer:\n\
        servers:\n\
          - url: \"http://127.0.0.1:8787\""
        .to_string();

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

fn render_secret_free_toml(
    modules: &[ModuleId],
    topology: &TopologyReport,
    shadow_patch: &Value,
) -> String {
    let mut lines = vec![
        "# Generated by Monarr Transition Service (strictly secret-free; all credentials live in AES-256-GCM SecretVault)".to_string(),
        String::new(),
        "[general]".to_string(),
        "data_dir = \"./monarr-data\"".to_string(),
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
    lines.push("tv_automation_dry_run = true".to_string());
    lines.push("movie_automation_dry_run = true".to_string());

    if let Some(routes) = shadow_patch
        .pointer("/clients/tracker_routes")
        .and_then(Value::as_object)
    {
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

    if let Some(arr) = shadow_patch.get("arr_sync").and_then(Value::as_array) {
        for item in arr {
            lines.push(String::new());
            lines.push("[[arr_sync]]".to_string());
            lines.push(format!(
                "id = \"{}\"",
                escape_toml(item.get("id").and_then(Value::as_str).unwrap_or("arr"))
            ));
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
            lines.push("api_key = \"\" # Hydrated from SecretVault".to_string());
        }
    }

    lines.join("\n")
}

fn render_docker_compose(topology: &TopologyReport) -> String {
    let mut vols = vec![
        "      - ./monarr-data:/config".to_string(),
        "      - /var/run/docker.sock:/var/run/docker.sock:ro".to_string(),
    ];
    for flag in &topology.docker_volume_flags {
        vols.push(format!("      - {flag}"));
    }
    format!(
        "services:\n  monarr:\n    image: ghcr.io/monarr/monarr:latest\n    container_name: monarr\n    restart: unless-stopped\n    ports:\n      - \"8787:8787\"\n    environment:\n      - MONARR_CONFIG=/config/monarr.toml\n    volumes:\n{}",
        vols.join("\n")
    )
}

fn escape_toml(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}
