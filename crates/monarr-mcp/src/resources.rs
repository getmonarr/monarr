use crate::{McpCallerPolicy, McpServer};
use monarr_core::{MonarrError, Result};
use serde_json::{json, Value};

const MAX_RESOURCE_TRANSFERS: usize = 100;

fn toolset_for_resource(uri: &str) -> Option<&'static str> {
    if uri == "monarr://agent-guide" {
        None
    } else if matches!(uri, "monarr://status" | "monarr://config") {
        Some("core")
    } else if uri.starts_with("monarr://qbit/") {
        Some("qbit")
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
        "monarr://qbit/instances" => Some("monarr_qbit_instances"),
        "monarr://qbit/health" => Some("monarr_qbit_diagnose"),
        "monarr://qbit/ip-audit" => Some("monarr_qbit_fleet_ip_audit"),
        "monarr://transfers" => Some("monarr_transfers_list"),
        _ => None,
    }
}

fn is_toolset_enabled(toolset: &str, toolsets: &[String]) -> bool {
    let mut has_non_empty = false;
    for raw in toolsets {
        let norm = crate::tools::normalize_toolset_name(raw);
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
    resources_list_for_sets_and_policy(toolsets, None, true)
}

pub(crate) fn resources_list_for_sets_and_policy(
    toolsets: &[String],
    policy: Option<&McpCallerPolicy>,
    operator_ok: bool,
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
            "uri": "monarr://qbit/instances",
            "name": "qBittorrent Fleet Instances",
            "description": "Configured qBittorrent instances with live sync freshness, capabilities, server state, free disk space, and VPN kill-switch status.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "monarr://qbit/health",
            "name": "qBittorrent Fleet Health & Diagnostics",
            "description": "Aggregated diagnostic report across all qBittorrent instances covering VPN binding, BTN whitelist status, disk space, and sync health.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "monarr://qbit/ip-audit",
            "name": "qBittorrent Fleet Egress IP Audit",
            "description": "Cross-instance distinct external IPv4/IPv6 audit enforcing BTN and PTP 3-IP simultaneous seeding limits.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "monarr://transfers",
            "name": "Unified Active Transfers",
            "description": "Active transfers across qBittorrent, Transmission, and Usenet with secrets redacted.",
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
            let operator_allowed = uri != "monarr://config" || operator_ok;
            toolset_ok && policy_ok && operator_allowed
        })
        .collect();
    json!({ "resources": filtered })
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
        "monarr://config" => {
            server.require_operator()?;
            crate::settings::redact_config(control.get_redacted_config().await?)?
        }
        "monarr://qbit/instances" => control.qbit_instances_list().await?,
        "monarr://qbit/health" => {
            let list = control.qbit_instances_list().await?;
            let instances = list
                .get("instances")
                .and_then(Value::as_array)
                .or_else(|| list.as_array())
                .cloned()
                .unwrap_or_default();
            let mut reports = Vec::with_capacity(instances.len());
            for inst in instances.iter().take(32) {
                let Some(id) = inst
                    .get("instance_id")
                    .or_else(|| inst.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                match control.qbit_instance_diagnose(id).await {
                    Ok(diag) => reports.push(diag),
                    Err(e) => {
                        let safe_err = crate::redact_text_with_qbit_tokens(&e.to_string());
                        reports.push(json!({
                            "instance_id": id,
                            "status": "critical",
                            "error": safe_err,
                        }));
                    }
                }
            }
            json!({
                "instances_checked": reports.len(),
                "reports": reports,
            })
        }
        "monarr://qbit/ip-audit" => control.qbit_fleet_ip_audit().await?,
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
    crate::sanitize_restricted_catalog_output(&mut content)?;
    crate::ensure_observed_at(&mut content);
    let is_untrusted = matches!(
        uri,
        "monarr://transfers"
            | "monarr://qbit/instances"
            | "monarr://qbit/health"
            | "monarr://qbit/ip-audit"
    );
    if is_untrusted {
        content = server.fence_payload_live(content).await;
        crate::scrub_inline_qbit_tokens_in_value(&mut content);
    } else {
        crate::scrub_inline_qbit_tokens_in_value(&mut content);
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
