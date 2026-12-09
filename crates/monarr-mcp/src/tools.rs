use serde_json::{json, Value};

pub fn toolset_for_tool(name: &str) -> &'static str {
    if name.starts_with("monarr_bt_")
        || name.starts_with("monarr_qbit_")
        || matches!(
            name,
            "monarr_transfer_inspect"
                | "monarr_transfer_tune"
                | "monarr_transfer_limits"
                | "monarr_transfer_route"
                | "monarr_transfer_migrate"
                | "monarr_transfer_bind"
                | "monarr_transfer_reannounce"
                | "monarr_transfer_pieces"
                | "monarr_transfer_queue_priority"
        )
    {
        return "qbit";
    }
    if matches!(
        name,
        "monarr_transfers_list"
            | "monarr_transfers_batch"
            | "monarr_transfer_add"
            | "monarr_transfer_control"
            | "monarr_transfer_blocklist"
            | "monarr_diagnose_transfer"
            | "monarr_queue_hygiene"
            | "monarr_queue_list"
            | "monarr_blocklist_list"
    ) {
        return "transfers";
    }
    if name.starts_with("monarr_guardian_")
        || name.starts_with("monarr_secret")
        || name.starts_with("monarr_crossseed_")
        || name.starts_with("monarr_cleanuperr_")
        || matches!(
            name,
            "monarr_btn_intel" | "monarr_retention_evaluate" | "monarr_racer_status"
        )
    {
        return "guardian";
    }
    if name.starts_with("monarr_horizon_") {
        return "horizon";
    }
    if name.starts_with("monarr_email_") {
        return "email";
    }
    if name.starts_with("monarr_youtube_") {
        return "youtube";
    }
    if name.starts_with("monarr_livetv_") {
        return "livetv";
    }
    if matches!(
        name,
        "monarr_status"
            | "monarr_modules_list"
            | "monarr_module_toggle"
            | "monarr_config_get"
            | "monarr_config_patch"
            | "monarr_arr_discover"
            | "monarr_arr_port"
            | "monarr_transition_status"
            | "monarr_transition_discover"
            | "monarr_transition_parity"
            | "monarr_transition_shadow"
            | "monarr_transition_cutover"
            | "monarr_transition_rollback"
    ) {
        return "core";
    }
    if name.starts_with("monarr_library_")
        || name.starts_with("monarr_mediaserver_")
        || name.starts_with("monarr_plex_")
        || name.starts_with("monarr_metadata_")
        || name.starts_with("monarr_artwork_")
        || name.starts_with("monarr_tv_")
        || name.starts_with("monarr_indexer")
        || name.starts_with("monarr_subtitles_")
        || name.starts_with("monarr_postprocess_")
        || matches!(
            name,
            "monarr_search"
                | "monarr_scoring_explain"
                | "monarr_movie_detail"
                | "monarr_interactive_search"
                | "monarr_wanted_list"
                | "monarr_rename_preview"
                | "monarr_profiles_list"
                | "monarr_node_priority"
                | "monarr_delete_preview"
                | "monarr_delete_catalog_item"
                | "monarr_import_lists"
        )
    {
        return "media";
    }
    "ecosystem"
}

fn annotations_for_tool(name: &str) -> Value {
    let read_only = matches!(
        name,
        "monarr_status"
            | "monarr_modules_list"
            | "monarr_config_get"
            | "monarr_indexer_list"
            | "monarr_indexer_test"
            | "monarr_indexer_telemetry"
            | "monarr_search"
            | "monarr_transfers_list"
            | "monarr_library_list"
            | "monarr_library_wall"
            | "monarr_delete_preview"
            | "monarr_import_lists"
            | "monarr_scoring_explain"
            | "monarr_guardian_audit"
            | "monarr_guardian_rules"
            | "monarr_guardian_orphans"
            | "monarr_cleanuperr_history"
            | "monarr_diagnose_transfer"
            | "monarr_mediaserver_status"
            | "monarr_plex_status"
            | "monarr_plex_sessions"
            | "monarr_plex_drift"
            | "monarr_secrets_status"
            | "monarr_secret_request"
            | "monarr_btn_intel"
            | "monarr_crossseed_btn_hashes"
            | "monarr_crossseed_status"
            | "monarr_arr_discover"
            | "monarr_transition_status"
            | "monarr_transition_discover"
            | "monarr_transition_parity"
            | "monarr_metadata_status"
            | "monarr_metadata_lookup"
            | "monarr_artwork_candidates"
            | "monarr_transfer_inspect"
            | "monarr_transfer_pieces"
            | "monarr_bt_categories_tags"
            | "monarr_qbit_instances"
            | "monarr_qbit_fleet_ip_audit"
            | "monarr_qbit_preferences_get"
            | "monarr_qbit_logs"
            | "monarr_qbit_verify_paths"
            | "monarr_qbit_diagnose"
            | "monarr_qbit_db_health"
            | "monarr_qbit_managed_status"
            | "monarr_ecosystem_overview"
            | "monarr_item_provenance"
            | "monarr_integrity_scan"
            | "monarr_collections_list"
            | "monarr_collections_rules"
            | "monarr_collections_overlay_status"
            | "monarr_policy_bundles"
            | "monarr_requests_list"
            | "monarr_issues_list"
            | "monarr_telemetry_summary"
            | "monarr_invites_list"
            | "monarr_livetv_channels"
            | "monarr_livetv_status"
            | "monarr_livetv_sources"
            | "monarr_livetv_sessions"
            | "monarr_livetv_epg_now"
            | "monarr_livetv_clients"
            | "monarr_tv_series_detail"
            | "monarr_movie_detail"
            | "monarr_interactive_search"
            | "monarr_wanted_list"
            | "monarr_queue_list"
            | "monarr_blocklist_list"
            | "monarr_rename_preview"
            | "monarr_profiles_list"
            | "monarr_subtitles_profiles"
            | "monarr_postprocess_jobs"
            | "monarr_horizon_status"
            | "monarr_horizon_recent"
            | "monarr_horizon_premieres"
            | "monarr_horizon_next"
            | "monarr_horizon_conflicts"
            | "monarr_email_status"
            | "monarr_racer_status"
            | "monarr_tv_release_metrics"
            | "monarr_email_test"
            | "monarr_youtube_status"
            | "monarr_youtube_channels"
            | "monarr_youtube_videos"
    );
    let destructive = matches!(
        name,
        "monarr_config_patch"
            | "monarr_transfer_control"
            | "monarr_transfers_batch"
            | "monarr_guardian_prune"
            | "monarr_retention_evaluate"
            | "monarr_transfer_blocklist"
            | "monarr_bt_peers_ban"
            | "monarr_qbit_preferences_patch"
            | "monarr_qbit_db_compact"
            | "monarr_qbit_managed_action"
            | "monarr_qbit_tuner"
            | "monarr_delete_catalog_item"
            | "monarr_cleanuperr_execute"
            | "monarr_collections_overlay_reset"
            | "monarr_livetv_session_control"
            | "monarr_livetv_client_revoke"
    );
    let idempotent = read_only
        || matches!(
            name,
            "monarr_module_toggle"
                | "monarr_transfer_limits"
                | "monarr_transfer_route"
                | "monarr_transfer_bind"
                | "monarr_node_priority"
                | "monarr_bt_peers_ban"
                | "monarr_qbit_preferences_patch"
                | "monarr_qbit_session_control"
                | "monarr_qbit_categories"
                | "monarr_qbit_tags"
                | "monarr_qbit_rename"
                | "monarr_transfer_reannounce"
                | "monarr_artwork_pin"
                | "monarr_tv_monitor"
                | "monarr_email_configure"
                | "monarr_youtube_channel_select"
                | "monarr_import_recyclarr_yaml"
                | "monarr_guardian_run_automation"
                | "monarr_subtitles_sync"
                | "monarr_issue_resolve"
                | "monarr_collections_sync"
                | "monarr_collections_overlay_apply"
                | "monarr_collections_overlay_reset"
                | "monarr_livetv_channel_streams_set"
                | "monarr_livetv_client_revoke"
        );
    let open_world = matches!(
        name,
        "monarr_indexer_test"
            | "monarr_search"
            | "monarr_transfer_add"
            | "monarr_transfer_reannounce"
            | "monarr_btn_intel"
            | "monarr_crossseed_btn_hashes"
            | "monarr_crossseed_search"
            | "monarr_metadata_lookup"
            | "monarr_metadata_refresh"
            | "monarr_artwork_candidates"
            | "monarr_interactive_search"
            | "monarr_subtitles_search"
            | "monarr_request_approve_rich"
            | "monarr_collections_sync"
            | "monarr_collections_overlay_apply"
            | "monarr_collections_overlay_reset"
            | "monarr_horizon_sync"
            | "monarr_horizon_curate"
            | "monarr_email_provision_muddlemail"
            | "monarr_email_test"
            | "monarr_email_send"
            | "monarr_youtube_sync_subscriptions"
            | "monarr_youtube_channel_add"
            | "monarr_youtube_poll"
            | "monarr_youtube_grab"
            | "monarr_livetv_source_sync"
    );
    json!({
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": open_world
    })
}

fn attach_tool_annotations(tools: &mut [Value]) {
    for tool in tools {
        if let Some(obj) = tool.as_object_mut() {
            let name = obj
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            obj.insert("annotations".into(), annotations_for_tool(&name));
        }
    }
}

/// Canonicalize a `[mcp].toolsets` entry, preserving `"bt"` as a deprecated
/// additive alias for `"qbit"`.
pub fn normalize_toolset_name(raw: &str) -> String {
    let norm = raw.trim().to_ascii_lowercase();
    if norm == "bt" {
        "qbit".to_string()
    } else {
        norm
    }
}

pub fn is_tool_allowed_for_sets(name: &str, toolsets: &[String]) -> bool {
    let wanted: Vec<String> = toolsets
        .iter()
        .map(|s| normalize_toolset_name(s))
        .filter(|s| !s.is_empty())
        .collect();
    if wanted.is_empty() {
        return true;
    }
    let set = toolset_for_tool(name);
    wanted.iter().any(|w| w == set)
}

/// Returns `true` when `name` is destructive in its default/unconditional invocation mode
/// (used to exclude unconditionally-destructive tools from `tools/list` when `allow_destructive == false`).
pub fn is_unconditionally_destructive_tool(name: &str) -> bool {
    matches!(
        name,
        "monarr_config_patch"
            | "monarr_module_toggle"
            | "monarr_transfer_blocklist"
            | "monarr_bt_peers_ban"
            | "monarr_qbit_preferences_patch"
            | "monarr_qbit_rename"
            | "monarr_delete_catalog_item"
            | "monarr_transfer_tune"
            | "monarr_transfer_queue_priority"
            | "monarr_transfer_bind"
            | "monarr_collections_overlay_reset"
            | "monarr_livetv_session_control"
            | "monarr_livetv_client_revoke"
            | "monarr_livetv_channel_streams_set"
            | "monarr_livetv_rules_apply"
            | "monarr_livetv_epg_automatch"
            | "monarr_email_configure"
            | "monarr_email_provision_muddlemail"
            | "monarr_secret_extract_passkey"
            | "monarr_subtitles_sync"
            | "monarr_horizon_resolve"
            | "monarr_node_priority"
    )
}

/// Returns `true` when invoking `name` with `args` performs a destructive, deleting,
/// configuration-mutating, or high-impact control-plane state change.
pub fn is_destructive_tool(name: &str, args: &Value) -> bool {
    match name {
        "monarr_delete_catalog_item" | "monarr_qbit_preferences_patch" => {
            // Live mutation unless explicitly called with dry_run=true.
            args.get("dry_run").and_then(Value::as_bool) != Some(true)
        }
        _ if is_unconditionally_destructive_tool(name) => true,
        "monarr_transfer_control" => args
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|a| a.eq_ignore_ascii_case("remove") || a.eq_ignore_ascii_case("delete")),
        "monarr_transfers_batch" => {
            if args.get("dry_run").and_then(Value::as_bool) == Some(true) {
                return false;
            }
            let act_name = args
                .get("action")
                .and_then(|v| {
                    v.as_str()
                        .or_else(|| v.get("action").and_then(Value::as_str))
                })
                .map(str::trim);
            act_name.is_some_and(|a| {
                a.eq_ignore_ascii_case("remove") || a.eq_ignore_ascii_case("delete")
            })
        }
        "monarr_qbit_categories" => args
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|a| a.eq_ignore_ascii_case("remove") || a.eq_ignore_ascii_case("delete")),
        "monarr_qbit_tags" => args
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|a| a.eq_ignore_ascii_case("delete") || a.eq_ignore_ascii_case("remove")),
        "monarr_qbit_db_compact" => args.get("dry_run").and_then(Value::as_bool) == Some(false),
        "monarr_qbit_managed_action" => {
            if args.get("dry_run").and_then(Value::as_bool) == Some(true) {
                return false;
            }
            args.get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|a| !a.eq_ignore_ascii_case("check_upgrade"))
        }
        "monarr_qbit_tuner" => {
            args.get("dry_run").and_then(Value::as_bool) != Some(true)
                && args
                    .get("action")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .is_some_and(|a| a.eq_ignore_ascii_case("apply"))
        }
        "monarr_transfer_limits" => {
            args.get("download_limit_bps").is_some()
                || args.get("upload_limit_bps").is_some()
                || args.get("alt_speed_enabled").is_some()
        }
        "monarr_transfer_route" => {
            args.get("tracker").is_some()
                || args.get("remove_tracker").is_some()
                || args.get("default_backend").is_some()
        }
        "monarr_guardian_prune"
        | "monarr_retention_evaluate"
        | "monarr_cleanuperr_execute"
        | "monarr_queue_hygiene"
        | "monarr_transfer_migrate"
        | "monarr_import_recyclarr_yaml"
        | "monarr_policy_sync"
        | "monarr_crossseed_plan_season_pack"
        | "monarr_guardian_run_automation"
        | "monarr_collections_sync"
        | "monarr_collections_overlay_apply"
        | "monarr_transition_shadow"
        | "monarr_transition_cutover"
        | "monarr_transition_rollback" => {
            args.get("dry_run").and_then(Value::as_bool) == Some(false)
        }
        _ => false,
    }
}

pub fn tool_definitions_for_sets(toolsets: &[String]) -> Value {
    let mut all = match all_tool_definitions() {
        Value::Array(arr) => arr,
        _ => Vec::new(),
    };
    all.retain(|t| {
        t.get("name")
            .and_then(|v| v.as_str())
            .is_some_and(|n| is_tool_allowed_for_sets(n, toolsets))
    });
    attach_tool_annotations(&mut all);
    Value::Array(all)
}

pub fn all_tool_definitions() -> Value {
    let mut base = match json!([
        {
            "name": "monarr_status",
            "description": "Get overall Monarr health, version, active modules, and runtime summary.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_modules_list",
            "description": "List every Monarr capability module with compiled status, runtime enabled flag, and live state.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_module_toggle",
            "description": "Enable or disable a compiled Monarr module at runtime without restarting other modules.",
            "inputSchema": {
                "type": "object",
                "required": ["module", "enabled"],
                "properties": {
                    "module": { "type": "string", "description": "Module slug (e.g. indexers, bt-external, media-tv, crossseed, guardian, mediaserver)" },
                    "enabled": { "type": "boolean" }
                }
            }
        },
        {
            "name": "monarr_config_get",
            "description": "Read the active Monarr configuration as JSON with all secrets/passkeys/API keys redacted.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_config_patch",
            "description": "Apply a JSON merge-patch to Monarr runtime configuration (preserves redacted secrets automatically). Requires confirm_token when explicit confirmation is enabled.",
            "inputSchema": {
                "type": "object",
                "required": ["patch"],
                "properties": {
                    "patch": { "type": "object" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by a dry-run preview call" }
                }
            }
        },
        {
            "name": "monarr_indexer_list",
            "description": "List configured indexers with health, circuit-breaker status, and passkey-redacted URLs.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_indexer_test",
            "description": "Test connectivity to a specific configured indexer.",
            "inputSchema": {
                "type": "object",
                "required": ["indexer_id"],
                "properties": { "indexer_id": { "type": "string" } }
            }
        },
        {
            "name": "monarr_search",
            "description": "Fan-out search across enabled indexers respecting isolated per-indexer rate limits and circuit breakers.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string" },
                    "imdb_id": { "type": "string" },
                    "tmdb_id": { "type": "integer" },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "monarr_transfers_list",
            "description": "List active transfers unified across qBittorrent instances, Transmission, and Usenet with pagination, filtering, and compact projection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "q": { "type": "string", "description": "Case-insensitive substring filter on name, info_hash, tracker_domain, or category" },
                    "state": { "type": "string", "description": "Filter by transfer state (e.g. downloading, seeding, paused, queued, checking, fetching_metadata, error) or client_state" },
                    "category": { "type": "string", "description": "Case-insensitive exact category filter" },
                    "tag": { "type": "string", "description": "Case-insensitive tag membership filter" },
                    "instance_id": { "type": "string", "description": "Case-insensitive qBittorrent instance_id filter" },
                    "backend": { "type": "string", "enum": ["qbittorrent", "transmission", "usenet"] },
                    "limit": { "type": "integer", "minimum": 0, "maximum": 250, "default": 50 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "include_files": { "type": "boolean", "default": false, "description": "Include per-transfer files[] array (default false for compact responses)" }
                }
            }
        },
        {
            "name": "monarr_transfer_add",
            "description": "Add a magnet link or base64-encoded .torrent to qBittorrent / TransferRouter (routed per tracker policy or explicit instance_id).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "magnet": { "type": "string" },
                    "torrent_base64": { "type": "string" },
                    "instance_id": { "type": "string" },
                    "save_path": { "type": "string" },
                    "category": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "paused": { "type": "boolean" },
                    "auto_tmm": { "type": "boolean" },
                    "content_layout": { "type": "string", "enum": ["Original", "Subfolder", "NoSubfolder"] },
                    "tracker_hint": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_transfer_control",
            "description": "Control a transfer (pause, resume, recheck, remove). Remove honors DeletePolicy (defaults to safe_hardlink) and requires confirm_token when explicit confirmation is enabled.",
            "inputSchema": {
                "type": "object",
                "required": ["info_hash", "action"],
                "properties": {
                    "info_hash": { "type": "string" },
                    "action": { "type": "string", "enum": ["pause", "resume", "recheck", "remove"] },
                    "delete_policy": { "type": "string", "enum": ["safe_hardlink", "torrent_only", "force_delete"] },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required for destructive remove operations" }
                }
            }
        },
        {
            "name": "monarr_library_list",
            "description": "List tracked media items across all 11 *arr media kinds.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["tv", "movie", "music", "book", "audiobook", "comic", "manga", "adult", "channel_feed", "live_channel", "subtitle"] }
                }
            }
        },
        {
            "name": "monarr_library_add",
            "description": "Add a new TV series, movie, music album, book, audiobook, comic, manga, adult scene, or feed to the unified catalog (auto-hydrates native metadata & artwork when TMDB/TVMaze IDs or title match).",
            "inputSchema": {
                "type": "object",
                "required": ["kind", "title"],
                "properties": {
                    "kind": { "type": "string", "enum": ["tv", "movie", "music", "book", "audiobook", "comic", "manga", "adult", "channel_feed", "live_channel", "subtitle"] },
                    "title": { "type": "string" },
                    "year": { "type": "integer" },
                    "external_id": { "type": "string" },
                    "tmdb_id": { "type": "integer" },
                    "tvdb_id": { "type": "integer" },
                    "tvmaze_id": { "type": "integer" },
                    "imdb_id": { "type": "string" },
                    "quality_profile": { "type": "string" },
                    "monitored": { "type": "boolean" }
                }
            }
        },
        {
            "name": "monarr_scoring_explain",
            "description": "Parse and score a release name using canonical Sonarr/Radarr quality profiles, custom formats, delay/release profiles, and size definitions.",
            "inputSchema": {
                "type": "object",
                "required": ["title"],
                "properties": {
                    "title": { "type": "string" },
                    "profile": { "type": "string", "description": "Canonical quality profile ID/name, preset (default, uhd-remux, hd-bluray-web), or JSON profile string" },
                    "profile_json": { "type": "object", "description": "Optional inline canonical, ARR v3, or legacy quality profile JSON" },
                    "kind": { "type": "string", "enum": ["tv", "movie", "music", "book", "audiobook", "comic", "manga", "adult", "channel_feed", "live_channel", "subtitle"] },
                    "item_id": { "type": "string", "description": "Optional catalog item ID to load profile, tags, runtime, and original language from DB" },
                    "size_bytes": { "type": "integer", "minimum": 0 }
                }
            }
        },
        {
            "name": "monarr_guardian_audit",
            "description": "Audit all transfers for HnR obligations, unregistered/trumped tracker status, shared hardlinks, and orphan files.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_guardian_prune",
            "description": "Run HnR/unregistered prune pass. Defaults to dry_run=true for safety; pass dry_run=false with confirm_token to execute.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dry_run": { "type": "boolean", "default": true },
                    "delete_policy": { "type": "string", "enum": ["safe_hardlink", "torrent_only", "force_delete"] },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required when dry_run=false" }
                }
            }
        },
        {
            "name": "monarr_diagnose_transfer",
            "description": "Composite read-only diagnostic correlating live qBittorrent/external transfer state, stall attribution, Guardian HnR/hardlink classification, missing files, and actionable findings.",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": { "type": "string", "description": "Info hash or case-insensitive torrent name substring" }
                }
            }
        },
        {
            "name": "monarr_mediaserver_status",
            "description": "Inspect built-in MediaServer status (Web Player, Jellyfin-compat API, HW transcode mode, indexed playable files).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_plex_status",
            "description": "Inspect connected Plex Media Server health, sections, active stream count, and recent coalesced scans.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_plex_sessions",
            "description": "List live active Plex playback sessions (Direct Play vs Transcode, user, player, progress).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_plex_drift",
            "description": "Run 3-way Plex drift audit across Disk, Monarr Catalog, and Plex Library (missing_in_plex, unmatched, plex_only, stale).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_plex_scan",
            "description": "Trigger a targeted path-scoped Plex library scan (defaults to dry_run=true; pass dry_run=false with confirm_token when required).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Monarr or Plex folder path to scan" },
                    "section_key": { "type": "string", "description": "Optional Plex library section key (auto-resolved from path if omitted)" },
                    "dry_run": { "type": "boolean", "description": "Default true; set false to actually call Plex refresh" },
                    "confirm_token": { "type": "string", "description": "Confirmation token returned when dry_run=false requires explicit confirm" }
                }
            }
        },
        {
            "name": "monarr_secrets_status",
            "description": "Inspect write-only encrypted vault status (configured secret slots and masked hints; never returns plaintext secret values).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_secret_request",
            "description": "Request a credential/secret from the human operator via the secure Web UI #config vault modal or CLI `monarr secrets set`. Never pass or echo raw secret values through MCP.",
            "inputSchema": {
                "type": "object",
                "required": ["key", "reason"],
                "properties": {
                    "key": { "type": "string", "description": "Vault secret slot key (e.g. btn.api_key, qbit.password, prowlarr.api_key, plex.token)" },
                    "reason": { "type": "string", "description": "Concise explanation of why the credential is needed" }
                }
            }
        },
        {
            "name": "monarr_secret_extract_passkey",
            "description": "Zero-exposure server-side passkey extractor: extracts tracker passkeys directly from connected download client transfers (never accepts raw URLs or secrets in chat) and seals them into the AES-256-GCM vault returning only masked hints. For local .torrent files or raw announce URLs, use Web UI /#config or CLI `monarr secrets extract-passkey`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tracker": { "type": "string", "description": "Optional tracker domain substring filter (e.g. landof.tv)" },
                    "info_hash": { "type": "string", "description": "Optional specific 40-char SHA-1 infohash to inspect" },
                    "key": { "type": "string", "description": "Optional vault key override (e.g. btn.passkey)" },
                    "overwrite": { "type": "boolean", "default": false, "description": "Whether to overwrite an existing stored passkey if different" }
                }
            }
        },
        {
            "name": "monarr_btn_intel",
            "description": "Read-only BTN site intelligence snapshot (News, TV News, Blog headlines, class stats, and unread Inbox notice headers with PII stripped).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_crossseed_btn_hashes",
            "description": "Read-only pre-2023 BTN infohash cross-seed scanner: checks provided hashes or local non-BTN transfers against BTN getTorrents({\"hash\": [...]}) and classifies Safe Candidates, Already Snatched, and Same-Client Collisions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "hashes": { "type": "array", "items": { "type": "string" }, "description": "Optional list of 40-char SHA-1 hex infohashes" },
                    "tracker": { "type": "string", "description": "Optional tracker domain substring filter when scanning local transfers" },
                    "limit": { "type": "integer", "description": "Maximum local transfers to scan (default 50, max 250)" }
                }
            }
        },
        {
            "name": "monarr_arr_discover",
            "description": "Probe the local *arr and media stack on loopback ports, match configured arr_sync sources, and report recommended Monarr modules.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_arr_port",
            "description": "Shadow read-only port of local *arr apps: discovers apps, syncs indexers from *arr, discovers and catalogs libraries, and persists a redacted summary.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dry_run": { "type": "boolean", "default": false },
                    "enable_matching_modules": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "monarr_indexers_sync",
            "description": "Ingest and sync indexer definitions from configured Prowlarr/Sonarr/Radarr arr_sync sources (shadow read-only ingestion).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_library_discover",
            "description": "Scan local media discovery roots and configured *arr apps to catalog TV, Movie, Music, and Book libraries.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "roots": { "type": "array", "items": { "type": "string" } },
                    "sync_arr": { "type": "boolean", "default": true },
                    "dry_run": { "type": "boolean", "default": false }
                }
            }
        }
    ]) {
        Value::Array(a) => a,
        _ => Vec::new(),
    };
    if let Value::Array(meta_ops) = json!([
        {
            "name": "monarr_metadata_status",
            "description": "Inspect Monarr native metadata & artwork coverage (TMDB key state, missing posters/fanart/overviews/external IDs, backfill queue, sidecar config).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_metadata_lookup",
            "description": "Search TMDB/TVMaze for verified movies or TV shows (titles, years, IDs, overviews, posters, fanart, and whether already in Monarr library).",
            "inputSchema": {
                "type": "object",
                "required": ["kind", "query"],
                "properties": {
                    "kind": { "type": "string", "enum": ["movie", "tv"] },
                    "query": { "type": "string", "description": "Movie or TV series search title" },
                    "year": { "type": "integer", "description": "Optional release year filter" }
                }
            }
        },
        {
            "name": "monarr_metadata_refresh",
            "description": "Hydrate or backfill native TMDB/TVMaze/Plex/sidecar metadata and artwork for one catalog item or missing library items.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "item_id": { "type": "string", "description": "Optional specific catalog item ID to refresh" },
                    "kind": { "type": "string", "enum": ["tv", "movie"], "description": "Optional media kind filter for batch backfill" },
                    "missing_only": { "type": "boolean", "description": "Default true; only process items missing poster/fanart/overview" },
                    "force": { "type": "boolean", "description": "Bypass retry backoff and re-fetch" },
                    "limit": { "type": "integer", "description": "Maximum items per batch (default 50, max 250)" }
                }
            }
        },
        {
            "name": "monarr_artwork_candidates",
            "description": "List available poster or fanart artwork candidates for a catalog item across TMDB, Plex, local sidecars, and pinned sources.",
            "inputSchema": {
                "type": "object",
                "required": ["item_id"],
                "properties": {
                    "item_id": { "type": "string" },
                    "kind": { "type": "string", "enum": ["poster", "fanart"], "description": "Default poster" }
                }
            }
        },
        {
            "name": "monarr_artwork_pin",
            "description": "Pin a chosen poster/fanart source for a catalog item so automated refreshes never overwrite it, or unpin to restore auto selection.",
            "inputSchema": {
                "type": "object",
                "required": ["item_id", "kind"],
                "properties": {
                    "item_id": { "type": "string" },
                    "kind": { "type": "string", "enum": ["poster", "fanart"] },
                    "source": { "type": "string", "description": "tmdb | tvmaze | plex | sidecar | custom | arr_legacy" },
                    "source_ref": { "type": "string", "description": "Candidate URL or local sidecar/Plex ref" },
                    "unpin": { "type": "boolean", "description": "Set true to unpin and revert to automatic selection" }
                }
            }
        }
    ]) {
        base.extend(meta_ops);
    }
    if let Value::Array(bt_ops) = json!([
        {
            "name": "monarr_transfer_inspect",
            "description": "Inspect live details and bidirectional provenance (bound library items, per-file episode slots, (dev, ino) cross-seed siblings, HnR safety) for a transfer with optional file/peer pagination.",
            "inputSchema": {
                "type": "object",
                "required": ["info_hash"],
                "properties": {
                    "info_hash": { "type": "string" },
                    "files_limit": { "type": "integer", "minimum": 0, "maximum": 500, "default": 50 },
                    "files_offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "peers_limit": { "type": "integer", "minimum": 0, "maximum": 250, "default": 50 }
                }
            }
        },
        {
            "name": "monarr_transfer_bind",
            "description": "Manually bind or remap (info_hash, file_index) torrent file slots to a library catalog item and optional episode/season nodes (locked as manual_override).",
            "inputSchema": {
                "type": "object",
                "required": ["info_hash", "catalog_item_id"],
                "properties": {
                    "info_hash": { "type": "string" },
                    "catalog_item_id": { "type": "string" },
                    "node_ids": { "type": "array", "items": { "type": "string" } },
                    "file_index": { "type": "integer", "minimum": 0 },
                    "catalog_node_id": { "type": "string" },
                    "slots": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["file_index"],
                            "properties": {
                                "file_index": { "type": "integer", "minimum": 0 },
                                "catalog_node_id": { "type": "string" }
                            }
                        }
                    }
                }
            }
        },
        {
            "name": "monarr_node_priority",
            "description": "Set download priority (skip/normal/high/maximal or 0/1/6/7) for a specific library episode or season node across every torrent bound to it.",
            "inputSchema": {
                "type": "object",
                "required": ["item_id", "node_id", "priority"],
                "properties": {
                    "item_id": { "type": "string" },
                    "node_id": { "type": "string" },
                    "priority": { "description": "0|1|6|7 or skip|normal|high|maximal" }
                }
            }
        },
        {
            "name": "monarr_transfer_tune",
            "description": "Tune a transfer's category, tags, speed/ratio/seed limits, flags, save location, file priorities, or trackers.",
            "inputSchema": {
                "type": "object",
                "required": ["info_hash"],
                "properties": {
                    "info_hash": { "type": "string" },
                    "category": { "type": "string" },
                    "add_tags": { "type": "array", "items": { "type": "string" } },
                    "remove_tags": { "type": "array", "items": { "type": "string" } },
                    "download_limit_bps": { "type": "integer" },
                    "upload_limit_bps": { "type": "integer" },
                    "ratio_limit": { "type": "number" },
                    "seeding_time_limit_mins": { "type": "integer" },
                    "force_start": { "type": "boolean" },
                    "super_seeding": { "type": "boolean" },
                    "sequential_download": { "type": "boolean" },
                    "first_last_piece_prio": { "type": "boolean" },
                    "auto_tmm": { "type": "boolean" },
                    "location": { "type": "string" },
                    "file_ids": { "type": "array", "items": { "type": "integer" } },
                    "priority": { "type": "integer" },
                    "trackers": { "type": "object" },
                    "confirm_token": { "type": "string", "description": "Confirmation token returned by the preview call to authorize this action." }
                }
            }
        },
        {
            "name": "monarr_transfer_limits",
            "description": "Read or update global BitTorrent download/upload speed limits and alt-speed mode.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "download_limit_bps": { "type": "integer" },
                    "upload_limit_bps": { "type": "integer" },
                    "alt_speed_enabled": { "type": "boolean" }
                }
            }
        },
        {
            "name": "monarr_transfer_route",
            "description": "View or update per-tracker BitTorrent backend routing (e.g. route trackers between qBittorrent instances, Transmission, or Usenet).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tracker": { "type": "string" },
                    "backend": { "type": "string", "enum": ["qbittorrent", "transmission", "usenet"] },
                    "remove_tracker": { "type": "string" },
                    "default_backend": { "type": "string", "enum": ["qbittorrent", "transmission", "usenet"] }
                }
            }
        },
        {
            "name": "monarr_transfer_migrate",
            "description": "Losslessly migrate transfers between download backends (dry-run by default; set dry_run=false to execute).",
            "inputSchema": {
                "type": "object",
                "required": ["source_backend", "target_backend"],
                "properties": {
                    "source_backend": { "type": "string", "enum": ["qbittorrent", "transmission"] },
                    "target_backend": { "type": "string", "enum": ["qbittorrent", "transmission"] },
                    "tracker_filter": { "type": "string" },
                    "info_hashes": { "type": "array", "items": { "type": "string" } },
                    "dry_run": { "type": "boolean" },
                    "remove_source": { "type": "boolean" },
                    "skip_hash_check": { "type": "boolean" },
                    "start_paused": { "type": "boolean" },
                    "flip_tracker_route": { "type": "boolean" },
                    "confirm_token": { "type": "string", "description": "Confirmation token returned by the preview call to authorize this action." }
                }
            }
        },
        {
            "name": "monarr_qbit_instances",
            "description": "List all configured qBittorrent fleet instances with sync freshness, 4.x/5.x capabilities, server state (free_space_on_disk, speed, cache/IO), VPN kill-switch status, and BTN whitelist verification.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_transfers_batch",
            "description": "Execute a batched qBittorrent transfer operation across multiple info_hashes in one RPC (pause, resume, recheck, reannounce, remove, set_category, add_tags, remove_tags, set_tags, set_force_start, set_auto_tmm, set_share_limits, set_speed_limits, set_location, queue_priority). Remove requires two-phase confirm_token and previews hardlink-safe cleanup counts.",
            "inputSchema": {
                "type": "object",
                "required": ["hashes", "action"],
                "properties": {
                    "hashes": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "instance_id": { "type": "string" },
                    "action": { "description": "Either a QbitBatchTransferAction tagged object (e.g. {\"action\":\"set_category\",\"category\":\"tv\"}) or action name string when action fields are top-level" },
                    "dry_run": { "type": "boolean", "default": false },
                    "delete_policy": { "type": "string", "enum": ["safe_hardlink", "torrent_only", "force_delete"] },
                    "category": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "enabled": { "type": "boolean" },
                    "location": { "type": "string" },
                    "op": { "type": "string", "enum": ["top", "bottom", "increase", "decrease"] },
                    "share_limits_mode": { "type": "string", "enum": ["Default", "MatchAny", "MatchAll"] },
                    "share_limit_action": { "type": "string", "enum": ["Default", "Stop", "Remove", "RemoveWithContent", "EnableSuperSeeding"] },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required for destructive batch remove operations" }
                }
            }
        },
        {
            "name": "monarr_qbit_preferences_get",
            "description": "Read the curated safe-allowlist qBittorrent preferences for an instance (excludes auth/web_ui/autorun keys).",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id"],
                "properties": {
                    "instance_id": { "type": "string", "description": "Configured qBittorrent instance_id" }
                }
            }
        },
        {
            "name": "monarr_qbit_preferences_patch",
            "description": "Patch safe-allowlisted qBittorrent preferences on an instance (strictly blocks web_ui_*, autorun_*, bypass_*, ssl_*, and path traversal). Supports dry_run=true preview and requires two-phase confirm_token for live writes.",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id", "patch"],
                "properties": {
                    "instance_id": { "type": "string", "description": "Configured qBittorrent instance_id" },
                    "patch": { "type": "object", "description": "Allowlisted qBittorrent preference key/value patch" },
                    "dry_run": { "type": "boolean", "default": false },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required for live preferences patch" }
                }
            }
        },
        {
            "name": "monarr_qbit_categories",
            "description": "List, upsert, or remove qBittorrent categories (with save_path and optional download_path) on an instance. Remove requires two-phase confirm_token.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["list", "upsert", "remove"] },
                    "instance_id": { "type": "string" },
                    "name": { "type": "string", "description": "Category name (for upsert or single remove)" },
                    "names": { "type": "array", "items": { "type": "string" }, "description": "Category names to remove" },
                    "save_path": { "type": "string" },
                    "download_path": { "type": "string" },
                    "download_path_enabled": { "type": "boolean" },
                    "ratio_limit": { "type": "number", "description": "Optional per-category share ratio limit (WebAPI >= 2.16.2)" },
                    "seeding_time_limit": { "type": "integer", "description": "Optional per-category seeding time limit in minutes (WebAPI >= 2.16.2)" },
                    "inactive_seeding_time_limit": { "type": "integer", "description": "Optional per-category inactive seeding time limit in minutes (WebAPI >= 2.16.2)" },
                    "share_limits_mode": { "type": "string", "enum": ["Default", "MatchAny", "MatchAll"] },
                    "share_limit_action": { "type": "string", "enum": ["Default", "Stop", "Remove", "RemoveWithContent", "EnableSuperSeeding"] },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required for remove" }
                }
            }
        },
        {
            "name": "monarr_qbit_tags",
            "description": "List, create, or delete qBittorrent tags on an instance. Delete requires two-phase confirm_token.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["list", "create", "delete"] },
                    "instance_id": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required for delete" }
                }
            }
        },
        {
            "name": "monarr_qbit_rename",
            "description": "Rename a qBittorrent torrent display name, individual file path, or folder path (rejects path traversal).",
            "inputSchema": {
                "type": "object",
                "required": ["info_hash", "kind"],
                "properties": {
                    "info_hash": { "type": "string" },
                    "kind": { "type": "string", "enum": ["torrent", "file", "folder"] },
                    "new_name": { "type": "string", "description": "New torrent name (when kind='torrent')" },
                    "old_path": { "type": "string", "description": "Existing relative file/folder path (when kind='file' or 'folder')" },
                    "new_path": { "type": "string", "description": "Target relative file/folder path (when kind='file' or 'folder')" }
                }
            }
        },
        {
            "name": "monarr_qbit_logs",
            "description": "Fetch secret-redacted qBittorrent main or peer logs for an instance (fenced as untrusted external data).",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id"],
                "properties": {
                    "instance_id": { "type": "string" },
                    "kind": { "type": "string", "enum": ["main", "peers"], "default": "main" },
                    "last_known_id": { "type": "integer", "default": -1 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 250, "default": 100 }
                }
            }
        },
        {
            "name": "monarr_qbit_verify_paths",
            "description": "Verify remote-to-local path mappings, readability/writability, and same-filesystem hardlink (EXDEV) compatibility for a qBittorrent instance.",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id"],
                "properties": {
                    "instance_id": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_qbit_diagnose",
            "description": "Diagnose a qBittorrent instance for VPN kill-switch binding, firewalled/disconnected status, sync staleness, disk pressure, and BTN version whitelist issues.",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id"],
                "properties": {
                    "instance_id": { "type": "string" }
                }
            }
        }
    ]) {
        base.extend(bt_ops);
    }
    if let Value::Array(qbit_531_ops) = json!([
        {
            "name": "monarr_qbit_fleet_ip_audit",
            "description": "Audit distinct external IPv4/IPv6 egress addresses across all qBittorrent instances seeding strict-whitelist trackers (BTN/PTP 3-IP simultaneous seeding limit).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_qbit_session_control",
            "description": "Pause or resume the entire libtorrent session on a qBittorrent v5.3+ instance (transfer/pauseSession or resumeSession).",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id", "action"],
                "properties": {
                    "instance_id": { "type": "string", "description": "Configured qBittorrent instance_id" },
                    "action": { "type": "string", "enum": ["pause", "resume"] }
                }
            }
        },
        {
            "name": "monarr_qbit_db_health",
            "description": "Inspect same-host qBittorrent torrents.db SQLite health read-only (size, WAL/SHM size, page_count, freelist bloat %, meta.version, torrent_count, journal_mode).",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id"],
                "properties": {
                    "instance_id": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_qbit_db_backup",
            "description": "Create a live online hot backup of same-host qBittorrent torrents.db via VACUUM INTO with strict 0600 permissions and PRAGMA quick_check verification.",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id"],
                "properties": {
                    "instance_id": { "type": "string" },
                    "output_path": { "type": "string", "description": "Optional target backup file path (no '..' traversal)" },
                    "backup_dir": { "type": "string", "description": "Optional target backup directory path (no '..' traversal)" }
                }
            }
        },
        {
            "name": "monarr_qbit_db_compact",
            "description": "Preview or run offline SQLite VACUUM + wal_checkpoint(TRUNCATE) compaction on torrents.db (refuses while qbittorrent-nox is running or free disk < 2x DB size). Defaults to dry_run=true; live execution requires dry_run=false and confirm_token.",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id"],
                "properties": {
                    "instance_id": { "type": "string" },
                    "dry_run": { "type": "boolean", "default": true },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required when dry_run=false" }
                }
            }
        },
        {
            "name": "monarr_qbit_managed_status",
            "description": "Inspect bare-metal managed qbittorrent-nox status, pinned v5.3.1 manifest/upgrade guard verdict, PID adoption state, and AutoRun HMAC webhook telemetry.",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id"],
                "properties": {
                    "instance_id": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_qbit_managed_action",
            "description": "Execute a managed qbittorrent-nox lifecycle action (init_config, install, start, stop, check_upgrade, upgrade, rollback). Enforces SHA-256 verification, BTN/PTP upgrade guard, single-SIGTERM drain, and requires two-phase confirm_token on all live mutating ops.",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id", "action"],
                "properties": {
                    "instance_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["init_config", "install", "start", "stop", "check_upgrade", "upgrade", "rollback"] },
                    "target_version": { "type": "string", "description": "Optional target release version for check_upgrade or upgrade" },
                    "lt_series": { "type": "string", "description": "Optional libtorrent series (e.g. 2.1.3, 2.0.16, 1.2.20)" },
                    "dry_run": { "type": "boolean", "default": false },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required for live mutating actions" }
                }
            }
        },
        {
            "name": "monarr_qbit_tuner",
            "description": "Inspect or control the optional Discounted-UCB external adaptive speed tuner for a qBittorrent instance (status, enable, disable, set_dry_run, step, apply, rollback). Live apply requires two-phase confirm_token.",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id", "action"],
                "properties": {
                    "instance_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["status", "enable", "disable", "set_dry_run", "step", "apply", "rollback"] },
                    "dry_run": { "type": "boolean", "description": "Optional dry-run toggle for set_dry_run or apply preview" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required for live apply" }
                }
            }
        },
        {
            "name": "monarr_qbit_create_torrent",
            "description": "Create a .torrent file either locally via monarr-maker (with optional BTN upload preflight) or remotely via qBittorrent torrentcreator API.",
            "inputSchema": {
                "type": "object",
                "required": ["source_path"],
                "properties": {
                    "mode": { "type": "string", "enum": ["local", "remote"], "default": "remote" },
                    "instance_id": { "type": "string" },
                    "source_path": { "type": "string", "description": "Source file or directory path (no '..' traversal)" },
                    "output_path": { "type": "string", "description": "Optional destination .torrent path (no '..' traversal)" },
                    "trackers": { "type": "array", "items": { "type": "string" } },
                    "url_seeds": { "type": "array", "items": { "type": "string" } },
                    "private": { "type": "boolean", "default": true },
                    "piece_size": { "type": "integer", "minimum": 16384 },
                    "comment": { "type": "string" },
                    "source_tag": { "type": "string" },
                    "format": { "type": "string", "enum": ["v1", "v2", "hybrid"] },
                    "start_seeding": { "type": "boolean" },
                    "btn_preflight": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "monarr_transfer_reannounce",
            "description": "Trigger an immediate tracker reannounce for a transfer (subject to tracker min_interval safety).",
            "inputSchema": {
                "type": "object",
                "required": ["info_hash"],
                "properties": {
                    "info_hash": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_transfer_pieces",
            "description": "Inspect run-length-encoded (RLE) piece state runs and summary counts (have, downloading, missing, total) for a qBittorrent transfer.",
            "inputSchema": {
                "type": "object",
                "required": ["info_hash"],
                "properties": {
                    "info_hash": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_bt_peers_ban",
            "description": "Ban one or more peer IP addresses or IP:port endpoints across BitTorrent backends. Requires confirm_token when explicit confirmation is enabled.",
            "inputSchema": {
                "type": "object",
                "required": ["peers"],
                "properties": {
                    "peers": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "List of IP addresses or IP:port peer endpoints to ban" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by a preview call" }
                }
            }
        },
        {
            "name": "monarr_transfer_queue_priority",
            "description": "Adjust a qBittorrent transfer's queue priority position (top, bottom, increase/up, or decrease/down).",
            "inputSchema": {
                "type": "object",
                "required": ["info_hash", "action"],
                "properties": {
                    "info_hash": { "type": "string" },
                    "action": { "type": "string", "enum": ["top", "bottom", "increase", "decrease", "up", "down"] }
                }
            }
        }
    ]) {
        base.extend(qbit_531_ops);
    }
    if let Value::Array(eco) = json!([
        {
            "name": "monarr_ecosystem_overview",
            "description": "Inspect all 24 *arr ecosystem modules grouped by the 6 structural archetypes, showing shared foundations, dissimilar axes, and live compiled/running state.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_item_provenance",
            "description": "Inspect unified Catalog <-> ExternalIds <-> Nodes <-> Transfers <-> Files/Hardlink nlink <-> Guardian HnR safety provenance for a catalog item.",
            "inputSchema": {
                "type": "object",
                "required": ["item_id"],
                "properties": { "item_id": { "type": "string" } }
            }
        },
        {
            "name": "monarr_queue_hygiene",
            "description": "Evaluate download queue hygiene (Cleanuperr/Decluttarr/Swaparr) for malware payloads, unregistered trackers, and stalled transfers while respecting HnR locks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dry_run": { "type": "boolean", "default": true },
                    "confirm_token": { "type": "string", "description": "Confirmation token returned by the preview call to authorize this action." }
                }
            }
        },
        {
            "name": "monarr_subtitles_scan",
            "description": "Scan imported video files for sidecar subtitles and missing language tracks (Bazarr).",
            "inputSchema": {
                "type": "object",
                "properties": { "dry_run": { "type": "boolean", "default": true } }
            }
        },
        {
            "name": "monarr_transcode_plan",
            "description": "Plan inode-safe transcode jobs (Tdarr) enforcing copy-on-write whenever nlink > 1 or HnR locked.",
            "inputSchema": {
                "type": "object",
                "properties": { "dry_run": { "type": "boolean", "default": true } }
            }
        },
        {
            "name": "monarr_integrity_scan",
            "description": "Verify container magic headers and file sizes across imported media files (Checkrr).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_collections_list",
            "description": "Evaluate declarative smart collections and overlay rules (Kometa).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_policy_bundles",
            "description": "List TRaSH-Guides and Dictionarry policy bundles with drift detection status (Recyclarr/Profilarr).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_policy_sync",
            "description": "Diff or apply a TRaSH/Dictionarry policy bundle or declarative policy_sync_configs ID (defaults to dry_run=true).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bundle_id": { "type": "string", "description": "Policy bundle ID or policy_sync_configs ID" },
                    "config_id": { "type": "string", "description": "Alias for policy_sync_configs ID" },
                    "dry_run": { "type": "boolean", "default": true }
                }
            }
        },
        {
            "name": "monarr_requests_list",
            "description": "List user media requests and fulfillment status (Seerr).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_request_submit",
            "description": "Submit a media request with per-user weekly quota checking (Seerr).",
            "inputSchema": {
                "type": "object",
                "required": ["kind", "title"],
                "properties": {
                    "kind": { "type": "string" },
                    "title": { "type": "string" },
                    "requested_by": { "type": "string" },
                    "external_id": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_request_approve",
            "description": "Approve a pending media request and add it to the catalog (Seerr).",
            "inputSchema": {
                "type": "object",
                "required": ["request_id"],
                "properties": { "request_id": { "type": "string" } }
            }
        },
        {
            "name": "monarr_retention_evaluate",
            "description": "Evaluate unwatched media retention rules while failing closed on HnR & hardlink locks (Maintainerr).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "min_unwatched_days": { "type": "integer" },
                    "dry_run": { "type": "boolean", "default": true },
                    "confirm_token": { "type": "string", "description": "Confirmation token returned by the preview call to authorize this action." }
                }
            }
        },
        {
            "name": "monarr_telemetry_summary",
            "description": "Inspect playback watch telemetry summary.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_invites_list",
            "description": "List user onboarding invites.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_invite_create",
            "description": "Create an expiring user onboarding invite token.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "created_by": { "type": "string" },
                    "max_uses": { "type": "integer" },
                    "expiry_hours": { "type": "integer" }
                }
            }
        },
        {
            "name": "monarr_livetv_channels",
            "description": "List configured IPTV / virtual linear TV channels (Dispatcharr/Tunarr). Optionally filter by search, group_id, profile_id, limit, or offset.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "search": { "type": "string" },
                    "group_id": { "type": "string" },
                    "profile_id": { "type": "string" },
                    "enabled_only": { "type": "boolean" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                    "offset": { "type": "integer", "minimum": 0 }
                }
            }
        },
        {
            "name": "monarr_transfer_blocklist",
            "description": "Blocklist a transfer by info_hash so it is never re-grabbed.",
            "inputSchema": {
                "type": "object",
                "required": ["info_hash"],
                "properties": {
                    "info_hash": { "type": "string" },
                    "reason": { "type": "string" },
                    "confirm_token": { "type": "string", "description": "Confirmation token returned by the preview call to authorize this action." }
                }
            }
        },
        {
            "name": "monarr_tv_series_detail",
            "description": "Inspect Sonarr series details, season tree, episode status, quality profile, custom formats, and file details.",
            "inputSchema": {
                "type": "object",
                "required": ["item_id"],
                "properties": {
                    "item_id": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_tv_monitor",
            "description": "Apply a Sonarr monitoring preset (all, future, missing, existing, firstSeason, latestSeason, pilot, recent, monitorSpecials, unmonitorSpecials, none) to a series.",
            "inputSchema": {
                "type": "object",
                "required": ["item_id", "monitor_type"],
                "properties": {
                    "item_id": { "type": "string" },
                    "monitor_type": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_movie_detail",
            "description": "Inspect Radarr movie details, availability window, cinema/digital/physical dates, collection, and file details.",
            "inputSchema": {
                "type": "object",
                "required": ["item_id"],
                "properties": {
                    "item_id": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_interactive_search",
            "description": "Run an interactive indexer search for a TV series/episode or Movie, scoring & ranking candidates with the Sonarr/Radarr 13-spec Decision Engine.",
            "inputSchema": {
                "type": "object",
                "required": ["item_id"],
                "properties": {
                    "item_id": { "type": "string" },
                    "node_id": { "type": "string" },
                    "season": { "type": "integer" },
                    "profile": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_wanted_list",
            "description": "List wanted missing or cutoff-unmet TV episodes and Movies.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["missing", "cutoff"], "default": "missing" },
                    "kind": { "type": "string", "enum": ["tv", "movie"] }
                }
            }
        },
        {
            "name": "monarr_queue_list",
            "description": "Inspect the live download activity queue correlated with tracked media items and HnR protection.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_blocklist_list",
            "description": "List blocklisted releases (optionally filtered by catalog item_id).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "item_id": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_rename_preview",
            "description": "Preview Sonarr/Radarr Organizer renames for an item with Tier-0B inode/hardlink and HnR safety checks.",
            "inputSchema": {
                "type": "object",
                "required": ["item_id"],
                "properties": {
                    "item_id": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_profiles_list",
            "description": "List quality profiles, custom formats, delay profiles, release profiles, and naming configuration.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["tv", "movie"] }
                }
            }
        },
        {
            "name": "monarr_horizon_status",
            "description": "Inspect Horizon TV & Movie schedule radar statistics, curator backend config, and per-source sync health.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "monarr_horizon_recent",
            "description": "List newly discovered TV & Movie additions with backdrop, network, genre, popularity, synopsis, and upcoming milestones.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["tv", "movie"] },
                    "genre": { "type": "string" },
                    "network": { "type": "string" },
                    "sort": { "type": "string", "enum": ["recent", "popularity"] },
                    "q": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "monarr_horizon_premieres",
            "description": "List monthly New TV Series, Returning TV Shows, and Movies Releasing (theatrical, digital, streaming, Blu-ray, 4K) for a given YYYY-MM month.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "month": { "type": "string", "description": "YYYY-MM month (defaults to current month)" },
                    "kind": { "type": "string", "enum": ["tv", "movie"] },
                    "milestone": { "type": "string" },
                    "sort": { "type": "string", "enum": ["date", "popularity"] },
                    "q": { "type": "string" }
                }
            }
        },
        {
            "name": "monarr_horizon_next",
            "description": "List upcoming TV episodes and Movie milestones (theatrical, digital, streaming, Blu-ray, 4K) with countdowns and source provenance.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["tv", "movie"] },
                    "milestone": { "type": "string", "enum": ["episode_air", "theatrical", "digital", "streaming", "physical_bluray", "physical_4k"] },
                    "in_library": { "type": "boolean" },
                    "days": { "type": "integer" },
                    "q": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "monarr_horizon_conflicts",
            "description": "List open or resolved Horizon schedule conflicts (date discrepancies, entity ambiguities, parser drift) with candidate observations.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": { "type": "string", "enum": ["open", "resolved_llm", "resolved_human", "dismissed", "all"] },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "monarr_horizon_sync",
            "description": "Trigger a polite multi-source Horizon scrape & deterministic reconciliation pass.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sources": { "type": "array", "items": { "type": "string" } }
                }
            }
        },
        {
            "name": "monarr_horizon_curate",
            "description": "Run the bounded LLM curator (agy | claude | codex | ollama) over open Horizon conflicts (defaults to dry_run=true).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dry_run": { "type": "boolean", "default": true },
                    "backend": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "monarr_horizon_resolve",
            "description": "Resolve a Horizon conflict by picking an observation ID, merging candidate titles, or dismissing.",
            "inputSchema": {
                "type": "object",
                "required": ["conflict_id", "decision"],
                "properties": {
                    "conflict_id": { "type": "string" },
                    "decision": { "type": "string", "enum": ["pick_observation", "merge_entities", "keep_separate", "ignore_noise", "dismiss"] },
                    "chosen_observation_id": { "type": "string" },
                    "source_title_id": { "type": "string" },
                    "target_title_id": { "type": "string" },
                    "reasoning": { "type": "string" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by preview" }
                }
            }
        }
    ]) {
        base.extend(eco);
    }
    base.extend([
        json!({
            "name": "monarr_email_status",
            "description": "Inspect Monarr email configuration, mode (muddlemail or imap_pop), and redacted secret flags.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_racer_status",
            "description": "Inspect IRC racer status, connected networks, tracker definitions, invite caps, and recent announces (read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_definitions": { "type": "boolean", "default": true },
                    "include_announces": { "type": "boolean", "default": true },
                    "tracker_key": { "type": "string" },
                    "decision": { "type": "string" },
                    "filter_id": { "type": "string" },
                    "q": { "type": "string" },
                    "limit": { "type": "integer", "default": 25 },
                    "offset": { "type": "integer", "default": 0 }
                }
            }
        }),
        json!({
            "name": "monarr_tv_release_metrics",
            "description": "Inspect IANA timezone/DST-aware TV release lag metrics by network/series and upcoming 48h drop windows (read-only).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_email_configure",
            "description": "Configure Monarr email settings manually using POP3/IMAP + SMTP credentials or MuddleMail settings (persists to DB).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "enabled": { "type": "boolean" },
                    "mode": { "type": "string", "enum": ["muddlemail", "imap_pop"] },
                    "address": { "type": "string" },
                    "display_name": { "type": "string" },
                    "notify_to": { "type": "array", "items": { "type": "string" } },
                    "notify_on_events": { "type": "boolean" },
                    "incoming_protocol": { "type": "string", "enum": ["imap", "pop3"] },
                    "imap_host": { "type": "string" },
                    "imap_port": { "type": "integer" },
                    "imap_tls": { "type": "boolean" },
                    "pop3_host": { "type": "string" },
                    "pop3_port": { "type": "integer" },
                    "pop3_tls": { "type": "boolean" },
                    "smtp_host": { "type": "string" },
                    "smtp_port": { "type": "integer" },
                    "smtp_tls": { "type": "boolean" },
                    "username": { "type": "string" },
                    "password": { "type": "string" },
                    "muddlemail_url": { "type": "string" },
                    "muddlemail_mcp_url": { "type": "string" },
                    "muddlemail_domain": { "type": "string" },
                    "muddlemail_provision_token": { "type": "string" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by preview" }
                }
            }
        }),
        json!({
            "name": "monarr_email_provision_muddlemail",
            "description": "Self-provision a domain and/or mailbox against a MuddleMail MCP server, store SMTP/IMAPS credentials in DB, and return required DNS records.",
            "inputSchema": {
                "type": "object",
                "required": ["muddlemail_url", "address"],
                "properties": {
                    "muddlemail_url": { "type": "string" },
                    "muddlemail_mcp_url": { "type": "string" },
                    "domain": { "type": "string" },
                    "address": { "type": "string" },
                    "display_name": { "type": "string" },
                    "provision_token": { "type": "string" },
                    "password": { "type": "string" },
                    "is_agent": { "type": "boolean" },
                    "notify_to": { "type": "array", "items": { "type": "string" } },
                    "notify_on_events": { "type": "boolean" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by preview" }
                }
            }
        }),
        json!({
            "name": "monarr_email_test",
            "description": "Test live IMAP/IMAPS or POP3/POP3S incoming login and INBOX status for the configured Monarr mailbox.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_email_send",
            "description": "Send an outbound notification email via the configured SMTP server (defaults to configured notify_to recipients).",
            "inputSchema": {
                "type": "object",
                "required": ["subject", "body"],
                "properties": {
                    "to": { "type": "array", "items": { "type": "string" } },
                    "subject": { "type": "string" },
                    "body": { "type": "string" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by preview" }
                }
            }
        }),
        json!({
            "name": "monarr_youtube_status",
            "description": "Report YouTube/yt-dlp status, binary availability, OAuth account connection state, and channel/video counts.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_youtube_channels",
            "description": "List YouTube channels (both OAuth-synced subscriptions and manual channels) with selection/download state and filter settings.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "q": { "type": "string" },
                    "download_enabled": { "type": "boolean" },
                    "source": { "type": "string", "enum": ["oauth_subscription", "manual"] },
                    "limit": { "type": "integer" },
                    "offset": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "monarr_youtube_videos",
            "description": "List discovered, queued, downloading, downloaded, skipped, or failed YouTube/yt-dlp videos.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel_id": { "type": "string" },
                    "status": { "type": "string", "enum": ["discovered", "queued", "downloading", "downloaded", "skipped", "failed", "deleted"] },
                    "q": { "type": "string" },
                    "limit": { "type": "integer" },
                    "offset": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "monarr_youtube_sync_subscriptions",
            "description": "Sync subscriptions from the linked YouTube OAuth account without overwriting existing per-channel download_enabled selections.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_youtube_channel_select",
            "description": "Select/deselect one or many YouTube channels for auto-download and optionally apply per-channel quality/filter overrides.",
            "inputSchema": {
                "type": "object",
                "required": ["download_enabled"],
                "properties": {
                    "channel_id": { "type": "string" },
                    "channel_ids": { "type": "array", "items": { "type": "string" } },
                    "download_enabled": { "type": "boolean" },
                    "set_cutoff_if_empty": { "type": "boolean" },
                    "quality_override": { "type": ["string", "null"] },
                    "skip_shorts": { "type": ["boolean", "null"] },
                    "min_duration_secs": { "type": ["integer", "null"] },
                    "retention_days": { "type": ["integer", "null"] }
                }
            }
        }),
        json!({
            "name": "monarr_youtube_channel_add",
            "description": "Add a YouTube channel manually by @handle, channel URL, or UC... ID.",
            "inputSchema": {
                "type": "object",
                "required": ["input"],
                "properties": {
                    "input": { "type": "string" },
                    "download_enabled": { "type": "boolean" },
                    "backfill_limit": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "monarr_youtube_poll",
            "description": "Poll a specific YouTube channel (optionally with yt-dlp backfill) or all auto-download-enabled channels.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel_id": { "type": "string" },
                    "backfill_limit": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "monarr_youtube_grab",
            "description": "Queue a single YouTube/yt-dlp URL or existing discovered video_id for download.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "video_id": { "type": "string" },
                    "url": { "type": "string" },
                    "title": { "type": "string" },
                    "quality": { "type": "string" },
                    "channel_id": { "type": "string" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by preview" }
                }
            }
        }),
        // ---- Stage 3E Parity Read-Only Query Tools ----
        json!({
            "name": "monarr_library_wall",
            "description": "List visual catalog wall items (posters, status, sizes, ratings, genres) for a given media kind (read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": {
                        "type": "string",
                        "enum": ["tv", "movie", "music", "book", "audiobook", "comic", "manga", "adult", "channel_feed", "live_channel", "subtitle"],
                        "default": "tv"
                    }
                }
            }
        }),
        json!({
            "name": "monarr_delete_preview",
            "description": "Preview the deletion impact for a catalog item (tracked media files, hardlink nlink counts, HnR locks, and safe-to-delete verdicts) without modifying anything.",
            "inputSchema": {
                "type": "object",
                "required": ["item_id"],
                "properties": {
                    "item_id": { "type": "string", "description": "Catalog item ID to inspect" }
                }
            }
        }),
        json!({
            "name": "monarr_import_lists",
            "description": "List configured Sonarr/Radarr import lists (optionally filtered by media kind).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": {
                        "type": "string",
                        "enum": ["tv", "movie", "music", "book", "audiobook", "comic", "manga", "adult", "channel_feed", "live_channel", "subtitle"]
                    }
                }
            }
        }),
        json!({
            "name": "monarr_indexer_telemetry",
            "description": "Inspect Prowlarr-parity indexer telemetry summary (queries, grabs, latency, failure rates, and circuit-breaker health).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_crossseed_status",
            "description": "Inspect native Cross-Seed status, match history, search cursors, and same-filesystem hardlink safety diagnostics (read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tracker": { "type": "string" },
                    "injected": { "type": "boolean" },
                    "partial_only": { "type": "boolean" },
                    "trigger_source": { "type": "string" },
                    "q": { "type": "string" },
                    "limit": { "type": "integer", "default": 50 },
                    "offset": { "type": "integer", "default": 0 }
                }
            }
        }),
        json!({
            "name": "monarr_guardian_rules",
            "description": "List configured Guardian tracker rules, share-limit rules, and transfer automation/tagging rules (read-only).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_guardian_orphans",
            "description": "Scan configured scan roots for orphan media/download files and RecycleBin staged entries with nlink verification (read-only).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_cleanuperr_history",
            "description": "Inspect recent Cleanuperr queue hygiene executions and audit log entries (read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "default": 50 }
                }
            }
        }),
        json!({
            "name": "monarr_subtitles_profiles",
            "description": "List Bazarr-parity subtitle language profiles, recent subtitle history, and optional per-item subtitle tracks/sidecars (read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "item_id": { "type": "string", "description": "Optional catalog item ID to inspect tracks and sidecars for" },
                    "history_limit": { "type": "integer", "default": 25 }
                }
            }
        }),
        json!({
            "name": "monarr_postprocess_jobs",
            "description": "List PostProcess worker pool jobs (subtitles, overlays, transcode) optionally filtered by status (read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": { "type": "string", "enum": ["queued", "running", "succeeded", "failed", "cancelled"] },
                    "limit": { "type": "integer", "default": 50 }
                }
            }
        }),
        json!({
            "name": "monarr_issues_list",
            "description": "List Seerr-parity media issues optionally filtered by status, issue_type, catalog_item_id, or reporter (read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": { "type": "string", "enum": ["open", "resolved"] },
                    "issue_type": { "type": "string", "enum": ["video", "audio", "subtitle", "other"] },
                    "catalog_item_id": { "type": "string" },
                    "reported_by_user_id": { "type": "string" },
                    "limit": { "type": "integer", "default": 50 }
                }
            }
        }),
        json!({
            "name": "monarr_bt_categories_tags",
            "description": "List qBittorrent categories (with save/download paths) and tags (read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instance_id": { "type": "string", "description": "Optional qBittorrent instance_id" }
                }
            }
        }),
        json!({
            "name": "monarr_collections_rules",
            "description": "List Kometa-parity smart collection and overlay rules (read-only).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_collections_overlay_status",
            "description": "Inspect Kometa poster overlay status, applied counts, and cached clean originals disk usage (read-only).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        // ---- Stage 3E Parity Mutating / Action Tools (Two-Phase Confirm) ----
        json!({
            "name": "monarr_delete_catalog_item",
            "description": "Delete a catalog item (honoring nlink > 1 hardlink and HnR safety gates). Supports dry_run=true preview and requires confirm_token for live deletion.",
            "inputSchema": {
                "type": "object",
                "required": ["item_id"],
                "properties": {
                    "item_id": { "type": "string", "description": "Catalog item ID to delete" },
                    "delete_files": { "type": "boolean", "default": false },
                    "delete_empty_folder": { "type": "boolean", "default": false },
                    "remove_transfers": { "type": "boolean", "default": false },
                    "add_import_exclusion": { "type": "boolean", "default": false },
                    "force_delete_protected": { "type": "boolean", "default": false },
                    "dry_run": { "type": "boolean", "default": false, "description": "Set true to only return catalog_delete_preview without deleting" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by preview" }
                }
            }
        }),
        json!({
            "name": "monarr_import_recyclarr_yaml",
            "description": "Parse and import a Recyclarr YAML configuration into Monarr quality profiles and custom formats. Defaults to dry_run=true; pass dry_run=false with confirm_token to apply.",
            "inputSchema": {
                "type": "object",
                "required": ["yaml"],
                "properties": {
                    "yaml": { "type": "string", "description": "Recyclarr YAML document" },
                    "dry_run": { "type": "boolean", "default": true },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required when dry_run=false" }
                }
            }
        }),
        json!({
            "name": "monarr_crossseed_search",
            "description": "Run a proactive Cross-Seed search scan across all due targets, a specific transfer info_hash, or a data directory. Defaults to dry_run=true; pass dry_run=false with confirm_token to inject matches.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["all_due", "transfer", "data_dir"], "default": "all_due" },
                    "info_hash": { "type": "string", "description": "Required when mode='transfer'" },
                    "path": { "type": "string", "description": "Required when mode='data_dir'" },
                    "dry_run": { "type": "boolean", "default": true },
                    "force_ignore_recent": { "type": "boolean", "default": false },
                    "limit": { "type": "integer" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required when dry_run=false" }
                }
            }
        }),
        json!({
            "name": "monarr_crossseed_plan_season_pack",
            "description": "Evaluate or apply a Cross-Seed season-pack migration plan for an existing transfer or .torrent payload. Defaults to dry_run=true; pass dry_run=false with confirm_token to apply.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "info_hash": { "type": "string" },
                    "torrent_base64": { "type": "string" },
                    "dry_run": { "type": "boolean", "default": true },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required when dry_run=false" }
                }
            }
        }),
        json!({
            "name": "monarr_guardian_run_automation",
            "description": "Run Guardian transfer automation rules (noHL, tracker tags, category mapping, share limits). Defaults to dry_run=true; pass dry_run=false with confirm_token to apply.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dry_run": { "type": "boolean", "default": true },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required when dry_run=false" }
                }
            }
        }),
        json!({
            "name": "monarr_cleanuperr_execute",
            "description": "Execute Cleanuperr queue hygiene actions (stalled/malware/unregistered quarantine, removal, blocklist) honoring HnR locks. Defaults to dry_run=true; pass dry_run=false with confirm_token to execute.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dry_run": { "type": "boolean", "default": true },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required when dry_run=false" }
                }
            }
        }),
        json!({
            "name": "monarr_subtitles_search",
            "description": "Search external subtitle providers (OpenSubtitles, Subdl, Podnapisi) for a catalog item. Requires confirm_token when explicit confirmation is enabled.",
            "inputSchema": {
                "type": "object",
                "required": ["item_id"],
                "properties": {
                    "item_id": { "type": "string" },
                    "file_id": { "type": "string" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by preview" }
                }
            }
        }),
        json!({
            "name": "monarr_subtitles_sync",
            "description": "Synchronize a sidecar subtitle file against its video audio track using alass/ffmpeg. Requires confirm_token when explicit confirmation is enabled.",
            "inputSchema": {
                "type": "object",
                "required": ["video_path", "sidecar_path"],
                "properties": {
                    "video_path": { "type": "string" },
                    "sidecar_path": { "type": "string" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by preview" }
                }
            }
        }),
        json!({
            "name": "monarr_postprocess_retry",
            "description": "Retry a failed or cancelled PostProcess worker job by ID. Requires confirm_token when explicit confirmation is enabled.",
            "inputSchema": {
                "type": "object",
                "required": ["job_id"],
                "properties": {
                    "job_id": { "type": "string" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by preview" }
                }
            }
        }),
        json!({
            "name": "monarr_request_approve_rich",
            "description": "Approve a Seerr media request with optional quality profile, root path, and exclusion override. Requires confirm_token when explicit confirmation is enabled.",
            "inputSchema": {
                "type": "object",
                "required": ["request_id"],
                "properties": {
                    "request_id": { "type": "string" },
                    "approved_by": { "type": "string" },
                    "quality_profile": { "type": "string" },
                    "root_path": { "type": "string" },
                    "override_exclusion": { "type": "boolean", "default": false },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by preview" }
                }
            }
        }),
        json!({
            "name": "monarr_issue_report",
            "description": "Report a new Seerr media issue (video, audio, subtitle, or other). Requires confirm_token when explicit confirmation is enabled.",
            "inputSchema": {
                "type": "object",
                "required": ["kind", "title", "issue_type", "message"],
                "properties": {
                    "catalog_item_id": { "type": "string" },
                    "kind": { "type": "string", "enum": ["tv", "movie", "music", "book", "audiobook", "comic", "manga", "adult", "channel_feed", "live_channel", "subtitle"] },
                    "title": { "type": "string" },
                    "tmdb_id": { "type": "integer" },
                    "season_number": { "type": "integer" },
                    "episode_number": { "type": "integer" },
                    "issue_type": { "type": "string", "enum": ["video", "audio", "subtitle", "other"] },
                    "message": { "type": "string" },
                    "reported_by_user_id": { "type": "string" },
                    "reported_by_name": { "type": "string", "default": "mcp" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by preview" }
                }
            }
        }),
        json!({
            "name": "monarr_issue_resolve",
            "description": "Resolve an open Seerr media issue by ID. Requires confirm_token when explicit confirmation is enabled.",
            "inputSchema": {
                "type": "object",
                "required": ["issue_id"],
                "properties": {
                    "issue_id": { "type": "string" },
                    "resolved_by": { "type": "string", "default": "mcp" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by preview" }
                }
            }
        }),
        json!({
            "name": "monarr_collections_sync",
            "description": "Evaluate Kometa collection dry-run diff or sync smart collections to Plex. Defaults to dry_run=true; pass dry_run=false with confirm_token to mutate Plex collections.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dry_run": { "type": "boolean", "default": true },
                    "rule_ids": { "type": "array", "items": { "type": "string" } },
                    "section_key": { "type": "string" },
                    "force_during_streams": { "type": "boolean", "default": false },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required when dry_run=false" }
                }
            }
        }),
        json!({
            "name": "monarr_collections_overlay_apply",
            "description": "Render and apply Kometa poster badge overlays (resolution, HDR/DV, Atmos, ratings) to Plex items. Defaults to dry_run=true; pass dry_run=false with confirm_token to upload.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "item_id": { "type": "string" },
                    "rating_key": { "type": "string" },
                    "style": { "type": "object" },
                    "dry_run": { "type": "boolean", "default": true },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token required when dry_run=false" }
                }
            }
        }),
        json!({
            "name": "monarr_collections_overlay_reset",
            "description": "Revert Plex poster overlays back to clean cached originals for one item or all applied items. Requires confirm_token when explicit confirmation is enabled.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "item_id": { "type": "string", "description": "Optional catalog item ID or Plex rating key; omit to reset all applied overlays" },
                    "confirm_token": { "type": "string", "description": "Two-phase confirmation token returned by preview" }
                }
            }
        }),
        json!({
            "name": "monarr_transition_status",
            "description": "Inspect the current zero-config *arr transition session phase, discovery report, parity scorecard, and rollback snapshots.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_transition_discover",
            "description": "Run read-only multi-source discovery (Docker socket, docker-compose, Unraid XML, local configs, SQLite snapshots, localhost probes) and seal harvested secrets into the AES-256-GCM vault.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "search_roots": { "type": "array", "items": { "type": "string" } },
                    "compose_files": { "type": "array", "items": { "type": "string" } },
                    "probe_localhost": { "type": "boolean", "default": true }
                }
            }
        }),
        json!({
            "name": "monarr_transition_parity",
            "description": "Compute the weighted Parity Scorecard comparing discovered upstream *arr stacks against Monarr's imported state, hardlink proof, and strict-whitelist safety.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_transition_shadow",
            "description": "Apply synthesized shadow config (read_only/dry_run/listen_only), persist native indexers, and run read-only upstream syncs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dry_run": { "type": "boolean", "default": true },
                    "write_config_path": {
                        "type": "string",
                        "description": "Optional relative .toml filename (confined strictly to {data_dir}/transition/exports) to write the generated secret-free monarr.toml."
                    },
                    "confirm_token": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "monarr_transition_cutover",
            "description": "Progressively cut over selected domains to active Monarr control, returning stop commands for legacy services and reverse-proxy snippets (dry_run=true by default).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "domains": { "type": "array", "items": { "type": "string" } },
                    "enable_compat_shims": { "type": "boolean", "default": true },
                    "migrate_non_whitelist_transfers": { "type": "boolean", "default": false },
                    "dry_run": { "type": "boolean", "default": true },
                    "confirm_token": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "monarr_transition_rollback",
            "description": "Restore Monarr to a pre-cutover snapshot (shadow/dry_run) and emit legacy restart commands (dry_run=true by default).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "snapshot_id": { "type": "string" },
                    "dry_run": { "type": "boolean", "default": true },
                    "confirm_token": { "type": "string" }
                }
            }
        }),
        // Parity 13: Dispatcharr Live IPTV toolset (`livetv`)
        json!({
            "name": "monarr_livetv_status",
            "description": "Inspect Live TV engine health, active channel/viewer counts, provider slot summary, and HDHomeRun/XC readiness.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_livetv_sources",
            "description": "List configured Live TV M3U/Xtream/custom sources with sync status, expiry metadata, and redacted hints (never plaintext secrets).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_livetv_sessions",
            "description": "List currently active Live TV channel sessions, connected viewers, active stream bindings, and failover/stall counters.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_livetv_epg_now",
            "description": "Fetch currently airing (Now/Next) EPG programmes for Live TV channels.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel_ids": { "type": "array", "items": { "type": "string" } },
                    "group_id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                    "offset": { "type": "integer", "minimum": 0 }
                }
            }
        }),
        json!({
            "name": "monarr_livetv_clients",
            "description": "List scoped Live TV client tokens / Xtream Codes accounts with prefix, profile, ACLs, and usage metadata (never secret values).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "monarr_livetv_source_sync",
            "description": "Trigger an immediate M3U or Xtream Codes source ingestion sync. Requires 2-phase confirm_token.",
            "inputSchema": {
                "type": "object",
                "required": ["source_id"],
                "properties": {
                    "source_id": { "type": "string" },
                    "confirm_token": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "monarr_livetv_rules_apply",
            "description": "Apply declarative Live TV channel curation rules (optionally pinned to a preview plan_hash). Requires 2-phase confirm_token.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "plan_hash": { "type": "string" },
                    "rule_ids": { "type": "array", "items": { "type": "string" } },
                    "confirm_token": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "monarr_livetv_epg_automatch",
            "description": "Apply 4-tier EPG auto-match assignments to unpinned Live TV channels. Requires 2-phase confirm_token.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "min_confidence": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                    "channel_ids": { "type": "array", "items": { "type": "string" } },
                    "matches": { "type": "array", "items": { "type": "object" } },
                    "confirm_token": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "monarr_livetv_channel_streams_set",
            "description": "Set ordered failover stream bindings for a Live TV channel. Requires 2-phase confirm_token.",
            "inputSchema": {
                "type": "object",
                "required": ["channel_id", "streams"],
                "properties": {
                    "channel_id": { "type": "string" },
                    "streams": { "type": "array", "items": { "type": "object" } },
                    "confirm_token": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "monarr_livetv_session_control",
            "description": "Control active Live TV playback: kick a client session, force failover to the next stream, or reconnect a channel. Requires 2-phase confirm_token.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["kick", "failover", "reconnect"] },
                    "session_id": { "type": "string" },
                    "channel_id": { "type": "string" },
                    "confirm_token": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "monarr_livetv_client_revoke",
            "description": "Revoke a scoped Live TV client token / Xtream Codes account immediately. Requires 2-phase confirm_token.",
            "inputSchema": {
                "type": "object",
                "required": ["client_id"],
                "properties": {
                    "client_id": { "type": "string" },
                    "confirm_token": { "type": "string" }
                }
            }
        }),
    ]);
    Value::Array(base)
}
