//! qBittorrent settings live on a configured backend. Never proxy user-supplied
//! destinations or raw WebAPI preferences through this interface.
use crate::{
    dispatch::{parse_opt_bool, req_str, scrub_mcp_qbit_secrets, validate_mcp_safe_path},
    recovery::require_unrestricted_roots,
    McpServer,
};
use monarr_core::{
    validate_mcp_qbit_preferences_json, MonarrError, Result, QBIT_MCP_WRITABLE_PREF_ALLOWLIST,
    QBIT_SAFE_PREF_ALLOWLIST,
};
use serde_json::{json, Value};

const SPEED_KEYS: [&str; 4] = ["dl_limit", "up_limit", "alt_dl_limit", "alt_up_limit"];

pub(super) fn has_add_options(args: &Value) -> bool {
    ["share_limits_mode", "forced", "downloader"]
        .iter()
        .any(|&k| args.get(k).is_some())
}

/// A whole-number limit of at least `min`. A wrong type is an error, because skipping it would
/// leave out a limit the caller asked for.
pub(super) fn int_limit(args: &Value, key: &str, min: i64) -> Result<Option<i64>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .filter(|n| *n >= min)
            .map(Some)
            .ok_or_else(|| {
                MonarrError::Parse(format!("'{key}' must be a whole number of at least {min}"))
            }),
    }
}

/// A share ratio, or -1 for no limit, or -2 for the client's own setting.
pub(super) fn ratio_limit(args: &Value) -> Result<Option<f64>> {
    match args.get("ratio_limit") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|r| r.is_finite() && (*r >= 0.0 || *r == -1.0 || *r == -2.0))
            .map(Some)
            .ok_or_else(|| {
                MonarrError::Parse(
                    "'ratio_limit' must be a finite number of at least 0, or -1 for no limit, or -2 for the client default".into(),
                )
            }),
    }
}

pub(super) fn add_options(args: &Value) -> Result<monarr_core::QbitAddOptions> {
    let text = |key| -> Result<String> {
        let value = req_str(args, key)?;
        if value.chars().any(char::is_control) {
            return Err(MonarrError::Parse("invalid qBittorrent add option".into()));
        }
        Ok(value.to_owned())
    };
    let opts = monarr_core::QbitAddOptions {
        share_limits_mode: args
            .get("share_limits_mode")
            .map(|_| text("share_limits_mode"))
            .transpose()?,
        forced: args
            .get("forced")
            .map(|_| parse_opt_bool(args, "forced", false))
            .transpose()?,
        downloader: args
            .get("downloader")
            .map(|_| text("downloader"))
            .transpose()?,
    };
    if opts
        .share_limits_mode
        .as_deref()
        .is_some_and(|s| !monarr_core::is_valid_share_limits_mode(s))
    {
        return Err(MonarrError::Parse(
            "expected Default, MatchAny or MatchAll for share_limits_mode".into(),
        ));
    }
    crate::operations::validate_input(&json!(opts))?;
    Ok(opts)
}

pub(super) fn definitions() -> Vec<Value> {
    let limits: Value = SPEED_KEYS
        .iter()
        .map(|&key| (key.to_owned(), json!({"type": "integer", "minimum": 0})))
        .collect::<serde_json::Map<String, Value>>()
        .into();
    vec![
        json!({
            "name": "monarr_qbit_instance",
            "description": "Test a configured connection, inspect network interfaces or query free space at a backend path. Only configured instance IDs are accepted.",
            "inputSchema": {"type": "object", "additionalProperties": false, "required": ["instance_id", "action"],
                "properties": {"instance_id": {"type":"string"}, "action": {"enum":["test","network_interfaces","free_space"], "type":"string"},
                    "path":{"type":"string","description":"Required only for free_space."}}}
        }),
        json!({
            "name":"monarr_qbit_speed_limits",
            "description":"Read normal and alternative qBittorrent limits, or preview and confirm an atomic four-limit update on supported versions. Values are bytes per second, zero means unlimited.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["instance_id"],
                "properties":{"instance_id":{"type":"string"},"limits":{"type":"object","additionalProperties":false,"required":SPEED_KEYS,"properties":limits},
                    "dry_run":{"type":"boolean","default":true},"confirm_token":{"type":"string"}}}
        }),
        json!({
            "name":"monarr_qbit_rotate_api_key",
            "description":"Operator only. Rotate the configured qBittorrent API key into Monarr's vault. The secret is never returned. Preview first, then use dry_run=false and confirm the exact request.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["instance_id"],
                "properties":{"instance_id":{"type":"string"},"dry_run":{"type":"boolean","default":true},"confirm_token":{"type":"string"}}}
        }),
    ]
}

/// Describe the canonical keys writable via MCP (`QBIT_MCP_WRITABLE_PREF_ALLOWLIST`),
/// excluding VPN interface, DHT/PeX/LSD, UPnP, and IP-filter settings.
pub(super) fn patch_schema() -> Value {
    let mut fields = serde_json::Map::new();
    for &key in QBIT_MCP_WRITABLE_PREF_ALLOWLIST {
        let shape = match key {
            "listen_port" => json!({"type":"integer","minimum":0,"maximum":65535}),
            "ssrf_mitigation" | "validate_https_tracker_certificate" => {
                json!({"type":"boolean","const":true})
            }
            "max_ratio_act" => json!({"type":"integer","const":0}),
            "slow_torrent_dl_rate_threshold" | "slow_torrent_ul_rate_threshold" => {
                json!({"type":"integer","minimum":0,"maximum":2097151})
            }
            "slow_torrent_inactive_timer" => json!({"type":"integer","minimum":1,"maximum":86400}),
            "save_resume_data_interval" => json!({"type":"integer","minimum":1,"maximum":1440}),
            "max_ratio" => json!({"type":"number"}),
            "share_limits_mode" => {
                json!({"type":"string","enum":["Default","MatchAny","MatchAll"]})
            }
            "resume_data_storage_type" => json!({"type":"string","enum":["Legacy","SQLite"]}),
            "torrent_content_layout" => {
                json!({"type":"string","enum":["Original","Subfolder","NoSubfolder"]})
            }
            "current_network_interface"
            | "current_interface_address"
            | "save_path"
            | "temp_path"
            | "ip_filter_path"
            | "banned_IPs" => json!({"type":"string"}),
            "random_port"
            | "upnp"
            | "dht"
            | "pex"
            | "lsd"
            | "anonymous_mode"
            | "queueing_enabled"
            | "dont_count_slow_torrents"
            | "temp_path_enabled"
            | "auto_tmm_enabled"
            | "max_ratio_enabled"
            | "max_seeding_time_enabled"
            | "max_inactive_seeding_time_enabled"
            | "scheduler_enabled"
            | "enable_coalesce_read_write"
            | "enable_piece_extent_affinity"
            | "seeding_outgoing_connections"
            | "recheck_completed_torrents"
            | "enable_upload_suggestions"
            | "resolve_peer_countries"
            | "announce_to_all_trackers"
            | "announce_to_all_tiers"
            | "ip_filter_enabled"
            | "ip_filter_trackers" => json!({"type":"boolean"}),
            _ => json!({"type":"integer"}),
        };
        fields.insert(key.to_owned(), shape);
    }
    json!({"type":"object","additionalProperties":false,"minProperties":1,"properties":fields})
}

fn check_fields(args: &Value, allowed: &[&str]) -> Result<()> {
    if args
        .as_object()
        .is_none_or(|obj| obj.keys().any(|k| !allowed.contains(&k.as_str())))
    {
        return Err(MonarrError::Parse(
            "unexpected qBittorrent arguments".into(),
        ));
    }
    Ok(())
}

fn current_field<'a>(prefs: &'a Value, key: &str) -> &'a Value {
    match key {
        "banned_IPs" if prefs.get("banned_ips").is_some() => &prefs["banned_ips"],
        _ => &prefs[key],
    }
}

impl McpServer {
    /// Refuse category share limits on a qBittorrent that is too old for them. The client
    /// would save the category without them and still report success.
    pub(super) async fn require_category_share_limits(&self, id: Option<&str>) -> Result<()> {
        let list = self.control.qbit_instances_list().await?;
        let mut instances = list["instances"].as_array().into_iter().flatten();
        // Without an ID the first instance is used, as in the category call itself.
        let instance = match id {
            Some(id) => instances.find(|i| {
                i["instance_id"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(id))
            }),
            None => instances.next(),
        };
        match instance.and_then(|i| i.get("capabilities")) {
            Some(caps) if caps["supports_category_share_limits"] != true => {
                Err(MonarrError::Policy(
                    "this qBittorrent instance does not support category share limits, or its version is not known yet; WebAPI 2.16.2 or newer is needed".into(),
                ))
            }
            _ => Ok(()),
        }
    }

    pub(super) async fn qbit_preferences_get(&self, args: Value) -> Result<Value> {
        check_fields(&args, &["instance_id", "include_schema"])?;
        let id = req_str(&args, "instance_id")?;
        let schema = parse_opt_bool(&args, "include_schema", false)?;
        let prefs = self.control.qbit_instance_preferences_get(id).await?;
        let mut out = json!({"instance_id":id,
            "manual_only":"Use the qBittorrent administrator interface for settings outside Monarr's safe list. Web UI, authentication, TLS, bypass and external program settings cannot be read or changed here."});
        let mut available = Vec::new();
        let mut unavailable = Vec::new();
        for &key in QBIT_SAFE_PREF_ALLOWLIST {
            let value = current_field(&prefs, key);
            if value.is_null() {
                unavailable.push(key);
            } else {
                available.push(key);
            }
            out[key] = value.clone();
        }
        // Keep the existing snake-case read field alongside the wire name.
        out["banned_ips"] = out["banned_IPs"].clone();
        out["available_keys"] = json!(available);
        out["unavailable_keys"] = json!(unavailable);
        if schema {
            out["patch_schema"] = patch_schema();
        }
        scrub_mcp_qbit_secrets(&mut out);
        Ok(self.fence_payload_live(out).await)
    }

    pub(super) async fn qbit_preferences_review(&self, args: &Value) -> Result<Value> {
        require_unrestricted_roots()?;
        check_fields(args, &["instance_id", "patch", "dry_run", "confirm_token"])?;
        let id = req_str(args, "instance_id")?;
        let validated = validate_mcp_qbit_preferences_json(&args["patch"])?;
        let patch = json!(validated);
        let preview = self
            .control
            .qbit_instance_preferences_patch(id, json!({"patch":patch,"dry_run":true}))
            .await?;
        let mut current = json!({});
        for key in patch.as_object().expect("typed qBittorrent patch").keys() {
            let value = current_field(&preview["current"], key);
            if value.is_null() {
                return Err(MonarrError::Policy(format!("qBittorrent did not report preference '{key}' on this instance. Cannot verify an edit.")));
            }
            current[key] = value.clone();
        }
        Ok(json!({"instance_id":id,"current":current,"patch":patch,"dry_run":true,"ok":true}))
    }

    pub(super) async fn qbit_instance(&self, args: Value) -> Result<Value> {
        let id = req_str(&args, "instance_id")?;
        let action = req_str(&args, "action")?;
        if action == "free_space" {
            check_fields(&args, &["instance_id", "action", "path"])?;
        } else {
            check_fields(&args, &["instance_id", "action"])?;
        }
        let mut out = match action {
            "test" => {
                let mut result = self
                    .control
                    .qbit_instance_test(json!({"instance_id":id}))
                    .await?;
                if let Some(fields) = result.as_object_mut() {
                    fields.retain(|key, _| {
                        matches!(
                            key.as_str(),
                            "reachable"
                                | "authenticated"
                                | "capabilities"
                                | "default_save_path"
                                | "vpn"
                                | "latency_ms"
                        )
                    });
                    fields.insert("instance_id".into(), json!(id));
                }
                result
            }
            "network_interfaces" => self.control.qbit_instance_network_interfaces(id).await?,
            "free_space" => {
                require_unrestricted_roots()?;
                let path = req_str(&args, "path")?;
                validate_mcp_safe_path(path, "path")?;
                self.control.qbit_free_space_at_path(id, path).await?
            }
            _ => {
                return Err(MonarrError::Parse(
                    "unknown qBittorrent instance action".into(),
                ))
            }
        };
        scrub_mcp_qbit_secrets(&mut out);
        Ok(self.fence_payload_live(out).await)
    }

    pub(super) async fn qbit_speed_limits(&self, name: &str, args: Value) -> Result<Value> {
        check_fields(
            &args,
            &["instance_id", "limits", "dry_run", "confirm_token"],
        )?;
        let id = req_str(&args, "instance_id")?;
        let dry = parse_opt_bool(&args, "dry_run", true)?;
        let Some(limits) = args.get("limits") else {
            if !dry || args.get("confirm_token").is_some() {
                return Err(MonarrError::Parse(
                    "speed limit writes require 'limits'".into(),
                ));
            }
            return Ok(self
                .fence_payload_live(self.control.qbit_speed_limits_v2(id, None).await?)
                .await);
        };
        require_unrestricted_roots()?;
        check_fields(limits, &SPEED_KEYS)?;
        if SPEED_KEYS
            .iter()
            .any(|&key| limits[key].as_i64().is_none_or(|v| v < 0))
        {
            return Err(MonarrError::Parse(
                "provide all four non-negative speed limits in bytes per second".into(),
            ));
        }
        let current = self.control.qbit_speed_limits_v2(id, None).await?;
        let review = json!({"instance_id":id,"current":current,"limits":limits,"dry_run":true});
        if dry {
            return Ok(self.fence_payload_live(review).await);
        }
        if let Some(response) = self.confirm_review(name, &args, &review).await? {
            return Ok(response);
        }
        let mut update = limits.clone();
        update["expected_current"] = current;
        let result = self.control.qbit_speed_limits_v2(id,Some(update)).await.map(|updated| json!({"ok":true,"instance_id":id,"limits":updated,"dry_run":false,"verified":true}));
        self.audit_and_fence(name, "set_speed_limits", false, true, id, result)
            .await
    }

    pub(super) async fn qbit_rotate_api_key(&self, name: &str, args: Value) -> Result<Value> {
        self.require_operator()?;
        check_fields(&args, &["instance_id", "dry_run", "confirm_token"])?;
        let id = req_str(&args, "instance_id")?;
        let review = json!({"instance_id":id,"dry_run":true,"operation":"rotate_api_key","impact":"Replaces the current qBittorrent API key and updates the Monarr vault."});
        if parse_opt_bool(&args, "dry_run", true)? {
            return Ok(self.fence_payload_live(review).await);
        }
        if let Some(response) = self.confirm_review(name, &args, &review).await? {
            return Ok(response);
        }
        let result = self.control.qbit_rotate_api_key(id).await.and_then(|r| {
            if r["ok"] == true && r["rotated"] == true {
                Ok(json!({"ok":true,"instance_id":id,"rotated":true}))
            } else {
                Err(MonarrError::Policy("key rotation was not confirmed".into()))
            }
        });
        self.audit_and_fence(name, "rotate_api_key", false, true, id, result)
            .await
    }
}

#[cfg(test)]
#[path = "qbit_tests.rs"]
mod tests;
