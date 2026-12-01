use async_trait::async_trait;
use base64::Engine as _;
use monarr_core::{
    AddTransferRequest, DeletePolicy, MediaKind, Module, ModuleId, MonarrError, Result,
    SearchQuery, TransferAction, TransferSource,
};
use monarr_kernel::ControlPlane;
use monarr_scoring::{evaluate_release, QualityProfile};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Native Model Context Protocol (MCP) JSON-RPC 2.0 server for agentic control,
/// configuration, diagnostics, and private-tracker maintenance of Monarr.
#[derive(Clone)]
pub struct McpServer {
    control: Arc<dyn ControlPlane>,
}

impl McpServer {
    pub fn new(control: Arc<dyn ControlPlane>) -> Self {
        Self { control }
    }

    pub fn tool_definitions() -> Value {
        json!([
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
                        "module": { "type": "string", "description": "Module slug (e.g. indexers, bt-native, media-tv, crossseed, guardian, mediaserver)" },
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
                "description": "Apply a JSON merge-patch to Monarr runtime configuration (preserves redacted secrets automatically).",
                "inputSchema": {
                    "type": "object",
                    "required": ["patch"],
                    "properties": {
                        "patch": { "type": "object" }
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
                "description": "List active transfers unified across native BitTorrent, qBittorrent, Transmission, and Usenet.",
                "inputSchema": { "type": "object", "properties": {} }
            },
            {
                "name": "monarr_transfer_add",
                "description": "Add a magnet link or base64-encoded .torrent to the TransferRouter (routed per tracker policy).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "magnet": { "type": "string" },
                        "torrent_base64": { "type": "string" },
                        "category": { "type": "string" },
                        "paused": { "type": "boolean" },
                        "tracker_hint": { "type": "string" }
                    }
                }
            },
            {
                "name": "monarr_transfer_control",
                "description": "Control a transfer (pause, resume, recheck, remove). Remove honors DeletePolicy (defaults to safe_hardlink).",
                "inputSchema": {
                    "type": "object",
                    "required": ["info_hash", "action"],
                    "properties": {
                        "info_hash": { "type": "string" },
                        "action": { "type": "string", "enum": ["pause", "resume", "recheck", "remove"] },
                        "delete_policy": { "type": "string", "enum": ["safe_hardlink", "torrent_only", "force_delete"] }
                    }
                }
            },
            {
                "name": "monarr_library_list",
                "description": "List tracked media items across TV, Movies, Music, Books, and Subtitles.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string", "enum": ["tv", "movie", "music", "book", "subtitle"] }
                    }
                }
            },
            {
                "name": "monarr_library_add",
                "description": "Add a new TV series, movie, music album, or book to the unified catalog.",
                "inputSchema": {
                    "type": "object",
                    "required": ["kind", "title"],
                    "properties": {
                        "kind": { "type": "string", "enum": ["tv", "movie", "music", "book", "subtitle"] },
                        "title": { "type": "string" },
                        "year": { "type": "integer" },
                        "external_id": { "type": "string" },
                        "quality_profile": { "type": "string" },
                        "monitored": { "type": "boolean" }
                    }
                }
            },
            {
                "name": "monarr_scoring_explain",
                "description": "Parse and score a release name against a quality profile, explaining every custom-format hit and rejection reason.",
                "inputSchema": {
                    "type": "object",
                    "required": ["title"],
                    "properties": {
                        "title": { "type": "string" },
                        "profile": { "type": "string", "description": "Profile preset: default, uhd-remux, lossless-flac" }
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
                "description": "Run HnR/unregistered prune pass. Defaults to dry_run=true for safety; pass dry_run=false explicitly to execute.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "dry_run": { "type": "boolean", "default": true },
                        "delete_policy": { "type": "string", "enum": ["safe_hardlink", "torrent_only", "force_delete"] }
                    }
                }
            },
            {
                "name": "monarr_mediaserver_status",
                "description": "Inspect built-in MediaServer status (Web Player, Jellyfin-compat API, HW transcode mode, indexed playable files).",
                "inputSchema": { "type": "object", "properties": {} }
            }
        ])
    }

    /// Handle a single JSON-RPC 2.0 MCP message (used by both stdio and HTTP `/mcp`).
    /// Returns `None` for JSON-RPC notifications (messages without an `id`).
    pub async fn handle_jsonrpc(&self, msg: Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        if method == "notifications/initialized" || id.is_none() {
            return None;
        }
        let id_val = id.unwrap_or(Value::Null);

        let response = match method {
            "initialize" => Ok(json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false }
                },
                "serverInfo": {
                    "name": "monarr",
                    "version": env!("CARGO_PKG_VERSION")
                }
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": Self::tool_definitions() })),
            "resources/list" => Ok(json!({
                "resources": [
                    {
                        "uri": "monarr://status",
                        "name": "Monarr Runtime Status",
                        "mimeType": "application/json"
                    },
                    {
                        "uri": "monarr://config",
                        "name": "Monarr Redacted Configuration",
                        "mimeType": "application/json"
                    }
                ]
            })),
            "resources/read" => {
                let uri = params.get("uri").and_then(|v| v.as_str()).unwrap_or("");
                let content_res = match uri {
                    "monarr://status" => self.control.status_json().await,
                    "monarr://config" => self.control.get_redacted_config().await,
                    other => Err(MonarrError::NotFound(format!("unknown resource '{other}'"))),
                };
                content_res.map(|val| {
                    json!({
                        "contents": [{
                            "uri": uri,
                            "mimeType": "application/json",
                            "text": serde_json::to_string_pretty(&val).unwrap_or_default()
                        }]
                    })
                })
            }
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match self.dispatch_tool(name, args).await {
                    Ok(result_val) => Ok(json!({
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string_pretty(&result_val).unwrap_or_default()
                        }],
                        "structuredContent": result_val,
                        "isError": false
                    })),
                    Err(e) => Ok(json!({
                        "content": [{
                            "type": "text",
                            "text": format!("error: {e}")
                        }],
                        "isError": true
                    })),
                }
            }
            other => Err(MonarrError::NotFound(format!(
                "unsupported MCP method '{other}'"
            ))),
        };

        match response {
            Ok(result) => Some(json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": result
            })),
            Err(e) => Some(json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "error": {
                    "code": -32601,
                    "message": e.to_string()
                }
            })),
        }
    }

    async fn dispatch_tool(&self, name: &str, args: Value) -> Result<Value> {
        match name {
            "monarr_status" => self.control.status_json().await,
            "monarr_modules_list" => Ok(json!({ "modules": self.control.list_modules().await })),
            "monarr_module_toggle" => {
                let mod_str = args
                    .get("module")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'module' argument".into()))?;
                let enabled = args
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .ok_or_else(|| MonarrError::Parse("missing 'enabled' boolean".into()))?;
                let id = ModuleId::parse(mod_str)
                    .ok_or_else(|| MonarrError::Parse(format!("unknown module '{mod_str}'")))?;
                let desc = self.control.toggle_module(id, enabled).await?;
                Ok(serde_json::to_value(desc).unwrap_or_default())
            }
            "monarr_config_get" => self.control.get_redacted_config().await,
            "monarr_config_patch" => {
                let patch = args
                    .get("patch")
                    .cloned()
                    .ok_or_else(|| MonarrError::Parse("missing 'patch' object".into()))?;
                self.control.patch_config(patch).await
            }
            "monarr_indexer_list" => self.control.list_indexers().await,
            "monarr_indexer_test" => {
                let id = args
                    .get("indexer_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'indexer_id'".into()))?;
                let res = self.control.test_indexer(id).await?;
                Ok(json!({ "indexer_id": id, "result": res }))
            }
            "monarr_search" => {
                let query = SearchQuery {
                    text: args
                        .get("text")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned),
                    imdb_id: args
                        .get("imdb_id")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned),
                    tmdb_id: args.get("tmdb_id").and_then(|v| v.as_u64()),
                    limit: args
                        .get("limit")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize)
                        .or(Some(30)),
                    ..Default::default()
                };
                self.control.search_indexers(query).await
            }
            "monarr_transfers_list" => {
                let list = self.control.list_transfers().await?;
                Ok(json!({ "count": list.len(), "transfers": list }))
            }
            "monarr_transfer_add" => {
                let source = if let Some(b64) = args.get("torrent_base64").and_then(|v| v.as_str())
                {
                    let raw = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map_err(|e| MonarrError::Parse(format!("invalid base64: {e}")))?;
                    TransferSource::TorrentBytes(raw)
                } else if let Some(m) = args.get("magnet").and_then(|v| v.as_str()) {
                    TransferSource::Magnet(m.to_string())
                } else {
                    return Err(MonarrError::Parse(
                        "provide either 'magnet' or 'torrent_base64'".into(),
                    ));
                };
                let added = self
                    .control
                    .add_transfer(AddTransferRequest {
                        source,
                        save_path: None,
                        category: args
                            .get("category")
                            .and_then(|v| v.as_str())
                            .map(ToOwned::to_owned),
                        tags: vec!["mcp".into()],
                        paused: args
                            .get("paused")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        skip_hash_check: false,
                        preferred_backend: None,
                        tracker_hint: args
                            .get("tracker_hint")
                            .and_then(|v| v.as_str())
                            .map(ToOwned::to_owned),
                    })
                    .await?;
                Ok(serde_json::to_value(added).unwrap_or_default())
            }
            "monarr_transfer_control" => {
                let hash = args
                    .get("info_hash")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'info_hash'".into()))?;
                let action_s = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'action'".into()))?;
                let action = match action_s {
                    "pause" => TransferAction::Pause,
                    "resume" => TransferAction::Resume,
                    "recheck" => TransferAction::Recheck,
                    "remove" => TransferAction::Remove,
                    other => return Err(MonarrError::Parse(format!("unknown action '{other}'"))),
                };
                let policy = match args.get("delete_policy").and_then(|v| v.as_str()) {
                    Some("torrent_only") => DeletePolicy::TorrentOnly,
                    Some("force_delete") => DeletePolicy::ForceDelete,
                    _ => DeletePolicy::SafeHardlink,
                };
                self.control.control_transfer(hash, action, policy).await?;
                Ok(
                    json!({ "ok": true, "info_hash": hash, "action": action_s, "delete_policy": policy }),
                )
            }
            "monarr_library_list" => {
                let kind = args
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .and_then(MediaKind::parse);
                let items = self.control.list_library(kind).await?;
                Ok(json!({ "count": items.len(), "items": items }))
            }
            "monarr_library_add" => {
                let item = self.control.add_library_item(args).await?;
                Ok(serde_json::to_value(item).unwrap_or_default())
            }
            "monarr_scoring_explain" => {
                let title = args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| MonarrError::Parse("missing 'title'".into()))?;
                let profile_name = args
                    .get("profile")
                    .and_then(|v| v.as_str())
                    .unwrap_or("default");
                let profile = QualityProfile::preset(profile_name);
                let explanation = evaluate_release(title, &profile);
                Ok(serde_json::to_value(explanation).unwrap_or_default())
            }
            "monarr_guardian_audit" => self.control.guardian_audit().await,
            "monarr_guardian_prune" => {
                let dry_run = Some(
                    args.get("dry_run")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true),
                );
                let policy = args
                    .get("delete_policy")
                    .and_then(|v| v.as_str())
                    .map(|p| match p {
                        "torrent_only" => DeletePolicy::TorrentOnly,
                        "force_delete" => DeletePolicy::ForceDelete,
                        _ => DeletePolicy::SafeHardlink,
                    });
                self.control.guardian_prune(dry_run, policy).await
            }
            "monarr_mediaserver_status" => self.control.mediaserver_status().await,
            other => Err(MonarrError::NotFound(format!("unknown MCP tool '{other}'"))),
        }
    }

    /// Serve MCP over newline-delimited JSON-RPC on stdin/stdout (`monarr mcp`).
    pub async fn serve_stdio(&self) -> Result<()> {
        let stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let mut lines = BufReader::new(stdin).lines();

        while let Some(line) = lines.next_line().await? {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    error!(error = %e, "invalid MCP JSON-RPC input");
                    let err_resp = json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": { "code": -32700, "message": format!("parse error: {e}") }
                    });
                    stdout.write_all(format!("{err_resp}\n").as_bytes()).await?;
                    stdout.flush().await?;
                    continue;
                }
            };
            if let Some(resp) = self.handle_jsonrpc(parsed).await {
                stdout.write_all(format!("{resp}\n").as_bytes()).await?;
                stdout.flush().await?;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Module for McpServer {
    fn id(&self) -> ModuleId {
        ModuleId::Mcp
    }

    fn display_name(&self) -> &'static str {
        "Native MCP Server"
    }

    fn description(&self) -> &'static str {
        "Model Context Protocol server (stdio + Streamable HTTP) for agentic config, search, and maintenance"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!("native MCP server module active");
        cancel.cancelled().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{MonarrConfig, SecretString};
    use tokio::sync::RwLock;

    struct DummyControl {
        cfg: RwLock<MonarrConfig>,
    }

    #[async_trait]
    impl ControlPlane for DummyControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "status": "ok" }))
        }
        async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(
            &self,
            id: ModuleId,
            enabled: bool,
        ) -> Result<monarr_core::ModuleDescriptor> {
            Ok(monarr_core::ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: monarr_core::ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            self.cfg.read().await.to_redacted_json()
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            let mut g = self.cfg.write().await;
            g.apply_json_patch(&patch)?;
            g.to_redacted_json()
        }
    }

    #[tokio::test]
    async fn mcp_redacts_secrets_and_explains_release_scoring() {
        let mut cfg = MonarrConfig::default();
        cfg.web.auth_token = Some(SecretString::new("super-secret-web-token"));
        let mcp = McpServer::new(Arc::new(DummyControl {
            cfg: RwLock::new(cfg),
        }));

        let init = mcp
            .handle_jsonrpc(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
            .await
            .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "monarr");

        let cfg_resp = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "monarr_config_get", "arguments": {} }
            }))
            .await
            .unwrap();
        let text = cfg_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("super-secret-web-token"));
        assert!(text.contains("[REDACTED]"));

        let score_resp = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "monarr_scoring_explain",
                    "arguments": {
                        "title": "Interstellar.2014.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-GRP",
                        "profile": "uhd-remux"
                    }
                }
            }))
            .await
            .unwrap();
        assert_eq!(score_resp["result"]["isError"], false);
        assert_eq!(score_resp["result"]["structuredContent"]["accepted"], true);
    }
}
