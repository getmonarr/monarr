//! Inspect Monarr's own config, including unset sections and fields in empty lists.
//! Runtime writes still go through ControlPlane::patch_config and its policy checks.
use crate::McpServer;
use monarr_core::{MonarrConfig, MonarrError, Result};
use serde_json::{json, Map, Value};
use std::sync::LazyLock;

pub(super) fn definition() -> Value {
    json!({
        "name":"monarr_settings",
        "description":"Operator-only Monarr settings directory. Browse a dotted path or section, e.g. clients.qbittorrent, plex, arr.retention, media or web. Shows types, defaults, redacted effective values, patch and restart policies. Nested array members use dotted paths and values in list order. Use monarr_config_patch with nested objects to change permitted fields.",
        "inputSchema":{
            "type":"object","additionalProperties":false,
            "properties":{
                "prefix":{"type":"string","description":"Exact dotted field or section. Omit to page through all sections."},
                "offset":{"type":"integer","minimum":0,"default":0},
                "limit":{"type":"integer","minimum":1,"maximum":100,"default":32}
            }
        }
    })
}

struct Inventory {
    fields: Map<String, Value>,
    defaults: Value,
}

static INVENTORY: LazyLock<std::result::Result<Inventory, String>> = LazyLock::new(|| {
    let mut generated: Value =
        serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/settings.json")))
            .map_err(|e| e.to_string())?;
    let Value::Object(fields) = generated["fields"].take() else {
        return Err("missing generated settings".into());
    };
    let seed: MonarrConfig = serde_json::from_value(generated["seed"].take())
        .map_err(|e| format!("invalid settings template: {e}"))?;
    let defaults = seed.to_redacted_json().map_err(|e| e.to_string())?;
    Ok(Inventory { fields, defaults })
});

fn inventory() -> Result<&'static Inventory> {
    INVENTORY
        .as_ref()
        .map_err(|e| MonarrError::Internal(e.clone()))
}

fn inside(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|s| s.starts_with('.'))
}

fn redacted(path: &str, field: &Value) -> bool {
    field["rust_type"]
        .as_str()
        .is_some_and(|s| s.contains("SecretString"))
        || inside(path, "mcp.agents")
        || inside(path, "plex.history_links")
        || matches!(
            path,
            "web.dashboard_token_sha256"
                | "indexers.extra_params"
                | "arr.notifications.channels.target"
                | "maker.default_announce_urls"
                | "mediaserver.external_webhooks.url"
                | "horizon.curator.cli_args"
        )
}

/// Mask by schema before reducing fields to a generic "current" value, and
/// before sending a proposed patch to approval, previews or audit logs.
pub(super) fn redact_config(mut config: Value) -> Result<Value> {
    fn mask(fields: &Map<String, Value>, prefix: &str, node: &mut Value) {
        match node {
            Value::Object(map) => {
                for (key, value) in map {
                    let path = format!("{prefix}{key}");
                    if let Some(field) = fields.get(&path) {
                        if redacted(&path, field) && !value.is_null() {
                            *value = json!("[REDACTED]");
                        } else if field["type"] == "object" || field["items"] == "object" {
                            mask(fields, &format!("{path}."), value);
                        }
                    }
                }
            }
            Value::Array(rows) => rows.iter_mut().for_each(|v| mask(fields, prefix, v)),
            _ => {}
        }
    }
    mask(&inventory()?.fields, "", &mut config);
    monarr_core::secret::redact_json_value_deep(&mut config);
    Ok(config)
}

/// A list member projects a list of values, including nulls for absent fields.
/// Never copy a whole object into a row, which would bypass child redaction.
fn project(source: &Value, path: &str, field: &Value, defaults: bool) -> Value {
    if let Some(rows) = source.as_array() {
        if defaults {
            return rows
                .first()
                .map_or(Value::Null, |row| project(row, path, field, true));
        }
        return Value::Array(
            rows.iter()
                .map(|row| project(row, path, field, false))
                .collect(),
        );
    }
    let (key, tail) = path.split_once('.').unwrap_or((path, ""));
    let value = &source[key];
    if !tail.is_empty() {
        return project(value, tail, field, defaults);
    }
    if field["type"] == "object" {
        return if value.is_object() {
            json!({"configured":true})
        } else {
            Value::Null
        };
    }
    if field["items"] == "object" {
        return json!({"count":value.as_array().map_or(0, Vec::len)});
    }
    value.clone()
}

fn change_method(path: &str, field: &Value) -> &'static str {
    if inside(path, "mcp.agents") || inside(path, "plex.history_links") {
        "offline_grants"
    } else if field["rust_type"]
        .as_str()
        .is_some_and(|s| s.contains("SecretString"))
    {
        if monarr_core::lookup_known_secret(path).is_some()
            || matches!(
                path,
                "clients.transmission.password"
                    | "clients.qbittorrent_instances.api_key"
                    | "clients.qbittorrent_instances.password"
                    | "usenet.servers.password"
            )
        {
            "vault"
        } else {
            "secret_configuration"
        }
    } else if (path.starts_with("email.")
        && !matches!(
            path,
            "email.enabled" | "email.notify_on_events" | "email.display_name"
        ))
        || (path.starts_with("racer.irc_bridge.")
            && !matches!(
                path,
                "racer.irc_bridge.enabled"
                    | "racer.irc_bridge.summarize_with_assistant"
                    | "racer.irc_bridge.require_dkim_or_spf_pass"
                    | "racer.irc_bridge.poll_interval_secs"
                    | "racer.irc_bridge.context_lines"
                    | "racer.irc_bridge.max_reply_lines"
            ))
    {
        "private_setup"
    } else if inside(path, "usenet")
        || inside(path, "web.assistant_ollama")
        || matches!(
            path,
            "mcp.http_path"
                | "web.assistant_url"
                | "web.assistant_native_incidents"
                | "web.assistant_builtin_diagnosis"
        )
    {
        "edit_file_and_restart"
    } else if matches!(
        path,
        "mcp.read_only"
            | "mcp.require_explicit_confirm_for_destructive"
            | "mcp.fence_untrusted_data"
            | "modules.web"
            | "racer.irc_bridge.require_dkim_or_spf_pass"
    ) {
        "enable_only"
    } else if inside(path, "modules") {
        "module_toggle"
    } else if monarr_core::config::config_key_is_unused(path) {
        "unused"
    } else if monarr_core::config::config_key_needs_restart(path) {
        "patch_then_restart"
    } else {
        "patch"
    }
}

pub(crate) fn validate_mail_request(tool: &str, req: &Value) -> Result<()> {
    let provision = tool == "monarr_email_provision_muddlemail";
    if req.as_object().is_none_or(|fields| {
        fields.is_empty()
            || (provision && !fields.contains_key("address"))
            || fields.iter().any(|(key, value)| !match key.as_str() {
                "enabled" if !provision => value.is_boolean(),
                "is_agent" if provision => value.is_boolean(),
                "notify_on_events" => value.is_boolean(),
                "display_name" => value
                    .as_str()
                    .is_some_and(|s| s.len() <= 256 && !s.chars().any(char::is_control)),
                "address" if provision => value.as_str().is_some_and(|s| {
                    s.len() <= 254
                        && !s.chars().any(|c| c.is_whitespace() || c.is_control())
                        && s.split_once('@').is_some_and(|(a, b)| {
                            !a.is_empty() && !b.is_empty() && !b.contains('@')
                        })
                }),
                _ => false,
            })
    }) {
        return Err(MonarrError::Policy(
            "use private mail setup for endpoints, credentials and recipient access".into(),
        ));
    }
    Ok(())
}

impl McpServer {
    pub(super) async fn settings(&self, args: Value) -> Result<Value> {
        self.require_operator()?;
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Query {
            prefix: Option<String>,
            offset: Option<usize>,
            limit: Option<usize>,
        }
        let query: Query = serde_json::from_value(args)
            .map_err(|_| MonarrError::Parse("expected prefix, offset and limit".into()))?;
        let prefix = query.prefix.as_deref().unwrap_or("").trim();
        let offset = query.offset.unwrap_or(0);
        let limit = query.limit.unwrap_or(32);
        let inv = inventory()?;
        if !(1..=100).contains(&limit) || (!prefix.is_empty() && !inv.fields.contains_key(prefix)) {
            return Err(MonarrError::Parse(
                "unknown settings prefix or limit outside 1..=100".into(),
            ));
        }
        let current = redact_config(self.control.get_redacted_config().await?)?;
        let stock = MonarrConfig::default().to_redacted_json()?;
        let locked = self.effective_cfg().await.read_only
            || current["general"]["lock_runtime_mutations"] == true;
        let sections: Vec<_> = inv.fields.keys().filter(|p| !p.contains('.')).collect();
        let matching: Vec<_> = inv
            .fields
            .iter()
            .filter(|(path, _)| prefix.is_empty() || inside(path, prefix))
            .collect();
        let total = matching.len();
        let mut rows = Vec::new();
        for (path, field) in matching.into_iter().skip(offset).take(limit) {
            let mut row = field.clone();
            let method = change_method(path, field);
            let sensitive = redacted(path, field);
            row["path"] = json!(path);
            row["change"] = json!(method);
            if matches!(path.as_str(), "plex.url" | "media.plex_refresh_url") {
                row["restriction"] = json!("A saved Plex token requires offline credential rebinding before changing this URL.");
            } else if method == "unused" {
                row["restriction"] = json!(
                    "Accepted so older files load. Nothing reads it, so changing it has no effect."
                );
            }
            row["patch_supported"] = json!(matches!(
                method,
                "patch" | "patch_then_restart" | "module_toggle" | "enable_only"
            ));
            row["redacted"] = json!(sensitive);
            if sensitive {
                row["current"] = json!("[REDACTED]");
                row["default"] = json!("[REDACTED]");
            } else {
                row["current"] = project(&current, path, field, false);
                row["default"] = if field["required"] == true {
                    Value::Null
                } else if field["type"] == "object" || field["items"] == "object" {
                    project(&stock, path, field, true)
                } else {
                    project(&inv.defaults, path, field, true)
                };
            }
            rows.push(row);
        }
        let end = offset.saturating_add(rows.len());
        Ok(json!({
            "sections":sections,"total":total,"offset":offset,"next_offset":(end<total).then_some(end),
            "mutation_locked":locked,
            "guidance":"Patch support is subject to current authorization, module availability and runtime policy. Use nested JSON, never dotted patch keys. Arrays replace membership. A persisted value may require a service restart: change patch_then_restart says so, and a config patch result lists such changes in restart_required. Required list fields have no default. Keep raw credentials out of MCP.",
            "fields":rows
        }))
    }
}

/// Reject ignored keys before the confirmation is issued, even when an optional
/// section is currently absent. User-defined map keys are data, not config names.
pub(super) fn validate_patch(patch: &Value) -> Result<()> {
    if patch.as_object().is_none_or(|o| o.is_empty()) {
        return Err(MonarrError::Parse(
            "patch must be a non-empty object".into(),
        ));
    }
    if let Some(mail) = patch.get("email") {
        validate_mail_request("monarr_email_configure", mail)?;
    }
    if let Some(bridge) = patch.pointer("/racer/irc_bridge") {
        crate::operations::validate_operation(
            "onboarding_configure_irc_bridge",
            &json!({"body":bridge}),
        )?;
    }
    if patch.pointer("/mcp/agents").is_some() || patch.pointer("/plex/history_links").is_some() {
        return Err(MonarrError::Policy(
            "MCP and Plex history grants must be edited offline".into(),
        ));
    }
    fn scalar_matches(field: &Value, ty: &Value, value: &Value) -> bool {
        match ty.as_str() {
            Some("boolean") => value.is_boolean(),
            Some("string") => {
                value.is_string()
                    && field["choices"]
                        .as_array()
                        .is_none_or(|choices| choices.contains(value))
            }
            Some("integer") => value.is_i64() || value.is_u64(),
            Some("number") => value.is_number(),
            _ => false,
        }
    }
    fn validate(fields: &Map<String, Value>, parent: &str, patch: &Value) -> Result<()> {
        let obj = patch
            .as_object()
            .ok_or_else(|| MonarrError::Parse("expected a settings object".into()))?;
        for (name, value) in obj {
            let key = if parent.is_empty() {
                name.clone()
            } else {
                format!("{parent}.{name}")
            };
            let Some(field) = fields.get(&key).filter(|_| !name.contains('.')) else {
                let section = if parent.is_empty() { "root" } else { parent };
                return Err(MonarrError::Parse(format!(
                    "unknown config field in {section}. Inspect monarr_settings for valid names."
                )));
            };
            if value.is_null() && field["optional"] == true || value == "[REDACTED]" {
                continue;
            }
            let invalid = || {
                MonarrError::Parse(format!(
                    "invalid value for {key}. Inspect monarr_settings for its type and choices."
                ))
            };
            match field["type"].as_str() {
                Some("object") => validate(fields, &key, value)?,
                Some("array") => {
                    for item in value.as_array().ok_or_else(invalid)? {
                        if field["items"] == "object" {
                            validate(fields, &key, item)?;
                        } else if !scalar_matches(field, &field["items"], item) {
                            return Err(invalid());
                        }
                    }
                }
                Some("map") => {
                    if !value.as_object().is_some_and(|obj| {
                        obj.values()
                            .all(|v| scalar_matches(field, &field["values"], v))
                    }) {
                        return Err(invalid());
                    }
                }
                _ if !scalar_matches(field, &field["type"], value) => return Err(invalid()),
                _ => {}
            }
        }
        Ok(())
    }
    validate(
        &inventory()?.fields,
        "",
        &monarr_core::normalize_config_patch_module_aliases(patch),
    )
}
