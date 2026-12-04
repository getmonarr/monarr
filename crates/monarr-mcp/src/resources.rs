use monarr_core::{MonarrError, Result};
use monarr_kernel::ControlPlane;
use serde_json::{json, Value};
use std::sync::Arc;

pub fn resources_list() -> Value {
    json!({
        "resources": [
            {
                "uri": "monarr://agent-guide",
                "name": "Monarr MCP & API Agent Guide",
                "description": "Operational handbook and security constitution for headless MCP/REST agents operating Monarr.",
                "mimeType": "text/markdown"
            },
            {
                "uri": "monarr://status",
                "name": "Monarr Runtime Status",
                "description": "Overall server health, version, active modules, and runtime summary.",
                "mimeType": "application/json"
            },
            {
                "uri": "monarr://config",
                "name": "Monarr Redacted Configuration",
                "description": "Effective Monarr configuration with all secrets, keys, and passkeys redacted.",
                "mimeType": "application/json"
            },
            {
                "uri": "monarr://bt/telemetry",
                "name": "Native BitTorrent Live Telemetry",
                "description": "Live peer, piece, wire, disk cache, and BEP-27/compliance audit counters.",
                "mimeType": "application/json"
            },
            {
                "uri": "monarr://bt/dials",
                "name": "Native BitTorrent Dials & RL State",
                "description": "All 54 atomic dials, 6 config-leashed caps, reward EMA, and Discounted UCB1 bandit Q-tables.",
                "mimeType": "application/json"
            },
            {
                "uri": "monarr://bt/diagnose",
                "name": "Native BitTorrent Bottleneck Diagnostics",
                "description": "Structured bottleneck analysis covering half-open dialing, disk write pressure, in-flight RAM, picker scans, and duplicate waste.",
                "mimeType": "application/json"
            },
            {
                "uri": "monarr://transfers",
                "name": "Unified Active Transfers",
                "description": "Active transfers across native_bt, qBittorrent, Transmission, and Usenet with secrets redacted.",
                "mimeType": "application/json"
            }
        ]
    })
}

pub async fn read_resource(control: &Arc<dyn ControlPlane>, uri: &str) -> Result<Value> {
    if uri == "monarr://agent-guide" {
        return Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": "text/markdown",
                "text": include_str!("../../../docs/MCP_AND_API_AGENT_GUIDE.md")
            }]
        }));
    }
    let mut content = match uri {
        "monarr://status" => control.status_json().await?,
        "monarr://config" => control.get_redacted_config().await?,
        "monarr://bt/telemetry" => control.bt_native_telemetry().await?,
        "monarr://bt/dials" => control.bt_native_dials_get().await?,
        "monarr://bt/diagnose" => control.bt_native_diagnose().await?,
        "monarr://transfers" => {
            let transfers = control.list_transfers().await?;
            json!({ "count": transfers.len(), "transfers": transfers })
        }
        other => {
            return Err(MonarrError::NotFound(format!(
                "unknown MCP resource '{other}'"
            )));
        }
    };
    monarr_core::secret::redact_json_secrets(&mut content);
    Ok(json!({
        "contents": [{
            "uri": uri,
            "mimeType": "application/json",
            "text": serde_json::to_string_pretty(&content).unwrap_or_default()
        }]
    }))
}
