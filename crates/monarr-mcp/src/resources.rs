use crate::{McpCallerPolicy, McpServer};
use monarr_core::{MonarrError, Result};
use serde_json::{json, Value};

const MAX_RESOURCE_TRANSFERS: usize = 100;
const MAX_RESOURCE_TELEMETRY_TORRENTS: usize = 100;
const MAX_RESOURCE_SECURITY_EVENTS: usize = 100;

fn toolset_for_resource(uri: &str) -> Option<&'static str> {
    if uri == "monarr://agent-guide" {
        None
    } else if matches!(uri, "monarr://status" | "monarr://config") {
        Some("core")
    } else if uri.starts_with("monarr://bt/") {
        Some("bt")
    } else if uri == "monarr://transfers" {
        Some("transfers")
    } else {
        None
    }
}

fn required_tool_for_resource(uri: &str) -> Option<&'static str> {
    match uri {
        "monarr://agent-guide" => None,
        "monarr://status" => Some("monarr_status"),
        "monarr://config" => Some("monarr_config_get"),
        "monarr://bt/telemetry" => Some("monarr_bt_telemetry"),
        "monarr://bt/dials" => Some("monarr_bt_dials_get"),
        "monarr://bt/diagnose" => Some("monarr_bt_diagnose"),
        "monarr://transfers" => Some("monarr_transfers_list"),
        _ => None,
    }
}

fn is_toolset_enabled(toolset: &str, toolsets: &[String]) -> bool {
    let mut has_non_empty = false;
    for raw in toolsets {
        let norm = raw.trim().to_ascii_lowercase();
        if norm.is_empty() {
            continue;
        }
        has_non_empty = true;
        if norm == toolset {
            return true;
        }
    }
    !has_non_empty
}

#[allow(dead_code)]
pub fn resources_list() -> Value {
    resources_list_for_sets(&[])
}

pub(crate) fn resources_list_for_sets(toolsets: &[String]) -> Value {
    resources_list_for_sets_and_policy(toolsets, None)
}

pub(crate) fn resources_list_for_sets_and_policy(
    toolsets: &[String],
    policy: Option<&McpCallerPolicy>,
) -> Value {
    let all = [
        json!({
            "uri": "monarr://agent-guide",
            "name": "Monarr MCP & API Agent Guide",
            "description": "Operational handbook and security constitution for headless MCP/REST agents operating Monarr.",
            "mimeType": "text/markdown"
        }),
        json!({
            "uri": "monarr://status",
            "name": "Monarr Runtime Status",
            "description": "Overall server health, version, active modules, and runtime summary.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "monarr://config",
            "name": "Monarr Redacted Configuration",
            "description": "Effective Monarr configuration with all secrets, keys, and passkeys redacted.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "monarr://bt/telemetry",
            "name": "Native BitTorrent Live Telemetry",
            "description": "Live peer, piece, wire, disk cache, and BEP-27/compliance audit counters.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "monarr://bt/dials",
            "name": "Native BitTorrent Dials & RL State",
            "description": "All 54 atomic dials, 6 config-leashed caps, reward EMA, and Discounted UCB1 bandit Q-tables.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "monarr://bt/diagnose",
            "name": "Native BitTorrent Bottleneck Diagnostics",
            "description": "Structured bottleneck analysis covering half-open dialing, disk write pressure, in-flight RAM, picker scans, and duplicate waste.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "monarr://transfers",
            "name": "Unified Active Transfers",
            "description": "Active transfers across native_bt, qBittorrent, Transmission, and Usenet with secrets redacted.",
            "mimeType": "application/json"
        }),
    ];
    let filtered: Vec<Value> = all
        .into_iter()
        .filter(|entry| {
            let uri = entry.get("uri").and_then(Value::as_str).unwrap_or("");
            let toolset_ok =
                toolset_for_resource(uri).is_none_or(|ts| is_toolset_enabled(ts, toolsets));
            let policy_ok = policy.is_none_or(|p| {
                required_tool_for_resource(uri).is_none_or(|tool| p.permits_tool(tool))
            });
            toolset_ok && policy_ok
        })
        .collect();
    json!({ "resources": filtered })
}

fn cap_bt_telemetry_preview(val: &mut Value) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    if let Some(Value::Array(torrents)) = obj.get_mut("torrents") {
        let total = torrents.len();
        if total > MAX_RESOURCE_TELEMETRY_TORRENTS {
            torrents.truncate(MAX_RESOURCE_TELEMETRY_TORRENTS);
            obj.insert("torrents_total".into(), json!(total));
            obj.insert("torrents_truncated".into(), json!(true));
        }
    }
    if let Some(Value::Array(events)) = obj.get_mut("recent_security_events") {
        let total = events.len();
        if total > MAX_RESOURCE_SECURITY_EVENTS {
            events.truncate(MAX_RESOURCE_SECURITY_EVENTS);
            obj.insert("security_events_total".into(), json!(total));
            obj.insert("security_events_truncated".into(), json!(true));
        }
    }
}

#[allow(dead_code)]
pub async fn read_resource(server: &McpServer, uri: &str) -> Result<Value> {
    read_resource_with_policy(server, uri, None).await
}

pub async fn read_resource_with_policy(
    server: &McpServer,
    uri: &str,
    policy: Option<&McpCallerPolicy>,
) -> Result<Value> {
    if uri == "monarr://agent-guide" {
        return Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": "text/markdown",
                "text": include_str!("../../../docs/MCP_AND_API_AGENT_GUIDE.md")
            }]
        }));
    }
    let live_cfg = server.effective_cfg().await;
    if let Some(ts) = toolset_for_resource(uri) {
        if !is_toolset_enabled(ts, &live_cfg.toolsets) {
            server
                .audit(
                    uri,
                    "toolset_policy",
                    false,
                    false,
                    "denied",
                    &format!("toolset '{ts}' not enabled"),
                )
                .await;
            return Err(MonarrError::Policy(format!(
                "resource '{uri}' belongs to toolset '{ts}', which is disabled by [mcp].toolsets"
            )));
        }
    }
    if let (Some(p), Some(req_tool)) = (policy, required_tool_for_resource(uri)) {
        if !p.permits_tool(req_tool) {
            server
                .audit(
                    uri,
                    "capability_resource_scope",
                    false,
                    false,
                    "denied",
                    &format!(
                        "actor '{}' denied resource '{uri}' (requires '{req_tool}')",
                        p.actor_id
                    ),
                )
                .await;
            return Err(MonarrError::Policy(format!(
                "resource '{uri}' is not permitted by caller capability scope (requires '{req_tool}')"
            )));
        }
    }
    let control = &server.control;
    let mut content = match uri {
        "monarr://status" => control.status_json().await?,
        "monarr://config" => control.get_redacted_config().await?,
        "monarr://bt/telemetry" => {
            let mut v = control.bt_native_telemetry().await?;
            cap_bt_telemetry_preview(&mut v);
            v
        }
        "monarr://bt/dials" => control.bt_native_dials_get().await?,
        "monarr://bt/diagnose" => control.bt_native_diagnose().await?,
        "monarr://transfers" => {
            let mut transfers = control.list_transfers().await?;
            if let Some(p) = policy {
                if !p.allowed_download_roots.is_empty() {
                    transfers.retain(|t| p.is_download_path_allowed(&t.save_path));
                }
            }
            let total = transfers.len();
            let truncated = total > MAX_RESOURCE_TRANSFERS;
            let page: Vec<Value> = transfers
                .into_iter()
                .take(MAX_RESOURCE_TRANSFERS)
                .map(|t| {
                    let files_count = t.files.len();
                    let mut v = serde_json::to_value(t).unwrap_or(Value::Null);
                    if truncated {
                        if let Some(obj) = v.as_object_mut() {
                            obj.remove("files");
                            obj.insert("files_count".into(), json!(files_count));
                        }
                    }
                    v
                })
                .collect();
            json!({
                "total": total,
                "count": page.len(),
                "truncated": truncated,
                "transfers": page,
            })
        }
        other => {
            return Err(MonarrError::NotFound(format!(
                "unknown MCP resource '{other}'"
            )));
        }
    };
    let is_untrusted = matches!(
        uri,
        "monarr://transfers" | "monarr://bt/telemetry" | "monarr://bt/diagnose"
    );
    if is_untrusted {
        content = server.fence_payload_live(content).await;
    } else {
        monarr_core::secret::redact_json_secrets(&mut content);
    }
    let pretty = serde_json::to_string_pretty(&content).unwrap_or_default();
    let text = if content
        .get("untrusted_external_data")
        .and_then(|v| v.as_bool())
        == Some(true)
    {
        format!("{}{pretty}", crate::UNTRUSTED_TEXT_BANNER)
    } else {
        pretty
    };
    Ok(json!({
        "contents": [{
            "uri": uri,
            "mimeType": "application/json",
            "text": text
        }]
    }))
}
