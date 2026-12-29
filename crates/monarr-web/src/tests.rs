use crate::assets;
use crate::assistant_proxy::proxy_json_post_with_auth;
use crate::auth;
use crate::globe;
use crate::handlers_media::{api_wanted_missing, enrich_library_item_value, WantedParams};
use crate::handlers_transfers::{
    cache_and_redact_search_urls, resolve_cached_search_url, PruneBody,
};
use crate::middleware::{
    internal_lan_bypass_header, is_same_origin_header, json_err, monarr_err_response,
    validate_web_bind_security, AuthRateLimiter, CONTENT_SECURITY_POLICY_VALUE,
    INTERNAL_AUTH_FAILED_HEADER, INTERNAL_LAN_BYPASS_HEADER, LAN_BYPASS_NONCE,
};
use crate::telemetry::{
    normalize_route_path, should_capture_http_site_error, slow_threshold_ms_for_path,
    WebTelemetryState,
};
use crate::transfer_ops;
use crate::ws::{handle_ws_with_keepalive, MAX_CONCURRENT_WS_CONNECTIONS};
use crate::{
    build_router, build_router_with_live_config, build_router_with_livetv,
    build_router_with_telemetry, internal_session_auth_header, is_cacheable_calendar_params,
    is_cacheable_globe_hash, is_cacheable_unreleased_stage, SingleFlightCache, WebAppState,
    WebReadCache, WebServerModule,
};
use async_trait::async_trait;
use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::ConnectInfo;
use axum::extract::Extension;
use axum::extract::Query;
use axum::extract::State;
use axum::http::header;
use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::Request;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::get;
use axum::Json;
use axum::Router;
use monarr_core::config::WebConfig;
use monarr_core::redact_url_secrets;
use monarr_core::AddTransferRequest;
use monarr_core::CatalogItem;
use monarr_core::DeletePolicy;
use monarr_core::EventBus;
use monarr_core::MediaKind;
use monarr_core::ModuleId;
use monarr_core::MonarrError;
use monarr_core::MonarrEvent;
use monarr_core::Result;
use monarr_core::SearchQuery;
use monarr_core::TransferAction;
use monarr_core::{ModuleDescriptor, ModuleState, MonarrConfig, SecretString, TransferInfo};
use monarr_kernel::ControlPlane;
use monarr_kernel::McpHttpAuthContext;
use monarr_kernel::McpHttpAuthError;
use monarr_kernel::McpHttpBridge;
use monarr_mcp::McpServer;
use serde_json::json;
use serde_json::Value;
use std::collections::HashMap;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::RwLock;
use tower::ServiceExt;

struct TestControl {
    cfg: RwLock<MonarrConfig>,
    transfers: RwLock<Vec<TransferInfo>>,
    library: RwLock<Vec<monarr_core::CatalogItem>>,
    vault_hints: RwLock<HashMap<String, String>>,
    hidden_slots: RwLock<Vec<String>>,
    shown_slots: RwLock<Vec<String>>,
    native_indexers: RwLock<Vec<Value>>,
    arr_commands: RwLock<Vec<Value>>,
    arr_cmd_seq: AtomicU64,
    incident_sink: Mutex<Option<tokio::sync::oneshot::Sender<Value>>>,
}

impl TestControl {
    fn with_cfg(cfg: MonarrConfig) -> Self {
        Self {
            cfg: RwLock::new(cfg),
            transfers: RwLock::new(Vec::new()),
            library: RwLock::new(Vec::new()),
            vault_hints: RwLock::new(HashMap::new()),
            hidden_slots: RwLock::new(Vec::new()),
            shown_slots: RwLock::new(Vec::new()),
            native_indexers: RwLock::new(Vec::new()),
            arr_commands: RwLock::new(Vec::new()),
            arr_cmd_seq: AtomicU64::new(1),
            incident_sink: Mutex::new(None),
        }
    }
}

#[async_trait]
impl ControlPlane for TestControl {
    async fn assistant_incident(
        &self,
        command: monarr_kernel::control::IncidentCommand,
    ) -> Result<Value> {
        if let monarr_kernel::control::IncidentCommand::Submit(body) = command {
            if let Some(tx) = self.incident_sink.lock().unwrap().take() {
                tx.send(body).unwrap();
                return Ok(json!({"ok": true, "queued": true}));
            }
        }
        Err(MonarrError::ModuleNotCompiled(ModuleId::Web))
    }

    async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
        if self.cfg.read().await.modules.is_enabled(id) {
            Ok(())
        } else {
            Err(MonarrError::ModuleDisabled(id))
        }
    }
    async fn require_any_module_enabled(&self, ids: &[ModuleId]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let cfg = self.cfg.read().await;
        if ids.iter().any(|&id| cfg.modules.is_enabled(id)) {
            Ok(())
        } else {
            Err(MonarrError::ModuleDisabled(ids[0]))
        }
    }
    async fn status_json(&self) -> Result<Value> {
        Ok(json!({ "instance_name": "monarr-test", "running_modules": 3 }))
    }
    async fn seerr_auth_check(&self) -> Result<Value> {
        Ok(json!({ "users_total": 0, "admins_total": 0, "setup_required": true }))
    }
    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        vec![ModuleDescriptor {
            id: ModuleId::Indexers,
            display_name: "Indexer Hub".into(),
            description: "Test".into(),
            compiled: true,
            enabled: true,
            state: ModuleState::Running,
            last_error: None,
        }]
    }
    async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
        if self.cfg.read().await.general.lock_runtime_mutations {
            return Err(MonarrError::Policy("runtime mutations locked".into()));
        }
        Ok(ModuleDescriptor {
            id,
            display_name: id.as_str().into(),
            description: String::new(),
            compiled: true,
            enabled,
            state: if enabled {
                ModuleState::Running
            } else {
                ModuleState::Disabled
            },
            last_error: None,
        })
    }
    async fn get_redacted_config(&self) -> Result<Value> {
        self.cfg.read().await.to_redacted_json()
    }
    async fn patch_config(&self, patch: Value) -> Result<Value> {
        if self.cfg.read().await.general.lock_runtime_mutations {
            return Err(MonarrError::Policy("runtime mutations locked".into()));
        }
        let mut g = self.cfg.write().await;
        g.apply_json_patch(&patch)?;
        g.to_redacted_json()
    }
    async fn list_indexers(&self) -> Result<Value> {
        let list = self.native_indexers.read().await.clone();
        Ok(json!({ "indexers": list, "total": list.len() }))
    }
    async fn indexer_presets(&self) -> Result<Value> {
        Ok(json!({
            "groups": [
                { "id": "private_trackers", "label": "Private Tracker APIs" },
                { "id": "usenet_feeds", "label": "Usenet & Feeds" }
            ],
            "presets": [
                {
                    "id": "ptp",
                    "name": "PassThePopcorn (PTP)",
                    "group": "private_trackers",
                    "kind": "ptp",
                    "privacy": "private",
                    "default_url": "https://passthepopcorn.me",
                    "default_priority": 10,
                    "default_rpm": 12,
                    "default_categories": [2000],
                    "hint": "Movie private tracker — requires ApiUser + ApiKey",
                    "fields": [
                        { "key": "api_user", "label": "ApiUser", "secret": true, "required": true },
                        { "key": "api_key", "label": "ApiKey", "secret": true, "required": true }
                    ]
                },
                {
                    "id": "btn",
                    "name": "BroadcasTheNet (BTN)",
                    "group": "private_trackers",
                    "kind": "btn",
                    "privacy": "private",
                    "default_url": "https://api.broadcasthe.net",
                    "default_priority": 10,
                    "default_rpm": 2,
                    "default_categories": [5000],
                    "hint": "TV private tracker JSON-RPC v1 (150/hr quota)",
                    "fields": [
                        { "key": "api_key", "label": "JSON-RPC API Key", "secret": true, "required": true }
                    ]
                },
                {
                    "id": "newznab",
                    "name": "Generic Newznab",
                    "group": "usenet_feeds",
                    "kind": "newznab",
                    "privacy": "private",
                    "default_url": "https://indexer.example.org",
                    "default_priority": 25,
                    "default_rpm": 30,
                    "default_categories": [2000, 5000],
                    "hint": "Standard Newznab API endpoint + API key",
                    "fields": [
                        { "key": "api_key", "label": "API Key", "secret": true, "required": true }
                    ]
                }
            ]
        }))
    }
    async fn upsert_native_indexer(&self, req: Value) -> Result<Value> {
        if self.cfg.read().await.general.lock_runtime_mutations {
            return Err(MonarrError::Policy("runtime mutations locked".into()));
        }
        let name = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing indexer name".into()))?
            .to_string();
        let kind = req
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("torznab")
            .trim()
            .to_string();
        let preset_id = req
            .get("preset_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let url = req
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing indexer url".into()))?
            .to_string();
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                let slug = preset_id.as_deref().unwrap_or(&kind);
                format!("{slug}-native")
            });
        if let Some(creds) = req.get("credentials").and_then(Value::as_object) {
            let mut hints = self.vault_hints.write().await;
            for (ck, cv) in creds {
                if let Some(raw) = cv.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    let slot = format!("{}.{}", preset_id.as_deref().unwrap_or(&id), ck.trim());
                    hints.insert(slot, monarr_core::mask_secret_hint(raw));
                }
            }
        }
        let entry = json!({
            "id": id,
            "name": name,
            "preset_id": preset_id,
            "kind": kind,
            "source_app": "native",
            "privacy": req.get("privacy").and_then(Value::as_str).unwrap_or("private"),
            "priority": req.get("priority").and_then(Value::as_i64).unwrap_or(25),
            "requests_per_minute": req.get("requests_per_minute").and_then(Value::as_u64).unwrap_or(10),
            "categories": req.get("categories").cloned().unwrap_or_else(|| json!([])),
            "enabled": req.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            "hunt_enabled": req.get("hunt_enabled").and_then(Value::as_bool).unwrap_or(true),
            "redacted_url": redact_url_secrets(&url),
            "stats": { "queries": 0, "grabs": 0, "failedQueries": 0 },
        });
        let mut list = self.native_indexers.write().await;
        if let Some(pos) = list
            .iter()
            .position(|x| x.get("id").and_then(Value::as_str) == Some(id.as_str()))
        {
            list[pos] = entry.clone();
        } else {
            list.push(entry.clone());
        }
        let verify = req.get("verify").and_then(Value::as_bool).unwrap_or(false);
        Ok(json!({
            "ok": true,
            "indexer": entry,
            "verify_result": if verify { json!({ "ok": true, "message": "verified" }) } else { Value::Null },
        }))
    }
    async fn delete_native_indexer(&self, id: &str) -> Result<Value> {
        if self.cfg.read().await.general.lock_runtime_mutations {
            return Err(MonarrError::Policy("runtime mutations locked".into()));
        }
        let mut list = self.native_indexers.write().await;
        let before = list.len();
        list.retain(|x| x.get("id").and_then(Value::as_str) != Some(id));
        if list.len() == before {
            return Err(MonarrError::NotFound(format!(
                "native indexer '{id}' not found"
            )));
        }
        Ok(json!({ "ok": true, "deleted": true, "id": id }))
    }
    async fn sync_indexers(&self) -> Result<Value> {
        Ok(json!({
            "synced_sources": ["prowlarr-local"],
            "synced_count": 2,
            "indexers": []
        }))
    }
    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(self.transfers.read().await.clone())
    }
    async fn transfer_titles(&self, hashes: &[String]) -> Result<HashMap<String, Value>> {
        // A library item with the transfer's hash as its ID stands in for the link.
        let library = self.library.read().await;
        Ok(library
            .iter()
            .filter(|item| hashes.contains(&item.id))
            .map(|item| {
                let mut title = item.metadata_json.clone();
                title["title"] = json!(item.title);
                title["item_id"] = json!(item.id);
                title["item_kind"] = json!(item.kind.as_str());
                (item.id.clone(), title)
            })
            .collect())
    }
    async fn transfer_library(&self) -> Result<monarr_kernel::control::TransferLibrary> {
        let titles: Vec<_> = self
            .library
            .read()
            .await
            .iter()
            .map(|item| monarr_kernel::control::TransferTitle {
                id: item.id.clone(),
                title: item.title.clone(),
                kind: item.kind.as_str().into(),
                poster_url: None,
            })
            .collect();
        Ok(monarr_kernel::control::TransferLibrary {
            links: titles
                .iter()
                .enumerate()
                .map(|(n, t)| (t.id.clone(), n))
                .collect(),
            titles,
            sheet_url: Some("/api/v1/artwork/poster-sheet-1?exp=9&sig=x".into()),
            sheet_columns: 1,
        })
    }
    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        if self.cfg.read().await.general.lock_runtime_mutations {
            return Err(MonarrError::Policy("runtime mutations locked".into()));
        }
        let info = make_transfer(
            "added123",
            "Added.Via.Compat",
            req.category.as_deref(),
            &[],
            "queued",
            req.tracker_hint.as_deref(),
        );
        self.transfers.write().await.push(info.clone());
        Ok(info)
    }
    async fn inspect_transfer(&self, info_hash: &str) -> Result<Value> {
        Ok(json!({ "info": { "info_hash": info_hash }, "trackers": [], "peers": [] }))
    }
    async fn transfer_routing_status(&self) -> Result<Value> {
        Ok(json!({
            "default_backend": "qbittorrent",
            "tracker_routes": { "passthepopcorn.me": "qbittorrent" },
            "registered_backends": ["qbittorrent", "transmission"]
        }))
    }
    async fn migrate_transfers(&self, req: Value) -> Result<Value> {
        Ok(json!({
            "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true),
            "planned": 1,
            "migrated": 0
        }))
    }
    async fn control_transfer(
        &self,
        _info_hash: &str,
        _action: TransferAction,
        _delete_policy: DeletePolicy,
    ) -> Result<()> {
        if self.cfg.read().await.general.lock_runtime_mutations {
            return Err(MonarrError::Policy("runtime mutations locked".into()));
        }
        Ok(())
    }
    async fn list_library(&self, kind: Option<MediaKind>) -> Result<Vec<monarr_core::CatalogItem>> {
        let guard = self.library.read().await;
        Ok(guard
            .iter()
            .filter(|i| kind.map(|k| i.kind == k).unwrap_or(true))
            .cloned()
            .collect())
    }
    async fn add_library_item(&self, _req: Value) -> Result<monarr_core::CatalogItem> {
        if self.cfg.read().await.general.lock_runtime_mutations {
            return Err(MonarrError::Policy("runtime mutations locked".into()));
        }
        Err(MonarrError::NotFound("not implemented".into()))
    }
    async fn discover_library(&self, req: Value) -> Result<Value> {
        Ok(json!({
            "discovered": 3,
            "cataloged": 3,
            "req": req,
        }))
    }
    async fn discover_local_arr(&self) -> Result<Value> {
        Ok(json!({
            "detected_count": 2,
            "apps": [
                { "id": "prowlarr", "name": "Prowlarr", "port": 9696, "reachable": true, "recommended_modules": ["indexers"] },
                { "id": "sonarr", "name": "Sonarr", "port": 8989, "reachable": true, "recommended_modules": ["media-tv"] }
            ]
        }))
    }
    async fn port_local_arr(&self, req: Value) -> Result<Value> {
        Ok(json!({
            "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false),
            "req": req,
            "summary": { "detected_count": 2 }
        }))
    }
    async fn transition_status(&self) -> Result<Value> {
        Ok(json!({ "phase": "idle", "first_boot_recommended": true, "snapshots": [] }))
    }
    async fn transition_discover(&self, req: Value) -> Result<Value> {
        Ok(json!({ "phase": "discovered", "req": req, "discovery": { "apps": [] } }))
    }
    async fn transition_submit_secrets(&self, req: Value) -> Result<Value> {
        let cnt = req
            .get("secrets")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        Ok(json!({ "ok": true, "sealed_count": cnt }))
    }
    async fn transition_shadow_sync(&self, req: Value) -> Result<Value> {
        Ok(json!({
            "phase": "shadow_synced",
            "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false),
        }))
    }
    async fn transition_parity(&self) -> Result<Value> {
        Ok(
            json!({ "phase": "cutover_ready", "parity": { "overall_score": 100, "readiness": "ready" } }),
        )
    }
    async fn transition_cutover(&self, req: Value) -> Result<Value> {
        Ok(json!({
            "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true),
            "domains": req.get("domains").cloned().unwrap_or_else(|| json!(["tv"])),
        }))
    }
    async fn transition_rollback(&self, req: Value) -> Result<Value> {
        Ok(json!({
            "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true),
            "snapshot_id": "snap-1",
        }))
    }
    async fn transition_artifacts(&self) -> Result<Value> {
        Ok(json!({ "monarr_toml": "[general]\n", "docker_compose_yml": "services:\n" }))
    }
    async fn guardian_prune(
        &self,
        dry_run: Option<bool>,
        _policy: Option<DeletePolicy>,
    ) -> Result<Value> {
        if self.cfg.read().await.guardian.lock_dry_run && dry_run == Some(false) {
            return Err(MonarrError::Policy(
                "guardian lock_dry_run is enabled".into(),
            ));
        }
        Ok(json!({ "dry_run": dry_run.unwrap_or(true) }))
    }
    async fn secrets_list(&self) -> Result<Value> {
        let hints = self.vault_hints.read().await;
        let hidden = self.hidden_slots.read().await.clone();
        let shown = self.shown_slots.read().await.clone();
        let entries: Vec<Value> = monarr_core::KNOWN_SECRETS
            .iter()
            .map(|s| {
                let h = hints.get(s.key);
                json!({
                    "key": s.key,
                    "label": s.label,
                    "configured": h.is_some(),
                    "hint": h,
                    "verifies_live": s.verifies_live,
                })
            })
            .collect();
        Ok(
            json!({ "secrets": entries, "hidden_slots": hidden, "shown_slots": shown, "write_only": true }),
        )
    }
    async fn guardian_btn_intel(&self) -> Result<Value> {
        Ok(json!({
            "news": [{ "id": "1", "title": "BTN OK", "excerpt": "Clean", "time_unix": 1737000000 }],
            "tv_news": [],
            "blog": [],
            "user_stats": [{ "class": "Master", "count": 500 }],
            "inbox": { "max_pages": 1, "unread_count": 0, "conversations": [] },
            "errors": {}
        }))
    }
    async fn crossseed_btn_hashes(&self, req: Value) -> Result<Value> {
        let count = req
            .get("hashes")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0);
        Ok(json!({
            "queried_hashes": count,
            "matched_on_btn": 0,
            "safe_candidates": 0,
            "already_snatched": 0,
            "collision_blocked": 0,
            "hits": []
        }))
    }
    async fn secrets_set(&self, key: &str, req: Value) -> Result<Value> {
        let k = monarr_core::validate_secret_key(key)?;
        let val = req
            .get("value")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let hint = monarr_core::mask_secret_hint(val);
        self.vault_hints
            .write()
            .await
            .insert(k.clone(), hint.clone());
        Ok(json!({ "status": "stored", "key": k, "hint": hint }))
    }
    async fn secrets_delete(&self, key: &str) -> Result<Value> {
        let k = monarr_core::validate_secret_key(key)?;
        let deleted = self.vault_hints.write().await.remove(&k).is_some();
        Ok(json!({ "status": "deleted", "key": k, "deleted": deleted }))
    }
    async fn secrets_test(&self, key: &str) -> Result<Value> {
        let k = monarr_core::validate_secret_key(key)?;
        let configured = self.vault_hints.read().await.contains_key(&k);
        if !configured {
            return Ok(json!({
                "key": k,
                "ok": false,
                "error": format!("Secret `{k}` not configured yet"),
            }));
        }
        Ok(json!({
            "key": k,
            "ok": true,
            "message": format!("Verified `{k}` live"),
        }))
    }
    async fn secrets_visibility_set(&self, req: Value) -> Result<Value> {
        let mut guard = self.hidden_slots.write().await;
        let mut shown_guard = self.shown_slots.write().await;
        if let Some(arr) = req.get("hidden").and_then(Value::as_array) {
            let mut next = Vec::new();
            for v in arr {
                if let Some(s) = v.as_str() {
                    next.push(monarr_core::validate_secret_key(s)?);
                }
            }
            if let Some(s_arr) = req.get("shown").and_then(Value::as_array) {
                let mut next_shown = Vec::new();
                for v in s_arr {
                    if let Some(s) = v.as_str() {
                        next_shown.push(monarr_core::validate_secret_key(s)?);
                    }
                }
                *shown_guard = next_shown;
            } else {
                for id in guard.iter() {
                    if !next.contains(id) {
                        shown_guard.push(id.clone());
                    }
                }
            }
            shown_guard.retain(|x| !next.contains(x));
            *guard = next;
        } else if let Some(action) = req.get("action").and_then(Value::as_str) {
            match action {
                "hide" => {
                    if let Some(id) = req.get("id").and_then(Value::as_str) {
                        let target = monarr_core::validate_secret_key(id)?;
                        guard.push(target.clone());
                        shown_guard.retain(|x| x != &target);
                    }
                }
                "show" => {
                    if let Some(id) = req.get("id").and_then(Value::as_str) {
                        let target = monarr_core::validate_secret_key(id)?;
                        guard.retain(|x| x != &target);
                        shown_guard.push(target);
                    }
                }
                "reset" => guard.clear(),
                other => {
                    return Err(MonarrError::Parse(format!("unknown action {other}")));
                }
            }
        }
        guard.sort();
        guard.dedup();
        shown_guard.sort();
        shown_guard.dedup();
        Ok(json!({ "ok": true, "hidden_slots": guard.clone(), "shown_slots": shown_guard.clone() }))
    }
    async fn secrets_extract_passkey(&self, req: Value) -> Result<Value> {
        let extracted = if let Some(b64) = req.get("torrent_base64").and_then(|v| v.as_str()) {
            monarr_core::extract_passkeys_from_torrent_base64(b64)?
        } else if let Some(url) = req.get("announce_url").and_then(|v| v.as_str()) {
            vec![monarr_core::extract_passkey_from_announce_url(url)?]
        } else if req
            .get("from_transfers")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            vec![monarr_core::extract_passkey_from_announce_url(
                "https://landof.tv/fedcba9876543210fedcba987654abcd/announce",
            )?]
        } else {
            return Err(MonarrError::Parse("missing extraction source".into()));
        };
        let key_override = req
            .get("key")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(monarr_core::validate_secret_key)
            .transpose()?;
        let mut results = Vec::with_capacity(extracted.len());
        for item in &extracted {
            let slot_key = key_override
                .clone()
                .unwrap_or_else(|| item.suggested_key.clone());
            self.vault_hints
                .write()
                .await
                .insert(slot_key.clone(), item.hint.clone());
            results.push(json!({
                "key": slot_key,
                "label": item.suggested_label,
                "tracker_domain": item.tracker_domain,
                "hint": item.hint,
                "location": item.location,
                "status": "stored",
            }));
        }
        Ok(json!({
            "encryption": "aes-256-gcm",
            "write_only": true,
            "extracted_count": results.len(),
            "stored_count": results.len(),
            "updated_count": 0,
            "unchanged_count": 0,
            "skipped_count": 0,
            "results": results,
        }))
    }
    async fn guardian_btn_account(&self) -> Result<Value> {
        let configured = self.vault_hints.read().await.contains_key("btn.api_key");
        Ok(
            json!({ "tracker_domain": "broadcasthe.net", "configured": configured, "account": null }),
        )
    }
    async fn guardian_btn_sync(&self) -> Result<Value> {
        Ok(json!({ "tracker_domain": "broadcasthe.net", "user_class": "Guru", "hnr_count": 0 }))
    }
    async fn tv_rss_sync(&self, dry_run: Option<bool>) -> Result<Value> {
        Ok(json!({ "dry_run": dry_run.unwrap_or(true), "grabbed": [] }))
    }
    async fn tv_refresh_metadata(&self, item_id: Option<&str>) -> Result<Value> {
        Ok(json!({ "refreshed": 1, "item_id": item_id }))
    }
    async fn sonarr_compat_lookup(&self, term: &str) -> Result<Value> {
        Ok(json!([{ "title": term, "tvdbId": 371980 }]))
    }
    async fn sonarr_compat_series_list(&self, _tvdb_id: Option<u64>) -> Result<Value> {
        Ok(json!([{ "id": 15, "title": "Severance", "tvdbId": 371980, "qualityProfileId": 7 }]))
    }
    async fn sonarr_compat_series_get(&self, id: u64) -> Result<Value> {
        Ok(json!({ "id": id, "title": "Severance", "tvdbId": 371980, "qualityProfileId": 7 }))
    }
    async fn sonarr_compat_series_add(&self, body: Value) -> Result<Value> {
        Ok(json!({ "id": 16, "title": body["title"], "tvdbId": body["tvdbId"] }))
    }
    async fn sonarr_compat_series_update(&self, id: u64, body: Value) -> Result<Value> {
        Ok(json!({ "id": id, "monitored": body["monitored"] }))
    }
    async fn sonarr_compat_episodes(
        &self,
        series_id: Option<u64>,
        _episode_ids: Option<Vec<u64>>,
        _episode_file_id: Option<u64>,
        _include_episode_file: bool,
    ) -> Result<Value> {
        Ok(json!([{ "id": 101, "seriesId": series_id.unwrap_or(15), "episodeFileId": 999 }]))
    }
    async fn sonarr_compat_episode_update(&self, id: u64, body: Value) -> Result<Value> {
        Ok(json!({ "id": id, "monitored": body["monitored"] }))
    }
    async fn sonarr_compat_episode_files(
        &self,
        series_id: Option<u64>,
        _file_ids: Option<Vec<u64>>,
    ) -> Result<Value> {
        Ok(
            json!([{ "id": 999, "seriesId": series_id.unwrap_or(15), "path": "/data/Library/tv/Severance/Season 01/S01E01.mkv" }]),
        )
    }
    async fn sonarr_compat_root_folders(&self) -> Result<Value> {
        Ok(json!([{ "id": 1, "path": "/data/Library/tv", "accessible": true }]))
    }
    async fn sonarr_compat_quality_profiles(&self) -> Result<Value> {
        Ok(json!([{ "id": 7, "name": "HD-720p First TV" }]))
    }
    async fn sonarr_compat_tags(&self) -> Result<Value> {
        Ok(json!([]))
    }
    async fn sonarr_compat_tag_create(&self, label: &str) -> Result<Value> {
        Ok(json!({ "id": 11, "label": label }))
    }
    async fn arr_compat_tag_create(&self, domain: &str, label: &str) -> Result<Value> {
        Ok(
            json!({ "id": if domain == "radarr" { 22 } else { 11 }, "label": label, "domain": domain }),
        )
    }
    async fn sonarr_compat_command(&self, body: Value) -> Result<Value> {
        Ok(json!({ "ok": true, "command": body["name"] }))
    }
    async fn sonarr_compat_release_push(&self, _body: Value) -> Result<Value> {
        Ok(json!([{ "approved": true, "rejections": [] }]))
    }
    async fn sonarr_compat_queue(&self) -> Result<Value> {
        Ok(json!({ "page": 1, "pageSize": 20, "totalRecords": 0, "records": [] }))
    }
    async fn sonarr_compat_history(&self, _page_size: usize) -> Result<Value> {
        Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 0, "records": [] }))
    }
    async fn sonarr_compat_wanted(&self, _cutoff: bool, _page_size: usize) -> Result<Value> {
        Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 0, "records": [] }))
    }
    async fn movie_rss_sync(&self, dry_run: Option<bool>) -> Result<Value> {
        Ok(json!({ "dry_run": dry_run.unwrap_or(true), "grabbed": [] }))
    }
    async fn movie_refresh_metadata(&self, item_id: Option<&str>) -> Result<Value> {
        Ok(json!({ "refreshed": 1, "item_id": item_id }))
    }
    async fn movie_collection_update(&self, id: &str, monitored: bool) -> Result<Value> {
        Ok(json!({ "id": id, "monitored": monitored, "updated": true }))
    }
    async fn movie_collection_delete(&self, id: &str) -> Result<Value> {
        Ok(json!({ "id": id, "deleted": true }))
    }
    async fn movie_exclusions_list(&self) -> Result<Value> {
        Ok(json!([]))
    }
    async fn movie_exclusion_add(&self, body: Value) -> Result<Value> {
        Ok(json!({
            "id": "monarr:ex:movie:329865",
            "external_id": body["tmdb_id"].as_u64().or_else(|| body["tmdbId"].as_u64()).unwrap_or(329865).to_string(),
            "title": body["title"],
        }))
    }
    async fn movie_exclusion_delete(&self, _id: &str) -> Result<Value> {
        Ok(json!({ "deleted": 1 }))
    }
    async fn quality_definitions_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!([{ "id": 3, "title": "WEBDL-1080p", "minSize": 0.0, "maxSize": 100.0 }]))
    }
    async fn quality_definition_upsert(&self, body: Value) -> Result<Value> {
        Ok(json!({ "updated": true, "title": body["title"] }))
    }
    async fn manual_import_preview(&self, folder: &str, _kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!([{ "id": 1, "path": format!("{folder}/Arrival.2016.mkv"), "rejections": [] }]))
    }
    async fn manual_import_execute(&self, _body: Value) -> Result<Value> {
        Ok(json!({ "imported": [{ "catalog_item_id": "radarr:329865" }], "failed": [] }))
    }
    async fn arr_compat_commands_list(&self, domain: &str) -> Result<Value> {
        let guard = self.arr_commands.read().await;
        let list: Vec<Value> = guard
            .iter()
            .rev()
            .filter(|c| c.get("domain").and_then(Value::as_str) == Some(domain))
            .cloned()
            .collect();
        Ok(Value::Array(list))
    }
    async fn arr_compat_command_get(&self, domain: &str, id: u64) -> Result<Value> {
        let guard = self.arr_commands.read().await;
        guard
            .iter()
            .find(|c| {
                c.get("domain").and_then(Value::as_str) == Some(domain)
                    && c.get("id").and_then(Value::as_u64) == Some(id)
            })
            .cloned()
            .ok_or_else(|| MonarrError::NotFound(format!("command {id} not found")))
    }
    async fn arr_compat_command_execute(&self, domain: &str, body: Value) -> Result<Value> {
        let id = self.arr_cmd_seq.fetch_add(1, Ordering::SeqCst);
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Unknown")
            .to_string();
        let now = chrono::Utc::now().to_rfc3339();
        let entry = json!({
            "id": id,
            "domain": domain,
            "name": name,
            "commandName": name,
            "message": "Completed",
            "body": body,
            "priority": "normal",
            "status": "completed",
            "result": "successful",
            "queued": now,
            "started": now,
            "ended": now,
            "trigger": "manual",
        });
        self.arr_commands.write().await.push(entry.clone());
        Ok(entry)
    }
    async fn arr_compat_quality_definitions(&self, _kind: MediaKind) -> Result<Value> {
        Ok(json!([{ "id": 3, "title": "WEBDL-1080p", "minSize": 0.0, "maxSize": 100.0 }]))
    }
    async fn arr_compat_custom_formats(&self, _kind: MediaKind) -> Result<Value> {
        Ok(json!([{ "id": 1, "name": "x265", "specifications": [] }]))
    }
    async fn radarr_compat_lookup(
        &self,
        term: &str,
        tmdb_id: Option<u64>,
        _imdb_id: Option<&str>,
    ) -> Result<Value> {
        Ok(json!([{ "title": term, "tmdbId": tmdb_id.unwrap_or(329865) }]))
    }
    async fn radarr_compat_movie_list(&self, _tmdb_id: Option<u64>) -> Result<Value> {
        Ok(json!([{ "id": 329865, "title": "Arrival", "tmdbId": 329865, "qualityProfileId": 6 }]))
    }
    async fn radarr_compat_movie_get(&self, id: u64) -> Result<Value> {
        Ok(json!({ "id": id, "title": "Arrival", "tmdbId": 329865, "qualityProfileId": 6 }))
    }
    async fn radarr_compat_movie_add(&self, body: Value) -> Result<Value> {
        Ok(json!({ "id": 329866, "title": body["title"], "tmdbId": body["tmdbId"] }))
    }
    async fn radarr_compat_movie_update(&self, id: u64, body: Value) -> Result<Value> {
        Ok(json!({ "id": id, "monitored": body["monitored"] }))
    }
    async fn radarr_compat_movie_delete(
        &self,
        id: u64,
        _delete_files: bool,
        _add_import_exclusion: bool,
    ) -> Result<Value> {
        Ok(json!({ "deleted": true, "id": id }))
    }
    async fn radarr_compat_movie_files(
        &self,
        movie_id: Option<u64>,
        _file_ids: Option<Vec<u64>>,
    ) -> Result<Value> {
        Ok(
            json!([{ "id": 888, "movieId": movie_id.unwrap_or(329865), "path": "/data/Library/movies/Arrival (2016)/Arrival.mkv" }]),
        )
    }
    async fn radarr_compat_movie_file_delete(&self, file_id: u64) -> Result<Value> {
        Ok(json!({ "deleted": true, "id": file_id }))
    }
    async fn radarr_compat_collections(&self) -> Result<Value> {
        Ok(json!([{ "id": 10, "tmdbId": 10, "title": "Collection", "monitored": true }]))
    }
    async fn radarr_compat_collection_update(&self, id: u64, body: Value) -> Result<Value> {
        Ok(json!({ "id": id, "monitored": body["monitored"] }))
    }
    async fn radarr_compat_exclusions_list(&self) -> Result<Value> {
        Ok(json!([{ "id": 329865, "tmdbId": 329865, "movieTitle": "Arrival", "movieYear": 2016 }]))
    }
    async fn radarr_compat_exclusion_add(&self, body: Value) -> Result<Value> {
        Ok(
            json!({ "id": body["tmdbId"], "tmdbId": body["tmdbId"], "movieTitle": body["movieTitle"] }),
        )
    }
    async fn radarr_compat_exclusion_delete(&self, id: u64) -> Result<Value> {
        Ok(json!({ "deleted": true, "id": id }))
    }
    async fn radarr_compat_root_folders(&self) -> Result<Value> {
        Ok(json!([{ "id": 1, "path": "/data/Library/movies", "accessible": true }]))
    }
    async fn radarr_compat_quality_profiles(&self) -> Result<Value> {
        Ok(json!([{ "id": 6, "name": "UHD-Remux" }]))
    }
    async fn radarr_compat_release_push(&self, _body: Value) -> Result<Value> {
        Ok(json!([{ "approved": true, "rejections": [] }]))
    }
    async fn radarr_compat_queue(&self) -> Result<Value> {
        Ok(json!({ "page": 1, "pageSize": 20, "totalRecords": 0, "records": [] }))
    }
    async fn radarr_compat_history(&self, _page_size: usize) -> Result<Value> {
        Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 0, "records": [] }))
    }
    async fn radarr_compat_wanted(&self, _cutoff: bool, _page_size: usize) -> Result<Value> {
        Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 0, "records": [] }))
    }
    async fn radarr_compat_calendar(
        &self,
        _start: Option<String>,
        _end: Option<String>,
    ) -> Result<Value> {
        Ok(json!([]))
    }
    async fn onboarding_status(&self) -> Result<Value> {
        let secrets_val = self.secrets_list().await?;
        let secrets_arr = secrets_val
            .get("secrets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let configured_count = secrets_arr
            .iter()
            .filter(|s| s.get("configured").and_then(Value::as_bool) == Some(true))
            .count();
        let tmdb_configured = secrets_arr.iter().any(|s| {
            s.get("key").and_then(Value::as_str) == Some("media.tmdb_api_key")
                && s.get("configured").and_then(Value::as_bool) == Some(true)
        });
        let idx_list = self.native_indexers.read().await.clone();
        let idx_enabled = idx_list
            .iter()
            .filter(|x| x.get("enabled").and_then(Value::as_bool) != Some(false))
            .count();
        let vault_ready = configured_count > 0;
        let metadata_ready = tmdb_configured;
        let indexers_ready = idx_enabled > 0;
        let plex_ready = false;
        let email_ready = false;
        let core_done = [
            vault_ready,
            metadata_ready,
            indexers_ready,
            plex_ready,
            email_ready,
        ]
        .into_iter()
        .filter(|b| *b)
        .count();
        Ok(json!({
            "vault": {
                "secrets": secrets_arr,
                "hidden_slots": secrets_val.get("hidden_slots").cloned().unwrap_or_else(|| json!([])),
                "shown_slots": secrets_val.get("shown_slots").cloned().unwrap_or_else(|| json!([])),
                "configured_count": configured_count,
                "write_only": true,
            },
            "metadata": {
                "tmdb_configured": tmdb_configured,
                "sidecar_policy": "preserve_only",
                "coverage": {
                    "total_items": self.library.read().await.len(),
                    "missing_posters": 0,
                    "missing_fanart": 0,
                }
            },
            "indexers": {
                "items": idx_list,
                "native_count": idx_list.len(),
                "enabled_count": idx_enabled,
            },
            "plex": {
                "connected": false,
                "sections_count": 0,
                "synced_items": 0,
            },
            "readiness": {
                "vault_ready": vault_ready,
                "metadata_ready": metadata_ready,
                "indexers_ready": indexers_ready,
                "plex_ready": plex_ready,
                "email_ready": email_ready,
                "irc_ready": false,
                "irc_bridge_ready": false,
                "assistant_ready": false,
                "core_done_count": core_done,
                "core_total_count": 5,
                "all_ready": core_done == 5,
            }
        }))
    }
    async fn youtube_status(&self) -> Result<Value> {
        Ok(json!({
            "module_enabled": true,
            "stats": { "channels_total": 2, "channels_enabled": 1, "videos_queued": 1 }
        }))
    }
    async fn youtube_channels_list(&self, query: Value) -> Result<Value> {
        Ok(json!({
            "total": 1,
            "count": 1,
            "query": query,
            "items": [{ "channel_id": "UC_TEST", "title": "Test Channel", "download_enabled": false }]
        }))
    }
    async fn youtube_channels_bulk_select(&self, req: Value) -> Result<Value> {
        Ok(json!({
            "updated": req.get("channel_ids").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
            "download_enabled": req.get("download_enabled").and_then(|v| v.as_bool()).unwrap_or(false),
        }))
    }
    async fn youtube_video_grab(&self, req: Value) -> Result<Value> {
        Ok(json!({ "queued": true, "req": req }))
    }
    async fn youtube_channel_grab_all(&self, channel_id: &str, req: Value) -> Result<Value> {
        Ok(json!({ "channel_id": channel_id, "queued": 231, "bucket_id": req["bucket_id"] }))
    }
    async fn youtube_video_channel(&self, video_id: &str) -> Result<Value> {
        assert_eq!(video_id, "Ho8329UT1PU");
        Ok(json!({ "channel_id": "UC1234567890123456789012", "title": "Selected channel" }))
    }
    async fn youtube_oauth_web_callback(&self, code: &str, state: &str) -> Result<Value> {
        if state == "valid-state" && code == "auth-code" {
            Ok(json!({ "status": "connected", "account": { "account_label": "Demo Account" } }))
        } else {
            Err(MonarrError::Policy("invalid OAuth state".into()))
        }
    }
    async fn discover_detail(&self, kind: &str, id: &str) -> Result<Value> {
        let tmdb_id = id.parse::<u64>().unwrap_or(550);
        Ok(json!({
            "id": tmdb_id,
            "tmdb_id": tmdb_id,
            "media_type": kind,
            "kind": kind,
            "title": if kind == "tv" { "Severance" } else { "Fight Club" },
            "year": 1999,
            "overview": "Rich detail overview from ControlPlane::discover_detail",
            "poster_url": "https://image.tmdb.org/t/p/w342/pB8BM7pdSp6B6Ih7QZ4DrQ3PmJK.jpg",
            "backdrop_url": "https://image.tmdb.org/t/p/w1280/hZkgoQYus5vegHoetLkCJzb17zJ.jpg",
            "imdb_id": "tt0137523"
        }))
    }
    async fn youtube_search_wanted(&self, req: Value) -> Result<Value> {
        Ok(json!({
            "ok": true,
            "query": req.get("query").and_then(Value::as_str).unwrap_or(""),
            "candidates": [
                { "video_id": "dQw4w9WgXcQ", "title": "Candidate One", "channel": "Channel A" }
            ]
        }))
    }
    async fn youtube_grab_wanted(&self, req: Value) -> Result<Value> {
        Ok(json!({
            "ok": true,
            "queued": true,
            "catalog_item_id": req.get("catalog_item_id").and_then(Value::as_str).unwrap_or(""),
            "video_url": req.get("video_url").and_then(Value::as_str).unwrap_or(""),
        }))
    }
}

#[tokio::test]
async fn configured_mcp_route_and_transport_gates() {
    for path in [
        "",
        "/",
        "/api/v1/status",
        "/calendar",
        "/media/x",
        "/:path",
        "/x/../y",
        "/foo/{*tail}",
        "//mcp",
    ] {
        assert!(crate::validate_mcp_path(path).is_err(), "{path}");
    }
    let path = "/custom/mcp";
    crate::validate_mcp_path(path).unwrap();
    for (web, http, expected) in [
        (true, true, StatusCode::OK),
        (false, true, StatusCode::NOT_FOUND),
        (true, false, StatusCode::NOT_FOUND),
    ] {
        let mut cfg = MonarrConfig::default();
        cfg.web.auth_token = Some(SecretString::new("web-token"));
        cfg.web.enable_mcp_http = web;
        cfg.mcp.auth_token = Some(SecretString::new("mcp-only"));
        cfg.mcp.enable_http = http;
        cfg.mcp.enable_stdio = false;
        cfg.mcp.http_path = path.into();
        let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(cfg.clone()));
        let mcp = McpServer::with_config(control.clone(), cfg.mcp);
        assert!(mcp
            .serve_stdio_streams(tokio::io::empty(), tokio::io::sink())
            .await
            .is_err());
        let app = build_router(
            WebAppState {
                cfg: cfg.web,
                control,
                mcp: Some(Arc::new(mcp)),
                events: EventBus::default(),
            },
            None,
        );
        let post = |uri, token: &str| {
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":9,"method":"tools/list"}"#,
                ))
                .unwrap()
        };
        let response = app.clone().oneshot(post(path, "mcp-only")).await.unwrap();
        assert_eq!(response.status(), expected);
        assert!(!app
            .clone()
            .oneshot(post(path, "web-token"))
            .await
            .unwrap()
            .status()
            .is_success());
        assert!(!app
            .oneshot(post("/mcp", "mcp-only"))
            .await
            .unwrap()
            .status()
            .is_success());
    }
}

#[tokio::test]
async fn enforces_bearer_auth_serves_ui_and_handles_http_mcp() {
    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let mcp = McpServer::new(Arc::clone(&control));
    let state = WebAppState {
        cfg: WebConfig {
            auth_token: Some(SecretString::new("secret-token")),
            enable_ui: true,
            enable_mcp_http: true,
            ..Default::default()
        },
        control,
        mcp: Some(Arc::new(mcp)),
        events: EventBus::default(),
    };
    let app = build_router(state, None);

    // /healthz is open.
    let r_health = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_health.status(), StatusCode::OK);

    // Unauthenticated API call returns 401.
    let r_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/modules")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

    // Authenticated MCP-over-HTTP call works.
    let r_mcp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": 9,
                        "method": "tools/list"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_mcp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(r_mcp.into_body(), 256 * 1024)
        .await
        .unwrap();
    let val: Value = serde_json::from_slice(&body).unwrap();
    assert!(val["result"]["tools"].as_array().unwrap().len() >= 15);

    // Malformed JSON over HTTP /mcp returns JSON-RPC -32700 Parse error.
    let r_bad_json = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{invalid json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_bad_json.status(), StatusCode::OK);
    let bad_body = axum::body::to_bytes(r_bad_json.into_body(), 65536)
        .await
        .unwrap();
    let bad_val: Value = serde_json::from_slice(&bad_body).unwrap();
    assert_eq!(bad_val["error"]["code"], json!(-32700));
}

async fn send_ws_upgrade_status(addr: std::net::SocketAddr, path: &str, auth: Option<&str>) -> u16 {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nSec-WebSocket-Version: 13\r\n"
    );
    if let Some(a) = auth {
        req.push_str(&format!("Authorization: {a}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 1024];
    let n = stream.read(&mut buf).await.unwrap();
    let head = String::from_utf8_lossy(&buf[..n]);
    head.lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap()
}

#[tokio::test]
async fn ws_events_rejects_unauthenticated_and_accepts_bearer_or_query_token() {
    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let state = WebAppState {
        cfg: WebConfig {
            auth_token: Some(SecretString::new("secret-token")),
            ..Default::default()
        },
        control,
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router(state, None);

    // Plain GET without auth returns 401 before ws.on_upgrade.
    let r_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/ws/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

    // Real TCP listener to exercise full WebSocketUpgrade handshake.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    assert_eq!(send_ws_upgrade_status(addr, "/ws/events", None).await, 401);
    assert_eq!(
        send_ws_upgrade_status(addr, "/ws/events?token=wrong", None).await,
        401
    );
    assert_eq!(
        send_ws_upgrade_status(addr, "/ws/events", Some("Bearer secret-token")).await,
        101
    );
    assert_eq!(
        send_ws_upgrade_status(addr, "/ws/events?token=secret-token", None).await,
        101
    );

    srv.abort();
}

#[tokio::test]
async fn ws_ticket_mints_scoped_single_use_tickets_and_fails_closed() {
    // 1. Unit-level expiry check on WsTicketStore
    let store = auth::WsTicketStore::new();
    let (expired_ticket, _) =
        store.issue_with_ttl(auth::WsTicketScope::Events, Duration::from_millis(1));
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(!store.consume(&expired_ticket, auth::WsTicketScope::Events));

    // 2. Bearer token mode: mint, scope isolation, single-use replay rejection, fail-closed
    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let state = WebAppState {
        cfg: WebConfig {
            auth_token: Some(SecretString::new("secret-token")),
            auth_max_failures: 100,
            ..Default::default()
        },
        control,
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router(state, None);

    // Unauthenticated POST /api/v1/auth/ws-ticket fails closed (401)
    let r_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/ws-ticket")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"scope":"events"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

    // Invalid scope returns 400
    let r_bad_scope = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/ws-ticket")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"scope":"admin"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_bad_scope.status(), StatusCode::BAD_REQUEST);

    // Mint an events-scoped ticket
    let r_ev = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/ws-ticket")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"scope":"events"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ev.status(), StatusCode::OK);
    assert_eq!(
        r_ev.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let ev_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_ev.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let ev_ticket = ev_body["ticket"].as_str().unwrap().to_string();
    assert!(ev_ticket.len() >= 32);
    assert_eq!(ev_body["scope"], "events");
    assert_eq!(ev_body["expires_in_secs"], auth::WS_TICKET_TTL_SECS);

    // Mint a globe-scoped ticket
    let r_gl = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/ws-ticket")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"scope":"globe"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_gl.status(), StatusCode::OK);
    let gl_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_gl.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let gl_ticket = gl_body["ticket"].as_str().unwrap().to_string();
    assert_eq!(gl_body["scope"], "globe");

    // Real TCP listener to exercise full WS upgrades with tickets
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Cross-scope tickets are rejected (401)
    assert_eq!(
        send_ws_upgrade_status(addr, &format!("/ws/globe?ticket={ev_ticket}"), None).await,
        401
    );
    assert_eq!(
        send_ws_upgrade_status(addr, &format!("/ws/events?ticket={gl_ticket}"), None).await,
        401
    );

    // Matching scope succeeds (101) once, and replay fails closed (401)
    assert_eq!(
        send_ws_upgrade_status(addr, &format!("/ws/events?ticket={ev_ticket}"), None).await,
        101
    );
    assert_eq!(
        send_ws_upgrade_status(addr, &format!("/ws/events?ticket={ev_ticket}"), None).await,
        401
    );
    assert_eq!(
        send_ws_upgrade_status(addr, &format!("/ws/globe?ticket={gl_ticket}"), None).await,
        101
    );
    assert_eq!(
        send_ws_upgrade_status(addr, &format!("/ws/globe?ticket={gl_ticket}"), None).await,
        401
    );

    srv.abort();

    // 3. Multi-user session-only mode (auth_token = None, has_users = true):
    //    unauth -> 401, requester -> 403, admin -> 200 + ticket works without cookie
    struct SessionTicketControl;
    #[async_trait]
    impl ControlPlane for SessionTicketControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(
            &self,
            id: ModuleId,
            _enabled: bool,
        ) -> Result<monarr_core::ModuleDescriptor> {
            Err(MonarrError::NotFound(id.as_str().into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({ "users_total": 2, "setup_required": false }))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            match token {
                "admin-sess" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-admin", "username": "boss", "role": "admin" }
                })),
                "req-sess" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-req", "username": "viewer", "role": "requester" }
                })),
                _ => Ok(json!({ "valid": false })),
            }
        }
    }
    let sess_app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: None,
                auth_max_failures: 100,
                ..Default::default()
            },
            control: Arc::new(SessionTicketControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // Unauthenticated fails closed (401)
    let r_s_unauth = sess_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/ws-ticket")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"scope":"events"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_s_unauth.status(), StatusCode::UNAUTHORIZED);

    // Non-admin requester session is forbidden (403)
    let r_s_req = sess_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/ws-ticket")
                .header(header::COOKIE, "monarr_session=req-sess")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"scope":"events"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_s_req.status(), StatusCode::FORBIDDEN);

    // Admin session mints ticket (200)
    let r_s_adm = sess_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/ws-ticket")
                .header(header::COOKIE, "monarr_session=admin-sess")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"scope":"events"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_s_adm.status(), StatusCode::OK);
    let adm_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_s_adm.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let sess_ticket = adm_body["ticket"].as_str().unwrap().to_string();

    let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let srv2 = tokio::spawn(async move {
        let _ = axum::serve(listener2, sess_app).await;
    });
    assert_eq!(send_ws_upgrade_status(addr2, "/ws/events", None).await, 401);
    assert_eq!(
        send_ws_upgrade_status(addr2, &format!("/ws/events?ticket={sess_ticket}"), None).await,
        101
    );
    assert_eq!(
        send_ws_upgrade_status(addr2, &format!("/ws/events?ticket={sess_ticket}"), None).await,
        401
    );
    srv2.abort();
}

#[tokio::test]
async fn api_events_recent_enforces_auth_and_returns_newest_first() {
    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let events = EventBus::default();
    events.publish(monarr_core::MonarrEvent::NotificationDispatched {
        channel: "discord".into(),
        event_kind: "first".into(),
        dry_run: true,
        tier: None,
        severity: None,
        at: chrono::Utc::now(),
    });
    events.publish(monarr_core::MonarrEvent::NotificationDispatched {
        channel: "discord".into(),
        event_kind: "second".into(),
        dry_run: false,
        tier: None,
        severity: None,
        at: chrono::Utc::now(),
    });
    let state = WebAppState {
        cfg: WebConfig {
            auth_token: Some(SecretString::new("secret-token")),
            ..Default::default()
        },
        control,
        mcp: None,
        events,
    };
    let app = build_router(state, None);

    let r_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/events/recent")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

    let r_ok = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/events/recent?limit=10")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ok.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(r_ok.into_body(), 65536).await.unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    let list = json["events"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["event_kind"], "second");
    assert_eq!(list[1]["event_kind"], "first");
}

#[tokio::test]
async fn policy_error_maps_to_403_forbidden() {
    let mut cfg = MonarrConfig::default();
    cfg.general.lock_runtime_mutations = true;
    cfg.guardian.lock_dry_run = true;
    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(cfg));
    let state = WebAppState {
        cfg: WebConfig::default(),
        control,
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router(state, None);

    let r_toggle = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/modules/indexers/toggle")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"enabled":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_toggle.status(), StatusCode::FORBIDDEN);

    let r_patch = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/v1/config")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"modules":{"racer":true}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_patch.status(), StatusCode::FORBIDDEN);

    let r_add_tx = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/transfers")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"magnet":"magnet:?xt=urn:btih:0000"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_add_tx.status(), StatusCode::FORBIDDEN);

    let r_ctrl_tx = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/transfers/abc/control")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"action":"pause"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ctrl_tx.status(), StatusCode::FORBIDDEN);

    let r_add_lib = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/library")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"kind":"movie","title":"Test"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_add_lib.status(), StatusCode::FORBIDDEN);

    let r_prune = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/guardian/prune")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"dry_run":false,"review_digest":"rev-1","policy_digest":"pol-1"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_prune.status(), StatusCode::FORBIDDEN);
}

fn make_transfer(
    hash: &str,
    name: &str,
    category: Option<&str>,
    tags: &[&str],
    state: &str,
    tracker: Option<&str>,
) -> TransferInfo {
    serde_json::from_value(json!({
        "id": hash,
        "info_hash": hash,
        "name": name,
        "backend": "qbittorrent",
        "state": state,
        "is_private": true,
        "tracker_domain": tracker,
        "tracker_status": null,
        "category": category,
        "tags": tags,
        "save_path": "/downloads",
        "total_bytes": 1000,
        "downloaded_bytes": 1000,
        "uploaded_bytes": 2000,
        "download_rate_bps": 0,
        "upload_rate_bps": 0,
        "progress": 1.0,
        "ratio": 2.0,
        "seed_time_secs": 3600,
        "added_at": "2026-01-01T00:00:00Z",
        "completed_at": "2026-01-01T00:00:00Z",
        "files": []
    }))
    .unwrap()
}

#[tokio::test]
async fn transfers_endpoint_supports_filtering_and_pagination() {
    let tc = TestControl::with_cfg(MonarrConfig::default());
    *tc.transfers.write().await = vec![
        make_transfer(
            "hash1",
            "Dune.2024.2160p",
            Some("movies"),
            &["4k", "ptp"],
            "seeding",
            Some("passthepopcorn.me"),
        ),
        make_transfer(
            "hash2",
            "Dune.Part.Two.1080p",
            Some("movies"),
            &["hd", "cross-seed"],
            "seeding",
            Some("hdbits.org"),
        ),
        make_transfer(
            "hash3",
            "Severance.S02E01",
            Some("tv"),
            &["hd"],
            "downloading",
            Some("broadcasthe.net"),
        ),
        make_transfer(
            "hash4",
            "Arrival.2016.1080p",
            Some("movies"),
            &["hd"],
            "seeding",
            Some("passthepopcorn.me"),
        ),
        make_transfer(
            "hash5",
            "Andor.S01",
            Some("tv"),
            &["4k"],
            "paused",
            Some("broadcasthe.net"),
        ),
    ];

    let state = WebAppState {
        cfg: WebConfig::default(),
        control: Arc::new(tc),
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router(state, None);

    // Unfiltered, unpaginated returns all 5 + total, no offset/limit keys.
    let r_all = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/transfers")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_all.status(), StatusCode::OK);
    let v_all: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_all.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v_all["total"], 5);
    assert_eq!(v_all["transfers"].as_array().unwrap().len(), 5);
    assert!(v_all.get("offset").is_none());

    // Case-insensitive q, category, tag, state filters.
    let r_filt = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/transfers?q=DUNE&category=MOVIES&tag=CROSS-SEED&state=SEEDING")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_filt.status(), StatusCode::OK);
    let v_filt: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_filt.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v_filt["total"], 1);
    assert_eq!(v_filt["transfers"][0]["info_hash"], "hash2");

    // Pagination with offset and limit.
    let r_page = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/transfers?offset=1&limit=2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_page.status(), StatusCode::OK);
    let v_page: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_page.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v_page["total"], 5);
    assert_eq!(v_page["offset"], 1);
    assert_eq!(v_page["limit"], 2);
    let arr = v_page["transfers"].as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["info_hash"], "hash2");
    assert_eq!(arr[1]["info_hash"], "hash3");

    // Combined filter + pagination.
    let r_comb = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/transfers?state=seeding&offset=1&limit=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_comb.status(), StatusCode::OK);
    let v_comb: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_comb.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v_comb["total"], 3);
    assert_eq!(v_comb["offset"], 1);
    assert_eq!(v_comb["limit"], 1);
    assert_eq!(v_comb["transfers"].as_array().unwrap().len(), 1);
    assert_eq!(v_comb["transfers"][0]["info_hash"], "hash2");
}

#[tokio::test]
async fn calendar_endpoint_requires_auth_and_returns_sorted_items() {
    let tc = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    *tc.library.write().await = vec![
        serde_json::from_value(json!({
            "id": "2",
            "kind": "movie",
            "title": "Later Film",
            "year": 2027,
            "external_id": null,
            "monitored": true,
            "quality_profile": "default",
            "root_path": "/movies",
            "status": "wanted",
            "metadata_json": { "release_date": "2027-03-15" },
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap(),
        serde_json::from_value(json!({
            "id": "1",
            "kind": "tv",
            "title": "Earlier Show",
            "year": 2026,
            "external_id": null,
            "monitored": true,
            "quality_profile": "default",
            "root_path": "/tv",
            "status": "wanted",
            "metadata_json": { "release_date": "2026-12-10" },
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap(),
    ];

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("cal-secret")),
                ..Default::default()
            },
            control: tc,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let r_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/calendar")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

    let r_ok = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/calendar")
                .header(header::AUTHORIZATION, "Bearer cal-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ok.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&axum::body::to_bytes(r_ok.into_body(), 65536).await.unwrap())
            .unwrap();
    assert_eq!(body["count"], 2);
    assert_eq!(body["items"][0]["title"], "Earlier Show");
    assert_eq!(body["items"][1]["title"], "Later Film");
}

fn make_catalog_item(
    id: &str,
    kind: &str,
    title: &str,
    year: u16,
    ext_id: Option<&str>,
    root: &str,
) -> monarr_core::CatalogItem {
    serde_json::from_value(json!({
        "id": id,
        "kind": kind,
        "title": title,
        "year": year,
        "external_id": ext_id,
        "monitored": true,
        "quality_profile": "default",
        "root_path": root,
        "status": "available",
        "metadata_json": {},
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z"
    }))
    .unwrap()
}

#[tokio::test]
async fn dashboard_summaries_count_visible_matches_before_paging_without_sending_rows() {
    let tc = TestControl::with_cfg(MonarrConfig::default());
    *tc.library.write().await = vec![
        make_catalog_item("1", "movie", "One", 2024, None, "/one"),
        make_catalog_item("2", "tv", "Two", 2025, None, "/two"),
        make_catalog_item("3", "music", "Three", 2026, None, "/three"),
        make_catalog_item("4", "adult", "Hidden", 2024, None, "/hidden"),
    ];
    let mut seed = make_transfer("1", "One", None, &[], "seeding", None);
    seed.upload_rate_bps = 71;
    let mut busy = make_transfer("2", "Two", None, &[], "downloading", None);
    busy.download_rate_bps = 100;
    busy.upload_rate_bps = 29;
    let mut stalled = make_transfer("3", "Three", None, &[], "downloading", None);
    stalled.client_state = Some("stalledDL".into());
    stalled.num_seeds = Some(0);
    stalled.num_leechs = Some(2);
    let mut missing = make_transfer("5", "Five", None, &[], "error", None);
    missing.client_state = Some("missingFiles".into());
    missing.num_seeds = Some(5);
    missing.error_message = Some("private file path".into());
    let mut tracker = make_transfer("6", "Six", None, &[], "downloading", None);
    tracker.client_state = Some("stalledDL".into());
    tracker.num_seeds = Some(-1);
    tracker.has_tracker_error = Some(false);
    tracker.has_other_announce_error = Some(true);
    let mut failed = make_transfer("7", "Seven", None, &[], "error", None);
    failed.backend = monarr_core::TransferBackendKind::Usenet;
    *tc.transfers.write().await = vec![
        seed,
        busy,
        stalled,
        make_transfer("4", "Four", None, &[], "paused", None),
        missing,
        tracker,
        failed,
    ];
    let app = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::new(tc),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    for (uri, expected) in [
        (
            "/api/v1/library?summary=true",
            json!({"total": 3, "tv": 1, "movies": 1}),
        ),
        (
            "/api/v1/library?summary=true&q=two",
            json!({"total": 1, "tv": 1, "movies": 0}),
        ),
        (
            "/api/v1/transfers?summary=true",
            json!({"total": 7, "active": 4, "download_rate_bps": 100, "upload_rate_bps": 100}),
        ),
        (
            "/api/v1/transfers?summary=true&attention=true",
            json!({
                "total": 7, "active": 4, "download_rate_bps": 100, "upload_rate_bps": 100,
                "blocked": 4, "attention": [
                    {"info_hash":"3","name":"Three","state":"Stalled","backend":"qbittorrent",
                        "num_seeds":0,"num_leechs":2},
                    {"info_hash":"5","name":"Five","state":"Error","backend":"qbittorrent",
                        "missing_files":true},
                    {"info_hash":"6","name":"Six","state":"Stalled","backend":"qbittorrent",
                        "tracker_error":true}
                ]
            }),
        ),
        (
            "/api/v1/transfers?summary=true&attention=true&q=seven",
            json!({
                "total": 1, "active": 0, "download_rate_bps": 0, "upload_rate_bps": 0,
                "blocked": 1, "attention": [
                    {"info_hash":"7","name":"Seven","state":"Error","backend":"usenet"}
                ]
            }),
        ),
        (
            "/api/v1/transfers?summary=true&state=downloading&limit=1",
            json!({"total": 3, "active": 3, "download_rate_bps": 100, "upload_rate_bps": 29}),
        ),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        // Allow 128 bytes per extra preview in the three-row response.
        let previews = expected["attention"].as_array().map_or(0, Vec::len);
        let limit = 256 + 128 * previews.saturating_sub(1);
        let bytes = axum::body::to_bytes(response.into_body(), limit)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            expected,
            "{uri}"
        );
    }
}

#[tokio::test]
async fn home_frames_add_titles_progress_and_the_soonest_arrivals() {
    let tc = TestControl::with_cfg(MonarrConfig::default());
    let signed = "/api/v1/artwork/two?exp=9999999999&sig=good";
    let mut show = make_catalog_item("stuck", "tv", "Glass Harbor", 2024, None, "/tv");
    show.metadata_json = json!({ "poster_url": signed });
    let mut film = make_catalog_item("eta-60", "movie", "Night Ferry", 2024, None, "/movies");
    film.metadata_json = json!({ "poster_url": "/api/v1/artwork/unsigned" });
    *tc.library.write().await = vec![show, film];
    let mut stuck = make_transfer("stuck", "Glass.Harbor.S01E04.WEB", None, &[], "error", None);
    stuck.progress = 0.62;
    stuck.instance_id = "archive".into();
    let mut transfers = vec![
        stuck,
        make_transfer("done", "Done", None, &[], "seeding", None),
    ];
    for (eta, progress) in [
        (Some(300), 0.1),
        (None, 0.2),
        (Some(60), 0.5),
        // The client's value for "no estimate" must not read as 100 days.
        (Some(8_640_000), 0.9),
        (Some(900), 0.3),
        (Some(1200), 0.3),
        (Some(1500), 0.3),
        (Some(2000), 0.3),
        (Some(2001), 0.3),
        (Some(2002), 0.3),
        (Some(2003), 0.3),
        (Some(2004), 0.3),
        (Some(2005), 0.3),
    ] {
        let hash = format!("eta-{}", eta.unwrap_or_default());
        let mut t = make_transfer(&hash, "Some.Release", None, &[], "downloading", None);
        (t.eta_secs, t.progress) = (eta, progress);
        transfers.push(t);
    }
    *tc.transfers.write().await = transfers;
    let app = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::new(tc),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let uri = "/api/v1/transfers?summary=true&attention=true&frames=true";
    let response = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body["attention"],
        json!([{
            "info_hash": "stuck", "name": "Glass.Harbor.S01E04.WEB", "state": "Error",
            "backend": "qbittorrent", "progress": 0.62, "is_private": true, "instance_id":"archive",
            "title": "Glass Harbor", "item_id": "stuck", "item_kind": "tv",
            "part": "S01E04", "poster_url": signed,
        }])
    );
    assert!(body["client_counts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["instance_id"] == "archive" && c["total"] == 1 && c["blocked"] == 1));
    let arriving = body["arriving"].as_array().unwrap();
    let order: Vec<_> = arriving.iter().map(|t| t["info_hash"].as_str()).collect();
    assert_eq!(
        order,
        [
            "eta-60",
            "eta-300",
            "eta-900",
            "eta-1200",
            "eta-1500",
            "eta-2000",
            "eta-2001",
            "eta-2002",
            "eta-2003",
            "eta-2004",
            "eta-2005",
            "eta-8640000"
        ]
        .map(Some)
    );
    assert_eq!(body["arriving_total"], 13);
    assert_eq!(
        arriving[0],
        json!({
            "info_hash": "eta-60", "name": "Some.Release", "title": "Night Ferry",
            "progress": 0.5, "eta_secs": 60, "backend": "qbittorrent",
        }),
        "an unsigned picture link must not leave the server"
    );
    assert_eq!(arriving[11]["eta_secs"], Value::Null);
}

#[tokio::test]
async fn wall_lists_every_transfer_once_with_its_title_state_and_place() {
    let tc = TestControl::with_cfg(MonarrConfig::default());
    *tc.library.write().await = vec![make_catalog_item(
        "aa",
        "tv",
        "Glass Harbor",
        2024,
        None,
        "/tv",
    )];
    let mut coming = make_transfer(
        "AA",
        "Glass.Harbor.S01E04.WEB",
        None,
        &[],
        "downloading",
        None,
    );
    (coming.progress, coming.eta_secs) = (0.25, Some(90));
    let mut lost = make_transfer("bb", "Some.Release", None, &[], "error", Some("t.example"));
    lost.client_state = Some("missingFiles".into());
    let mut stuck = make_transfer("cc", "Other.Release", None, &[], "downloading", None);
    (stuck.progress, stuck.eta_secs) = (0.0, Some(8_640_000));
    stuck.client_state = Some("stalledDL".into());
    *tc.transfers.write().await = vec![coming, lost, stuck];
    let control: Arc<dyn ControlPlane> = Arc::new(tc);
    let router = |cfg: WebConfig| {
        build_router(
            WebAppState {
                cfg,
                control: Arc::clone(&control),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        )
    };
    let get = || {
        Request::builder()
            .uri("/api/v1/transfers/wall")
            .body(Body::empty())
            .unwrap()
    };
    let response = router(WebConfig::default()).oneshot(get()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["titles"][0]["title"], "Glass Harbor");
    assert_eq!(body["sheet"]["columns"], 1);
    let rows = body["transfers"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    // The hash's case differs between the client and the library link.
    assert_eq!(rows[0]["title"], 0);
    assert_eq!(rows[0]["part"], "S01E04");
    assert_eq!(rows[0]["progress"], 0.25);
    assert_eq!(rows[0]["eta_secs"], 90);
    assert!(rows[0].get("name").is_none());
    assert_eq!(rows[1]["name"], "Some.Release");
    assert_eq!(rows[1]["state"], "error");
    assert_eq!(rows[1]["missing_files"], true);
    assert_eq!(rows[2]["stalled"], true);
    assert!(rows[2].get("eta_secs").is_none());

    let locked = WebConfig {
        auth_token: Some(SecretString::new("secret-token")),
        ..WebConfig::default()
    };
    let refused = router(locked).oneshot(get()).await.unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn arr_discover_port_indexers_sync_and_library_endpoints_work_with_auth() {
    let tc = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    *tc.library.write().await = vec![
        make_catalog_item(
            "1",
            "tv",
            "Severance",
            2022,
            Some("tt11280740"),
            "/data/tv/Severance",
        ),
        make_catalog_item(
            "2",
            "movie",
            "Dune",
            2021,
            Some("tt1160419"),
            "/data/movies/Dune",
        ),
        make_catalog_item(
            "3",
            "movie",
            "Dune: Part Two",
            2024,
            Some("tt15239678"),
            "/data/movies/Dune2",
        ),
        make_catalog_item(
            "4",
            "music",
            "Random Access Memories",
            2013,
            None,
            "/data/music/DaftPunk",
        ),
    ];

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("arr-secret")),
                ..Default::default()
            },
            control: tc,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // Unauthenticated calls return 401.
    for (method, uri) in [
        ("GET", "/api/v1/arr/discover"),
        ("GET", "/api/v1/library?summary=true"),
        ("GET", "/api/v1/transfers?summary=true"),
        ("POST", "/api/v1/arr/port"),
        ("POST", "/api/v1/indexers/sync"),
        ("POST", "/api/v1/library/discover"),
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
    }

    // GET /api/v1/arr/discover
    let r_disc = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/arr/discover")
                .header(header::AUTHORIZATION, "Bearer arr-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_disc.status(), StatusCode::OK);
    let v_disc: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_disc.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v_disc["detected_count"], 2);

    // POST /api/v1/arr/port with empty body falls back to {}
    let r_port_empty = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/arr/port")
                .header(header::AUTHORIZATION, "Bearer arr-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_port_empty.status(), StatusCode::OK);
    let v_port: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_port_empty.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v_port["dry_run"], false);

    // POST /api/v1/indexers/sync
    let r_sync = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/indexers/sync")
                .header(header::AUTHORIZATION, "Bearer arr-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_sync.status(), StatusCode::OK);
    let v_sync: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_sync.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v_sync["synced_count"], 2);

    // POST /api/v1/library/discover with empty body and with JSON body
    let r_lib_empty = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/library/discover")
                .header(header::AUTHORIZATION, "Bearer arr-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_lib_empty.status(), StatusCode::OK);

    let r_lib_body = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/library/discover")
                .header(header::AUTHORIZATION, "Bearer arr-secret")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"roots":["/data/Library"],"dry_run":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_lib_body.status(), StatusCode::OK);
    let v_lib_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_lib_body.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v_lib_body["req"]["dry_run"], true);

    // GET /api/v1/library unpaginated includes total
    let r_lib_all = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/library")
                .header(header::AUTHORIZATION, "Bearer arr-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_lib_all.status(), StatusCode::OK);
    let v_lib_all: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_lib_all.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v_lib_all["total"], 4);
    assert_eq!(v_lib_all["items"].as_array().unwrap().len(), 4);
    assert!(v_lib_all.get("offset").is_none());

    // GET /api/v1/library?kind=movie&q=dune&offset=1&limit=1
    let r_lib_page = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/library?kind=movie&q=DUNE&offset=1&limit=1")
                .header(header::AUTHORIZATION, "Bearer arr-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_lib_page.status(), StatusCode::OK);
    let v_lib_page: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_lib_page.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v_lib_page["total"], 2);
    assert_eq!(v_lib_page["offset"], 1);
    assert_eq!(v_lib_page["limit"], 1);
    assert_eq!(v_lib_page["items"].as_array().unwrap().len(), 1);
    assert_eq!(v_lib_page["items"][0]["title"], "Dune: Part Two");
}

#[tokio::test]
async fn transition_endpoints_enforce_auth_and_lifecycle() {
    let tc = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("tx-secret")),
                ..Default::default()
            },
            control: tc,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    for (method, uri) in [
        ("GET", "/api/v1/transition/status"),
        ("POST", "/api/v1/transition/discover"),
        ("POST", "/api/v1/transition/secrets"),
        ("POST", "/api/v1/transition/shadow"),
        ("POST", "/api/v1/transition/parity"),
        ("POST", "/api/v1/transition/cutover"),
        ("POST", "/api/v1/transition/rollback"),
        ("GET", "/api/v1/transition/artifacts"),
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
    }

    let r_st = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/transition/status")
                .header(header::AUTHORIZATION, "Bearer tx-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_st.status(), StatusCode::OK);

    let r_cut = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/transition/cutover")
                .header(header::AUTHORIZATION, "Bearer tx-secret")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"domains":["tv","movies"],"dry_run":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_cut.status(), StatusCode::OK);
    let v_cut: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_cut.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v_cut["dry_run"], true);
}

#[tokio::test]
async fn ecosystem_provenance_and_ops_endpoints_enforce_auth_and_respond() {
    struct EcoControl;
    #[async_trait]
    impl ControlPlane for EcoControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn ecosystem_overview(&self) -> Result<Value> {
            Ok(json!({ "total_modules": 26, "archetypes": [] }))
        }
        async fn library_item_provenance(&self, item_id: &str) -> Result<Value> {
            Ok(
                json!({ "item": { "id": item_id }, "overall_safety": { "safe_to_delete_file": false } }),
            )
        }
        async fn list_policy_bundles(&self) -> Result<Value> {
            Ok(json!([{ "spec": { "id": "trash-uhd-remux" } }]))
        }
        async fn list_requests(&self) -> Result<Value> {
            Ok(json!([]))
        }
        async fn livetv_m3u(&self) -> Result<String> {
            Ok("#EXTM3U\n".into())
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(monarr_core::SecretString::new("eco-tok")),
                ..Default::default()
            },
            control: Arc::new(EcoControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // Unauthorized rejected.
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/ecosystem")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Authorized succeeds across ecosystem, provenance, policy, requests, and m3u.
    for (uri, expected_status) in [
        ("/api/v1/ecosystem", StatusCode::OK),
        ("/api/v1/library/mov-1/provenance", StatusCode::OK),
        ("/api/v1/policy/bundles", StatusCode::OK),
        ("/api/v1/requests", StatusCode::OK),
        ("/api/v1/livetv/playlist.m3u", StatusCode::OK),
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer eco-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), expected_status, "failed on {uri}");
    }
}

#[tokio::test]
async fn postops_and_ops_execution_endpoints_enforce_auth_and_delegate() {
    struct ExecControl;
    #[async_trait]
    impl ControlPlane for ExecControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn execute_transcode_job(&self, req: Value) -> Result<Value> {
            Ok(
                json!({ "executed": true, "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true) }),
            )
        }
        async fn run_integrity_check_detailed(
            &self,
            limit: Option<usize>,
            _time_budget_ms: Option<u64>,
            use_ffprobe: bool,
            include_sha256: bool,
        ) -> Result<Value> {
            Ok(
                json!({ "detailed": true, "limit": limit, "use_ffprobe": use_ffprobe, "include_sha256": include_sha256 }),
            )
        }
        async fn sync_collections_to_plex(&self, req: Value) -> Result<Value> {
            Ok(
                json!({ "synced": true, "dry_run": req.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true) }),
            )
        }
        async fn seerr_redeem_invite(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "code": req.get("code").and_then(Value::as_str).unwrap_or(""),
                "username": req.get("username").and_then(Value::as_str),
                "email": req.get("email").and_then(Value::as_str),
            }))
        }
        async fn livetv_import_m3u(&self, m3u: &str) -> Result<Value> {
            Ok(json!({ "imported_count": 1, "bytes": m3u.len() }))
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(monarr_core::SecretString::new("exec-tok")),
                ..Default::default()
            },
            control: Arc::new(ExecControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/transcode/execute")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"dry_run":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    for (uri, payload, expected_key) in [
        (
            "/api/v1/transcode/execute",
            r##"{"dry_run":true}"##,
            "executed",
        ),
        (
            "/api/v1/integrity/scan",
            r##"{"detailed":true,"use_ffprobe":false,"limit":5}"##,
            "detailed",
        ),
        (
            "/api/v1/collections/sync-plex",
            r##"{"dry_run":true}"##,
            "synced",
        ),
        (
            "/api/v1/invites/redeem",
            r##"{"code":"INV-1","username":"alice","email":"a@b.c"}"##,
            "username",
        ),
        (
            "/api/v1/livetv/import-m3u",
            r##"{"m3u":"#EXTM3U\n"}"##,
            "imported_count",
        ),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer exec-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "failed POST on {uri}");
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            v.get(expected_key).is_some(),
            "missing {expected_key} on {uri}: {v}"
        );
    }

    // Retired /api/v1/hunt/run returns 410 Gone with Deprecation: true.
    let hunt_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/hunt/run")
                .header(header::AUTHORIZATION, "Bearer exec-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"execute_searches":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hunt_resp.status(), StatusCode::GONE);
    assert_eq!(
        hunt_resp
            .headers()
            .get("deprecation")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
}

#[tokio::test]
async fn sonarr_radarr_fidelity_endpoints_and_ui_smoke() {
    struct ArrFidelityControl;
    #[async_trait]
    impl ControlPlane for ArrFidelityControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn tv_series_detail(&self, item_id: &str) -> Result<Value> {
            Ok(json!({ "item": { "id": item_id, "kind": "tv" }, "seasons": [] }))
        }
        async fn tv_apply_monitoring(&self, item_id: &str, monitor_type: &str) -> Result<Value> {
            Ok(json!({ "item_id": item_id, "monitor_type": monitor_type, "updated_episodes": 3 }))
        }
        async fn library_node_monitor(
            &self,
            item_id: &str,
            node_id: &str,
            monitored: bool,
        ) -> Result<Value> {
            Ok(json!({ "id": node_id, "catalog_item_id": item_id, "monitored": monitored }))
        }
        async fn movie_detail(&self, item_id: &str) -> Result<Value> {
            Ok(json!({ "item": { "id": item_id, "kind": "movie" }, "available_now": true }))
        }
        async fn movie_collections_list(&self) -> Result<Value> {
            Ok(json!([{ "id": "col-1", "title": "Dune Collection", "tmdb_id": 726871 }]))
        }
        async fn interactive_search(&self, item_id: &str, req: Value) -> Result<Value> {
            assert_ne!(item_id, "never-search");
            assert_ne!(item_id, "__explain__");
            Ok(
                json!({ "item": { "id": item_id }, "req": req, "results": [], "total_results": 0, "approved_count": 0 }),
            )
        }
        async fn wanted_missing(&self, kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!({
                "kind": kind,
                "count": 2,
                "items": [
                    { "kind": "tv", "series_title": "Andor", "episode_title": "Kassa", "quality_profile": "WEB-2160p" },
                    { "kind": "tv", "series_title": "Severance", "episode_title": "Half Loop", "quality_profile": "WEB-2160p" },
                ]
            }))
        }
        async fn wanted_cutoff(&self, kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!({ "kind": kind, "count": 2, "items": [] }))
        }
        async fn storage_stats(&self) -> Result<Value> {
            Ok(json!({
                "stats": {
                    "total_files": 16867,
                    "unique_inodes": 15200,
                    "shared_hardlink_files": 3334,
                    "total_bytes": 1000000,
                    "unique_bytes": 800000,
                    "saved_bytes": 200000
                }
            }))
        }
        async fn storage_scan(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "files_indexed": 16867,
                "req": req,
            }))
        }
        async fn activity_queue(&self) -> Result<Value> {
            Ok(json!({ "count": 1, "items": [] }))
        }
        async fn activity_history(&self, item_id: Option<&str>, limit: usize) -> Result<Value> {
            Ok(json!([{ "item_id": item_id, "limit": limit }]))
        }
        async fn blocklist_list(&self, item_id: Option<&str>) -> Result<Value> {
            Ok(json!([{ "id": "bl-1", "catalog_item_id": item_id }]))
        }
        async fn blocklist_remove(&self, id: &str) -> Result<Value> {
            Ok(json!({ "deleted": 1, "id": id }))
        }
        async fn calendar_events(
            &self,
            _start: Option<&str>,
            _end: Option<&str>,
            include_unmonitored: bool,
            _horizon_overlay: Option<&str>,
        ) -> Result<Value> {
            Ok(
                json!({ "include_unmonitored": include_unmonitored, "count": 1, "items": [{ "event_type": "episode_air" }] }),
            )
        }
        async fn rename_preview(&self, item_id: &str) -> Result<Value> {
            Ok(json!({ "catalog_item_id": item_id, "count": 0, "items": [] }))
        }
        async fn rename_apply(&self, item_id: &str, dry_run: bool) -> Result<Value> {
            Ok(
                json!({ "catalog_item_id": item_id, "dry_run": dry_run, "renamed": [], "skipped": [] }),
            )
        }
        async fn quality_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!([{ "name": "WEB-2160p" }]))
        }
        async fn quality_profile_upsert(&self, req: Value) -> Result<Value> {
            Ok(req)
        }
        async fn custom_formats_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!([{ "name": "DV" }]))
        }
        async fn custom_format_upsert(&self, req: Value) -> Result<Value> {
            Ok(req)
        }
        async fn delay_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!([]))
        }
        async fn release_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!([]))
        }
        async fn naming_config_get(&self, kind: MediaKind) -> Result<Value> {
            Ok(json!({ "kind": kind.as_str(), "renameEpisodes": true }))
        }
        async fn naming_config_set(&self, _kind: MediaKind, req: Value) -> Result<Value> {
            Ok(req)
        }
        async fn horizon_status(&self) -> Result<Value> {
            Ok(json!({ "module": "horizon", "stats": { "open_conflicts": 1 } }))
        }
        async fn horizon_next(&self, query: Value) -> Result<Value> {
            Ok(
                json!({ "total": 1, "count": 1, "query": query, "items": [{ "title": "Severance", "milestone": "episode_air" }] }),
            )
        }
        async fn horizon_recent(&self, query: Value) -> Result<Value> {
            Ok(
                json!({ "total": 1, "count": 1, "query": query, "items": [{ "title": "Harry Potter", "kind": "tv" }], "available_networks": ["HBO"], "available_genres": ["Fantasy"] }),
            )
        }
        async fn horizon_premieres(&self, query: Value) -> Result<Value> {
            Ok(json!({
                "month": query.get("month").and_then(|v| v.as_str()).unwrap_or("2026-12"),
                "month_label": "December 2026",
                "prev_month": "2026-11",
                "next_month": "2027-01",
                "new_tv": [{ "title": "Trinity", "kind": "tv" }],
                "returning_tv": [{ "title": "Bad Monkey", "kind": "tv" }],
                "movies": [],
                "available_networks": ["Netflix"],
                "available_genres": ["Drama"]
            }))
        }
        async fn horizon_conflicts(&self, status: Option<&str>, _limit: usize) -> Result<Value> {
            Ok(
                json!({ "count": 1, "status": status, "items": [{ "id": "conf-1", "conflict_kind": "date_discrepancy" }] }),
            )
        }
        async fn youtube_status(&self) -> Result<Value> {
            Ok(json!({
                "module_enabled": true,
                "stats": { "channels_total": 2, "channels_enabled": 1, "videos_queued": 1 }
            }))
        }
        async fn youtube_channels_list(&self, query: Value) -> Result<Value> {
            Ok(json!({
                "total": 1,
                "count": 1,
                "query": query,
                "items": [{ "channel_id": "UC_TEST", "title": "Test Channel", "download_enabled": false }]
            }))
        }
        async fn youtube_channels_bulk_select(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "updated": req.get("channel_ids").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
                "download_enabled": req.get("download_enabled").and_then(|v| v.as_bool()).unwrap_or(false),
            }))
        }
        async fn youtube_video_grab(&self, req: Value) -> Result<Value> {
            Ok(json!({ "queued": true, "req": req }))
        }
        async fn youtube_oauth_web_callback(&self, code: &str, state: &str) -> Result<Value> {
            if state == "valid-state" && code == "auth-code" {
                Ok(json!({ "status": "connected", "account": { "account_label": "Demo Account" } }))
            } else {
                Err(MonarrError::Policy("invalid OAuth state".into()))
            }
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("arr-fid-tok")),
                ..Default::default()
            },
            control: Arc::new(ArrFidelityControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // Unauthorized rejected on new Sonarr/Radarr routes.
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/tv/tv-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Dashboard HTML contains the new modular Sonarr/Radarr shell, auth gate, palette, and drawer.
    let ui = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(ui.status(), StatusCode::OK);
    assert_eq!(
        ui.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    let html = String::from_utf8(
        axum::body::to_bytes(ui.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    for needle in [
        r#"id="app""#,
        r#"id="monarr-boot-splash""#,
        "/assets/monarr-ui.css?v=",
        "/assets/monarr-boot.js?v=",
        "/assets/globe.js?v=",
        "Monarr",
    ] {
        assert!(html.contains(needle), "dashboard missing {needle}");
    }
    assert!(!html.contains("__CSS_V__"));
    assert!(!html.contains("__BOOT_V__"));
    assert!(!html.contains("__GLOBE_V__"));
    assert!(!html.contains("/*__MONARR_CSS__*/"));
    assert!(!html.contains("/*__MONARR_JS__*/"));

    // Paginated & filtered Wanted endpoint works cleanly.
    let r_wanted_page = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/wanted/missing?kind=tv&q=andor&offset=0&limit=1")
                .header(header::AUTHORIZATION, "Bearer arr-fid-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_wanted_page.status(), StatusCode::OK);
    let wp: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_wanted_page.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(wp["total"], 1);
    assert_eq!(wp["count"], 1);
    assert_eq!(wp["items"][0]["series_title"], "Andor");

    // Scoring explain requires auth and includes sonarr_parse & radarr_parse.
    let explain_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/scoring/explain")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(explain_unauth.status(), StatusCode::UNAUTHORIZED);

    let explain = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/scoring/explain?title=Severance.S02E01.2160p.WEB-DL.DDP5.1.Atmos.DV.H.265-NTb")
                .header(header::AUTHORIZATION, "Bearer arr-fid-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(explain.status(), StatusCode::OK);
    let exp_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(explain.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(exp_v["sonarr_parse"].is_object());
    assert!(exp_v["radarr_parse"].is_object());

    assert_eq!(exp_v["simulation"]["kind"], "tv");
    for (query, code) in [
        (
            "title=Example.2024.720p&kind=movie&item_id=never-search",
            StatusCode::OK,
        ),
        (
            "title=Example.S02E01&profile=unknown-profile",
            StatusCode::BAD_REQUEST,
        ),
        ("title=%20", StatusCode::BAD_REQUEST),
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/scoring/explain?{query}"))
                    .header(header::AUTHORIZATION, "Bearer arr-fid-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), code);
    }

    // All new GET routes return 200 OK.
    for uri in [
        "/api/v1/tv/tv-1",
        "/api/v1/movies/mv-1",
        "/api/v1/movies/collections",
        "/api/v1/wanted/missing?kind=tv",
        "/api/v1/wanted/cutoff?kind=movie",
        "/api/v1/activity/queue",
        "/api/v1/activity/history?limit=10",
        "/api/v1/activity/blocklist",
        "/api/v1/library/tv-1/rename-preview",
        "/api/v1/profiles/quality?kind=tv",
        "/api/v1/profiles/custom-formats?kind=tv",
        "/api/v1/profiles/delay?kind=tv",
        "/api/v1/profiles/release?kind=tv",
        "/api/v1/naming/tv",
        "/api/v1/calendar?include_unmonitored=true",
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer arr-fid-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "failed GET {uri}");
    }

    // POST /api/v1/library/{id}/rename-apply defaults dry_run = true with empty body.
    let r_rename = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/library/tv-1/rename-apply")
                .header(header::AUTHORIZATION, "Bearer arr-fid-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_rename.status(), StatusCode::OK);
    let v_rename: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_rename.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v_rename["dry_run"], true);

    // Mutations: POST /monitor, PATCH /nodes/{node_id}, POST /interactive-search, PUT /naming/tv, DELETE /blocklist/{id}.
    for (method, uri, body_json) in [
        (
            "POST",
            "/api/v1/tv/tv-1/monitor",
            r#"{"monitor_type":"pilot"}"#,
        ),
        (
            "PATCH",
            "/api/v1/library/tv-1/nodes/ep-1",
            r#"{"monitored":false}"#,
        ),
        (
            "POST",
            "/api/v1/library/tv-1/interactive-search",
            r#"{"season":1}"#,
        ),
        ("PUT", "/api/v1/naming/tv", r#"{"renameEpisodes":true}"#),
        ("PATCH", "/api/v1/naming/tv", r#"{"renameEpisodes":false}"#),
        ("PATCH", "/api/v1/naming/movie", r#"{"renameMovies":true}"#),
        ("DELETE", "/api/v1/activity/blocklist/bl-1", ""),
    ] {
        let req_b = if body_json.is_empty() {
            Body::empty()
        } else {
            Body::from(body_json)
        };
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer arr-fid-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(req_b)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "failed {method} {uri}");
    }
}

#[tokio::test]
async fn local_lan_auth_bypass_allows_direct_lan_and_blocks_external_or_proxied() {
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("lan-secret")),
                auth_bypass_local_lan: true,
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let lan_ip: SocketAddr = "192.168.1.50:55555".parse().unwrap();
    let lan_mapped: SocketAddr = "[::ffff:192.168.1.50]:55555".parse().unwrap();
    let ext_ip: SocketAddr = "203.0.113.9:55555".parse().unwrap();

    // Direct RFC1918 LAN peer -> 200 OK without Authorization header.
    let r_lan = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .extension(ConnectInfo(lan_ip))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_lan.status(), StatusCode::OK);

    // IPv4-mapped IPv6 RFC1918 peer -> 200 OK without Authorization header.
    let r_mapped = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .extension(ConnectInfo(lan_mapped))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_mapped.status(), StatusCode::OK);

    // LAN peer with X-Forwarded-For proxy header -> 401 Unauthorized.
    let r_proxied = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .header("x-forwarded-for", "203.0.113.9")
                .extension(ConnectInfo(lan_ip))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_proxied.status(), StatusCode::UNAUTHORIZED);

    // External IP without token -> 401 Unauthorized.
    let r_ext = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .extension(ConnectInfo(ext_ip))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ext.status(), StatusCode::UNAUTHORIZED);

    // Spoofed internal header from external IP -> 401 Unauthorized.
    let r_spoof = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .header(INTERNAL_LAN_BYPASS_HEADER, LAN_BYPASS_NONCE.as_str())
                .extension(ConnectInfo(ext_ip))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_spoof.status(), StatusCode::UNAUTHORIZED);

    // External IP with valid Bearer token -> 200 OK.
    let r_ext_auth = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .header(header::AUTHORIZATION, "Bearer lan-secret")
                .extension(ConnectInfo(ext_ip))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ext_auth.status(), StatusCode::OK);
}

#[tokio::test]
async fn horizon_endpoints_require_auth_and_return_next_and_conflicts() {
    struct HorizonMockControl;
    #[async_trait]
    impl ControlPlane for HorizonMockControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("noop".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn horizon_next(&self, query: Value) -> Result<Value> {
            Ok(
                json!({ "total": 1, "count": 1, "query": query, "items": [{ "title": "Severance", "milestone": "episode_air" }] }),
            )
        }
        async fn horizon_recent(&self, query: Value) -> Result<Value> {
            Ok(
                json!({ "total": 1, "count": 1, "query": query, "items": [{ "title": "Harry Potter", "kind": "tv" }], "available_networks": ["HBO"], "available_genres": ["Fantasy"] }),
            )
        }
        async fn horizon_premieres(&self, query: Value) -> Result<Value> {
            Ok(json!({
                "month": query.get("month").and_then(|v| v.as_str()).unwrap_or("2026-12"),
                "month_label": "December 2026",
                "prev_month": "2026-11",
                "next_month": "2027-01",
                "new_tv": [{ "title": "Trinity", "kind": "tv" }],
                "returning_tv": [{ "title": "Bad Monkey", "kind": "tv" }],
                "movies": [],
                "available_networks": ["Netflix"],
                "available_genres": ["Drama"]
            }))
        }
        async fn horizon_conflicts(&self, status: Option<&str>, _limit: usize) -> Result<Value> {
            Ok(
                json!({ "count": 1, "status": status, "items": [{ "id": "conf-1", "conflict_kind": "date_discrepancy" }] }),
            )
        }
        async fn youtube_status(&self) -> Result<Value> {
            Ok(json!({
                "module_enabled": true,
                "stats": { "channels_total": 2, "channels_enabled": 1, "videos_queued": 1 }
            }))
        }
        async fn youtube_channels_list(&self, query: Value) -> Result<Value> {
            Ok(json!({
                "total": 1,
                "count": 1,
                "query": query,
                "items": [{ "channel_id": "UC_TEST", "title": "Test Channel", "download_enabled": false }]
            }))
        }
        async fn youtube_channels_bulk_select(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "updated": req.get("channel_ids").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
                "download_enabled": req.get("download_enabled").and_then(|v| v.as_bool()).unwrap_or(false),
            }))
        }
        async fn youtube_video_grab(&self, req: Value) -> Result<Value> {
            Ok(json!({ "queued": true, "req": req }))
        }
        async fn youtube_oauth_web_callback(&self, code: &str, state: &str) -> Result<Value> {
            if state == "valid-state" && code == "auth-code" {
                Ok(json!({ "status": "connected", "account": { "account_label": "Demo Account" } }))
            } else {
                Err(MonarrError::Policy("invalid OAuth state".into()))
            }
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("dop-secret")),
                ..Default::default()
            },
            control: Arc::new(HorizonMockControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let r_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/horizon/next")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

    let r_next = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/horizon/next?kind=tv")
                .header(header::AUTHORIZATION, "Bearer dop-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_next.status(), StatusCode::OK);
    let next_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_next.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(next_body["items"][0]["title"], "Severance");
    assert_eq!(next_body["query"]["kind"], "tv");

    let r_conf = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/horizon/conflicts?status=open")
                .header(header::AUTHORIZATION, "Bearer dop-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_conf.status(), StatusCode::OK);
    let conf_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_conf.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(conf_body["items"][0]["id"], "conf-1");

    let r_rec = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/horizon/recent?kind=tv")
                .header(header::AUTHORIZATION, "Bearer dop-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_rec.status(), StatusCode::OK);
    let rec_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_rec.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(rec_body["items"][0]["title"], "Harry Potter");

    let r_rec_pk = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/horizon/recent?kind=tv&premiere_kind=series_premiere")
                .header(header::AUTHORIZATION, "Bearer dop-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_rec_pk.status(), StatusCode::OK);
    let rec_pk_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_rec_pk.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(rec_pk_body["query"]["premiere_kind"], "series_premiere");

    let r_prem = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/horizon/premieres?month=2026-12")
                .header(header::AUTHORIZATION, "Bearer dop-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_prem.status(), StatusCode::OK);
    let prem_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_prem.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(prem_body["new_tv"][0]["title"], "Trinity");
    assert_eq!(prem_body["returning_tv"][0]["title"], "Bad Monkey");
}

#[tokio::test]
async fn storage_stats_and_scan_routes_honor_auth() {
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("store-tok")),
                auth_bypass_local_lan: false,
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/storage/stats")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let stats_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/storage/stats")
                .header(header::AUTHORIZATION, "Bearer store-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // Default TestControl does not override storage_stats -> 503 ModuleUnavailable.
    assert_eq!(stats_res.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Authorized POST with empty body parses cleanly.
    let scan_res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/storage/scan")
                .header(header::AUTHORIZATION, "Bearer store-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(scan_res.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn wanted_unreleased_and_library_availability_filter_work() {
    struct AvailMockControl {
        movies: Vec<CatalogItem>,
    }
    #[async_trait]
    impl ControlPlane for AvailMockControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
            Ok(self.movies.clone())
        }
        async fn wanted_unreleased(
            &self,
            _kind: Option<MediaKind>,
            stage: Option<&str>,
        ) -> Result<Value> {
            let items = if stage == Some("in_cinemas") {
                vec![
                    json!({ "kind": "movie", "title": "Theater Film", "availability_state": "in_cinemas" }),
                ]
            } else {
                vec![
                    json!({ "kind": "movie", "title": "Theater Film", "availability_state": "in_cinemas" }),
                    json!({ "kind": "tv", "series_title": "Future Show", "title": "Ep", "availability_state": "upcoming" }),
                ]
            };
            Ok(json!({
                "count": items.len(),
                "stage_counts": { "in_cinemas": 1, "upcoming": 1, "tba": 0, "total": 2 },
                "items": items,
            }))
        }
    }

    let now = chrono::Utc::now();
    let make_movie =
        |id: &str, title: &str, status: &str, monitored: bool, meta: Value| CatalogItem {
            id: id.into(),
            kind: MediaKind::Movie,
            title: title.into(),
            year: Some(2026),
            external_id: None,
            monitored,
            quality_profile: "default".into(),
            root_path: std::path::PathBuf::from("/movies"),
            status: status.into(),
            metadata_json: meta,
            created_at: now,
            updated_at: now,
        };
    let movies = vec![
        make_movie("m1", "On Disk Movie", "available", true, json!({})),
        make_movie(
            "m2",
            "Released Missing",
            "wanted",
            true,
            json!({
                "status": "released",
                "minimum_availability": "released",
                "digital_release": (now - chrono::Duration::days(10)).to_rfc3339(),
            }),
        ),
        make_movie(
            "m3",
            "In Cinemas Only",
            "wanted",
            true,
            json!({
                "status": "inCinemas",
                "minimum_availability": "released",
                "in_cinemas": (now - chrono::Duration::days(5)).to_rfc3339(),
                "digital_release": (now + chrono::Duration::days(30)).to_rfc3339(),
            }),
        ),
        make_movie(
            "m4",
            "Upcoming Movie",
            "wanted",
            true,
            json!({
                "status": "announced",
                "minimum_availability": "released",
                "in_cinemas": (now + chrono::Duration::days(60)).to_rfc3339(),
            }),
        ),
        make_movie("m5", "Unmonitored Movie", "wanted", false, json!({})),
        make_movie(
            "fs:movie:kungfu",
            "Kung Fu Panda",
            "wanted",
            true,
            json!({ "source_app": "filesystem", "file_count": 0 }),
        ),
    ];

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("avail-tok")),
                auth_bypass_local_lan: false,
                ..Default::default()
            },
            control: Arc::new(AvailMockControl { movies }),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let r_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/wanted/unreleased")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

    let r_unrel = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/wanted/unreleased?stage=in_cinemas&limit=10&offset=0")
                .header(header::AUTHORIZATION, "Bearer avail-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unrel.status(), StatusCode::OK);
    let unrel_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_unrel.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unrel_body["total"], 1);
    assert_eq!(unrel_body["stage_counts"]["total"], 2);
    assert_eq!(unrel_body["items"][0]["availability_state"], "in_cinemas");

    for (filter, expected_total, expected_state) in [
        ("in_cinemas", 1usize, "in_cinemas"),
        ("unreleased", 2usize, "in_cinemas"),
        ("tba", 0usize, ""),
        ("missing_released", 1usize, "missing_released"),
        ("on_disk", 1usize, "on_disk"),
    ] {
        let r_lib = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/v1/library?kind=movie&availability={filter}&limit=10"
                    ))
                    .header(header::AUTHORIZATION, "Bearer avail-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_lib.status(), StatusCode::OK);
        let lib_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_lib.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(lib_body["total"], expected_total, "filter={filter}");
        if expected_total > 0 {
            assert_eq!(
                lib_body["items"][0]["availability_state"], expected_state,
                "filter={filter}"
            );
        }
    }
}

#[test]
fn wasm_ui_bundle_and_csp_invariants_hold() {
    use flate2::read::GzDecoder;
    use std::io::Read as _;

    let total_gz = assets::MONARR_UI_WASM_GZ.len()
        + assets::MONARR_UI_JS_GZ.len()
        + assets::MONARR_UI_CSS_GZ.len()
        + assets::MONARR_BOOT_JS_GZ.len();
    assert!(
        total_gz <= 2_097_152,
        "combined gzipped WASM UI bundle ({total_gz} B) exceeds 2 MiB limit"
    );

    assert!(CONTENT_SECURITY_POLICY_VALUE.contains("default-src 'self'"));
    assert!(CONTENT_SECURITY_POLICY_VALUE.contains("script-src 'self' 'wasm-unsafe-eval'"));
    assert!(CONTENT_SECURITY_POLICY_VALUE.contains("media-src 'self' blob:"));
    assert!(CONTENT_SECURITY_POLICY_VALUE.contains("connect-src 'self'"));
    assert!(CONTENT_SECURITY_POLICY_VALUE.contains("manifest-src 'self'"));
    assert!(CONTENT_SECURITY_POLICY_VALUE.contains("object-src 'none'"));
    assert!(!CONTENT_SECURITY_POLICY_VALUE.contains("script-src 'self' 'unsafe-inline'"));

    let mut html = String::new();
    GzDecoder::new(assets::DASHBOARD_HTML_GZ)
        .read_to_string(&mut html)
        .unwrap();
    assert!(html.contains(r#"id="app""#));
    assert!(html.contains(r#"<link rel="manifest" href="/manifest.webmanifest" />"#));
    assert!(html.contains("/assets/monarr-ui.css?v="));
    assert!(html.contains("/assets/monarr-boot.js?v="));
    assert!(html.contains(r#"data-globe-src="/assets/globe.js?v="#));
    assert!(!html.contains(r#" src="/assets/globe.js"#));
    assert!(!html.contains(r#" href="/assets/globe.js"#));
    assert!(!html.contains("__CSS_V__"));
    assert!(!html.contains("__BOOT_V__"));
    assert!(!html.contains("__GLOBE_V__"));
    assert!(!html.contains("onclick="));
    assert!(!html.contains(".innerHTML"));
    // Verify no inline <script> body exists (every <script ...> immediately closes with </script>).
    let mut rest = html.as_str();
    while let Some(pos) = rest.find("<script") {
        let after = &rest[pos..];
        let gt = after.find('>').expect("script open tag closes");
        let after_gt = &after[gt + 1..];
        assert!(
            after_gt.starts_with("</script>"),
            "inline script body forbidden under strict CSP: {}",
            &after[..after.len().min(120)]
        );
        rest = &after_gt["</script>".len()..];
    }

    let mut css = String::new();
    GzDecoder::new(assets::MONARR_UI_CSS_GZ)
        .read_to_string(&mut css)
        .unwrap();
    assert!(css.contains(":root {") || css.contains(":root{"));
    assert_eq!(css.matches('{').count(), css.matches('}').count());
}

#[tokio::test]
async fn wasm_spa_routes_and_assets_serve_with_gzip_etag_and_csp() {
    let app = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    for route in [
        "/",
        "/overview",
        "/library/tv",
        "/calendar",
        "/schedule",
        "/requests",
        "/pipeline/transfers",
        "/globe",
        "/ops/guardian",
        "/settings/vault",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(route)
                    .header(header::ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "route={route}");
        let csp = resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(csp.contains("'wasm-unsafe-eval'"), "route={route}");
        assert!(csp.contains("media-src 'self' blob:"), "route={route}");
        assert!(
            !csp.contains("script-src 'self' 'unsafe-inline'"),
            "route={route}"
        );
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip"),
            "route={route}"
        );
    }

    let wasm_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/monarr-ui.wasm")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wasm_resp.status(), StatusCode::OK);
    assert_eq!(
        wasm_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/wasm")
    );
    assert_eq!(
        wasm_resp
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    let etag = wasm_resp
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    assert_eq!(etag, assets::MONARR_UI_WASM_ETAG);

    let not_mod = app
        .oneshot(
            Request::builder()
                .uri("/assets/monarr-ui.wasm")
                .header(header::IF_NONE_MATCH, &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn bt_control_routing_and_migration_endpoints_coexist_with_hash_routes() {
    let app = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let routing_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/transfers/routing")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(routing_resp.status(), StatusCode::OK);
    let routing_bytes = axum::body::to_bytes(routing_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let routing_json: Value = serde_json::from_slice(&routing_bytes).unwrap();
    assert_eq!(
        routing_json["tracker_routes"]["passthepopcorn.me"],
        "qbittorrent"
    );

    let inspect_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/transfers/deadbeef1234")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inspect_resp.status(), StatusCode::OK);
    let inspect_bytes = axum::body::to_bytes(inspect_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let inspect_json: Value = serde_json::from_slice(&inspect_bytes).unwrap();
    assert_eq!(inspect_json["info"]["info_hash"], "deadbeef1234");

    let mig_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/transfers/migrate")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "source_backend": "qbittorrent",
                        "target_backend": "transmission"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mig_resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn sonarr_compat_disabled_by_default_and_serves_v3_routes_with_apikey_when_enabled() {
    let disabled_app = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let r404 = disabled_app
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/system/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r404.status(), StatusCode::NOT_FOUND);

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("main-token")),
                enable_sonarr_compat: true,
                sonarr_compat_api_key: Some(SecretString::new("sonarr-shim-key")),
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let r_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/system/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

    for (uri, header_key) in [
        ("/sonarr/api", true),
        ("/sonarr/api/v3/system/status", true),
        ("/sonarr/api/v3/rootfolder", true),
        ("/sonarr/api/v3/rootFolder", true),
        ("/sonarr/api/v3/qualityprofile", true),
        ("/sonarr/api/v3/qualityProfile", true),
        ("/sonarr/api/v3/profile", true),
        ("/sonarr/api/v3/series", true),
        ("/sonarr/api/v3/series/", true),
        ("/sonarr/api/v3/episode?seriesId=15", true),
        ("/sonarr/api/v3/episodefile?seriesId=15", true),
        ("/sonarr/api/v3/episodeFile?seriesId=15", true),
        ("/sonarr/api/v3/queue?apikey=sonarr-shim-key", false),
        (
            "/sonarr/api/v3/wanted/missing?apikey=sonarr-shim-key",
            false,
        ),
    ] {
        let mut rb = Request::builder().uri(uri);
        if header_key {
            rb = rb.header("X-Api-Key", "sonarr-shim-key");
        }
        let resp = app
            .clone()
            .oneshot(rb.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "failed GET {uri}");
    }

    let put_series_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/sonarr/api/v3/series")
                .header("X-Api-Key", "sonarr-shim-key")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "id": 15, "monitored": true }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_series_resp.status(), StatusCode::OK);

    let ep_mon_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/sonarr/api/v3/episode/monitor")
                .header("X-Api-Key", "sonarr-shim-key")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "episodeIds": [101], "monitored": true }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ep_mon_resp.status(), StatusCode::OK);

    let cmd_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/sonarr/api/v3/command")
                .header("X-Api-Key", "sonarr-shim-key")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "name": "RssSync" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cmd_resp.status(), StatusCode::CREATED);
    let cmd_bytes = axum::body::to_bytes(cmd_resp.into_body(), 65536)
        .await
        .unwrap();
    let cmd_json: Value = serde_json::from_slice(&cmd_bytes).unwrap();
    assert_eq!(cmd_json["status"], "completed");

    let rss_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/tv/rss-sync?dry_run=true")
                .header(header::AUTHORIZATION, "Bearer main-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rss_resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn radarr_compat_disabled_by_default_and_serves_v3_routes_with_apikey_when_enabled() {
    let disabled_app = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let r404 = disabled_app
        .oneshot(
            Request::builder()
                .uri("/radarr/api/v3/system/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r404.status(), StatusCode::NOT_FOUND);

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("main-token")),
                enable_radarr_compat: true,
                radarr_compat_api_key: Some(SecretString::new("radarr-shim-key")),
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let r_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/radarr/api/v3/system/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

    for (uri, header_key) in [
        ("/radarr/api", true),
        ("/radarr/api/v3/system/status", true),
        ("/radarr/api/v3/rootfolder", true),
        ("/radarr/api/v3/qualityprofile", true),
        ("/radarr/api/v3/qualitydefinition", true),
        ("/radarr/api/v3/customformat", true),
        ("/radarr/api/v3/tag", true),
        ("/radarr/api/v3/movie", true),
        ("/radarr/api/v3/movie/329865", true),
        ("/radarr/api/v3/movie/lookup?term=Arrival", true),
        ("/radarr/api/v3/moviefile?movieId=329865", true),
        ("/radarr/api/v3/collection", true),
        ("/radarr/api/v3/exclusions", true),
        ("/radarr/api/v3/queue?apikey=radarr-shim-key", false),
        ("/radarr/api/v3/queue/status", true),
        ("/radarr/api/v3/history", true),
        (
            "/radarr/api/v3/wanted/missing?apikey=radarr-shim-key",
            false,
        ),
        ("/radarr/api/v3/wanted/cutoff", true),
        ("/radarr/api/v3/calendar", true),
        ("/radarr/api/v3/manualimport?folder=/Inbox", true),
        ("/radarr/api/v3/health", true),
    ] {
        let mut rb = Request::builder().uri(uri);
        if header_key {
            rb = rb.header("X-Api-Key", "radarr-shim-key");
        }
        let resp = app
            .clone()
            .oneshot(rb.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "failed GET {uri}");
    }

    let post_movie = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/radarr/api/v3/movie")
                .header("X-Api-Key", "radarr-shim-key")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "title": "Dune", "tmdbId": 438631 }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(post_movie.status(), StatusCode::CREATED);

    let post_tag = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/radarr/api/v3/tag")
                .header("X-Api-Key", "radarr-shim-key")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "label": "4k-hdr" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(post_tag.status(), StatusCode::CREATED);
    let tag_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(post_tag.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(tag_json["domain"], "radarr");

    let put_movie = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/radarr/api/v3/movie")
                .header("X-Api-Key", "radarr-shim-key")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "id": 329865, "monitored": true }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_movie.status(), StatusCode::OK);

    let cmd_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/radarr/api/v3/command")
                .header("X-Api-Key", "radarr-shim-key")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "name": "RssSync" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cmd_resp.status(), StatusCode::CREATED);
    let cmd_bytes = axum::body::to_bytes(cmd_resp.into_body(), 65536)
        .await
        .unwrap();
    let cmd_json: Value = serde_json::from_slice(&cmd_bytes).unwrap();
    let cmd_id = cmd_json["id"].as_u64().unwrap();
    assert_eq!(cmd_json["status"], "completed");

    let cmd_get = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/radarr/api/v3/command/{cmd_id}"))
                .header("X-Api-Key", "radarr-shim-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cmd_get.status(), StatusCode::OK);

    let push_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/radarr/api/v3/release/push")
                .header("X-Api-Key", "radarr-shim-key")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "title": "Arrival.2016.1080p.WEB-DL", "downloadUrl": "magnet:?xt=urn:btih:1234" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(push_resp.status(), StatusCode::OK);

    // Native Monarr endpoints for Movie RSS Sync, Exclusions, Quality Definitions & Manual Import
    for (method, uri, body_opt) in [
        ("POST", "/api/v1/movies/rss-sync?dry_run=true", None),
        ("GET", "/api/v1/movies/exclusions", None),
        (
            "GET",
            "/api/v1/profiles/quality-definitions?kind=movie",
            None,
        ),
        (
            "GET",
            "/api/v1/manual-import?folder=/Inbox&kind=movie",
            None,
        ),
        (
            "POST",
            "/api/v1/manual-import",
            Some(json!({ "items": [] }).to_string()),
        ),
    ] {
        let mut rb = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, "Bearer main-token");
        let req_body = if let Some(b) = body_opt {
            rb = rb.header("content-type", "application/json");
            Body::from(b)
        } else {
            Body::empty()
        };
        let resp = app
            .clone()
            .oneshot(rb.body(req_body).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "failed {method} {uri}");
    }
}

#[tokio::test]
async fn youtube_endpoints_enforce_auth_and_handle_bulk_select_grab_and_oauth_callback() {
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("secret")),
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // Unauthenticated status & bulk-select must fail closed
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/youtube/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Authenticated status & channels
    let st_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/youtube/status")
                .header(header::AUTHORIZATION, "Bearer secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(st_resp.status(), StatusCode::OK);

    let bulk_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/youtube/channels/bulk-select")
                .header(header::AUTHORIZATION, "Bearer secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "channel_ids": ["UC1", "UC2"], "download_enabled": true }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bulk_resp.status(), StatusCode::OK);
    let bulk_bytes = axum::body::to_bytes(bulk_resp.into_body(), 65536)
        .await
        .unwrap();
    let bulk_json: Value = serde_json::from_slice(&bulk_bytes).unwrap();
    assert_eq!(bulk_json["updated"], 2);

    let grab_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/youtube/grab")
                .header(header::AUTHORIZATION, "Bearer secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ", "quality": "1080p" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(grab_resp.status(), StatusCode::CREATED);

    let owner_url = "/api/v1/youtube/videos/Ho8329UT1PU/channel";
    let unauth = app
        .clone()
        .oneshot(Request::get(owner_url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    let owner = app
        .clone()
        .oneshot(
            Request::get(owner_url)
                .header(header::AUTHORIZATION, "Bearer secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(owner.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(owner.into_body(), 65536)
        .await
        .unwrap();
    let owner: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(owner["channel_id"], "UC1234567890123456789012");

    let channel_grab = || {
        Request::builder()
            .method("POST")
            .uri("/api/v1/youtube/channels/UC1234567890123456789012/grab-all")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"bucket_id":"kids"}"#))
            .unwrap()
    };
    let unauth = app.clone().oneshot(channel_grab()).await.unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    let mut request = channel_grab();
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    let batch: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(batch["channel_id"], "UC1234567890123456789012");
    assert_eq!(batch["bucket_id"], "kids");
    assert_eq!(batch["queued"], 231);

    // Wanted YouTube search & grab enforce auth and forward payloads.
    let unauth_search_wanted = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/youtube/search-wanted")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "query": "Test Video" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_search_wanted.status(), StatusCode::UNAUTHORIZED);

    let search_wanted = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/youtube/search-wanted")
                .header(header::AUTHORIZATION, "Bearer secret")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "query": "Test Video" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(search_wanted.status(), StatusCode::OK);
    let sw_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(search_wanted.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sw_json["query"], "Test Video");
    assert_eq!(sw_json["candidates"][0]["video_id"], "dQw4w9WgXcQ");

    let unauth_grab_wanted = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/youtube/grab-wanted")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "catalog_item_id": "cat-1",
                        "video_url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_grab_wanted.status(), StatusCode::UNAUTHORIZED);

    let grab_wanted = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/youtube/grab-wanted")
                .header(header::AUTHORIZATION, "Bearer secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "catalog_item_id": "cat-1",
                        "video_url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(grab_wanted.status(), StatusCode::OK);
    let gw_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(grab_wanted.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(gw_json["queued"], true);
    assert_eq!(gw_json["catalog_item_id"], "cat-1");

    // OAuth callback renders HTML without Bearer header, authenticated by state
    let cb_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/youtube/oauth/callback?code=auth-code&state=valid-state")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cb_ok.status(), StatusCode::OK);
    let cb_html = String::from_utf8_lossy(
        &axum::body::to_bytes(cb_ok.into_body(), 65536)
            .await
            .unwrap(),
    )
    .to_string();
    assert!(cb_html.contains("Demo Account"));
    assert!(cb_html.contains(r#"src="/assets/oauth-callback.js""#));
    assert!(
        !cb_html.contains("<script>("),
        "OAuth callback HTML must not contain inline script bodies under strict CSP"
    );

    let cb_js = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/oauth-callback.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cb_js.status(), StatusCode::OK);
    let cb_js_body = String::from_utf8_lossy(
        &axum::body::to_bytes(cb_js.into_body(), 65536)
            .await
            .unwrap(),
    )
    .to_string();
    assert!(cb_js_body.contains("BroadcastChannel('monarr-youtube-oauth')"));
    assert!(cb_js_body.contains("monarr_yt_oauth_result"));
}

#[tokio::test]
async fn wave2_web_security_enforces_mcp_token_csrf_media_auth_bind_and_search_redaction() {
    // 1. Fail-closed non-loopback bind check.
    let unauth_non_loop = WebConfig {
        bind_addr: "0.0.0.0:8787".into(),
        auth_token: None,
        allow_unauthenticated_non_loopback: false,
        ..Default::default()
    };
    assert!(validate_web_bind_security(&unauth_non_loop).is_err());
    let allowed_with_token = WebConfig {
        bind_addr: "0.0.0.0:8787".into(),
        auth_token: Some(SecretString::new("tok")),
        ..Default::default()
    };
    assert!(validate_web_bind_security(&allowed_with_token).is_ok());
    assert!(validate_web_bind_security(&WebConfig::default()).is_ok());

    // 2. Search URL caching & redaction preserves grab resolution.
    let mut search_payload = json!({
        "results": [{
            "id": "99001",
            "indexer_id": "btn-rpc",
            "title": "Severance.S02E01.1080p",
            "download_url": "https://broadcasthe.net/torrents.php?action=download&id=99001&authkey=ak_secret&torrent_pass=tp_secret"
        }]
    });
    cache_and_redact_search_urls(&mut search_payload);
    let red_str = search_payload.to_string();
    assert!(!red_str.contains("ak_secret"));
    assert!(!red_str.contains("tp_secret"));
    assert!(red_str.contains("REDACTED"));

    let mut grab_req = json!({
        "candidate": search_payload["results"][0].clone()
    });
    resolve_cached_search_url(&mut grab_req);
    assert!(grab_req["candidate"]["download_url"]
        .as_str()
        .unwrap()
        .contains("ak_secret"));

    // 3. Dedicated McpConfig::auth_token + CSRF + /media non-loopback auth.
    let mut monarr_cfg = MonarrConfig::default();
    monarr_cfg.web.auth_token = Some(SecretString::new("web-secret"));
    monarr_cfg.web.enable_mcp_http = true;
    monarr_cfg.mcp.enable_http = true;
    monarr_cfg.mcp.auth_token = Some(SecretString::new("dedicated-mcp-secret"));
    let control = Arc::new(TestControl::with_cfg(monarr_cfg.clone()));
    let mcp = McpServer::with_config(
        Arc::clone(&control) as Arc<dyn ControlPlane>,
        monarr_cfg.mcp.clone(),
    );
    let state = WebAppState {
        cfg: monarr_cfg.web.clone(),
        control,
        mcp: Some(Arc::new(mcp)),
        events: EventBus::default(),
    };
    let media_router = Router::new().route("/test.mkv", get(|| async { "ok" }));
    let app = build_router(state, Some(media_router));

    // /mcp refuses web-secret when McpConfig::auth_token is configured, accepts dedicated token.
    let mcp_bad = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_bad.status(), StatusCode::UNAUTHORIZED);

    let mcp_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer dedicated-mcp-secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_ok.status(), StatusCode::OK);

    // Cross-origin POST blocked by CSRF middleware.
    let csrf_bad = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/guardian/prune")
                .header(header::HOST, "localhost:8787")
                .header(header::ORIGIN, "https://evil.example")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(csrf_bad.status(), StatusCode::FORBIDDEN);

    // With LAN bypass off, the media gateway also requires a grant on loopback.
    for peer in [[203, 0, 113, 42], [127, 0, 0, 1]] {
        let mut media_unauth_req = Request::builder()
            .uri("/media/test.mkv")
            .body(Body::empty())
            .unwrap();
        media_unauth_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from((peer, 5555))));
        let media_unauth = app.clone().oneshot(media_unauth_req).await.unwrap();
        assert_eq!(media_unauth.status(), StatusCode::UNAUTHORIZED);
    }

    let mut media_auth_req = Request::builder()
        .uri("/media/test.mkv")
        .header(header::AUTHORIZATION, "Bearer web-secret")
        .body(Body::empty())
        .unwrap();
    media_auth_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 5555))));
    let media_auth = app.oneshot(media_auth_req).await.unwrap();
    assert_eq!(media_auth.status(), StatusCode::OK);
}

#[tokio::test]
async fn secrets_and_btn_guardian_routes_enforce_auth_and_never_echo_plaintext() {
    let mut cfg = MonarrConfig::default();
    cfg.web.auth_token = Some(SecretString::new("web-secret"));
    let tc = Arc::new(TestControl::with_cfg(cfg.clone()));

    let state = WebAppState {
        cfg: cfg.web.clone(),
        control: tc as Arc<dyn ControlPlane>,
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router(state, None);

    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/secrets")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let set_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/secrets/btn.api_key")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"value":"super_secret_btn_key_123456","verify":false}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(set_resp.status(), StatusCode::OK);
    let set_bytes = axum::body::to_bytes(set_resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    let set_text = String::from_utf8_lossy(&set_bytes);
    assert!(set_text.contains("btn.api_key"));
    assert!(!set_text.contains("super_secret_btn_key"));

    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/secrets")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);

    let test_secret = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/secrets/btn.api_key/test")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(test_secret.status(), StatusCode::OK);
    let test_bytes = axum::body::to_bytes(test_secret.into_body(), 16 * 1024)
        .await
        .unwrap();
    let test_json: Value = serde_json::from_slice(&test_bytes).unwrap();
    assert_eq!(test_json["ok"], true);
    assert_eq!(test_json["key"], "btn.api_key");

    let hide_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/secrets/visibility")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"action":"hide","id":"hdbits"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hide_resp.status(), StatusCode::OK);
    let hide_bytes = axum::body::to_bytes(hide_resp.into_body(), 16 * 1024)
        .await
        .unwrap();
    let hide_json: Value = serde_json::from_slice(&hide_bytes).unwrap();
    assert_eq!(hide_json["hidden_slots"], json!(["hdbits"]));

    let btn_acct = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/guardian/btn-account")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(btn_acct.status(), StatusCode::OK);

    let btn_intel = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/guardian/btn-intel")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(btn_intel.status(), StatusCode::OK);

    let xseed_hashes = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/crossseed/btn-hashes")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"hashes":["1111111111111111111111111111111111111111"]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(xseed_hashes.status(), StatusCode::OK);

    let raw_pk_url = "0123456789abcdef0123456789ab99zz";
    let raw_url = format!("https://landof.tv/{raw_pk_url}/announce");
    let extract_url = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/secrets/extract-passkey")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "announce_url": raw_url })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(extract_url.status(), StatusCode::OK);
    let extract_url_body = String::from_utf8(
        axum::body::to_bytes(extract_url.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!extract_url_body.contains(raw_pk_url));
    assert!(!extract_url_body.contains("landof.tv/"));
    assert!(extract_url_body.contains("btn.passkey"));
    assert!(extract_url_body.contains("••••99zz"));

    let raw_pk_tor = "fedcba9876543210fedcba987654xy12";
    let ann = format!("https://landof.tv/{raw_pk_tor}/announce");
    let mut torrent = Vec::new();
    torrent.push(b'd');
    torrent.extend_from_slice(b"8:announce");
    torrent.extend_from_slice(format!("{}:{}", ann.len(), ann).as_bytes());
    torrent.extend_from_slice(b"4:infod6:lengthi10e4:name4:test6:pieces2:\xff\x00ee");
    let b64 = monarr_core::encode_torrent_bytes_base64(&torrent).unwrap();
    let extract_tor = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/secrets/extract-passkey")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "torrent_base64": b64.as_str() })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(extract_tor.status(), StatusCode::OK);
    let extract_tor_body = String::from_utf8(
        axum::body::to_bytes(extract_tor.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!extract_tor_body.contains(raw_pk_tor));
    assert!(extract_tor_body.contains("btn.passkey"));
    assert!(extract_tor_body.contains("••••xy12"));
}

#[tokio::test]
async fn native_indexers_routes_enforce_auth_lock_and_never_echo_credentials() {
    let mut cfg = MonarrConfig::default();
    cfg.web.auth_token = Some(SecretString::new("web-secret"));
    let tc = Arc::new(TestControl::with_cfg(cfg.clone()));

    let state = WebAppState {
        cfg: cfg.web.clone(),
        control: Arc::clone(&tc) as Arc<dyn ControlPlane>,
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router(state, None);

    // Unauthenticated requests are rejected with 401.
    for (method, uri) in [
        ("GET", "/api/v1/indexers?view=settings"),
        ("GET", "/api/v1/indexers/presets"),
        ("POST", "/api/v1/indexers"),
        ("DELETE", "/api/v1/indexers/ptp-native"),
    ] {
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
    }

    let settings = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/indexers?view=settings")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(settings.status(), StatusCode::OK);
    assert_eq!(
        settings.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );

    // Authenticated GET /api/v1/indexers/presets returns groups and presets.
    let presets_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/indexers/presets")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(presets_resp.status(), StatusCode::OK);
    let presets_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(presets_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        presets_json["presets"]
            .as_array()
            .is_some_and(|a| a.iter().any(|p| p["id"] == "ptp")),
        "expected ptp preset in /api/v1/indexers/presets"
    );

    // Authenticated POST /api/v1/indexers saves indexer without echoing credentials.
    let secret_user = "ptp_super_secret_user_9988";
    let secret_key = "ptp_super_secret_apikey_7766";
    let upsert_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/indexers")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "preset_id": "ptp",
                        "name": "PassThePopcorn",
                        "kind": "ptp",
                        "url": "https://passthepopcorn.me",
                        "priority": 10,
                        "requests_per_minute": 12,
                        "categories": [2000],
                        "enabled": true,
                        "hunt_enabled": true,
                        "privacy": "private",
                        "credentials": {
                            "api_user": secret_user,
                            "api_key": secret_key
                        },
                        "extra_params": {},
                        "verify": true
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(upsert_resp.status(), StatusCode::OK);
    let upsert_text = String::from_utf8(
        axum::body::to_bytes(upsert_resp.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!upsert_text.contains(secret_user));
    assert!(!upsert_text.contains(secret_key));
    assert!(upsert_text.contains("PassThePopcorn"));

    // Mutation lock blocks POST and DELETE with 403 FORBIDDEN.
    tc.cfg.write().await.general.lock_runtime_mutations = true;
    let locked_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/indexers")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"preset_id":"btn","name":"BTN","kind":"btn","url":"https://api.broadcasthe.net"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(locked_post.status(), StatusCode::FORBIDDEN);
    let locked_del = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/indexers/ptp-native")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(locked_del.status(), StatusCode::FORBIDDEN);
    tc.cfg.write().await.general.lock_runtime_mutations = false;

    // Authenticated DELETE /api/v1/indexers/{id} removes it, then returns 404 on repeat.
    let del_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/indexers/ptp-native")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    let del_missing = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/indexers/ptp-native")
                .header(header::AUTHORIZATION, "Bearer web-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn web_telemetry_enforces_auth_and_records_http_and_client_errors() {
    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let state = WebAppState {
        cfg: WebConfig {
            auth_token: Some(SecretString::new("tel-secret")),
            ..Default::default()
        },
        control,
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router(state, None);

    // Unauthenticated GET & POST must be rejected (and still counted in HTTP telemetry).
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/web/telemetry")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let report_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/web/telemetry/client-error")
                .header(header::AUTHORIZATION, "Bearer tel-secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "kind": "error",
                        "message": "ReferenceError: /Users/alice/example-private/Film?token=private-fixture",
                        "source": "https://example-private.invalid/app.js",
                        "line": 42,
                        "col": 7,
                        "tab": "automation"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(report_resp.status(), StatusCode::OK);

    let tel_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/web/telemetry")
                .header(header::AUTHORIZATION, "Bearer tel-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tel_resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(tel_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["http"]["status_4xx"], 1);
    assert_eq!(body["http"]["in_flight"], 1);
    assert_eq!(body["client_error_count"], 1);
    assert_eq!(body["recent_client_errors"][0]["message"], "ReferenceError");
    assert_eq!(body["recent_client_errors"][0]["source"], "browser");
    assert!(!body.to_string().contains("example-private"));
    assert!(!body.to_string().contains("private-fixture"));
    assert_eq!(body["recent_client_errors"][0]["tab"], "automation");
}

#[tokio::test]
async fn active_error_stack_captures_publishes_live_event_toggles_and_dismisses() {
    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let events = EventBus::default();
    let mut rx = events.subscribe();
    let state = WebAppState {
        cfg: WebConfig {
            auth_token: Some(SecretString::new("err-secret")),
            assistant_native_incidents: true,
            assistant_ollama: Some(monarr_core::config::LocalDiagnostics {
                address: "127.0.0.1:11434".parse().unwrap(),
                model: "fixture".into(),
            }),
            ..Default::default()
        },
        control,
        mcp: None,
        events,
    };
    let app = build_router(state, None);

    // Disable auto-remediate so test does not hit assistant sidecar URL
    let cfg_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/web/errors/config")
                .header(header::AUTHORIZATION, "Bearer err-secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "auto_remediate_enabled": false })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cfg_resp.status(), StatusCode::OK);

    let report_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/web/telemetry/client-error")
                .header(header::AUTHORIZATION, "Bearer err-secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "kind": "api_error",
                        "severity": "error",
                        "message": "TypeError: cannot read settings",
                        "source": "app.js",
                        "tab": "rules"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(report_resp.status(), StatusCode::OK);
    let report_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(report_resp.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let fp = report_json["fingerprint"].as_str().unwrap().to_string();

    // Live event must be emitted immediately on EventBus
    let ev = rx.recv().await.unwrap();
    assert!(matches!(
        ev,
        MonarrEvent::SiteErrorCaptured {
            ref fingerprint,
            ref route_or_tab,
            ref source,
            ..
        } if fingerprint == &fp && route_or_tab == "rules" && source == "monarr-web"
    ));

    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/web/errors")
                .header(header::AUTHORIZATION, "Bearer err-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(list_resp.into_body(), 32 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(list_json["active_count"], 1);
    assert_eq!(list_json["auto_remediate_enabled"], false);
    assert_eq!(list_json["items"][0]["fingerprint"], fp);
    assert_eq!(list_json["items"][0]["source"], "app.js");
    assert_eq!(list_json["items"][0]["remediation_stage"], "captured");

    // Dismiss removes it from active_count
    let dismiss_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/web/errors/{fp}/dismiss"))
                .header(header::AUTHORIZATION, "Bearer err-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dismiss_resp.status(), StatusCode::OK);
    let dismiss_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(dismiss_resp.into_body(), 32 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(dismiss_json["active_count"], 0);
}

#[tokio::test]
async fn assistant_incidents_and_auto_remediate_enforce_auth() {
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("secret-token")),
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let diagnosis = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/assistant/diagnose")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(diagnosis.status(), StatusCode::UNAUTHORIZED);

    let r_inc = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/assistant/incidents")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_inc.status(), StatusCode::UNAUTHORIZED);

    let r_auto = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/assistant/auto-remediate")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "fingerprint": "test:1" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_auto.status(), StatusCode::UNAUTHORIZED);

    // Unauthenticated /api/v1/assistant/config must not flip auto_remediate_enabled
    let r_cfg_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/assistant/config")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "auto_triage_enabled": false }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_cfg_unauth.status(), StatusCode::UNAUTHORIZED);

    let r_err_list = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/web/errors")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let err_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(r_err_list.into_body(), 32 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(err_json["auto_remediate_enabled"], true);

    // Merge endpoint enforces auth and fail-closed config flag
    let r_merge_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/assistant/incidents/inc-1/merge")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "head_sha": "abc" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_merge_unauth.status(), StatusCode::UNAUTHORIZED);

    let r_merge_forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/assistant/incidents/inc-1/merge")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "head_sha": "abc" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_merge_forbidden.status(), StatusCode::FORBIDDEN);

    // Verification endpoint enforces auth and rejects path traversal / invalid ids
    let r_ver_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/assistant/incidents/inc-1/verification")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "head_sha": "abc", "status": "pass" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ver_unauth.status(), StatusCode::UNAUTHORIZED);

    let r_ver_bad = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/assistant/incidents/inc%2E%2Ebad/verification")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "head_sha": "abc", "status": "pass" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ver_bad.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn single_flight_cache_coalesces_concurrent_fetches_and_invalidates() {
    let cache = Arc::new(SingleFlightCache::<usize>::new(Duration::from_secs(30)));
    let calls = Arc::new(AtomicU64::new(0));

    let mut handles = Vec::new();
    for _ in 0..16 {
        let c = Arc::clone(&cache);
        let n = Arc::clone(&calls);
        handles.push(tokio::spawn(async move {
            c.get_or_fetch(|| async {
                tokio::time::sleep(Duration::from_millis(25)).await;
                let v = n.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(v as usize)
            })
            .await
            .unwrap()
        }));
    }
    for h in handles {
        let val = h.await.unwrap();
        assert_eq!(*val, 1);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    cache.invalidate().await;
    let next = cache
        .get_or_fetch(|| async {
            let v = calls.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(v as usize)
        })
        .await
        .unwrap();
    assert_eq!(*next, 2);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn ws_events_releases_active_guard_on_client_close_without_events() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let app = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET /ws/events HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\n\r\n"
    );
    tcp.write_all(req.as_bytes()).await.unwrap();
    let mut buf = [0u8; 512];
    let n = tcp.read(&mut buf).await.unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).contains("101 Switching Protocols"));
    tokio::time::sleep(Duration::from_millis(50)).await;

    let tel_url = format!("http://{addr}/api/v1/web/telemetry");
    let client = reqwest::Client::new();
    let before: Value = client
        .get(&tel_url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(before["websocket"]["ws_events_active"], 1);

    // Send masked RFC 6455 Close(1000) frame and verify clean Close echo (0x88) before TCP shutdown
    tcp.write_all(&[0x88, 0x82, 0x00, 0x00, 0x00, 0x00, 0x03, 0xe8])
        .await
        .unwrap();
    let mut close_buf = [0u8; 64];
    let close_n = tokio::time::timeout(Duration::from_secs(2), tcp.read(&mut close_buf))
        .await
        .expect("server should echo Close frame")
        .unwrap();
    assert!(
        close_n >= 2 && (close_buf[0] & 0x0f) == 0x08,
        "expected WS Close frame (0x88), got close_n={close_n}, bytes={:?}",
        &close_buf[..close_n]
    );

    let _ = tcp.shutdown().await;
    drop(tcp);

    let mut released = false;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let after: Value = client
            .get(&tel_url)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if after["websocket"]["ws_events_active"] == 0 {
            released = true;
            break;
        }
    }
    server.abort();
    assert!(
        released,
        "ws_events_active should return to 0 on client close"
    );
}

#[tokio::test]
async fn web_read_cache_prunes_expired_entries_and_ignores_fuzz_keys() {
    assert!(is_cacheable_unreleased_stage(None));
    assert!(is_cacheable_unreleased_stage(Some("in_cinemas")));
    assert!(!is_cacheable_unreleased_stage(Some("../etc/passwd")));
    assert!(is_cacheable_calendar_params(Some("2026-12-01"), None, None));
    assert!(!is_cacheable_calendar_params(
        Some("not a date with spaces"),
        None,
        None
    ));
    assert!(is_cacheable_globe_hash(Some(
        "0123456789abcdef0123456789abcdef01234567"
    )));
    assert!(!is_cacheable_globe_hash(Some("../../etc/passwd")));

    let cache = SingleFlightCache::<usize>::new(Duration::from_millis(5));
    let v1 = cache.get_or_fetch(|| async { Ok(42usize) }).await.unwrap();
    assert_eq!(*v1, 42);
    assert!(!cache.prune_if_expired(Duration::from_secs(5)).await);
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert!(cache.prune_if_expired(Duration::from_millis(10)).await);
    let v2 = cache.get_or_fetch(|| async { Ok(99usize) }).await.unwrap();
    assert_eq!(*v2, 99);
}

#[tokio::test]
async fn web_read_cache_library_enrichment_matches_and_wanted_full_skips_dom_cache() {
    struct CompactCacheMock {
        item: CatalogItem,
    }
    #[async_trait]
    impl ControlPlane for CompactCacheMock {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
            Ok(vec![
                self.item.clone(),
                CatalogItem {
                    id: "hidden".into(),
                    kind: MediaKind::Adult,
                    title: "Restricted fixture".into(),
                    ..self.item.clone()
                },
            ])
        }
        async fn wanted_missing(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!({ "count": 1, "items": [{ "id": "m1", "title": "Sample" }] }))
        }
    }

    let now = chrono::Utc::now();
    let item = CatalogItem {
        id: "m1".into(),
        kind: MediaKind::Movie,
        title: "Sample Film".into(),
        year: Some(2025),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: std::path::PathBuf::from("/movies"),
        status: "available".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    let st = WebAppState {
        cfg: WebConfig::default(),
        control: Arc::new(CompactCacheMock { item: item.clone() }),
        mcp: None,
        events: EventBus::default(),
    };
    let cache = WebReadCache::new();
    let full_lib_bytes = cache.get_library_full_json(&st).await.unwrap();
    let parsed_lib: Value = serde_json::from_slice(&full_lib_bytes).unwrap();
    assert_eq!(parsed_lib["total"], 1);
    assert_eq!(cache.get_library_all(&st).await.unwrap().len(), 1);
    assert!(!parsed_lib.to_string().contains("Restricted fixture"));
    assert_eq!(
        parsed_lib["items"][0],
        enrich_library_item_value(&item, now)
    );

    let cache2 = Arc::new(WebReadCache::new());
    let resp = api_wanted_missing(
        State(st),
        Extension(Arc::clone(&cache2)),
        HeaderMap::new(),
        Query(WantedParams {
            kind: None,
            stage: None,
            q: None,
            offset: None,
            limit: None,
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(cache2.wanted_missing.lock().unwrap().is_empty());
    assert_eq!(cache2.wanted_full_json.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn plex_routes_shadow_guard_and_signed_artwork_proxy_work() {
    struct PlexWebMockControl {
        locked: bool,
    }
    #[async_trait]
    impl ControlPlane for PlexWebMockControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "p".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
            Ok(vec![CatalogItem {
                id: "sonarr:10".into(),
                kind: MediaKind::Tv,
                title: "Local Kids Show".into(),
                year: Some(2024),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: std::path::PathBuf::from("/tv/kids"),
                status: "available".into(),
                metadata_json: json!({}),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }])
        }
        async fn plex_status(&self) -> Result<Value> {
            Ok(json!({ "configured": true, "enabled": true }))
        }
        async fn plex_sessions(&self) -> Result<Value> {
            Ok(json!({ "count": 0, "sessions": [] }))
        }
        async fn plex_drift(&self) -> Result<Value> {
            Ok(json!({ "counts": { "missing_in_plex": 0 } }))
        }
        async fn plex_scan(&self, req: Value) -> Result<Value> {
            let dry = req.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
            if self.locked && !dry {
                return Err(MonarrError::Policy("mutations locked".into()));
            }
            Ok(json!({ "section_key": "2", "dry_run": dry }))
        }
        async fn plex_artwork_signed(
            &self,
            item_id: &str,
            _exp: i64,
            sig: &str,
        ) -> Result<(Vec<u8>, String)> {
            if sig != "good-sig" {
                return Err(MonarrError::Policy("invalid signature".into()));
            }
            Ok((
                format!("img-{item_id}").into_bytes(),
                "image/jpeg".to_string(),
            ))
        }
        async fn plex_library_enrichment(&self) -> Result<Value> {
            Ok(json!({
                "artwork_mode": "fallback",
                "items": {
                    "sonarr:10": {
                        "matched": true,
                        "view_count": 2,
                        "signed_artwork_url": "/api/v1/artwork/sonarr%3A10?exp=9999999999&sig=good-sig"
                    }
                }
            }))
        }
    }

    let cfg = WebConfig {
        auth_token: Some(SecretString::new("plex-web-tok")),
        ..Default::default()
    };
    let app = build_router(
        WebAppState {
            cfg,
            control: Arc::new(PlexWebMockControl { locked: true }),
            mcp: None,
            events: monarr_core::EventBus::new(16),
        },
        None,
    );

    // 1. Authenticated GET /api/v1/plex/status & /api/v1/library enrichment
    let st_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/plex/status")
                .header(header::AUTHORIZATION, "Bearer plex-web-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(st_res.status(), StatusCode::OK);

    let lib_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/library?kind=tv")
                .header(header::AUTHORIZATION, "Bearer plex-web-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(lib_res.status(), StatusCode::OK);
    let lib_bytes = axum::body::to_bytes(lib_res.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let lib_json: Value = serde_json::from_slice(&lib_bytes).unwrap();
    assert_eq!(
        lib_json["items"][0]["metadata_json"]["poster_url"],
        "/api/v1/artwork/sonarr%3A10?exp=9999999999&sig=good-sig"
    );
    assert_eq!(lib_json["items"][0]["plex"]["view_count"], 2);

    // 2. Shadow lock returns 403 on live POST /api/v1/plex/scan
    let scan_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/plex/scan")
                .header(header::AUTHORIZATION, "Bearer plex-web-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"path":"/tv/kids"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(scan_res.status(), StatusCode::FORBIDDEN);

    // 3. Artwork proxy rejects bad signature with 403 and serves valid signature with 200 (no Bearer needed)
    let bad_art = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/artwork/sonarr:10?exp=9999999999&sig=bad")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_art.status(), StatusCode::FORBIDDEN);

    let good_art = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/artwork/sonarr:10?exp=9999999999&sig=good-sig")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(good_art.status(), StatusCode::OK);
    assert_eq!(
        good_art.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
}

#[tokio::test]
async fn native_metadata_routes_and_artwork_pin_work() {
    struct MetaWebMockControl;
    #[async_trait]
    impl ControlPlane for MetaWebMockControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn metadata_status(&self) -> Result<Value> {
            Ok(json!({
                "tmdb_configured": true,
                "coverage": { "total_items": 10, "missing_poster": 1, "missing_fanart": 2 }
            }))
        }
        async fn metadata_lookup(
            &self,
            kind: &str,
            query: &str,
            _year: Option<i32>,
        ) -> Result<Value> {
            Ok(json!({
                "kind": kind,
                "query": query,
                "tmdb_configured": true,
                "candidates": [{ "title": "Arrival", "year": 2016, "tmdb_id": 329865 }]
            }))
        }
        async fn metadata_refresh(&self, req: Value) -> Result<Value> {
            Ok(json!({ "processed": 2, "updated": 2, "req": req }))
        }
        async fn artwork_candidates(&self, item_id: &str, kind: &str) -> Result<Value> {
            Ok(json!({
                "item_id": item_id,
                "kind": kind,
                "candidates": [{ "source": "tmdb", "kind": kind, "source_ref": "https://image.tmdb.org/t/p/w1280/a.jpg" }]
            }))
        }
        async fn artwork_pin(&self, item_id: &str, req: Value) -> Result<Value> {
            Ok(json!({ "status": "pinned", "item_id": item_id, "kind": req["kind"] }))
        }
        async fn artwork_signed(
            &self,
            item_id: &str,
            kind: &str,
            _season: i32,
            _source: Option<&str>,
            _exp: i64,
            sig: &str,
        ) -> Result<(Vec<u8>, String)> {
            if item_id == "mov:1" && kind == "fanart" && sig == "fanart-sig" {
                return Ok((vec![0xFF, 0xD8, 0xFF, 0xE0], "image/jpeg".to_string()));
            }
            Err(MonarrError::Policy("bad sig".into()))
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(monarr_core::SecretString::new("meta-tok")),
                ..WebConfig::default()
            },
            control: Arc::new(MetaWebMockControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let st = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/metadata/status")
                .header(header::AUTHORIZATION, "Bearer meta-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(st.status(), StatusCode::OK);

    let lk = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/metadata/lookup?kind=movie&q=Arrival")
                .header(header::AUTHORIZATION, "Bearer meta-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(lk.status(), StatusCode::OK);

    let rf = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/metadata/refresh")
                .header(header::AUTHORIZATION, "Bearer meta-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rf.status(), StatusCode::OK);

    let cand = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/library/mov:1/artwork/candidates?kind=fanart")
                .header(header::AUTHORIZATION, "Bearer meta-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cand.status(), StatusCode::OK);

    let pin = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/library/mov:1/artwork/pin")
                .header(header::AUTHORIZATION, "Bearer meta-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"kind":"fanart","source":"tmdb","source_ref":"https://image.tmdb.org/t/p/w1280/a.jpg"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pin.status(), StatusCode::OK);

    let fan = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/artwork/mov:1?kind=fanart&exp=9999999999&sig=fanart-sig")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fan.status(), StatusCode::OK);
}

#[tokio::test]
async fn cutover_readiness_enforces_auth_and_returns_checks() {
    struct CutoverMockControl;
    #[async_trait]
    impl ControlPlane for CutoverMockControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "status": "ok" }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("not used".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn cutover_readiness(&self) -> Result<Value> {
            Ok(json!({
                "mode": "canary_shadow",
                "lock_runtime_mutations": true,
                "allow_tv_mutations_in_shadow": true,
                "allow_movie_mutations_in_shadow": false,
                "tv_automation": { "enabled": true, "dry_run": false, "canary_count": 2 },
                "movie_automation": { "enabled": false, "dry_run": true, "canary_count": 0 },
                "qbittorrent": {
                    "configured": true,
                    "instance_count": 1,
                    "read_only": true,
                    "allowed_write_categories": ["tv-canary"]
                },
                "guardian": { "dry_run": true, "lock_dry_run": true },
                "racer": { "listen_only": true },
                "plex": {
                    "enabled": true,
                    "configured": true,
                    "media_plex_configured": true,
                    "path_mappings_count": 0
                },
                "rss_mib": 64.5,
                "checks": [
                    { "id": "shadow_lock", "label": "Mutation Policy", "status": "ok", "detail": "canary_shadow" },
                    { "id": "qbittorrent", "label": "qBittorrent Write Scope", "status": "ok", "detail": "scoped" },
                    { "id": "plex_paths", "label": "Plex Integration & Path Mappings", "status": "ok", "detail": "media plex configured" },
                    { "id": "guardian", "label": "HnR Guardian Dry-Run Guard", "status": "ok", "detail": "dry_run=true" },
                    { "id": "bt_whitelist", "label": "qBittorrent External Client Whitelist", "status": "ok", "detail": "qBittorrent fleet instances configured: 1" },
                    { "id": "memory_headroom", "label": "Container RSS Headroom", "status": "ok", "detail": "64.5 MiB RSS" }
                ]
            }))
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("cutover-tok")),
                ..WebConfig::default()
            },
            control: Arc::new(CutoverMockControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let no_auth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/system/cutover-readiness")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        matches!(
            no_auth.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "expected 401 or 403 without token, got {}",
        no_auth.status()
    );

    let bad_auth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/system/cutover-readiness")
                .header(header::AUTHORIZATION, "Bearer wrong-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        matches!(
            bad_auth.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "expected 401 or 403 with invalid token, got {}",
        bad_auth.status()
    );

    let ok_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/system/cutover-readiness")
                .header(header::AUTHORIZATION, "Bearer cutover-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(ok_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(body["mode"], "canary_shadow");
    assert_eq!(body["plex"]["configured"], true);
    assert_eq!(body["plex"]["media_plex_configured"], true);
    let checks = body["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 6);
    let ids: Vec<&str> = checks
        .iter()
        .filter_map(|c| c.get("id").and_then(Value::as_str))
        .collect();
    for expected in [
        "shadow_lock",
        "qbittorrent",
        "plex_paths",
        "guardian",
        "bt_whitelist",
        "memory_headroom",
    ] {
        assert!(ids.contains(&expected), "missing check id {expected}");
    }
}

#[test]
fn normalize_route_path_and_assistant_telemetry_exemptions() {
    assert_eq!(
        normalize_route_path("/api/v1/assistant/incidents/inc-1796351322265-b82d85/verification"),
        "/api/v1/assistant/incidents/:id/verification"
    );
    assert_eq!(
        normalize_route_path("/api/v1/assistant/incidents/inc-1/merge"),
        "/api/v1/assistant/incidents/:id/merge"
    );
    assert_eq!(
        slow_threshold_ms_for_path("/api/v1/assistant/incidents/:id/verification"),
        60_000
    );
    assert_eq!(slow_threshold_ms_for_path("/api/v1/horizon/sync"), 180_000);
    assert_eq!(slow_threshold_ms_for_path("/api/v1/guardian/prune"), 35_000);
    assert_eq!(
        slow_threshold_ms_for_path("/api/v1/guardian/orphans/scan"),
        35_000
    );
    assert_eq!(slow_threshold_ms_for_path("/sonarr/api/v3/command"), 10_000);
    assert_eq!(slow_threshold_ms_for_path("/radarr/api/v3/command"), 10_000);
    assert_eq!(slow_threshold_ms_for_path("/api/v1/library"), 3_000);
    assert!(!should_capture_http_site_error(
        "/api/v1/assistant/incidents/:id/verification",
        200
    ));
    assert!(!should_capture_http_site_error(
        "/api/v1/assistant/incidents/:id/merge",
        200
    ));
    assert!(should_capture_http_site_error(
        "/api/v1/assistant/incidents/:id/verification",
        502
    ));
    assert!(!should_capture_http_site_error(
        "/api/v1/assistant/auth/start",
        500
    ));
    assert!(should_capture_http_site_error("/api/v1/library", 200));

    // Per-ID route normalization across artwork, library, tv, tv-alerts, errors, livetv, media
    assert_eq!(
        normalize_route_path("/api/v1/artwork/sonarr%3A371980"),
        "/api/v1/artwork/:id"
    );
    assert_eq!(
        normalize_route_path("/api/v1/artwork/radarr:123"),
        "/api/v1/artwork/:id"
    );
    assert_eq!(
        normalize_route_path("/api/v1/posters/col-2026"),
        "/api/v1/posters/:id"
    );
    assert_eq!(
        normalize_route_path("/api/v1/library/sonarr%3A10/nodes"),
        "/api/v1/library/:id/nodes"
    );
    assert_eq!(
        normalize_route_path("/api/v1/library/sonarr:10/artwork/candidates"),
        "/api/v1/library/:id/artwork/candidates"
    );
    assert_eq!(
        normalize_route_path("/api/v1/library/wall"),
        "/api/v1/library/wall"
    );
    assert_eq!(
        normalize_route_path("/api/v1/tv/sonarr:400/monitor"),
        "/api/v1/tv/:id/monitor"
    );
    assert_eq!(
        normalize_route_path("/api/v1/tv/release-metrics"),
        "/api/v1/tv/release-metrics"
    );
    assert_eq!(
        normalize_route_path("/api/v1/tv-alerts/alert-abc/clear"),
        "/api/v1/tv-alerts/:id/clear"
    );
    assert_eq!(
        normalize_route_path("/api/v1/tv-alerts/clear-all"),
        "/api/v1/tv-alerts/clear-all"
    );
    assert_eq!(
        normalize_route_path("/api/v1/web/errors/http-slow:get:1b682bd5/dismiss"),
        "/api/v1/web/errors/:id/dismiss"
    );
    assert_eq!(
        normalize_route_path("/api/v1/web/errors/config"),
        "/api/v1/web/errors/config"
    );
    assert_eq!(
        normalize_route_path("/api/v1/livetv/channels/page"),
        "/api/v1/livetv/channels/page"
    );
    assert_eq!(
        normalize_route_path("/api/v1/livetv/channels/ch-hbo-1"),
        "/api/v1/livetv/channels/:id"
    );
    assert_eq!(
        normalize_route_path("/media/Videos/file-123/stream"),
        "/media/Videos/:id/stream"
    );
    assert_eq!(
        normalize_route_path("/media/stream/file-123"),
        "/media/stream/:id"
    );
    assert_eq!(
        normalize_route_path("/media/LiveTv/Channels"),
        "/media/LiveTv/Channels"
    );
}

#[tokio::test]
async fn web_telemetry_aggregates_artwork_routes_and_reports_host_rss() {
    let state = WebAppState {
        cfg: WebConfig {
            auth_token: Some(SecretString::new("tel-norm-secret")),
            ..Default::default()
        },
        control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router(state, None);

    // Hit 75 distinct artwork IDs; they must collapse to a single telemetry bucket
    // instead of saturating the 60-entry `routes` summary list.
    for i in 0..75 {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/artwork/sonarr%3A{i}"))
                    .header(header::AUTHORIZATION, "Bearer tel-norm-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    let tel_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/web/telemetry")
                .header(header::AUTHORIZATION, "Bearer tel-norm-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tel_resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(tel_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();

    let routes = body["routes"].as_array().unwrap();
    let artwork_entries: Vec<&Value> = routes
        .iter()
        .filter(|r| r["route"] == "GET /api/v1/artwork/:id")
        .collect();
    assert_eq!(artwork_entries.len(), 1);
    assert_eq!(artwork_entries[0]["count"], 75);
    assert!(
        routes.iter().all(|r| r["route"] != "other"),
        "collapsed artwork routes must not overflow telemetry route slots"
    );

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let rss = body["process_rss_bytes"].as_u64().unwrap_or(0);
        assert!(rss > 0, "expected positive process_rss_bytes, got {rss}");
    }
}

#[tokio::test]
async fn builtin_diagnosis_http_is_authenticated_and_never_uses_sidecars() {
    let sink = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", sink.local_addr().unwrap());
    let control = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let (tx, rx) = tokio::sync::oneshot::channel();
    *control.incident_sink.lock().unwrap() = Some(tx);
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("asst-secret")),
                assistant_url: Some(url.clone()),
                tv_gateway_url: Some(url),
                assistant_builtin_diagnosis: true,
                assistant_native_incidents: true,
                assistant_auto_triage: true,
                ..Default::default()
            },
            control,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let report = Request::builder()
        .method("POST")
        .uri("/api/v1/web/telemetry/client-error")
        .header(header::AUTHORIZATION, "Bearer asst-secret")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"message":"HTTP 429: Bearer secret_not_for_echo"}"#,
        ))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(report).await.unwrap().status(),
        StatusCode::OK
    );
    let queued = tokio::time::timeout(Duration::from_secs(2), rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(queued["summary"], "HTTP 429");
    assert_eq!(queued["apply"], false);
    assert!(queued.get("raw_event").is_none());
    assert!(queued.get("recent_events").is_none());
    assert!(!queued.to_string().contains("secret_not_for_echo"));
    for (method, endpoint, code) in [
        ("GET", "status", StatusCode::OK),
        ("GET", "config", StatusCode::OK),
        ("POST", "diagnose", StatusCode::OK),
        ("POST", "repair", StatusCode::FORBIDDEN),
        ("POST", "config", StatusCode::FORBIDDEN),
    ] {
        let req = Request::builder().method(method)
            .uri(format!("/api/v1/assistant/{endpoint}"))
            .header(header::AUTHORIZATION, "Bearer asst-secret")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error_text":"HTTP 429. Bearer secret_not_for_echo","auto_triage_enabled":true}"#))
            .unwrap();
        let reply =
            tokio::time::timeout(std::time::Duration::from_secs(2), app.clone().oneshot(req))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(reply.status(), code, "{method} {endpoint}");
        let bytes = axum::body::to_bytes(reply.into_body(), 16 * 1024)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        if endpoint == "status" {
            assert_eq!(body["builtin_diagnosis"], true);
            assert_eq!(body["tv_alerts"]["checked"], false);
        } else if endpoint == "diagnose" {
            assert_eq!(body["backend"], "builtin");
            assert!(body["answer"].as_str().unwrap().contains("cooldown"));
            assert!(!body.to_string().contains("secret_not_for_echo"));
        }
    }
    let req = Request::builder()
        .uri("/api/v1/assistant/status")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(25), sink.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn api_assistant_status_reflects_sidecar_health() {
    async fn spawn_mock_server(
        status: StatusCode,
        payload: Value,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let router = Router::new().fallback(move || {
            let p = payload.clone();
            async move { (status, Json(p)) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (addr, handle)
    }

    async fn fetch_status(assistant_url: String, tv_gateway_url: String) -> (StatusCode, Value) {
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("asst-secret")),
                assistant_url: Some(assistant_url),
                tv_gateway_url: Some(tv_gateway_url),
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        };
        let app = build_router(state, None);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/assistant/status")
                    .header(header::AUTHORIZATION, "Bearer asst-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let st = resp.status();
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        (st, body)
    }

    // Bind-and-drop listeners to reserve unreachable ports without hitting a live daemon.
    let dead_l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_a = dead_l1.local_addr().unwrap();
    drop(dead_l1);
    let dead_l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_tv = dead_l2.local_addr().unwrap();
    drop(dead_l2);

    // 1. Both sidecars unreachable -> ok=false, degraded=true
    let (st1, b1) = fetch_status(format!("http://{dead_a}"), format!("http://{dead_tv}")).await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(b1["ok"], false);
    assert_eq!(b1["degraded"], true);
    assert_eq!(b1["all_ok"], false);
    assert_eq!(b1["assistant_ok"], false);
    assert_eq!(b1["tv_alerts_ok"], false);
    assert_eq!(b1["assistant"]["ok"], false);
    assert_eq!(b1["tv_alerts"]["ok"], false);

    // 2. Assistant healthy, optional tv_alerts unreachable -> ok=true, degraded=true
    let (ok_a_addr, ok_a_srv) = spawn_mock_server(
        StatusCode::OK,
        json!({ "ok": true, "active_backend": "agy", "active_ready": true }),
    )
    .await;
    let (st2, b2) = fetch_status(format!("http://{ok_a_addr}"), format!("http://{dead_tv}")).await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(b2["ok"], true);
    assert_eq!(b2["degraded"], true);
    assert_eq!(b2["all_ok"], false);
    assert_eq!(b2["assistant_ok"], true);
    assert_eq!(b2["tv_alerts_ok"], false);

    // 3. Assistant unhealthy (HTTP 503), tv_alerts healthy (HTTP 200 without `ok` key) -> ok=false
    let (bad_a_addr, bad_a_srv) =
        spawn_mock_server(StatusCode::SERVICE_UNAVAILABLE, json!({ "detail": "down" })).await;
    let (ok_tv_addr, ok_tv_srv) =
        spawn_mock_server(StatusCode::OK, json!({ "alerts": [], "count": 0 })).await;
    let (st3, b3) = fetch_status(
        format!("http://{bad_a_addr}"),
        format!("http://{ok_tv_addr}"),
    )
    .await;
    assert_eq!(st3, StatusCode::OK);
    assert_eq!(b3["ok"], false);
    assert_eq!(b3["degraded"], true);
    assert_eq!(b3["all_ok"], false);
    assert_eq!(b3["assistant_ok"], false);
    assert_eq!(b3["tv_alerts_ok"], true);

    // 4. Both sidecars healthy -> ok=true, degraded=false, all_ok=true
    let (st4, b4) = fetch_status(
        format!("http://{ok_a_addr}"),
        format!("http://{ok_tv_addr}"),
    )
    .await;
    assert_eq!(st4, StatusCode::OK);
    assert_eq!(b4["ok"], true);
    assert_eq!(b4["degraded"], false);
    assert_eq!(b4["all_ok"], true);
    assert_eq!(b4["assistant_ok"], true);
    assert_eq!(b4["tv_alerts_ok"], true);

    ok_a_srv.abort();
    bad_a_srv.abort();
    ok_tv_srv.abort();
}

#[tokio::test]
async fn f009_status_cache_lru_eviction_queue_status_and_ws_semaphore() {
    struct CacheProbeControl {
        status_calls: AtomicU64,
        queue_calls: AtomicU64,
        transfers: Vec<TransferInfo>,
    }
    #[async_trait]
    impl ControlPlane for CacheProbeControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            let n = self.status_calls.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(json!({ "ok": true, "call": n }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn secrets_set(&self, key: &str, _req: Value) -> Result<Value> {
            Ok(json!({ "key": key, "saved": true }))
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.clone())
        }
        async fn sonarr_compat_queue(&self) -> Result<Value> {
            self.queue_calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "totalRecords": 99 }))
        }
        async fn radarr_compat_queue(&self) -> Result<Value> {
            self.queue_calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "totalRecords": 99 }))
        }
    }

    let probe = Arc::new(CacheProbeControl {
        status_calls: AtomicU64::new(0),
        queue_calls: AtomicU64::new(0),
        transfers: vec![
            make_transfer(
                "h1",
                "Show.S01E01",
                Some("tv-sonarr"),
                &[],
                "downloading",
                None,
            ),
            make_transfer("h2", "Show.S01E02", Some("tv"), &[], "seeding", None),
            make_transfer("h3", "Movie.2025", Some("radarr"), &[], "error", None),
        ],
    });
    // Adjust h1 and h3 progress < 1.0 so they count as active queue items.
    let mut transfers = probe.transfers.clone();
    transfers[0].progress = 0.5;
    transfers[2].progress = 0.25;
    let probe = Arc::new(CacheProbeControl {
        status_calls: AtomicU64::new(0),
        queue_calls: AtomicU64::new(0),
        transfers,
    });

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("f009-tok")),
                enable_sonarr_compat: true,
                enable_radarr_compat: true,
                ..Default::default()
            },
            control: Arc::clone(&probe) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // Concurrent /api/v1/status polls share a single cached status_json() fetch.
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .header(header::AUTHORIZATION, "Bearer f009-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let r2 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .header(header::AUTHORIZATION, "Bearer f009-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(probe.status_calls.load(Ordering::SeqCst), 1);

    // Module toggle invalidates status cache.
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/modules/indexers/toggle")
                .header(header::AUTHORIZATION, "Bearer f009-tok")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"enabled":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .header(header::AUTHORIZATION, "Bearer f009-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(probe.status_calls.load(Ordering::SeqCst), 2);

    // Config patch and vault mutation invalidate status cache.
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/v1/config")
                .header(header::AUTHORIZATION, "Bearer f009-tok")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .header(header::AUTHORIZATION, "Bearer f009-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(probe.status_calls.load(Ordering::SeqCst), 3);

    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/secrets/tmdb.api_key")
                .header(header::AUTHORIZATION, "Bearer f009-tok")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"value":"abc"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .header(header::AUTHORIZATION, "Bearer f009-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(probe.status_calls.load(Ordering::SeqCst), 4);

    // Single-entry LRU eviction preserves 31 existing entries when 33rd key is inserted.
    let cache = WebReadCache::new();
    for i in 0..33 {
        let k = format!("k{i}");
        let _ = WebReadCache::slot_for_key(&cache.wanted_missing, &k, Duration::from_secs(5));
    }
    {
        let guard = cache.wanted_missing.lock().unwrap();
        assert_eq!(guard.len(), 32);
        assert!(!guard.contains_key("k0"));
        assert!(guard.contains_key("k1"));
        assert!(guard.contains_key("k32"));
    }

    // Sonarr/Radarr queue/status uses lightweight transfers count without calling *_compat_queue.
    let sq = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/queue/status")
                .header("X-Api-Key", "f009-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sq.status(), StatusCode::OK);
    let sq_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(sq.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sq_json["totalCount"], 1);
    assert_eq!(sq_json["errors"], false);

    let rq = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/radarr/api/v3/queue/status")
                .header("X-Api-Key", "f009-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rq.status(), StatusCode::OK);
    let rq_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(rq.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(rq_json["totalCount"], 1);
    assert_eq!(rq_json["errors"], true);
    assert_eq!(probe.queue_calls.load(Ordering::SeqCst), 0);

    // WebSocket semaphore bounds concurrent connections and returns 503 when exhausted.
    let tel = Arc::new(WebTelemetryState::with_runtime(
        EventBus::default(),
        "http://127.0.0.1:8788".into(),
    ));
    let mut held = Vec::new();
    for _ in 0..MAX_CONCURRENT_WS_CONNECTIONS {
        held.push(tel.try_acquire_ws_permit().expect("permit available"));
    }
    assert!(tel.try_acquire_ws_permit().is_none());
    let limited_app = build_router_with_telemetry(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("f009-tok")),
                ..Default::default()
            },
            control: probe,
            mcp: None,
            events: EventBus::default(),
        },
        None,
        Arc::clone(&tel),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, limited_app).await;
    });
    assert_eq!(
        send_ws_upgrade_status(addr, "/ws/events?token=f009-tok", None).await,
        503
    );
    drop(held);
    assert_eq!(
        send_ws_upgrade_status(addr, "/ws/events?token=f009-tok", None).await,
        101
    );
    srv.abort();
}

#[tokio::test]
async fn f010_api_qa_query_validation_clamping_err_status_and_auth_order() {
    struct ErrorProbeControl;
    #[async_trait]
    impl ControlPlane for ErrorProbeControl {
        async fn status_json(&self) -> Result<Value> {
            Err(MonarrError::Policy("policy denied".into()))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("denied".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Err(MonarrError::NotFound("no config".into()))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_indexers(&self) -> Result<Value> {
            Err(MonarrError::Config("bad indexer cfg".into()))
        }
        async fn search_indexers(&self, _q: SearchQuery) -> Result<Value> {
            Err(MonarrError::RateLimited {
                retry_after_ms: 30_000,
            })
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Err(MonarrError::Policy("transfers denied".into()))
        }
        async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
            Err(MonarrError::NotFound("library missing".into()))
        }
        async fn guardian_audit(&self) -> Result<Value> {
            Err(MonarrError::Parse("bad audit".into()))
        }
        async fn mediaserver_status(&self) -> Result<Value> {
            Err(MonarrError::NotFound("no media server".into()))
        }
        async fn activity_history(&self, _item_id: Option<&str>, limit: usize) -> Result<Value> {
            Ok(json!({ "limit": limit }))
        }
        async fn horizon_conflicts(&self, _status: Option<&str>, limit: usize) -> Result<Value> {
            Ok(json!({ "limit": limit }))
        }
        async fn horizon_audit(&self, limit: usize) -> Result<Value> {
            Ok(json!({ "limit": limit }))
        }
        async fn youtube_channels_list(&self, query: Value) -> Result<Value> {
            Ok(json!({ "limit": query["limit"] }))
        }
        async fn youtube_videos_list(&self, query: Value) -> Result<Value> {
            Ok(json!({ "limit": query["limit"] }))
        }
    }

    let err_app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("f010-tok")),
                ..Default::default()
            },
            control: Arc::new(ErrorProbeControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // /api/v1/health is open (no 401) and truthfully reflects ControlPlane health:
    // 503 when ControlPlane::status_json() fails, 200 when healthy.
    let health_err = err_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_err.status(), StatusCode::SERVICE_UNAVAILABLE);

    let healthy_app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("f010-tok")),
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let health_ok = healthy_app
        .oneshot(
            Request::builder()
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_ok.status(), StatusCode::OK);

    // Unauth checks run BEFORE query extraction on scoring/explain, manual-import, metadata/lookup.
    for uri in [
        "/api/v1/scoring/explain",
        "/api/v1/manual-import",
        "/api/v1/metadata/lookup",
    ] {
        let unauth = err_app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "GET {uri}");

        let bad_q = err_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer f010-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_q.status(), StatusCode::BAD_REQUEST, "authed GET {uri}");
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(bad_q.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(body["error"].is_string());
    }

    // /api/v1/artwork/{id} remains signature-authed and returns JSON 400 when exp/sig missing.
    let art_bad = err_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/artwork/item1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(art_bad.status(), StatusCode::BAD_REQUEST);
    let art_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(art_bad.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(art_json["error"].is_string());

    // err_status mapping verified across all refactored routes.
    for (uri, expected_status) in [
        ("/api/v1/status", StatusCode::FORBIDDEN),
        ("/api/v1/config", StatusCode::NOT_FOUND),
        ("/api/v1/indexers", StatusCode::BAD_REQUEST),
        ("/api/v1/search?q=dune", StatusCode::TOO_MANY_REQUESTS),
        ("/api/v1/transfers", StatusCode::FORBIDDEN),
        ("/api/v1/library", StatusCode::NOT_FOUND),
        ("/api/v1/guardian/audit", StatusCode::BAD_REQUEST),
        ("/api/v1/mediaserver/status", StatusCode::NOT_FOUND),
    ] {
        let r = err_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer f010-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), expected_status, "err_status mismatch for {uri}");
    }

    // Limit clamping (1..=500) on history, horizon, youtube endpoints.
    for uri in [
        "/api/v1/activity/history?limit=9999",
        "/api/v1/horizon/conflicts?limit=9999",
        "/api/v1/horizon/audit?limit=9999",
        "/api/v1/youtube/channels?limit=9999",
        "/api/v1/youtube/videos?limit=9999",
    ] {
        let r = err_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer f010-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{uri}");
        let v: Value = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v["limit"], 500, "expected clamped limit 500 for {uri}");
    }

    // Library ?kind=bogus returns 400, and transfers/library omit limit when absent & clamp limit.
    let tc = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    *tc.transfers.write().await = vec![
        make_transfer("h1", "Alpha", None, &[], "seeding", None),
        make_transfer("h2", "Beta", None, &[], "seeding", None),
    ];
    let ok_app = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: tc,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let bad_kind = ok_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/library?kind=bogus")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_kind.status(), StatusCode::BAD_REQUEST);

    for uri in ["/api/v1/transfers?offset=0", "/api/v1/library?offset=0"] {
        let r = ok_app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v: Value = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            v.get("limit").is_none(),
            "{uri} must not serialize limit: null"
        );
    }

    for uri in [
        "/api/v1/transfers?offset=0&limit=9999",
        "/api/v1/library?offset=0&limit=9999",
    ] {
        let r = ok_app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v: Value = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v["limit"], 500, "{uri} must clamp limit to 500");
    }
}

#[tokio::test]
async fn f011_arr_compat_hardening() {
    struct ArrHealthControl {
        created_tag_calls: AtomicU64,
    }
    #[async_trait]
    impl ControlPlane for ArrHealthControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "runtime_mutations_locked": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("unused".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_indexers(&self) -> Result<Value> {
            Ok(json!({
                "indexers": [{
                    "id": "btn",
                    "name": "BTN",
                    "enabled": true,
                    "circuit_open_until": "2026-12-04T00:00:00Z",
                    "last_error": "timeout"
                }]
            }))
        }
        async fn sonarr_compat_tags(&self) -> Result<Value> {
            Ok(json!([{ "id": 11, "label": "4k" }]))
        }
        async fn arr_compat_tags(&self, _domain: &str) -> Result<Value> {
            Ok(json!([{ "id": 11, "label": "4k" }]))
        }
        async fn arr_compat_tag_create(&self, _domain: &str, label: &str) -> Result<Value> {
            self.created_tag_calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "id": 12, "label": label }))
        }
        async fn arr_compat_tag_update(
            &self,
            _domain: &str,
            id: u64,
            label: &str,
        ) -> Result<Value> {
            if id == 11 {
                Ok(json!({ "id": 11, "label": label }))
            } else {
                Err(MonarrError::NotFound(format!("tag {id} not found")))
            }
        }
        async fn calendar_events(
            &self,
            _start: Option<&str>,
            _end: Option<&str>,
            _include_unmonitored: bool,
            _horizon_overlay: Option<&str>,
        ) -> Result<Value> {
            Ok(json!({
                "count": 1,
                "items": [{
                    "kind": "tv",
                    "catalog_item_id": "sonarr:15",
                    "node_id": "sonarr:101",
                    "series_title": "Andor",
                    "title": "Kassa",
                    "season": 1,
                    "episode": 1,
                    "monitored": true,
                    "has_file": false,
                    "release_date": "2026-12-01"
                }]
            }))
        }
    }

    let ctrl = Arc::new(ArrHealthControl {
        created_tag_calls: AtomicU64::new(0),
    });
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("main-tok")),
                auth_bypass_local_lan: true,
                enable_sonarr_compat: true,
                sonarr_compat_api_key: Some(SecretString::new("dedicated-sonarr-key")),
                enable_radarr_compat: true,
                radarr_compat_api_key: Some(SecretString::new("dedicated-radarr-key")),
                ..Default::default()
            },
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // Dedicated compat key cannot be bypassed by LAN IP when auth_bypass_local_lan=true,
    // and returns {"message": "Unauthorized"}.
    let mut lan_unauth_req = Request::builder()
        .uri("/sonarr/api/v3/system/status")
        .body(Body::empty())
        .unwrap();
    lan_unauth_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 50], 4444))));
    let lan_unauth = app.clone().oneshot(lan_unauth_req).await.unwrap();
    assert_eq!(lan_unauth.status(), StatusCode::UNAUTHORIZED);
    let unauth_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(lan_unauth.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unauth_body["message"], "Unauthorized");

    // Invalid CSV numeric IDs return 400 Bad Request instead of unfiltered results.
    for uri in [
        "/sonarr/api/v3/episode?episodeIds=abc",
        "/sonarr/api/v3/episodefile?episodeFileIds=1,bad",
        "/radarr/api/v3/moviefile?movieFileIds=xyz",
    ] {
        let key = if uri.starts_with("/radarr") {
            "dedicated-radarr-key"
        } else {
            "dedicated-sonarr-key"
        };
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("X-Api-Key", key)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{uri}");
    }

    // PUT /tag/{id} stops creating duplicate tags.
    let put_match = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/sonarr/api/v3/tag/11")
                .header("X-Api-Key", "dedicated-sonarr-key")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"id":11,"label":"4k"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_match.status(), StatusCode::OK);
    let put_missing = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/sonarr/api/v3/tag/999")
                .header("X-Api-Key", "dedicated-sonarr-key")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"id":999,"label":"missing"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(ctrl.created_tag_calls.load(Ordering::SeqCst), 0);

    // /sonarr/api/v3/health populates real warnings from indexers & runtime lock.
    let health = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/health")
                .header("X-Api-Key", "dedicated-sonarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let health_arr: Value = serde_json::from_slice(
        &axum::body::to_bytes(health.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(health_arr.as_array().unwrap().len() >= 2);

    // /sonarr/api/v3/calendar returns TV episode array and system/status derives urlBase dynamically.
    let cal = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/calendar?includeSeries=true")
                .header("X-Api-Key", "dedicated-sonarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cal.status(), StatusCode::OK);
    let cal_arr: Value = serde_json::from_slice(
        &axum::body::to_bytes(cal.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cal_arr[0]["seriesId"], 15);
    assert_eq!(cal_arr[0]["series"]["title"], "Andor");

    let sys = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/system/status")
                .header("X-Api-Key", "dedicated-sonarr-key")
                .header("x-forwarded-prefix", "/proxy/sonarr")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let sys_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(sys.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sys_v["urlBase"], "/proxy/sonarr");
    assert_eq!(sys_v["authentication"], "forms");
}

#[tokio::test]
async fn f012_ws_cswsh_origin_and_media_missing_peer_ip_hardening() {
    let media_router = Router::new().route("/test.mkv", get(|| async { "ok" }));
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("f012-tok")),
                auth_bypass_local_lan: true,
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        Some(media_router),
    );

    // Mismatched Origin on GET WebSocket upgrade is blocked with 403 even with auth_bypass_local_lan=true.
    for ws_path in ["/ws/events", "/ws/globe"] {
        let mut req = Request::builder()
            .uri(ws_path)
            .header(header::HOST, "localhost:8787")
            .header(header::UPGRADE, "websocket")
            .header(header::CONNECTION, "Upgrade")
            .header(header::ORIGIN, "https://evil.example")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 25], 12345))));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "CSWSH {ws_path}");
    }

    // /media/* with peer_ip = None must NOT skip auth.
    let media_no_peer = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/media/test.mkv")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(media_no_peer.status(), StatusCode::UNAUTHORIZED);

    // Trust the direct peer only when LAN bypass is explicitly enabled.
    for (peer, forwarded, expected) in [
        ([192, 168, 1, 25], false, StatusCode::OK),
        ([127, 0, 0, 1], false, StatusCode::OK),
        ([127, 0, 0, 1], true, StatusCode::UNAUTHORIZED),
    ] {
        let mut request = Request::builder().uri("/media/test.mkv");
        if forwarded {
            request = request.header("x-forwarded-for", "203.0.113.42");
        }
        let mut req = request.body(Body::empty()).unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from((peer, 12345))));
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), expected);
    }
}

#[tokio::test]
async fn f022_f026_f027_movie_patch_compat_deletes_tags_and_read_caching() {
    type MovieUpdateCall = (String, Option<bool>, Option<i64>);
    #[derive(Default)]
    struct Batch2WebMock {
        movie_update_calls: Mutex<Vec<MovieUpdateCall>>,
        series_list_calls: AtomicU64,
        movie_list_calls: AtomicU64,
        library_calls: AtomicU64,
        tag_list_domains: Mutex<Vec<String>>,
        tag_update_calls: Mutex<Vec<(String, u64, String)>>,
        tag_delete_calls: Mutex<Vec<(String, u64)>>,
        series_delete_calls: Mutex<Vec<(u64, bool, bool)>>,
        episode_file_delete_calls: Mutex<Vec<u64>>,
        movie_delete_calls: Mutex<Vec<(u64, bool, bool)>>,
    }

    #[async_trait]
    impl ControlPlane for Batch2WebMock {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
            self.library_calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![])
        }
        async fn add_library_item(&self, _req: Value) -> Result<CatalogItem> {
            Ok(CatalogItem {
                id: "radarr:329865".into(),
                kind: MediaKind::Movie,
                title: "Arrival".into(),
                year: Some(2016),
                monitored: true,
                quality_profile: "UHD-Remux".into(),
                root_path: std::path::PathBuf::from("/movies/Arrival"),
                external_id: Some("329865".into()),
                status: "monitored".into(),
                metadata_json: json!({}),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            })
        }
        async fn movie_update(
            &self,
            item_id: &str,
            monitored: Option<bool>,
            quality_profile_id: Option<i64>,
        ) -> Result<Value> {
            self.movie_update_calls.lock().unwrap().push((
                item_id.to_string(),
                monitored,
                quality_profile_id,
            ));
            Ok(json!({
                "id": item_id,
                "monitored": monitored,
                "quality_profile_id": quality_profile_id,
            }))
        }
        async fn tv_apply_monitoring(&self, id: &str, monitor_type: &str) -> Result<Value> {
            Ok(json!({ "id": id, "monitor_type": monitor_type }))
        }
        async fn arr_compat_tags(&self, domain: &str) -> Result<Value> {
            self.tag_list_domains
                .lock()
                .unwrap()
                .push(domain.to_string());
            Ok(json!([{ "id": 7, "label": "uhd", "domain": domain }]))
        }
        async fn arr_compat_tag_create(&self, domain: &str, label: &str) -> Result<Value> {
            Ok(json!({ "id": 8, "label": label, "domain": domain }))
        }
        async fn arr_compat_tag_update(&self, domain: &str, id: u64, label: &str) -> Result<Value> {
            self.tag_update_calls
                .lock()
                .unwrap()
                .push((domain.to_string(), id, label.to_string()));
            Ok(json!({ "id": id, "label": label, "domain": domain }))
        }
        async fn arr_compat_tag_delete(&self, domain: &str, id: u64) -> Result<Value> {
            self.tag_delete_calls
                .lock()
                .unwrap()
                .push((domain.to_string(), id));
            Ok(json!({ "deleted": true, "id": id, "domain": domain }))
        }
        async fn sonarr_compat_series_list(&self, tvdb_id: Option<u64>) -> Result<Value> {
            self.series_list_calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!([{ "id": 15, "title": "Severance", "tvdbId": tvdb_id.unwrap_or(371980) }]))
        }
        async fn sonarr_compat_series_add(&self, body: Value) -> Result<Value> {
            Ok(json!({ "id": 16, "title": body["title"] }))
        }
        async fn sonarr_compat_series_update(&self, id: u64, body: Value) -> Result<Value> {
            Ok(json!({ "id": id, "monitored": body["monitored"] }))
        }
        async fn sonarr_compat_series_delete(
            &self,
            id: u64,
            delete_files: bool,
            add_import_exclusion: bool,
        ) -> Result<Value> {
            self.series_delete_calls
                .lock()
                .unwrap()
                .push((id, delete_files, add_import_exclusion));
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn sonarr_compat_episode_update(&self, id: u64, body: Value) -> Result<Value> {
            Ok(json!({ "id": id, "monitored": body["monitored"] }))
        }
        async fn sonarr_compat_episode_file_delete(&self, file_id: u64) -> Result<Value> {
            self.episode_file_delete_calls.lock().unwrap().push(file_id);
            Ok(json!({ "deleted": true, "id": file_id }))
        }
        async fn radarr_compat_movie_list(&self, tmdb_id: Option<u64>) -> Result<Value> {
            self.movie_list_calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!([{ "id": 329865, "title": "Arrival", "tmdbId": tmdb_id.unwrap_or(329865) }]))
        }
        async fn radarr_compat_movie_add(&self, body: Value) -> Result<Value> {
            Ok(json!({ "id": 329866, "title": body["title"] }))
        }
        async fn radarr_compat_movie_update(&self, id: u64, body: Value) -> Result<Value> {
            Ok(json!({ "id": id, "monitored": body["monitored"] }))
        }
        async fn radarr_compat_movie_delete(
            &self,
            id: u64,
            delete_files: bool,
            add_import_exclusion: bool,
        ) -> Result<Value> {
            self.movie_delete_calls
                .lock()
                .unwrap()
                .push((id, delete_files, add_import_exclusion));
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn radarr_compat_movie_file_delete(&self, file_id: u64) -> Result<Value> {
            Ok(json!({ "deleted": true, "id": file_id }))
        }
    }

    let ctrl = Arc::new(Batch2WebMock::default());
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("b2-tok")),
                enable_sonarr_compat: true,
                sonarr_compat_api_key: Some(SecretString::new("sonarr-k")),
                enable_radarr_compat: true,
                radarr_compat_api_key: Some(SecretString::new("radarr-k")),
                ..Default::default()
            },
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // 1. F-022: PATCH /api/v1/movies/{id} auth, validation, delegation.
    let unauth_patch = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/v1/movies/radarr:329865")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"monitored":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_patch.status(), StatusCode::UNAUTHORIZED);

    let empty_patch = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/v1/movies/radarr:329865")
                .header(header::AUTHORIZATION, "Bearer b2-tok")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_patch.status(), StatusCode::BAD_REQUEST);

    let ok_patch = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/v1/movies/radarr:329865")
                .header(header::AUTHORIZATION, "Bearer b2-tok")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"monitored":false,"quality_profile_id":6}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_patch.status(), StatusCode::OK);
    let patch_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(ok_patch.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(patch_body["id"], "radarr:329865");
    assert_eq!(patch_body["monitored"], false);
    assert_eq!(patch_body["quality_profile_id"], 6);
    assert_eq!(
        ctrl.movie_update_calls.lock().unwrap().as_slice(),
        &[("radarr:329865".to_string(), Some(false), Some(6))]
    );

    // 2. F-027: Tag list/update/delete across Sonarr & Radarr.
    for (prefix, key, domain) in [
        ("/sonarr", "sonarr-k", "sonarr"),
        ("/radarr", "radarr-k", "radarr"),
    ] {
        let get_tags = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("{prefix}/api/v3/tag"))
                    .header("X-Api-Key", key)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_tags.status(), StatusCode::OK);

        let bad_put = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("{prefix}/api/v3/tag/7"))
                    .header("X-Api-Key", key)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"label":"   "}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_put.status(), StatusCode::BAD_REQUEST);

        let put_tag = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("{prefix}/api/v3/tag/7"))
                    .header("X-Api-Key", key)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"label":"4k-dolby"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_tag.status(), StatusCode::OK);

        let del_tag = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("{prefix}/api/v3/tag/7"))
                    .header("X-Api-Key", key)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_tag.status(), StatusCode::OK);
        let del_tag_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("{prefix}/api/v3/tag/7"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_tag_unauth.status(), StatusCode::UNAUTHORIZED);
        let _ = domain;
    }
    assert_eq!(
        ctrl.tag_list_domains.lock().unwrap().as_slice(),
        &["sonarr".to_string(), "radarr".to_string()]
    );
    assert_eq!(
        ctrl.tag_update_calls.lock().unwrap().as_slice(),
        &[
            ("sonarr".to_string(), 7, "4k-dolby".to_string()),
            ("radarr".to_string(), 7, "4k-dolby".to_string()),
        ]
    );
    assert_eq!(
        ctrl.tag_delete_calls.lock().unwrap().as_slice(),
        &[("sonarr".to_string(), 7), ("radarr".to_string(), 7)]
    );

    // 3. F-027: Sonarr DELETE series/{id} and episodefile/{id} / episodeFile/{id} + Radarr DELETE movie/{id}.
    let del_series = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/sonarr/api/v3/series/15?deleteFiles=true&addImportListExclusion=true")
                .header("X-Api-Key", "sonarr-k")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_series.status(), StatusCode::OK);
    assert_eq!(
        ctrl.series_delete_calls.lock().unwrap().as_slice(),
        &[(15, true, true)]
    );

    for ep_path in [
        "/sonarr/api/v3/episodefile/999",
        "/sonarr/api/v3/episodeFile/1000",
    ] {
        let del_ep = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(ep_path)
                    .header("X-Api-Key", "sonarr-k")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_ep.status(), StatusCode::OK);
    }
    assert_eq!(
        ctrl.episode_file_delete_calls.lock().unwrap().as_slice(),
        &[999, 1000]
    );

    let del_movie = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/radarr/api/v3/movie/329865?deleteFiles=true&addImportExclusion=false")
                .header("X-Api-Key", "radarr-k")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_movie.status(), StatusCode::OK);
    assert_eq!(
        ctrl.movie_delete_calls.lock().unwrap().as_slice(),
        &[(329865, true, false)]
    );

    // 4. F-026: series_list & movie_list read caching and invalidation.
    for _ in 0..3 {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/series")
                    .header("X-Api-Key", "sonarr-k")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }
    assert_eq!(ctrl.series_list_calls.load(Ordering::SeqCst), 1);

    // Filtered query bypasses unfiltered cache.
    let r_filtered_s = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/series?tvdbId=371980")
                .header("X-Api-Key", "sonarr-k")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_filtered_s.status(), StatusCode::OK);
    assert_eq!(ctrl.series_list_calls.load(Ordering::SeqCst), 2);

    for _ in 0..3 {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/movie")
                    .header("X-Api-Key", "radarr-k")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }
    assert_eq!(ctrl.movie_list_calls.load(Ordering::SeqCst), 1);

    let r_filtered_m = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/radarr/api/v3/movie?tmdbId=329865")
                .header("X-Api-Key", "radarr-k")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_filtered_m.status(), StatusCode::OK);
    assert_eq!(ctrl.movie_list_calls.load(Ordering::SeqCst), 2);

    // Invalidate via Sonarr writes & /api/v1/tv/{id}/monitor.
    let sonarr_writes: Vec<(&str, &str, &str, Body)> = vec![
        (
            "POST",
            "/sonarr/api/v3/series",
            "sonarr-k",
            Body::from(r#"{"title":"New","tvdbId":1}"#),
        ),
        (
            "PUT",
            "/sonarr/api/v3/series/15",
            "sonarr-k",
            Body::from(r#"{"monitored":true}"#),
        ),
        (
            "DELETE",
            "/sonarr/api/v3/series/15",
            "sonarr-k",
            Body::empty(),
        ),
        (
            "PUT",
            "/sonarr/api/v3/episode/101",
            "sonarr-k",
            Body::from(r#"{"monitored":false}"#),
        ),
        (
            "DELETE",
            "/sonarr/api/v3/episodefile/999",
            "sonarr-k",
            Body::empty(),
        ),
        (
            "POST",
            "/sonarr/api/v3/tag",
            "sonarr-k",
            Body::from(r#"{"label":"t1"}"#),
        ),
        (
            "PUT",
            "/sonarr/api/v3/tag/7",
            "sonarr-k",
            Body::from(r#"{"label":"t2"}"#),
        ),
        ("DELETE", "/sonarr/api/v3/tag/7", "sonarr-k", Body::empty()),
    ];
    let mut expected_series_calls = 2;
    for (method, uri, key, body) in sonarr_writes {
        let mut rb = Request::builder()
            .method(method)
            .uri(uri)
            .header("X-Api-Key", key);
        if matches!(method, "POST" | "PUT") {
            rb = rb.header("content-type", "application/json");
        }
        let w = app.clone().oneshot(rb.body(body).unwrap()).await.unwrap();
        assert!(w.status().is_success(), "{method} {uri}");
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/series")
                    .header("X-Api-Key", "sonarr-k")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        expected_series_calls += 1;
        assert_eq!(
            ctrl.series_list_calls.load(Ordering::SeqCst),
            expected_series_calls,
            "cache not invalidated by {method} {uri}"
        );
    }

    // Invalidate via Radarr writes & /api/v1/movies/{id}, /api/v1/tv/*, /api/v1/library.
    let radarr_writes: Vec<(&str, &str, &str, Body)> = vec![
        (
            "POST",
            "/radarr/api/v3/movie",
            "radarr-k",
            Body::from(r#"{"title":"New","tmdbId":1}"#),
        ),
        (
            "PUT",
            "/radarr/api/v3/movie/329865",
            "radarr-k",
            Body::from(r#"{"monitored":true}"#),
        ),
        (
            "DELETE",
            "/radarr/api/v3/movie/329865",
            "radarr-k",
            Body::empty(),
        ),
        (
            "DELETE",
            "/radarr/api/v3/moviefile/888",
            "radarr-k",
            Body::empty(),
        ),
        (
            "POST",
            "/radarr/api/v3/tag",
            "radarr-k",
            Body::from(r#"{"label":"r1"}"#),
        ),
        (
            "PUT",
            "/radarr/api/v3/tag/7",
            "radarr-k",
            Body::from(r#"{"label":"r2"}"#),
        ),
        ("DELETE", "/radarr/api/v3/tag/7", "radarr-k", Body::empty()),
    ];
    let mut expected_movie_calls = 2;
    for (method, uri, key, body) in radarr_writes {
        let mut rb = Request::builder()
            .method(method)
            .uri(uri)
            .header("X-Api-Key", key);
        if matches!(method, "POST" | "PUT") {
            rb = rb.header("content-type", "application/json");
        }
        let w = app.clone().oneshot(rb.body(body).unwrap()).await.unwrap();
        assert!(w.status().is_success(), "{method} {uri}");
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/movie")
                    .header("X-Api-Key", "radarr-k")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        expected_movie_calls += 1;
        assert_eq!(
            ctrl.movie_list_calls.load(Ordering::SeqCst),
            expected_movie_calls,
            "cache not invalidated by {method} {uri}"
        );
    }

    // Native /api/v1/movies/{id}, /api/v1/tv/{id}/monitor, and /api/v1/library invalidate compat caches too.
    for (method, uri, body) in [
        (
            "PATCH",
            "/api/v1/movies/radarr:329865",
            r#"{"monitored":true}"#,
        ),
        (
            "POST",
            "/api/v1/tv/sonarr:15/monitor",
            r#"{"monitor_type":"all"}"#,
        ),
        (
            "POST",
            "/api/v1/library",
            r#"{"kind":"movie","title":"Arrival"}"#,
        ),
    ] {
        let w = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer b2-tok")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(w.status().is_success(), "{method} {uri}");

        let sr = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/series")
                    .header("X-Api-Key", "sonarr-k")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sr.status(), StatusCode::OK);
        expected_series_calls += 1;
        assert_eq!(
            ctrl.series_list_calls.load(Ordering::SeqCst),
            expected_series_calls,
            "series cache not invalidated by {method} {uri}"
        );

        let mr = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/movie")
                    .header("X-Api-Key", "radarr-k")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mr.status(), StatusCode::OK);
        expected_movie_calls += 1;
        assert_eq!(
            ctrl.movie_list_calls.load(Ordering::SeqCst),
            expected_movie_calls,
            "movie cache not invalidated by {method} {uri}"
        );
    }
}

#[tokio::test]
async fn f029_unsigned_artwork_urls_are_sanitized_across_handlers() {
    struct ArtworkSafetyMock;
    #[async_trait]
    impl ControlPlane for ArtworkSafetyMock {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
            Ok(vec![CatalogItem {
                id: "mov:1".into(),
                kind: MediaKind::Movie,
                title: "UnsafePoster".into(),
                year: Some(2025),
                monitored: true,
                quality_profile: "default".into(),
                root_path: std::path::PathBuf::from("/movies/UnsafePoster"),
                external_id: Some("1".into()),
                status: "monitored".into(),
                metadata_json: json!({
                    "poster_url": "/api/v1/artwork/mov%3A1",
                    "fanart_url": "/api/v1/artwork/mov%3A1?kind=fanart&exp=1999999999&sig=",
                }),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }])
        }
        async fn library_artwork_enrichment(&self) -> Result<Value> {
            Ok(json!({
                "artwork_mode": "prefer_plex",
                "items": {
                    "mov:1": {
                        "signed_poster_url": "/api/v1/artwork/mov%3A1?exp=1999999999",
                        "signed_fanart_url": "/api/v1/artwork/mov%3A1?kind=fanart&exp=1999999999&sig=valid-sig",
                    }
                }
            }))
        }
        async fn calendar_events(
            &self,
            _start: Option<&str>,
            _end: Option<&str>,
            _include_unmonitored: bool,
            _horizon_overlay: Option<&str>,
        ) -> Result<Value> {
            Ok(json!({
                "count": 2,
                "items": [
                    {
                        "id": "mov:1",
                        "poster_url": "/api/v1/artwork/mov%3A1",
                    },
                    {
                        "id": "mov:2",
                        "poster_url": "/api/v1/artwork/mov%3A2?exp=1999999999&sig=good-sig",
                    }
                ]
            }))
        }
        async fn movie_detail(&self, item_id: &str) -> Result<Value> {
            Ok(json!({
                "item": {
                    "id": item_id,
                    "metadata_json": {
                        "poster_url": "/api/v1/artwork/mov%3A1",
                        "fanart_url": "https://image.tmdb.org/t/p/w1280/ok.jpg",
                    }
                }
            }))
        }
        async fn artwork_candidates(&self, _item_id: &str, _kind: &str) -> Result<Value> {
            Ok(json!({
                "candidates": [
                    { "source": "local", "url": "/api/v1/artwork/mov%3A1" },
                    { "source": "plex", "url": "/api/v1/artwork/mov%3A1?exp=1999999999&sig=cand-sig" }
                ]
            }))
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("art-tok")),
                ..Default::default()
            },
            control: Arc::new(ArtworkSafetyMock),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // /api/v1/library omits unsigned poster_url & empty-sig signed_poster_url, keeps valid signed fanart_url.
    let lib_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/library")
                .header(header::AUTHORIZATION, "Bearer art-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(lib_resp.status(), StatusCode::OK);
    let lib_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(lib_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(lib_json["items"][0]["metadata_json"]
        .get("poster_url")
        .is_none());
    assert_eq!(
        lib_json["items"][0]["metadata_json"]["fanart_url"],
        "/api/v1/artwork/mov%3A1?kind=fanart&exp=1999999999&sig=valid-sig"
    );

    // /api/v1/calendar omits unsigned poster_url, preserves signed poster_url.
    let cal_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/calendar")
                .header(header::AUTHORIZATION, "Bearer art-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cal_resp.status(), StatusCode::OK);
    let cal_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(cal_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(cal_json["items"][0].get("poster_url").is_none());
    assert_eq!(
        cal_json["items"][1]["poster_url"],
        "/api/v1/artwork/mov%3A2?exp=1999999999&sig=good-sig"
    );

    // /api/v1/movies/{id} and /api/v1/library/{id}/artwork/candidates sanitize unsigned URLs.
    let det_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/movies/mov:1")
                .header(header::AUTHORIZATION, "Bearer art-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(det_resp.status(), StatusCode::OK);
    let det_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(det_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(det_json["item"]["metadata_json"]
        .get("poster_url")
        .is_none());
    assert_eq!(
        det_json["item"]["metadata_json"]["fanart_url"],
        "https://image.tmdb.org/t/p/w1280/ok.jpg"
    );

    let cand_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/library/mov:1/artwork/candidates")
                .header(header::AUTHORIZATION, "Bearer art-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cand_resp.status(), StatusCode::OK);
    let cand_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(cand_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(cand_json["candidates"][0].get("url").is_none());
    assert_eq!(
        cand_json["candidates"][1]["url"],
        "/api/v1/artwork/mov%3A1?exp=1999999999&sig=cand-sig"
    );
}

#[tokio::test]
async fn api_indexer_test_returns_structured_ok_false_for_credential_and_indexer_errors() {
    struct IndexerTestControl;

    #[async_trait]
    impl ControlPlane for IndexerTestControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(vec![])
        }
        async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
            Ok(vec![])
        }
        async fn test_indexer_for_settings(&self, id: &str) -> Result<String> {
            match id {
                "btn-rpc" => Ok("BTN JSON-RPC v1 OK".to_string()),
                "ptp-native" => Err(MonarrError::Config(
                    "PTP indexer 'ptp-native' has identical ApiUser and ApiKey".to_string(),
                )),
                "hdbits-native" => Err(MonarrError::Indexer {
                    indexer: "hdbits-native".to_string(),
                    message: "HTTP 401 unauthorized".to_string(),
                }),
                _ => Err(MonarrError::NotFound(format!("indexer '{id}' not found"))),
            }
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("idx-tok")),
                ..Default::default()
            },
            control: Arc::new(IndexerTestControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let ok_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/indexers/btn-rpc/test")
                .header(header::AUTHORIZATION, "Bearer idx-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let ok_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(ok_resp.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ok_json["ok"], true);
    assert_eq!(ok_json["message"], "BTN JSON-RPC v1 OK");

    for (id, expected_substr) in [
        ("ptp-native", "identical ApiUser and ApiKey"),
        ("hdbits-native", "HTTP 401 unauthorized"),
    ] {
        let err_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/indexers/{id}/test"))
                    .header(header::AUTHORIZATION, "Bearer idx-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(err_resp.status(), StatusCode::BAD_GATEWAY);
        let err_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(err_resp.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(err_json["ok"], false);
        assert!(
            err_json["error"]
                .as_str()
                .unwrap_or_default()
                .contains(expected_substr),
            "expected error for {id} to contain {expected_substr:?}, got {err_json}"
        );
    }

    let missing_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/indexers/unknown-idx/test")
                .header(header::AUTHORIZATION, "Bearer idx-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn f068_queue_caching_coalesces_and_compat_auth_fail_closed_behavior() {
    struct QueueProbeControl {
        sonarr_q_calls: AtomicU64,
        radarr_q_calls: AtomicU64,
        activity_q_calls: AtomicU64,
        transfers_calls: AtomicU64,
    }
    #[async_trait]
    impl ControlPlane for QueueProbeControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            self.transfers_calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![make_transfer(
                "q1",
                "Show.S01E01",
                Some("tv-sonarr"),
                &[],
                "downloading",
                None,
            )])
        }
        async fn sonarr_compat_queue(&self) -> Result<Value> {
            self.sonarr_q_calls.fetch_add(1, Ordering::SeqCst);
            Ok(
                json!({ "page": 1, "pageSize": 20, "totalRecords": 1, "records": [{ "id": 1, "title": "Show.S01E01" }] }),
            )
        }
        async fn radarr_compat_queue(&self) -> Result<Value> {
            self.radarr_q_calls.fetch_add(1, Ordering::SeqCst);
            Ok(
                json!({ "page": 1, "pageSize": 20, "totalRecords": 1, "records": [{ "id": 2, "title": "Movie.2025" }] }),
            )
        }
        async fn activity_queue(&self) -> Result<Value> {
            self.activity_q_calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "count": 1, "items": [{ "id": "q1" }] }))
        }
    }

    let probe = Arc::new(QueueProbeControl {
        sonarr_q_calls: AtomicU64::new(0),
        radarr_q_calls: AtomicU64::new(0),
        activity_q_calls: AtomicU64::new(0),
        transfers_calls: AtomicU64::new(0),
    });
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("main-tok")),
                auth_bypass_local_lan: true,
                enable_sonarr_compat: true,
                sonarr_compat_api_key: Some(SecretString::new("sonarr-only-key")),
                enable_radarr_compat: true,
                radarr_compat_api_key: Some(SecretString::new("")),
                ..Default::default()
            },
            control: Arc::clone(&probe) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // Concurrent/repeated queue polls coalesce onto 1 backend call per 3s cache slot.
    for _ in 0..3 {
        let sr = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/sonarr/api/v3/queue")
                    .header("X-Api-Key", "sonarr-only-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sr.status(), StatusCode::OK);

        let rr = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/queue")
                    .header("X-Api-Key", "main-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rr.status(), StatusCode::OK);

        let ar = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/activity/queue")
                    .header(header::AUTHORIZATION, "Bearer main-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ar.status(), StatusCode::OK);

        let qr = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers")
                    .header(header::AUTHORIZATION, "Bearer main-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(qr.status(), StatusCode::OK);
    }
    assert_eq!(probe.sonarr_q_calls.load(Ordering::SeqCst), 1);
    assert_eq!(probe.radarr_q_calls.load(Ordering::SeqCst), 1);
    assert_eq!(probe.activity_q_calls.load(Ordering::SeqCst), 1);
    assert_eq!(probe.transfers_calls.load(Ordering::SeqCst), 1);

    // Reproduce live NAS deployment behavior: sonarr_compat_api_key configured -> 401 on LAN without key,
    // radarr_compat_api_key empty + auth_bypass_local_lan=true -> 200 on direct LAN, 401 when proxied.
    let mut lan_sonarr = Request::builder()
        .uri("/sonarr/api/v3/system/status")
        .body(Body::empty())
        .unwrap();
    lan_sonarr
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 168, 10, 50], 1234))));
    assert_eq!(
        app.clone().oneshot(lan_sonarr).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    let mut lan_radarr = Request::builder()
        .uri("/radarr/api/v3/system/status")
        .body(Body::empty())
        .unwrap();
    lan_radarr
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 168, 10, 50], 1234))));
    assert_eq!(
        app.clone().oneshot(lan_radarr).await.unwrap().status(),
        StatusCode::OK
    );

    let mut proxied_radarr = Request::builder()
        .uri("/radarr/api/v3/system/status")
        .header("X-Forwarded-For", "192.168.1.50")
        .body(Body::empty())
        .unwrap();
    proxied_radarr
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 168, 10, 50], 1234))));
    assert_eq!(
        app.oneshot(proxied_radarr).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn api_and_mcp_hardening_enforces_host_guard_rate_limit_headers_and_payload_limits() {
    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let mcp = McpServer::new(Arc::clone(&control));
    let state = WebAppState {
        cfg: WebConfig {
            auth_token: Some(SecretString::new("hardened-token")),
            enable_ui: false,
            enable_mcp_http: true,
            allowed_hosts: vec!["monarr.home.arpa".to_string()],
            auth_max_failures: 3,
            auth_ban_secs: 60,
            ..Default::default()
        },
        control,
        mcp: Some(Arc::new(mcp)),
        events: EventBus::default(),
    };
    let app = build_router(state, None);

    // 1. DNS-rebinding Host guard rejects unknown external Hostnames (403) and allows localhost / allowed_hosts.
    let evil_host = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .header(header::HOST, "evil.attacker.com:8787")
                .header(header::AUTHORIZATION, "Bearer hardened-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(evil_host.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        evil_host
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );

    let allowed_host = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .header(header::HOST, "monarr.home.arpa:8787")
                .header(header::AUTHORIZATION, "Bearer hardened-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(allowed_host.status(), StatusCode::OK);
    assert_eq!(
        allowed_host
            .headers()
            .get(header::X_FRAME_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
    assert_eq!(
        allowed_host
            .headers()
            .get(header::REFERRER_POLICY)
            .and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert_eq!(
        allowed_host
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    // 2. HTTP /mcp enforces Content-Type: application/json (415) and MAX_MCP_MESSAGE_BYTES (413).
    let wrong_ct = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::HOST, "localhost:8787")
                .header(header::AUTHORIZATION, "Bearer hardened-token")
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_ct.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let too_large_body = vec![b' '; monarr_mcp::MAX_MCP_MESSAGE_BYTES + 16];
    let too_large = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::HOST, "localhost:8787")
                .header(header::AUTHORIZATION, "Bearer hardened-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(too_large_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 3. AuthRateLimiter locks out repeated bad tokens with 429 + Retry-After.
    let attacker_ip = SocketAddr::from(([198, 51, 100, 9], 44444));
    for _ in 0..3 {
        let mut bad_req = Request::builder()
            .uri("/api/v1/status")
            .header(header::HOST, "localhost:8787")
            .header(header::AUTHORIZATION, "Bearer wrong-token")
            .body(Body::empty())
            .unwrap();
        bad_req.extensions_mut().insert(ConnectInfo(attacker_ip));
        let resp = app.clone().oneshot(bad_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    let mut locked_req = Request::builder()
        .uri("/api/v1/status")
        .header(header::HOST, "localhost:8787")
        .header(header::AUTHORIZATION, "Bearer hardened-token")
        .body(Body::empty())
        .unwrap();
    locked_req.extensions_mut().insert(ConnectInfo(attacker_ip));
    let locked_resp = app.oneshot(locked_req).await.unwrap();
    assert_eq!(locked_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(locked_resp.headers().contains_key(header::RETRY_AFTER));
}

#[tokio::test]
async fn mcp_http_returns_503_with_unavailable_header_when_bridge_absent() {
    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let state = WebAppState {
        cfg: WebConfig {
            auth_token: Some(SecretString::new("secret-token")),
            enable_ui: false,
            enable_mcp_http: true,
            ..Default::default()
        },
        control,
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router(state, None);

    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let unavail = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unavail.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        unavail
            .headers()
            .get("x-monarr-module-unavailable")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        unavail
            .headers()
            .get("x-monarr-module-state")
            .and_then(|v| v.to_str().ok()),
        Some("not_compiled")
    );
}

#[tokio::test]
async fn guardian_prune_selected_and_history_endpoints_forward_hashes_and_limit() {
    struct GuardianControl;
    #[async_trait]
    impl ControlPlane for GuardianControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("not used".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn guardian_prune_selected_reviewed(
            &self,
            dry_run: Option<bool>,
            policy: Option<DeletePolicy>,
            info_hashes: Option<Vec<String>>,
            principal: &str,
            review_digest: Option<&str>,
            policy_digest: Option<&str>,
        ) -> Result<Value> {
            let eff_dry = dry_run.unwrap_or(true);
            let expected_principal = monarr_core::principal_from_secret("bearer", "g-tok");
            if !eff_dry
                && (principal != expected_principal
                    || review_digest != Some("g-rev-1")
                    || policy_digest != Some("g-pol-1"))
            {
                return Err(MonarrError::Policy(
                    "guardian review_digest mismatch or wrong principal".into(),
                ));
            }
            Ok(json!({
                "dry_run": eff_dry,
                "policy_used": policy.unwrap_or(DeletePolicy::SafeHardlink),
                "pruned": info_hashes.unwrap_or_default(),
                "items": [],
                "review_digest": "g-rev-1",
                "policy_digest": "g-pol-1",
            }))
        }
        async fn guardian_history(&self, limit: usize) -> Result<Value> {
            Ok(json!({
                "limit": limit,
                "entries": [
                    {
                        "id": "log-1",
                        "info_hash": "abc123",
                        "classification": "Unregistered",
                        "action": "pruned",
                        "dry_run": false,
                        "reason": "tracker reported unregistered",
                        "created_at": "2026-12-04T18:00:00Z"
                    }
                ]
            }))
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("g-tok")),
                ..Default::default()
            },
            control: Arc::new(GuardianControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let preview_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/guardian/prune")
                .header(header::AUTHORIZATION, "Bearer g-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"dry_run":true,"delete_policy":"torrent_only","info_hashes":["abc123"]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(preview_resp.status(), StatusCode::OK);
    let preview_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(preview_resp.into_body(), 16384)
            .await
            .unwrap(),
    )
    .unwrap();
    let rd = preview_body["review_digest"].as_str().unwrap();
    let pd = preview_body["policy_digest"].as_str().unwrap();

    let prune_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/guardian/prune")
                .header(header::AUTHORIZATION, "Bearer g-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "dry_run": false,
                        "delete_policy": "torrent_only",
                        "info_hashes": ["abc123"],
                        "review_digest": rd,
                        "policy_digest": pd,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prune_resp.status(), StatusCode::OK);
    let prune_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(prune_resp.into_body(), 16384)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(prune_body["dry_run"], false);
    assert_eq!(prune_body["policy_used"], "torrent_only");
    assert_eq!(prune_body["pruned"], json!(["abc123"]));

    let hist_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/guardian/history?limit=999")
                .header(header::AUTHORIZATION, "Bearer g-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hist_resp.status(), StatusCode::OK);
    let hist_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(hist_resp.into_body(), 16384)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(hist_body["limit"], 200);
    assert_eq!(hist_body["entries"][0]["action"], "pruned");
}

#[test]
fn prune_body_deserializes_canonical_legacy_aliases_and_additive_fields() {
    let canonical: PruneBody = serde_json::from_str(
        r#"{"dry_run":false,"delete_policy":"torrent_only","info_hashes":["h1","h2"],"future_field":true}"#,
    )
    .unwrap();
    assert_eq!(canonical.dry_run, Some(false));
    assert_eq!(canonical.delete_policy, Some(DeletePolicy::TorrentOnly));
    assert_eq!(
        canonical.info_hashes,
        Some(vec!["h1".to_string(), "h2".to_string()])
    );

    let aliased: PruneBody =
        serde_json::from_str(r#"{"dry_run":false,"policy":"torrent_only","hashes":["legacy1"]}"#)
            .unwrap();
    assert_eq!(aliased.dry_run, Some(false));
    assert_eq!(aliased.delete_policy, Some(DeletePolicy::TorrentOnly));
    assert_eq!(aliased.info_hashes, Some(vec!["legacy1".to_string()]));

    let empty_sel: PruneBody =
        serde_json::from_str(r#"{"dry_run":false,"info_hashes":[]}"#).unwrap();
    assert_eq!(empty_sel.info_hashes, Some(vec![]));
}

#[tokio::test]
async fn guardian_prune_accepts_legacy_aliases_and_rejects_empty_selection() {
    struct GuardianAliasControl;
    #[async_trait]
    impl ControlPlane for GuardianAliasControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("not used".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn guardian_prune_selected_reviewed(
            &self,
            dry_run: Option<bool>,
            policy: Option<DeletePolicy>,
            info_hashes: Option<Vec<String>>,
            principal: &str,
            review_digest: Option<&str>,
            policy_digest: Option<&str>,
        ) -> Result<Value> {
            let eff_dry = dry_run.unwrap_or(true);
            let expected_principal = monarr_core::principal_from_secret("bearer", "g-tok");
            if !eff_dry
                && (principal != expected_principal
                    || review_digest != Some("alias-rev-1")
                    || policy_digest != Some("alias-pol-1"))
            {
                return Err(MonarrError::Policy(
                    "guardian review_digest mismatch or wrong principal".into(),
                ));
            }
            Ok(json!({
                "dry_run": eff_dry,
                "policy_used": policy.unwrap_or(DeletePolicy::SafeHardlink),
                "pruned": info_hashes,
                "review_digest": "alias-rev-1",
                "policy_digest": "alias-pol-1",
            }))
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("g-tok")),
                ..Default::default()
            },
            control: Arc::new(GuardianAliasControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // Legacy aliases `hashes` + `policy` are accepted additively (2-phase preview -> apply).
    let alias_prev = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/guardian/prune")
                .header(header::AUTHORIZATION, "Bearer g-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"dry_run":true,"policy":"torrent_only","hashes":["legacy1"]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alias_prev.status(), StatusCode::OK);
    let alias_prev_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(alias_prev.into_body(), 16384)
            .await
            .unwrap(),
    )
    .unwrap();
    let alias_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/guardian/prune")
                .header(header::AUTHORIZATION, "Bearer g-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "dry_run": false,
                        "policy": "torrent_only",
                        "hashes": ["legacy1"],
                        "review_digest": alias_prev_body["review_digest"],
                        "policy_digest": alias_prev_body["policy_digest"],
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alias_resp.status(), StatusCode::OK);
    let alias_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(alias_resp.into_body(), 16384)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(alias_body["dry_run"], false);
    assert_eq!(alias_body["policy_used"], "torrent_only");
    assert_eq!(alias_body["pruned"], json!(["legacy1"]));

    // Explicit empty `info_hashes: []` must fail closed with HTTP 400.
    for bad_payload in [
        r#"{"dry_run":false,"delete_policy":"torrent_only","info_hashes":[]}"#,
        r#"{"dry_run":false,"policy":"torrent_only","hashes":[]}"#,
        r#"{"dry_run":false,"delete_policy":"torrent_only","info_hashes":["   "]}"#,
    ] {
        let empty_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/guardian/prune")
                    .header(header::AUTHORIZATION, "Bearer g-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(bad_payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            empty_resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for payload {bad_payload}"
        );
    }

    // Omitted `info_hashes` remains valid for full live prune (2-phase preview -> apply).
    let all_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/guardian/prune")
                .header(header::AUTHORIZATION, "Bearer g-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "dry_run": false,
                        "delete_policy": "torrent_only",
                        "review_digest": alias_prev_body["review_digest"],
                        "policy_digest": alias_prev_body["policy_digest"],
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(all_resp.status(), StatusCode::OK);
    let all_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(all_resp.into_body(), 16384)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(all_body["policy_used"], "torrent_only");
    assert!(all_body["pruned"].is_null());
}

#[tokio::test]
async fn api_transfer_bindings_and_node_priority_enforce_auth_and_validate_inputs() {
    struct ProvenanceControl;
    #[async_trait]
    impl ControlPlane for ProvenanceControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("not used".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn bind_transfer_files(&self, info_hash: &str, req: Value) -> Result<Value> {
            Ok(
                json!({ "info_hash": info_hash, "bindings_received": req["bindings"].as_array().map(|a| a.len()).unwrap_or(0) }),
            )
        }
        async fn set_library_node_priority(
            &self,
            item_id: &str,
            node_id: &str,
            priority: u8,
        ) -> Result<Value> {
            Ok(json!({
                "catalog_item_id": item_id,
                "catalog_node_id": node_id,
                "priority": priority
            }))
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("p-tok")),
                ..Default::default()
            },
            control: Arc::new(ProvenanceControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/transfers/abc123/bindings")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"bindings":[{"file_index":0,"catalog_item_id":"i1"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let bind_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/transfers/abc123/bindings")
                .header(header::AUTHORIZATION, "Bearer p-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"bindings":[{"file_index":0,"catalog_item_id":"item-1","catalog_node_id":"ep-1"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bind_ok.status(), StatusCode::OK);
    let bind_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(bind_ok.into_body(), 16384)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(bind_body["info_hash"], "abc123");
    assert_eq!(bind_body["bindings_received"], 1);

    let bad_prio = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/library/item-1/nodes/ep-1/priority")
                .header(header::AUTHORIZATION, "Bearer p-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"priority":"ultra"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_prio.status(), StatusCode::BAD_REQUEST);

    let prio_ok = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/library/item-1/nodes/ep-1/priority")
                .header(header::AUTHORIZATION, "Bearer p-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"priority":"high"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prio_ok.status(), StatusCode::OK);
    let prio_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(prio_ok.into_body(), 16384)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(prio_body["priority"], 6);
}

#[tokio::test]
async fn f072_arr_v3_discovery_pagination_grab_and_episode_monitor() {
    struct ArrDiscoveryControl {
        duplicate: AtomicBool,
        locked: AtomicBool,
        backup_fail: AtomicBool,
        naming_tv: tokio::sync::RwLock<Value>,
        resumed: tokio::sync::RwLock<Vec<String>>,
        ep_updates: tokio::sync::RwLock<Vec<u64>>,
    }
    #[async_trait]
    impl ControlPlane for ArrDiscoveryControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({
                "runtime_mutations_locked": self.locked.load(Ordering::SeqCst),
                "clients": [
                    { "kind": "qbittorrent", "name": "seedbox-qb", "reachable": true },
                    { "kind": "usenet", "name": "Monarr Usenet", "reachable": true }
                ]
            }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            let mut cfg = MonarrConfig::default();
            cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
                id: Some("seedbox-qb".into()),
                url: "https://qb.example.com:8443".into(),
                username: "alice".into(),
                password: SecretString::new("super-secret-qb-pass"),
                default_category: Some("tv-sonarr".into()),
                read_only: false,
                allowed_write_categories: vec![],
                audit_concurrency: 4,
                ..Default::default()
            });
            cfg.arr.notifications.channels = vec![monarr_core::config::NotificationChannelConfig {
                name: "Discord".into(),
                kind: "webhook".into(),
                target: "https://discord.com/api/webhooks/123?token=secret_tok".into(),
                webhook_secret: Some(SecretString::new("wh-secret")),
                enabled: true,
                allow_local: false,
            }];
            cfg.to_redacted_json()
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn naming_config_get(&self, kind: MediaKind) -> Result<Value> {
            if kind == MediaKind::Tv {
                Ok(self.naming_tv.read().await.clone())
            } else {
                Err(MonarrError::ModuleUnavailable("media".into()))
            }
        }
        async fn naming_config_set(&self, _kind: MediaKind, req: Value) -> Result<Value> {
            *self.naming_tv.write().await = req.clone();
            Ok(req)
        }
        async fn sonarr_compat_queue(&self) -> Result<Value> {
            if self.duplicate.load(Ordering::SeqCst) {
                return Ok(json!({"records":[
                    {"id":10,"downloadId":"HASH10"},
                    {"id":10,"downloadId":"SIBLING"}
                ]}));
            }
            Ok(json!({
                "page": 1,
                "pageSize": 20,
                "totalRecords": 3,
                "records": [
                    { "id": 10, "seriesId": 1, "episodeId": 101, "downloadId": "HASH10", "title": "Ep1" },
                    { "id": 20, "seriesId": 1, "episodeId": 102, "downloadId": "HASH20", "title": "Ep2" },
                    { "id": 30, "seriesId": 2, "episodeId": 201, "downloadId": "HASH30", "title": "Ep3" }
                ]
            }))
        }
        async fn radarr_compat_queue(&self) -> Result<Value> {
            Ok(json!({
                "page": 1,
                "pageSize": 20,
                "totalRecords": 2,
                "records": [
                    { "id": 11, "movieId": 55, "downloadId": "MHASH1", "title": "Movie1" },
                    { "id": 12, "movieId": 77, "downloadId": "MHASH2", "title": "Movie2" }
                ]
            }))
        }
        async fn sonarr_compat_history(&self, _page_size: usize) -> Result<Value> {
            let recs: Vec<Value> = (1..=5)
                .map(|i| json!({ "id": i, "sourceTitle": format!("Hist{i}") }))
                .collect();
            Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 5, "records": recs }))
        }
        async fn sonarr_compat_wanted(&self, _cutoff: bool, _page_size: usize) -> Result<Value> {
            let recs: Vec<Value> = (1..=5)
                .map(|i| json!({ "id": i, "title": format!("Want{i}") }))
                .collect();
            Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 5, "records": recs }))
        }
        async fn radarr_compat_wanted(&self, _cutoff: bool, _page_size: usize) -> Result<Value> {
            let recs: Vec<Value> = (1..=5)
                .map(|i| json!({ "id": i, "title": format!("Cutoff{i}") }))
                .collect();
            Ok(json!({ "page": 1, "pageSize": 50, "totalRecords": 5, "records": recs }))
        }
        async fn control_transfer(
            &self,
            info_hash: &str,
            _action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            if self.locked.load(Ordering::SeqCst) {
                return Err(MonarrError::Policy("locked".into()));
            }
            self.resumed.write().await.push(info_hash.to_string());
            Ok(())
        }
        async fn sonarr_compat_episode_update(&self, id: u64, body: Value) -> Result<Value> {
            if id == 999 {
                return Err(MonarrError::NotFound("episode 999 not found".into()));
            }
            self.ep_updates.write().await.push(id);
            Ok(json!({ "id": id, "monitored": body["monitored"] }))
        }
        async fn arr_compat_backups_list(&self, domain: &str) -> Result<Value> {
            if self.backup_fail.load(Ordering::SeqCst) {
                return Err(MonarrError::Database("backups unavailable".into()));
            }
            match domain {
                "sonarr" => Ok(json!([
                    { "id": 1, "name": "sonarr_backup_2026_12_12.zip", "type": "manual", "size": 1024 }
                ])),
                "radarr" => Ok(json!([
                    { "id": 2, "name": "radarr_backup_2026_12_12.zip", "type": "scheduled", "size": 2048 }
                ])),
                other => Err(MonarrError::NotFound(format!("unknown domain {other}"))),
            }
        }
    }

    let ctrl = Arc::new(ArrDiscoveryControl {
        duplicate: AtomicBool::new(false),
        locked: AtomicBool::new(false),
        backup_fail: AtomicBool::new(false),
        naming_tv: tokio::sync::RwLock::new(
            serde_json::to_value(monarr_scoring::SonarrNamingConfig::default()).unwrap(),
        ),
        resumed: tokio::sync::RwLock::new(Vec::new()),
        ep_updates: tokio::sync::RwLock::new(Vec::new()),
    });
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                enable_sonarr_compat: true,
                sonarr_compat_api_key: Some(SecretString::new("sk")),
                enable_radarr_compat: true,
                radarr_compat_api_key: Some(SecretString::new("rk")),
                ..Default::default()
            },
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // /api/system/status alias and derive_url_base
    for (uri, key, exp_base) in [
        ("/sonarr/api/system/status", "sk", "/sonarr"),
        ("/radarr/api/system/status", "rk", "/radarr"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("X-Api-Key", key)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v["urlBase"], exp_base);
    }

    // Unauthenticated requests to new endpoints fail closed with 401.
    for uri in [
        "/sonarr/api/v3/config/naming",
        "/sonarr/api/v3/config/host",
        "/sonarr/api/v3/config/mediamanagement",
        "/sonarr/api/v3/downloadclient",
        "/sonarr/api/v3/notification",
        "/sonarr/api/v3/queue/details",
        "/radarr/api/v3/config/naming",
        "/radarr/api/v3/downloadclient",
    ] {
        let r = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{uri}");
    }

    // /config/naming GET/PUT + /config/host + /config/mediamanagement + /downloadclient + /notification + /system/backup
    let naming_put = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/sonarr/api/v3/config/naming")
                .header("X-Api-Key", "sk")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "renameEpisodes": false, "seriesFolderFormat": "{Series Title}" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(naming_put.status(), StatusCode::OK);
    let naming_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(naming_put.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(naming_v["renameEpisodes"], false);

    // Radarr naming falls back cleanly on ModuleUnavailable
    let r_naming = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/radarr/api/v3/config/naming")
                .header("X-Api-Key", "rk")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_naming.status(), StatusCode::OK);

    let dc_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/downloadclient")
                .header("X-Api-Key", "sk")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dc_resp.status(), StatusCode::OK);
    let dc_txt = String::from_utf8(
        axum::body::to_bytes(dc_resp.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!dc_txt.contains("super-secret-qb-pass"));
    assert!(dc_txt.contains("seedbox-qb"));
    assert!(!dc_txt.contains("MonarrNativeBt"));

    let notif_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/notification")
                .header("X-Api-Key", "sk")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(notif_resp.status(), StatusCode::OK);
    let notif_txt = String::from_utf8(
        axum::body::to_bytes(notif_resp.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!notif_txt.contains("secret_tok"));
    assert!(!notif_txt.contains("wh-secret"));

    // Exercise the unauthenticated backup client separately from the discovery
    // client. Failed authorizations are rate limited per source address.
    let peer: std::net::SocketAddr = "192.0.2.7:42000".parse().unwrap();
    for (uri, wrong_key) in [
        ("/sonarr/api/v3/system/backup", "rk"),
        ("/radarr/api/v3/system/backup", "sk"),
    ] {
        for key in [None, Some(wrong_key)] {
            let mut req = Request::builder()
                .uri(uri)
                .extension(axum::extract::ConnectInfo(peer));
            if let Some(key) = key {
                req = req.header("X-Api-Key", key);
            }
            let r = app
                .clone()
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }
    }

    for (uri, key, exp_id, exp_name, exp_type) in [
        (
            "/sonarr/api/v3/system/backup",
            "sk",
            1,
            "sonarr_backup_2026_12_12.zip",
            "manual",
        ),
        (
            "/radarr/api/v3/system/backup",
            "rk",
            2,
            "radarr_backup_2026_12_12.zip",
            "scheduled",
        ),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("X-Api-Key", key)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        let arr: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(arr.as_array().unwrap().len(), 1, "{uri}");
        assert_eq!(arr[0]["id"], exp_id, "{uri}");
        assert_eq!(arr[0]["name"], exp_name, "{uri}");
        assert_eq!(arr[0]["type"], exp_type, "{uri}");
    }

    ctrl.backup_fail.store(true, Ordering::SeqCst);
    for (uri, key) in [
        ("/sonarr/api/v3/system/backup", "sk"),
        ("/radarr/api/v3/system/backup", "rk"),
    ] {
        let err_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("X-Api-Key", key)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            err_resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{uri}"
        );
    }
    ctrl.backup_fail.store(false, Ordering::SeqCst);

    // /queue/details filtering + bad CSV -> 400
    let qd_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/queue/details?seriesId=1&episodeIds=102")
                .header("X-Api-Key", "sk")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(qd_ok.status(), StatusCode::OK);
    let qd_arr: Value = serde_json::from_slice(
        &axum::body::to_bytes(qd_ok.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(qd_arr.as_array().unwrap().len(), 1);
    assert_eq!(qd_arr[0]["id"], 20);

    let qd_bad = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/queue/details?episodeIds=bad")
                .header("X-Api-Key", "sk")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(qd_bad.status(), StatusCode::BAD_REQUEST);

    // Real (page - 1) * pageSize slicing on queue, history, wanted/missing, wanted/cutoff
    for uri in [
        "/sonarr/api/v3/queue?page=2&pageSize=2",
        "/sonarr/api/v3/history?page=2&pageSize=2",
        "/sonarr/api/v3/wanted/missing?page=2&pageSize=2",
        "/radarr/api/v3/wanted/cutoff?page=2&pageSize=2",
    ] {
        let key = if uri.starts_with("/radarr") {
            "rk"
        } else {
            "sk"
        };
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("X-Api-Key", key)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{uri}");
        let v: Value = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v["page"], 2, "{uri}");
        assert_eq!(v["pageSize"], 2, "{uri}");
        let expected_len = if uri.contains("/queue") { 1 } else { 2 };
        assert_eq!(
            v["records"].as_array().unwrap().len(),
            expected_len,
            "{uri}"
        );
    }

    // POST /queue/grab/{id}
    ctrl.duplicate.store(true, Ordering::SeqCst);
    let conflict = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/sonarr/api/v3/queue/grab/10")
                .header("X-Api-Key", "sk")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert!(ctrl.resumed.read().await.is_empty());
    ctrl.duplicate.store(false, Ordering::SeqCst);
    let grab_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/sonarr/api/v3/queue/grab/10")
                .header("X-Api-Key", "sk")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(grab_ok.status(), StatusCode::OK);
    assert_eq!(ctrl.resumed.read().await.as_slice(), &["HASH10"]);

    let grab_404 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/sonarr/api/v3/queue/grab/999")
                .header("X-Api-Key", "sk")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(grab_404.status(), StatusCode::NOT_FOUND);

    ctrl.locked.store(true, Ordering::SeqCst);
    let grab_403 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/sonarr/api/v3/queue/grab/10")
                .header("X-Api-Key", "sk")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(grab_403.status(), StatusCode::FORBIDDEN);

    // PUT /episode/monitor clean error handling
    for bad_body in [
        json!({ "episodeIds": [], "monitored": true }),
        json!({ "episodeIds": [101] }),
        json!({ "episodeIds": ["abc"], "monitored": true }),
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/sonarr/api/v3/episode/monitor")
                    .header("X-Api-Key", "sk")
                    .header("content-type", "application/json")
                    .body(Body::from(bad_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    let ep_404 = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/sonarr/api/v3/episode/monitor")
                .header("X-Api-Key", "sk")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "episodeIds": [999], "monitored": false }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ep_404.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn f067_f077_ssrf_redaction_telemetry_budget_and_youtube_oauth() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Start a mock assistant HTTP server to inspect outbound redacted JSON payloads.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured_bodies = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
    let captured_clone = Arc::clone(&captured_bodies);
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let cb = Arc::clone(&captured_clone);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 32768];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                if let Some((_, body)) = raw.split_once("\r\n\r\n") {
                    cb.lock().await.push(body.to_string());
                }
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    struct OauthAssistantTestControl;
    #[async_trait]
    impl ControlPlane for OauthAssistantTestControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            Ok(patch)
        }
        async fn youtube_oauth_web_start(&self, redirect_uri: Option<&str>) -> Result<Value> {
            Ok(json!({ "redirect_uri": redirect_uri }))
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("sec-tok")),
                assistant_url: Some(format!("http://{addr}")),
                ..Default::default()
            },
            control: Arc::new(OauthAssistantTestControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // SSRF / scheme checks on assistant_url and tv_gateway_url in PATCH /api/v1/config
    for bad_url in [
        "http://169.254.169.254/latest/meta-data",
        "ftp://127.0.0.1:8788",
        "http://0.0.0.0:8788",
        "http://[::ffff:169.254.169.254]/",
        "http://metadata.google.internal/",
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/config")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "web": { "assistant_url": bad_url } }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad_url}");

        let r2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/config")
                    .header(header::AUTHORIZATION, "Bearer sec-tok")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "web": { "tv_gateway_url": bad_url } }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::BAD_REQUEST, "{bad_url}");
    }

    // Unauthenticated 404/401/403 probe traffic must NOT capture site errors.
    for uri in [
        "/nonexistent-probe",
        "/api/v1/status",
        "/sonarr/api/v3/system/status",
    ] {
        let _ = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
    }
    let errs_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/web/errors")
                .header(header::AUTHORIZATION, "Bearer sec-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let errs_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(errs_resp.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(errs_json["total_count"], 0);
    assert_eq!(errs_json["items"].as_array().unwrap().len(), 0);
    assert!(!should_capture_http_site_error("/api/v1/library", 404));
    assert!(!should_capture_http_site_error("/api/v1/status", 401));
    assert!(!should_capture_http_site_error("/api/v1/status", 403));

    // Disabled optional modules return 503 with x-monarr-module-unavailable and do NOT trigger auto-triage site errors.
    let mod_err = json_err(
        StatusCode::SERVICE_UNAVAILABLE,
        "module 'notifications' is disabled or unavailable",
    );
    assert_eq!(mod_err.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        mod_err
            .headers()
            .get("x-monarr-module-unavailable")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let notif_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/notifications/channels")
                .header(header::AUTHORIZATION, "Bearer sec-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(notif_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        notif_resp
            .headers()
            .get("x-monarr-module-unavailable")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let errs_after = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/web/errors")
                .header(header::AUTHORIZATION, "Bearer sec-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let errs_after_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(errs_after.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(errs_after_json["total_count"], 0);

    let ce_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/web/telemetry/client-error")
                .header(header::AUTHORIZATION, "Bearer sec-tok")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "kind": "wasm_ui_error",
                        "message": "HTTP 503: module 'postprocess' is disabled or unavailable",
                        "tab": "/api/v1/postprocess/jobs"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ce_resp.status(), StatusCode::OK);
    let ce_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(ce_resp.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ce_json["ignored"], "module_unavailable");
    let errs_after_ce = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/web/errors")
                .header(header::AUTHORIZATION, "Bearer sec-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let errs_after_ce_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(errs_after_ce.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(errs_after_ce_json["total_count"], 0);

    // Outbound assistant diagnose & auto-remediate payloads redact secret keys and URLs.
    let diag = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/assistant/diagnose")
                .header(header::AUTHORIZATION, "Bearer sec-tok")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "prompt": "check",
                        "passkey": "secret-pk-999",
                        "url": "https://tracker.test/dl?authkey=ak999&torrent_pass=tp999"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(diag.status(), StatusCode::OK);

    let rem = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/assistant/auto-remediate")
                .header(header::AUTHORIZATION, "Bearer sec-tok")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "api_key": "secret-api-888",
                        "password": "secret-pw-777"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rem.status(), StatusCode::OK);

    let bodies = captured_bodies.lock().await;
    assert_eq!(bodies.len(), 2);
    let joined = bodies.join("\n");
    assert!(!joined.contains("secret-pk-999"));
    assert!(!joined.contains("ak999"));
    assert!(!joined.contains("tp999"));
    assert!(!joined.contains("secret-api-888"));
    assert!(!joined.contains("secret-pw-777"));

    // YouTube OAuth web start: Host validation, X-Forwarded-Proto, and redirect_uri validation
    let bad_host = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/youtube/oauth/start")
                .header(header::AUTHORIZATION, "Bearer sec-tok")
                .header(header::HOST, "evil.com/foo")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        matches!(
            bad_host.status(),
            StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST
        ),
        "unexpected status for malformed/untrusted Host header: {}",
        bad_host.status()
    );

    let bad_redir = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/youtube/oauth/start")
                .header(header::AUTHORIZATION, "Bearer sec-tok")
                .header(header::HOST, "monarr.local:8787")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "redirect_uri": "https://attacker.example/api/v1/youtube/oauth/callback" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_redir.status(), StatusCode::BAD_REQUEST);

    let bad_path = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/youtube/oauth/start")
                .header(header::AUTHORIZATION, "Bearer sec-tok")
                .header(header::HOST, "monarr.local:8787")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "redirect_uri": "http://127.0.0.1:8787/wrong/path" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_path.status(), StatusCode::BAD_REQUEST);

    let ok_xfp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/youtube/oauth/start")
                .header(header::AUTHORIZATION, "Bearer sec-tok")
                .header(header::HOST, "monarr.local")
                .header("x-forwarded-proto", "https")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_xfp.status(), StatusCode::OK);
    let ok_xfp_v: Value = serde_json::from_slice(
        &axum::body::to_bytes(ok_xfp.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    // WEB-P2-04 / AS-76: untrusted X-Forwarded-Proto (no trusted_proxy_hops / peer_ip) is ignored.
    assert_eq!(
        ok_xfp_v["redirect_uri"],
        "http://monarr.local/api/v1/youtube/oauth/callback"
    );

    let ok_loopback = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/youtube/oauth/start")
                .header(header::AUTHORIZATION, "Bearer sec-tok")
                .header(header::HOST, "monarr.local")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "redirect_uri": "http://127.0.0.1:8787/api/v1/youtube/oauth/callback" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_loopback.status(), StatusCode::OK);

    srv.abort();
}

#[tokio::test]
async fn precompressed_assets_and_security_headers_work() {
    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let state = WebAppState {
        cfg: WebConfig {
            enable_ui: true,
            ..Default::default()
        },
        control,
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router(state, None);

    // 1. /healthz sets strict security headers.
    let hz = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hz.status(), StatusCode::OK);
    assert_eq!(
        hz.headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        hz.headers()
            .get(header::X_FRAME_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
    assert_eq!(
        hz.headers()
            .get(header::REFERRER_POLICY)
            .and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    let csp = hz
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(csp.contains("default-src 'self'"));
    assert!(csp.contains("frame-ancestors 'none'"));

    // 2. Dashboard / serves pre-compressed gzip when Accept-Encoding: gzip, plus ETag + security headers.
    let gz_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::ACCEPT_ENCODING, "gzip, deflate")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gz_resp.status(), StatusCode::OK);
    assert_eq!(
        gz_resp
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    let etag = gz_resp
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    assert_eq!(etag, assets::DASHBOARD_HTML_ETAG);

    // 3. If-None-Match returns 304 Not Modified with empty body.
    let not_mod = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::IF_NONE_MATCH, &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);

    // 4. Identity fallback without Accept-Encoding decodes cleanly.
    let plain_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/globe.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(plain_resp.status(), StatusCode::OK);
    assert!(plain_resp.headers().get(header::CONTENT_ENCODING).is_none());
    let body = axum::body::to_bytes(plain_resp.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let expected = globe::UI_GLOBE_JS
        .replace("__GLOBE_JS_V__", assets::GEOMETRY_JS_ETAG.trim_matches('"'))
        .replace(
            "__GLOBE_WASM_V__",
            assets::GEOMETRY_WASM_ETAG.trim_matches('"'),
        );
    assert_eq!(body.as_ref(), expected.as_bytes());
    for (path, mime, etag, bytes) in [
        (
            "/assets/monarr-globe.js",
            "application/javascript; charset=utf-8",
            assets::GEOMETRY_JS_ETAG,
            assets::GEOMETRY_JS_GZ,
        ),
        (
            "/assets/monarr-globe.wasm",
            "application/wasm",
            assets::GEOMETRY_WASM_ETAG,
            assets::GEOMETRY_WASM_GZ,
        ),
    ] {
        let url = format!("{path}?v={}", etag.trim_matches('"'));
        assert!(expected.contains(&url));
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&url)
                    .header(header::ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], mime);
        assert_eq!(resp.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(resp.headers()[header::ETAG], etag);
        assert_eq!(
            resp.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            axum::body::to_bytes(resp.into_body(), 65536)
                .await
                .unwrap()
                .as_ref(),
            bytes
        );
    }
}

fn completed_badge_transfer() -> TransferInfo {
    let mut row = make_transfer(
        &"a".repeat(40),
        "Night Ferry",
        Some("movies"),
        &["monarr-12345678-1234-4123-8123-123456789abc"],
        "seeding",
        None,
    );
    row.instance_id = "demo".into();
    row.amount_left = Some(0);
    row
}

#[tokio::test]
async fn cached_transfers_shares_single_fetch_across_json_and_typed() {
    struct CountingTransferControl {
        calls: AtomicU64,
        checks: AtomicU64,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait]
    impl ControlPlane for CountingTransferControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![completed_badge_transfer()])
        }
        async fn annotate_transfer_rows(&self, rows: &mut [TransferInfo]) {
            self.checks.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            self.release.notified().await;
            rows[0].monarr_verified = Some(true);
        }
    }

    let ctrl = Arc::new(CountingTransferControl {
        calls: AtomicU64::new(0),
        checks: AtomicU64::new(0),
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let st = WebAppState {
        cfg: WebConfig::default(),
        control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
        mcp: None,
        events: EventBus::default(),
    };
    let cache = WebReadCache::new();
    // Neither list reader can depend on the badge check. Only these readers
    // can release it, even with two simultaneous requests for verification.
    let read_list = async {
        ctrl.started.notified().await;
        let typed = cache.get_transfers(&st).await.unwrap();
        let raw = cache.get_transfers_full_json(&st).await.unwrap();
        let again = cache.get_transfers_full_json(&st).await.unwrap();
        assert!(Arc::ptr_eq(&raw, &again));
        assert_eq!(typed.len(), 1);
        assert_eq!(typed[0].monarr_verified, None);
        let list: Value = serde_json::from_slice(&raw).unwrap();
        let row = &list["transfers"][0];
        assert!(row.get("monarr_verified").is_none());
        assert!(row["badge_key"].as_str().is_some_and(|k| !k.is_empty()));
        ctrl.release.notify_one();
        row["badge_key"].clone()
    };
    let (first, second, key) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            cache.get_transfer_badges_json(&st, None),
            cache.get_transfer_badges_json(&st, None),
            read_list
        )
    })
    .await
    .expect("the base list was blocked by badge verification");
    let first = first.unwrap();
    assert_eq!(first, second.unwrap());
    let result: Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(result["badges"][0]["badge_key"], key);
    assert_eq!(result["badges"][0]["monarr_verified"], true);
    assert_eq!(ctrl.checks.load(Ordering::SeqCst), 1);
    assert_eq!(
        ctrl.calls.load(Ordering::SeqCst),
        1,
        "typed list and pre-serialized JSON must share one ControlPlane fetch"
    );
}

#[tokio::test]
async fn transfer_badge_key_tracks_ownership_and_generation_but_not_telemetry() {
    let ctrl = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let st = WebAppState {
        cfg: WebConfig::default(),
        control: ctrl.clone(),
        mcp: None,
        events: EventBus::default(),
    };
    let cache = WebReadCache::new();
    let key = |row: TransferInfo| async {
        *ctrl.transfers.write().await = vec![row];
        cache.invalidate_transfers().await;
        let raw = cache.get_transfers_full_json(&st).await.unwrap();
        let list: Value = serde_json::from_slice(&raw).unwrap();
        list["transfers"][0]["badge_key"].clone()
    };
    let mut row = completed_badge_transfer();
    let original = key(row.clone()).await;
    assert!(original.is_string());
    row.upload_rate_bps = 500;
    row.seed_time_secs += 8;
    row.num_seeds = Some(20);
    assert_eq!(key(row.clone()).await, original);
    let event = MonarrEvent::TransferDelta {
        instance_id: row.instance_id.clone(),
        updated: vec![row.clone()],
        removed: vec![],
        server_state: None,
        at: chrono::Utc::now(),
    };
    let wire = crate::ws::serialize_ws_event(&event).unwrap();
    let delta: Value = serde_json::from_str(&wire).unwrap();
    assert_eq!(delta["updated"][0]["badge_key"], original);
    assert!(delta["updated"][0].get("monarr_verified").is_none());

    let mut changed = row.clone();
    changed.category = Some("tv".into());
    assert_ne!(key(changed).await, original);
    let mut changed = row.clone();
    changed.tags[0] = "monarr-87654321-1234-4123-8123-123456789abc".into();
    assert_ne!(key(changed).await, original);
    row.added_at += chrono::Duration::seconds(1);
    assert_ne!(key(row.clone()).await, original);
    row.tags = vec!["✓ Monarr Verified".into()];
    let legacy = key(row.clone()).await;
    assert!(legacy.as_str().is_some_and(|k| k.starts_with("lib-")));
    let owned = cache
        .get_transfer_badges_json(&st, Some(crate::cache::BadgeScope::Owned))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&owned).unwrap()["badges"],
        json!([])
    );
    let historical = cache
        .get_transfer_badges_json(&st, Some(crate::cache::BadgeScope::Library))
        .await
        .unwrap();
    let projected = serde_json::from_slice::<Value>(&historical).unwrap();
    assert_eq!(projected["badges"][0]["badge_key"], legacy);
    assert_ne!(projected["badges"][0]["monarr_verified"], true);
    row.tags.clear();
    assert!(key(row.clone())
        .await
        .as_str()
        .is_some_and(|k| k.starts_with("lib-")));
    row.progress = 0.5;
    assert!(key(row).await.is_null());
}

#[tokio::test]
async fn monarr_err_response_emits_typed_headers_and_json_contract() {
    let limited = monarr_err_response(&MonarrError::RateLimited {
        retry_after_ms: 1001,
    });
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited.headers()[header::RETRY_AFTER], "2");
    use axum::body::to_bytes;

    let disabled_resp = monarr_err_response(&MonarrError::ModuleDisabled(ModuleId::Horizon));
    assert_eq!(disabled_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        disabled_resp
            .headers()
            .get("x-monarr-module-unavailable")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        disabled_resp
            .headers()
            .get("x-monarr-module-state")
            .and_then(|v| v.to_str().ok()),
        Some("disabled")
    );
    let body = to_bytes(disabled_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["code"], json!("module_disabled"));
    assert_eq!(v["module"], json!("horizon"));
    assert_eq!(v["state"], json!("disabled"));
    assert!(v["error"].as_str().unwrap().contains("is disabled"));

    let not_compiled_resp =
        monarr_err_response(&MonarrError::ModuleNotCompiled(ModuleId::MediaServer));
    assert_eq!(not_compiled_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        not_compiled_resp
            .headers()
            .get("x-monarr-module-unavailable")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        not_compiled_resp
            .headers()
            .get("x-monarr-module-state")
            .and_then(|v| v.to_str().ok()),
        Some("not_compiled")
    );
    let body = to_bytes(not_compiled_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["code"], json!("module_not_compiled"));
    assert_eq!(v["module"], json!("media-server"));
    assert_eq!(v["state"], json!("not_compiled"));

    // Fallback json_err also recognizes "is disabled" for 503 responses.
    let fallback_resp = json_err(
        StatusCode::SERVICE_UNAVAILABLE,
        "module 'cross-seed' is disabled",
    );
    assert_eq!(
        fallback_resp
            .headers()
            .get("x-monarr-module-unavailable")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        fallback_resp
            .headers()
            .get("x-monarr-module-state")
            .and_then(|v| v.to_str().ok()),
        Some("disabled")
    );

    let policy_resp = monarr_err_response(&MonarrError::Policy("cannot disable web".into()));
    assert_eq!(policy_resp.status(), StatusCode::FORBIDDEN);
    assert!(policy_resp
        .headers()
        .get("x-monarr-module-unavailable")
        .is_none());
}

#[tokio::test]
async fn compat_shims_and_keys_toggle_dynamically_across_cutover_and_rollback() {
    struct DynamicCompatControl {
        live_cfg: Arc<tokio::sync::RwLock<WebConfig>>,
    }

    #[async_trait]
    impl ControlPlane for DynamicCompatControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            let w = self.live_cfg.read().await;
            Ok(json!({
                "instance_name": "monarr-compat-test",
                "compat_shims": {
                    "enable_sonarr_compat": w.enable_sonarr_compat,
                    "enable_radarr_compat": w.enable_radarr_compat,
                    "enable_torznab_proxy": w.enable_torznab_proxy,
                }
            }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn torznab_proxy_request(
            &self,
            _indexer_id: Option<&str>,
            _params: std::collections::BTreeMap<String, String>,
        ) -> Result<Value> {
            Ok(json!({
                "status_code": 200,
                "content_type": "application/xml; charset=utf-8",
                "body": "<caps/>"
            }))
        }
    }

    let boot_cfg = WebConfig {
        auth_token: Some(SecretString::new("main-admin-token")),
        enable_sonarr_compat: false,
        enable_radarr_compat: false,
        enable_torznab_proxy: false,
        ..Default::default()
    };
    let live_web_cfg = Arc::new(tokio::sync::RwLock::new(boot_cfg.clone()));
    let ctrl = Arc::new(DynamicCompatControl {
        live_cfg: Arc::clone(&live_web_cfg),
    });
    let app = build_router_with_live_config(
        WebAppState {
            cfg: boot_cfg,
            control: ctrl,
            mcp: None,
            events: EventBus::default(),
        },
        None,
        Arc::clone(&live_web_cfg),
    );

    // 1. Pre-cutover (all compat shims disabled) -> compat routes return 404; unauth unknown /qbit/* returns 401 (WEB-P1-01).
    for (uri, expected) in [
        ("/sonarr/api/v3/system/status", StatusCode::NOT_FOUND),
        ("/radarr/api/v3/system/status", StatusCode::NOT_FOUND),
        ("/qbit/api/v2/app/version", StatusCode::UNAUTHORIZED),
        ("/torznab/all/api?t=caps", StatusCode::NOT_FOUND),
    ] {
        let r = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            expected,
            "{uri} must return {expected} before cutover"
        );
    }

    // 2. Cutover enables all shims + dedicated compat API keys WITHOUT rebuilding router
    {
        let mut w = live_web_cfg.write().await;
        w.enable_sonarr_compat = true;
        w.enable_radarr_compat = true;
        w.enable_torznab_proxy = true;
        w.sonarr_compat_api_key = Some(SecretString::new("live-sonarr-key"));
        w.radarr_compat_api_key = Some(SecretString::new("live-radarr-key"));
        w.torznab_api_key = Some(SecretString::new("live-torznab-key"));
    }

    // Main auth token must NOT satisfy dedicated live Sonarr/Radarr/Torznab keys
    let bad_sonarr = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/system/status")
                .header("X-Api-Key", "main-admin-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_sonarr.status(), StatusCode::UNAUTHORIZED);

    let ok_sonarr = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/system/status")
                .header("X-Api-Key", "live-sonarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_sonarr.status(), StatusCode::OK);

    let ok_radarr = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/radarr/api/v3/system/status")
                .header("X-Api-Key", "live-radarr-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_radarr.status(), StatusCode::OK);

    let bad_tz = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/torznab/all/api?t=caps&apikey=wrong")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_tz.status(), StatusCode::UNAUTHORIZED);

    let ok_tz = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/torznab/all/api?t=caps&apikey=live-torznab-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_tz.status(), StatusCode::OK);

    // 3. Rollback disables all shims immediately WITHOUT router rebuild -> all return 404
    {
        let mut w = live_web_cfg.write().await;
        w.enable_sonarr_compat = false;
        w.enable_radarr_compat = false;
        w.enable_torznab_proxy = false;
    }
    for (uri, hdr_name, hdr_val) in [
        (
            "/sonarr/api/v3/system/status",
            "X-Api-Key",
            "live-sonarr-key",
        ),
        (
            "/radarr/api/v3/system/status",
            "X-Api-Key",
            "live-radarr-key",
        ),
        (
            "/torznab/all/api?t=caps&apikey=live-torznab-key",
            "X-Api-Key",
            "live-torznab-key",
        ),
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(hdr_name, hdr_val)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::NOT_FOUND,
            "{uri} must 404 immediately after rollback"
        );
    }
}

#[test]
fn livetv_normalize_route_path_and_slow_exemptions() {
    let cases = [
        ("/livetv/m3u/ltv_secretToken123456", "/livetv/m3u/:token"),
        (
            "/livetv/epg/ltv_secretToken123456.xml.gz",
            "/livetv/epg/:token",
        ),
        (
            "/livetv/stream/ltv_secretToken123456/ch-espn-1",
            "/livetv/stream/:token/:id",
        ),
        (
            "/livetv/logo/deadbeef0123456789abcdef01234567/logo-42",
            "/livetv/logo/:sig/:id",
        ),
        (
            "/xc/live/alice_user/super_secret_pass/101.ts",
            "/xc/live/:user/:pass/:id",
        ),
        (
            "/xc/movie/alice_user/super_secret_pass/501.mp4",
            "/xc/movie/:user/:pass/:id",
        ),
        (
            "/xc/series/alice_user/super_secret_pass/701.mkv",
            "/xc/series/:user/:pass/:id",
        ),
        (
            "/xc/timeshift/alice_user/super_secret_pass/60/2026-12-05:12-00/101.ts",
            "/xc/timeshift/:user/:pass/:id",
        ),
        (
            "/xc/alice_user/super_secret_pass/101",
            "/xc/:user/:pass/:id",
        ),
        ("/xc/player_api.php", "/xc/player_api.php"),
        ("/xc/get.php", "/xc/get.php"),
        ("/xc/xmltv.php", "/xc/xmltv.php"),
        (
            "/hdhr/ltv_secretToken123456/discover.json",
            "/hdhr/:token/discover.json",
        ),
        (
            "/hdhr/ltv_secretToken123456/auto/v101.1",
            "/hdhr/:token/auto/:id",
        ),
        ("/hdhr/discover.json", "/hdhr/discover.json"),
        ("/hdhr/auto/v101", "/hdhr/auto/:id"),
    ];

    for (raw, expected) in cases {
        let norm = normalize_route_path(raw);
        assert_eq!(norm, expected, "normalize_route_path({raw})");
        assert!(
            !norm.contains("ltv_secretToken")
                && !norm.contains("alice_user")
                && !norm.contains("super_secret_pass")
                && !norm.contains("deadbeef"),
            "secret leaked in normalized path for {raw}: {norm}"
        );
    }

    // Streaming & SSE routes must be exempt from 3s slow-response warnings.
    for path in [
        "/livetv/stream/:token/:id",
        "/hdhr/:token/auto/:id",
        "/hdhr/auto/:id",
        "/xc/live/:user/:pass/:id",
        "/xc/movie/:user/:pass/:id",
        "/xc/series/:user/:pass/:id",
        "/xc/timeshift/:user/:pass/:id",
        "/xc/:user/:pass/:id",
        "/api/v1/livetv/telemetry/stream",
    ] {
        assert_eq!(
            slow_threshold_ms_for_path(path),
            u64::MAX,
            "expected slow-response exemption for {path}"
        );
    }
    assert_eq!(slow_threshold_ms_for_path("/api/v1/livetv/sources"), 3_000);
}

#[tokio::test]
async fn livetv_router_mount_non_admin_cookie_passthrough_and_xc_rate_limit() {
    struct NonAdminUserControl {
        livetv_enabled: std::sync::atomic::AtomicBool,
    }
    #[async_trait]
    impl ControlPlane for NonAdminUserControl {
        async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
            if id == ModuleId::LiveTv {
                if self
                    .livetv_enabled
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    Ok(())
                } else {
                    Err(MonarrError::ModuleDisabled(ModuleId::LiveTv))
                }
            } else {
                Err(MonarrError::ModuleNotCompiled(id))
            }
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({ "users_total": 1, "setup_required": false }))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            if token == "non-admin-session" {
                Ok(json!({
                    "valid": true,
                    "user": {
                        "id": "u-viewer",
                        "username": "viewer",
                        "role": "user",
                        "is_admin": false
                    }
                }))
            } else {
                Ok(json!({ "valid": false }))
            }
        }
        async fn livetv_list_sources(&self) -> Result<Value> {
            Ok(json!({ "sources": [] }))
        }
    }

    // Mock protocol router:
    // - /hdhr/tok/discover.json returns 200
    // - /livetv/m3u/tok returns 200
    // - /xc/player_api.php returns 200 with {"user_info":{"auth":0}} and x-monarr-auth-failed: 1
    // - /xc/spoof-check echoes whether incoming request still contained x-monarr-auth-failed
    let mock_livetv_router = Router::new()
        .route(
            "/hdhr/{token}/discover.json",
            get(|| async { Json(json!({ "DeviceID": "AABBCCDD" })) }),
        )
        .route(
            "/livetv/m3u/{token}",
            get(|| async { (StatusCode::OK, "#EXTM3U\n") }),
        )
        .route(
            "/xc/player_api.php",
            get(|| async {
                let mut resp = Json(json!({ "user_info": { "auth": 0 } })).into_response();
                resp.headers_mut().insert(
                    header::HeaderName::from_static(INTERNAL_AUTH_FAILED_HEADER),
                    HeaderValue::from_static("1"),
                );
                resp
            }),
        )
        .route(
            "/xc/spoof-check",
            get(|headers: HeaderMap| async move {
                let saw = headers.contains_key(INTERNAL_AUTH_FAILED_HEADER);
                Json(json!({ "saw_spoofed_header": saw }))
            }),
        );

    let ctrl = Arc::new(NonAdminUserControl {
        livetv_enabled: std::sync::atomic::AtomicBool::new(true),
    });
    let state = WebAppState {
        cfg: WebConfig {
            auth_token: None,
            auth_max_failures: 3,
            auth_ban_secs: 60,
            ..Default::default()
        },
        control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
        mcp: None,
        events: EventBus::default(),
    };

    // Verify WebServerModule::new + with_livetv_router builder preserves ::new verbatim.
    let module = WebServerModule::new(state.clone(), None)
        .with_livetv_router(Some(mock_livetv_router.clone()));
    assert!(module.livetv_router.is_some());

    let app = build_router_with_livetv(state, None, Some(mock_livetv_router));
    let peer: SocketAddr = "203.0.113.10:55555".parse().unwrap();

    // 1. Non-admin session cookie must pass through to self-authed external routes (/hdhr/, /livetv/, /xc/)
    //    instead of getting 403 from session_rbac_middleware.
    for uri in ["/hdhr/ltv_abc/discover.json", "/livetv/m3u/ltv_abc"] {
        let mut req = Request::builder()
            .uri(uri)
            .header(header::COOKIE, "monarr_session=non-admin-session")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "non-admin cookie should pass through to {uri}"
        );
    }

    // 2. Non-admin session cookie MUST still get 403 on admin /api/v1/livetv/sources.
    {
        let mut req = Request::builder()
            .uri("/api/v1/livetv/sources")
            .header(header::COOKIE, "monarr_session=non-admin-session")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    // 3. Anti-spoof: client-supplied x-monarr-auth-failed header is stripped on ingress.
    {
        let mut req = Request::builder()
            .uri("/xc/spoof-check")
            .header(INTERNAL_AUTH_FAILED_HEADER, "1")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["saw_spoofed_header"], false);
    }

    // 4. Failed XC auth (HTTP 200 with x-monarr-auth-failed: 1) strips the internal header
    //    from the client response AND triggers AuthRateLimiter 429 lockout after 3 failures.
    let attacker: SocketAddr = "198.51.100.77:41234".parse().unwrap();
    for attempt in 1..=3 {
        let mut req = Request::builder()
            .uri("/xc/player_api.php?username=bad&password=wrong")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(attacker));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "XC bad auth attempt {attempt} returns wire-compat 200"
        );
        assert!(
            resp.headers().get(INTERNAL_AUTH_FAILED_HEADER).is_none(),
            "internal x-monarr-auth-failed header must be stripped before reaching client"
        );
    }
    // 4th request from same IP must be locked out with 429 Too Many Requests!
    {
        let mut req = Request::builder()
            .uri("/xc/player_api.php?username=bad&password=wrong")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(attacker));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(resp.headers().get(header::RETRY_AFTER).is_some());
    }

    // 5. Disabling ModuleId::LiveTv at runtime fails closed on /hdhr/*, /livetv/*, /xc/*
    //    while leaving unrelated routes (/healthz) operational.
    ctrl.livetv_enabled
        .store(false, std::sync::atomic::Ordering::SeqCst);
    for uri in [
        "/hdhr/ltv_abc/discover.json",
        "/livetv/m3u/ltv_abc",
        "/xc/player_api.php",
    ] {
        let mut req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{uri} must fail closed (503) when ModuleId::LiveTv is disabled"
        );
    }
    {
        let mut req = Request::builder()
            .uri("/healthz")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn livetv_legacy_and_additive_admin_routes_delegate_to_control_plane() {
    struct FullLiveTvMockControl;
    #[async_trait]
    impl ControlPlane for FullLiveTvMockControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        // Legacy 5
        async fn list_live_channels(&self) -> Result<Value> {
            Ok(json!({ "channels": [{ "id": "legacy-1" }] }))
        }
        async fn upsert_live_channel(&self, req: Value) -> Result<Value> {
            Ok(json!({ "legacy_upsert": req }))
        }
        async fn livetv_import_m3u(&self, m3u: &str) -> Result<Value> {
            Ok(json!({ "imported_len": m3u.len() }))
        }
        async fn livetv_m3u(&self) -> Result<String> {
            Ok("#EXTM3U\n".into())
        }
        async fn livetv_xmltv(&self) -> Result<String> {
            Ok("<tv/>".into())
        }
        // Additive
        async fn livetv_status(&self) -> Result<Value> {
            Ok(json!({ "route": "status" }))
        }
        async fn livetv_list_sources(&self) -> Result<Value> {
            Ok(json!({ "route": "sources" }))
        }
        async fn livetv_upsert_source(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "upsert_source", "req": req }))
        }
        async fn livetv_delete_source(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "delete_source", "id": id }))
        }
        async fn livetv_sync_source(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "sync_source", "id": id }))
        }
        async fn livetv_list_stream_profiles(&self) -> Result<Value> {
            Ok(json!({ "route": "stream_profiles" }))
        }
        async fn livetv_upsert_stream_profile(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "upsert_stream_profile", "req": req }))
        }
        async fn livetv_delete_stream_profile(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "delete_stream_profile", "id": id }))
        }
        async fn livetv_list_groups(
            &self,
            include_adult: bool,
            include_hidden: bool,
        ) -> Result<Value> {
            Ok(json!({
                "route": "groups",
                "include_adult": include_adult,
                "include_hidden": include_hidden
            }))
        }
        async fn livetv_upsert_group(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "upsert_group", "req": req }))
        }
        async fn livetv_delete_group(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "delete_group", "id": id }))
        }
        async fn livetv_list_channels_page(&self, query: Value) -> Result<Value> {
            Ok(json!({ "route": "channels_page", "query": query }))
        }
        async fn livetv_get_channel(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "get_channel", "id": id }))
        }
        async fn livetv_upsert_channel(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "upsert_channel", "req": req }))
        }
        async fn livetv_delete_channel(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "delete_channel", "id": id }))
        }
        async fn livetv_get_channel_streams(&self, channel_id: &str) -> Result<Value> {
            Ok(json!({ "route": "get_channel_streams", "channel_id": channel_id }))
        }
        async fn livetv_set_channel_streams(&self, channel_id: &str, req: Value) -> Result<Value> {
            Ok(json!({ "route": "set_channel_streams", "channel_id": channel_id, "req": req }))
        }
        async fn livetv_list_streams_page(&self, query: Value) -> Result<Value> {
            Ok(json!({ "route": "streams_page", "query": query }))
        }
        async fn livetv_list_channel_profiles(&self) -> Result<Value> {
            Ok(json!({ "route": "profiles" }))
        }
        async fn livetv_upsert_channel_profile(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "upsert_profile", "req": req }))
        }
        async fn livetv_delete_channel_profile(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "delete_profile", "id": id }))
        }
        async fn livetv_set_channel_profile_items(
            &self,
            profile_id: &str,
            req: Value,
        ) -> Result<Value> {
            Ok(json!({ "route": "set_profile_items", "profile_id": profile_id, "req": req }))
        }
        async fn livetv_list_rules(&self) -> Result<Value> {
            Ok(json!({ "route": "rules" }))
        }
        async fn livetv_upsert_rule(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "upsert_rule", "req": req }))
        }
        async fn livetv_delete_rule(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "delete_rule", "id": id }))
        }
        async fn livetv_rules_preview(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "rules_preview", "req": req }))
        }
        async fn livetv_rules_apply(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "rules_apply", "req": req }))
        }
        async fn livetv_list_epg_sources(&self) -> Result<Value> {
            Ok(json!({ "route": "epg_sources" }))
        }
        async fn livetv_upsert_epg_source(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "upsert_epg_source", "req": req }))
        }
        async fn livetv_delete_epg_source(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "delete_epg_source", "id": id }))
        }
        async fn livetv_sync_epg_source(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "sync_epg_source", "id": id }))
        }
        async fn livetv_list_epg_channels(&self, query: Value) -> Result<Value> {
            Ok(json!({ "route": "epg_channels", "query": query }))
        }
        async fn livetv_epg_guide(&self, query: Value) -> Result<Value> {
            Ok(json!({ "route": "epg_guide", "query": query }))
        }
        async fn livetv_epg_now(&self, query: Value) -> Result<Value> {
            Ok(json!({ "route": "epg_now", "query": query }))
        }
        async fn livetv_epg_automatch_preview(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "epg_automatch_preview", "req": req }))
        }
        async fn livetv_epg_automatch_apply(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "epg_automatch_apply", "req": req }))
        }
        async fn livetv_list_clients(&self) -> Result<Value> {
            Ok(json!({ "route": "clients" }))
        }
        async fn livetv_upsert_client(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "upsert_client", "req": req }))
        }
        async fn livetv_rotate_client(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "rotate_client", "id": id }))
        }
        async fn livetv_revoke_client(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "revoke_client", "id": id }))
        }
        async fn livetv_delete_client(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "delete_client", "id": id }))
        }
        async fn livetv_endpoints_preview(
            &self,
            client_id: Option<&str>,
            base_url: Option<&str>,
        ) -> Result<Value> {
            Ok(json!({
                "route": "endpoints_preview",
                "client_id": client_id,
                "base_url": base_url
            }))
        }
        async fn livetv_list_sessions(&self) -> Result<Value> {
            Ok(json!({ "route": "sessions" }))
        }
        async fn livetv_session_kick(&self, session_id: &str) -> Result<Value> {
            Ok(json!({ "route": "kick_session", "id": session_id }))
        }
        async fn livetv_session_failover(&self, channel_id: &str) -> Result<Value> {
            Ok(json!({ "route": "failover", "channel_id": channel_id }))
        }
        async fn livetv_session_reconnect(&self, channel_id: &str) -> Result<Value> {
            Ok(json!({ "route": "reconnect", "channel_id": channel_id }))
        }
        async fn livetv_telemetry_snapshot(&self) -> Result<Value> {
            Ok(json!({ "active_channels": 2, "active_clients": 5 }))
        }
        async fn livetv_telemetry_subscribe(
            &self,
        ) -> Result<tokio::sync::broadcast::Receiver<Value>> {
            let (tx, rx) = tokio::sync::broadcast::channel(4);
            let _ = tx.send(json!({ "active_channels": 2 }));
            Ok(rx)
        }
        async fn livetv_vod_mappings(&self, query: Value) -> Result<Value> {
            Ok(json!({ "route": "vod_mappings", "query": query }))
        }
        async fn livetv_vod_sync(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "vod_sync", "req": req }))
        }
        async fn livetv_probe_source(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "probe_source", "req": req }))
        }
        async fn livetv_onboard_source(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "onboard_source", "req": req }))
        }
        async fn livetv_mint_watch_ticket(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "watch_ticket", "req": req }))
        }
        async fn livetv_dvr_list_recordings(&self, query: Value) -> Result<Value> {
            Ok(json!({ "route": "dvr_list_recordings", "query": query }))
        }
        async fn livetv_dvr_schedule_recording(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "dvr_schedule_recording", "req": req }))
        }
        async fn livetv_dvr_stop_recording(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "dvr_stop_recording", "id": id }))
        }
        async fn livetv_dvr_delete_recording(&self, id: &str, delete_file: bool) -> Result<Value> {
            Ok(json!({ "route": "dvr_delete_recording", "id": id, "delete_file": delete_file }))
        }
        async fn livetv_dvr_list_rules(&self) -> Result<Value> {
            Ok(json!({ "route": "dvr_list_rules" }))
        }
        async fn livetv_dvr_upsert_rule(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "dvr_upsert_rule", "req": req }))
        }
        async fn livetv_dvr_delete_rule(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "dvr_delete_rule", "id": id }))
        }
        async fn livetv_vod_categories(&self, query: Value) -> Result<Value> {
            Ok(json!({ "route": "vod_categories", "query": query }))
        }
        async fn livetv_vod_series_info(&self, vod_id: &str) -> Result<Value> {
            Ok(json!({ "route": "vod_series_info", "vod_id": vod_id }))
        }
        async fn livetv_vod_queue_download(&self, req: Value) -> Result<Value> {
            Ok(json!({ "route": "vod_queue_download", "req": req }))
        }
        async fn livetv_vod_list_downloads(&self, query: Value) -> Result<Value> {
            Ok(json!({ "route": "vod_list_downloads", "query": query }))
        }
        async fn livetv_vod_cancel_download(&self, id: &str) -> Result<Value> {
            Ok(json!({ "route": "vod_cancel_download", "id": id }))
        }
        async fn livetv_vod_delete_download(&self, id: &str, delete_file: bool) -> Result<Value> {
            Ok(json!({ "route": "vod_delete_download", "id": id, "delete_file": delete_file }))
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("admin-secret")),
                ..Default::default()
            },
            control: Arc::new(FullLiveTvMockControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let call = |method: &str, uri: &str, body: Option<Value>| {
        let app = app.clone();
        let method = method.to_string();
        let uri = uri.to_string();
        async move {
            let mut builder = Request::builder()
                .method(method.as_str())
                .uri(&uri)
                .header(header::AUTHORIZATION, "Bearer admin-secret");
            let req = if let Some(b) = body {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                builder.body(Body::from(b.to_string())).unwrap()
            } else {
                builder.body(Body::empty()).unwrap()
            };
            app.oneshot(req).await.unwrap()
        }
    };

    // Legacy 5 routes preserved verbatim
    assert_eq!(
        call("GET", "/api/v1/livetv/channels", None).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        call(
            "POST",
            "/api/v1/livetv/channels",
            Some(json!({"name":"CNN"}))
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        call(
            "POST",
            "/api/v1/livetv/import-m3u",
            Some(json!({"m3u":"#EXTM3U"}))
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        call("GET", "/api/v1/livetv/playlist.m3u", None)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        call("GET", "/api/v1/livetv/epg.xml", None).await.status(),
        StatusCode::OK
    );

    // Unauthorized check on additive route
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/livetv/sources")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // All additive routes
    let checks: Vec<(&str, &str, Option<Value>, &str)> = vec![
        ("GET", "/api/v1/livetv/status", None, "status"),
        ("GET", "/api/v1/livetv/sources", None, "sources"),
        (
            "POST",
            "/api/v1/livetv/sources",
            Some(json!({"name":"p1"})),
            "upsert_source",
        ),
        (
            "PUT",
            "/api/v1/livetv/sources/src-1",
            Some(json!({"name":"p1"})),
            "upsert_source",
        ),
        (
            "DELETE",
            "/api/v1/livetv/sources/src-1",
            None,
            "delete_source",
        ),
        (
            "POST",
            "/api/v1/livetv/sources/src-1/sync",
            None,
            "sync_source",
        ),
        (
            "GET",
            "/api/v1/livetv/stream-profiles",
            None,
            "stream_profiles",
        ),
        (
            "POST",
            "/api/v1/livetv/stream-profiles",
            Some(json!({"name":"hd"})),
            "upsert_stream_profile",
        ),
        (
            "PUT",
            "/api/v1/livetv/stream-profiles/sp-1",
            Some(json!({"name":"hd"})),
            "upsert_stream_profile",
        ),
        (
            "DELETE",
            "/api/v1/livetv/stream-profiles/sp-1",
            None,
            "delete_stream_profile",
        ),
        (
            "GET",
            "/api/v1/livetv/groups?include_adult=true&include_hidden=false",
            None,
            "groups",
        ),
        (
            "POST",
            "/api/v1/livetv/groups",
            Some(json!({"name":"News"})),
            "upsert_group",
        ),
        (
            "PUT",
            "/api/v1/livetv/groups/g-1",
            Some(json!({"name":"News"})),
            "upsert_group",
        ),
        ("DELETE", "/api/v1/livetv/groups/g-1", None, "delete_group"),
        (
            "GET",
            "/api/v1/livetv/channels/page?limit=50&offset=10&search=espn",
            None,
            "channels_page",
        ),
        ("GET", "/api/v1/livetv/channels/ch-1", None, "get_channel"),
        (
            "PUT",
            "/api/v1/livetv/channels/ch-1",
            Some(json!({"name":"ESPN"})),
            "upsert_channel",
        ),
        (
            "DELETE",
            "/api/v1/livetv/channels/ch-1",
            None,
            "delete_channel",
        ),
        (
            "GET",
            "/api/v1/livetv/channels/ch-1/streams",
            None,
            "get_channel_streams",
        ),
        (
            "PUT",
            "/api/v1/livetv/channels/ch-1/streams",
            Some(json!({"streams":[]})),
            "set_channel_streams",
        ),
        (
            "POST",
            "/api/v1/livetv/channels/ch-1/failover",
            None,
            "failover",
        ),
        (
            "POST",
            "/api/v1/livetv/channels/ch-1/reconnect",
            None,
            "reconnect",
        ),
        (
            "GET",
            "/api/v1/livetv/streams?source_id=src-1&limit=25",
            None,
            "streams_page",
        ),
        ("GET", "/api/v1/livetv/profiles", None, "profiles"),
        (
            "POST",
            "/api/v1/livetv/profiles",
            Some(json!({"name":"Plex"})),
            "upsert_profile",
        ),
        (
            "PUT",
            "/api/v1/livetv/profiles/p-1",
            Some(json!({"name":"Plex"})),
            "upsert_profile",
        ),
        (
            "DELETE",
            "/api/v1/livetv/profiles/p-1",
            None,
            "delete_profile",
        ),
        (
            "PUT",
            "/api/v1/livetv/profiles/p-1/channels",
            Some(json!({"channels":[]})),
            "set_profile_items",
        ),
        ("GET", "/api/v1/livetv/rules", None, "rules"),
        (
            "POST",
            "/api/v1/livetv/rules",
            Some(json!({"name":"r1"})),
            "upsert_rule",
        ),
        (
            "PUT",
            "/api/v1/livetv/rules/r-1",
            Some(json!({"name":"r1"})),
            "upsert_rule",
        ),
        ("DELETE", "/api/v1/livetv/rules/r-1", None, "delete_rule"),
        (
            "POST",
            "/api/v1/livetv/rules/preview",
            None,
            "rules_preview",
        ),
        (
            "POST",
            "/api/v1/livetv/rules/apply",
            Some(json!({"plan_hash":"abc"})),
            "rules_apply",
        ),
        ("GET", "/api/v1/livetv/epg/sources", None, "epg_sources"),
        (
            "POST",
            "/api/v1/livetv/epg/sources",
            Some(json!({"name":"xmltv"})),
            "upsert_epg_source",
        ),
        (
            "PUT",
            "/api/v1/livetv/epg/sources/e-1",
            Some(json!({"name":"xmltv"})),
            "upsert_epg_source",
        ),
        (
            "DELETE",
            "/api/v1/livetv/epg/sources/e-1",
            None,
            "delete_epg_source",
        ),
        (
            "POST",
            "/api/v1/livetv/epg/sources/e-1/sync",
            None,
            "sync_epg_source",
        ),
        (
            "GET",
            "/api/v1/livetv/epg/channels?q=abc&limit=30&epg_source_id=e-1",
            None,
            "epg_channels",
        ),
        ("GET", "/api/v1/livetv/epg/guide?hours=6", None, "epg_guide"),
        ("GET", "/api/v1/livetv/epg/now?limit=20", None, "epg_now"),
        (
            "POST",
            "/api/v1/livetv/epg/auto-match/preview",
            None,
            "epg_automatch_preview",
        ),
        (
            "POST",
            "/api/v1/livetv/epg/auto-match/apply",
            Some(json!({"matches":[]})),
            "epg_automatch_apply",
        ),
        ("GET", "/api/v1/livetv/clients", None, "clients"),
        (
            "POST",
            "/api/v1/livetv/clients",
            Some(json!({"name":"TiviMate"})),
            "upsert_client",
        ),
        (
            "PUT",
            "/api/v1/livetv/clients/c-1",
            Some(json!({"name":"TiviMate"})),
            "upsert_client",
        ),
        (
            "DELETE",
            "/api/v1/livetv/clients/c-1",
            None,
            "delete_client",
        ),
        (
            "POST",
            "/api/v1/livetv/clients/c-1/rotate",
            None,
            "rotate_client",
        ),
        (
            "POST",
            "/api/v1/livetv/clients/c-1/revoke",
            None,
            "revoke_client",
        ),
        (
            "GET",
            "/api/v1/livetv/endpoints/preview?client_id=c-1",
            None,
            "endpoints_preview",
        ),
        ("GET", "/api/v1/livetv/sessions", None, "sessions"),
        (
            "POST",
            "/api/v1/livetv/sessions/s-1/kick",
            None,
            "kick_session",
        ),
        (
            "GET",
            "/api/v1/livetv/vod/mappings?limit=10",
            None,
            "vod_mappings",
        ),
        ("POST", "/api/v1/livetv/vod/sync", None, "vod_sync"),
        (
            "POST",
            "/api/v1/livetv/sources/probe",
            Some(json!({"kind":"xtream"})),
            "probe_source",
        ),
        (
            "POST",
            "/api/v1/livetv/sources/onboard",
            Some(json!({"name":"P1"})),
            "onboard_source",
        ),
        (
            "POST",
            "/api/v1/livetv/watch-ticket",
            Some(json!({"scope":"channel","id":"ch-1"})),
            "watch_ticket",
        ),
        (
            "GET",
            "/api/v1/livetv/dvr/recordings",
            None,
            "dvr_list_recordings",
        ),
        (
            "POST",
            "/api/v1/livetv/dvr/recordings",
            Some(json!({"channel_id":"ch-1","record_now":true})),
            "dvr_schedule_recording",
        ),
        (
            "POST",
            "/api/v1/livetv/dvr/recordings/dvr-1/stop",
            None,
            "dvr_stop_recording",
        ),
        (
            "DELETE",
            "/api/v1/livetv/dvr/recordings/dvr-1?delete_file=true",
            None,
            "dvr_delete_recording",
        ),
        ("GET", "/api/v1/livetv/dvr/rules", None, "dvr_list_rules"),
        (
            "POST",
            "/api/v1/livetv/dvr/rules",
            Some(json!({"name":"News","title_regex":"News"})),
            "dvr_upsert_rule",
        ),
        (
            "DELETE",
            "/api/v1/livetv/dvr/rules/r-1",
            None,
            "dvr_delete_rule",
        ),
        (
            "GET",
            "/api/v1/livetv/vod/categories?vod_kind=movie",
            None,
            "vod_categories",
        ),
        (
            "GET",
            "/api/v1/livetv/vod/v-1/episodes",
            None,
            "vod_series_info",
        ),
        (
            "GET",
            "/api/v1/livetv/vod/downloads",
            None,
            "vod_list_downloads",
        ),
        (
            "POST",
            "/api/v1/livetv/vod/downloads",
            Some(json!({"vod_id":"v-1"})),
            "vod_queue_download",
        ),
        (
            "POST",
            "/api/v1/livetv/vod/downloads/dl-1/cancel",
            None,
            "vod_cancel_download",
        ),
        (
            "DELETE",
            "/api/v1/livetv/vod/downloads/dl-1?delete_file=true",
            None,
            "vod_delete_download",
        ),
    ];

    for (method, uri, body, expected_route) in checks {
        let resp = call(method, uri, body).await;
        assert_eq!(resp.status(), StatusCode::OK, "{method} {uri} failed");
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            v["route"].as_str(),
            Some(expected_route),
            "{method} {uri} returned unexpected payload: {v}"
        );
    }

    // Verify unauthenticated 401 and query forwarding on /api/v1/livetv/epg/channels
    let epg_ch_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/livetv/epg/channels?q=abc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(epg_ch_unauth.status(), StatusCode::UNAUTHORIZED);
    let epg_ch_resp = call(
        "GET",
        "/api/v1/livetv/epg/channels?q=abc&limit=30&epg_source_id=e-1",
        None,
    )
    .await;
    assert_eq!(epg_ch_resp.status(), StatusCode::OK);
    let epg_ch_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(epg_ch_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(epg_ch_body["query"]["q"], "abc");
    assert_eq!(epg_ch_body["query"]["limit"], 30);
    assert_eq!(epg_ch_body["query"]["epg_source_id"], "e-1");

    // Verify telemetry snapshot + SSE stream
    let tel_resp = call("GET", "/api/v1/livetv/telemetry", None).await;
    assert_eq!(tel_resp.status(), StatusCode::OK);
    let sse_resp = call("GET", "/api/v1/livetv/telemetry/stream", None).await;
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert!(
        sse_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("text/event-stream")),
        "expected text/event-stream content-type"
    );

    // Verify new VOD explorer query params type-coerce cleanly and default include_adult=false.
    let vod_q_resp = call(
        "GET",
        "/api/v1/livetv/vod/mappings?vod_kind=movie&sort=year_desc&year_min=2020&year_max=2026&starts_with=M&container_ext=mkv&library_status=in_library",
        None,
    )
    .await;
    assert_eq!(vod_q_resp.status(), StatusCode::OK);
    let vod_q_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(vod_q_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(vod_q_json["query"]["year_min"], json!(2020));
    assert_eq!(vod_q_json["query"]["year_max"], json!(2026));
    assert_eq!(vod_q_json["query"]["sort"], json!("year_desc"));
    assert_eq!(vod_q_json["query"]["starts_with"], json!("M"));
    assert_eq!(vod_q_json["query"]["container_ext"], json!("mkv"));
    assert_eq!(vod_q_json["query"]["library_status"], json!("in_library"));
    assert_eq!(vod_q_json["query"]["include_adult"], json!(false));

    let cat_resp = call("GET", "/api/v1/livetv/vod/categories?vod_kind=movie", None).await;
    assert_eq!(cat_resp.status(), StatusCode::OK);
    let cat_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(cat_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cat_json["query"]["include_adult"], json!(false));
}

#[tokio::test]
async fn livetv_watch_router_enforces_fail_closed_auth_header_stripping_and_wt_passthrough() {
    struct AuthUsersControl;
    #[async_trait]
    impl ControlPlane for AuthUsersControl {
        async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
            if id == ModuleId::LiveTv {
                Ok(())
            } else {
                Err(MonarrError::ModuleNotCompiled(id))
            }
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({ "users_total": 1, "setup_required": false }))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            match token {
                "admin-sess" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-adm", "username": "adm", "role": "admin", "is_admin": true }
                })),
                "viewer-sess" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-view", "username": "view", "role": "user", "is_admin": false }
                })),
                _ => Ok(json!({ "valid": false })),
            }
        }
    }

    let (hdr_name, hdr_nonce) = internal_session_auth_header();
    let mock_watch_router = Router::new()
        .route(
            "/api/v1/livetv/channels/{id}/watch",
            get(move |headers: HeaderMap| async move {
                let has_sess_nonce = headers
                    .get(hdr_name)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v == hdr_nonce);
                if has_sess_nonce {
                    StatusCode::OK.into_response()
                } else {
                    StatusCode::UNAUTHORIZED.into_response()
                }
            }),
        )
        .route(
            "/api/v1/livetv/vod/{id}/watch",
            get(
                |axum::extract::Query(q): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >,
                 headers: HeaderMap| async move {
                    let has_sess = headers.contains_key(crate::auth::INTERNAL_SESSION_AUTH_HEADER);
                    let has_wt = q.get("wt").is_some_and(|w| w.starts_with("wt_"));
                    if has_sess || has_wt {
                        StatusCode::OK.into_response()
                    } else {
                        StatusCode::UNAUTHORIZED.into_response()
                    }
                },
            ),
        );

    let app = build_router_with_livetv(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("admin-secret")),
                ..Default::default()
            },
            control: Arc::new(AuthUsersControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
        Some(mock_watch_router),
    );
    let peer: SocketAddr = "203.0.113.20:55555".parse().unwrap();

    // 1. Spoofed internal session header must be stripped -> 401
    let mut r_spoof = Request::builder()
        .uri("/api/v1/livetv/channels/ch-1/watch")
        .header(hdr_name, hdr_nonce)
        .body(Body::empty())
        .unwrap();
    r_spoof.extensions_mut().insert(ConnectInfo(peer));
    assert_eq!(
        app.clone().oneshot(r_spoof).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // 2. Non-admin cookie -> 403
    let mut r_non_admin = Request::builder()
        .uri("/api/v1/livetv/channels/ch-1/watch")
        .header(header::COOKIE, "monarr_session=viewer-sess")
        .body(Body::empty())
        .unwrap();
    r_non_admin.extensions_mut().insert(ConnectInfo(peer));
    assert_eq!(
        app.clone().oneshot(r_non_admin).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    // 3. Admin bearer + Admin session cookie -> receive internal nonce -> 200
    for mut req in [
        Request::builder()
            .uri("/api/v1/livetv/channels/ch-1/watch")
            .header(header::AUTHORIZATION, "Bearer admin-secret")
            .body(Body::empty())
            .unwrap(),
        Request::builder()
            .uri("/api/v1/livetv/channels/ch-1/watch")
            .header(header::COOKIE, "monarr_session=admin-sess")
            .body(Body::empty())
            .unwrap(),
    ] {
        req.extensions_mut().insert(ConnectInfo(peer));
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::OK
        );
    }

    // 4. Unauthenticated watch-ticket passthrough reaches watch handler -> 200 (handler verifies HMAC)
    let mut r_wt = Request::builder()
        .uri("/api/v1/livetv/vod/v-1/watch?wt=wt_valid_signed_ticket_123456")
        .body(Body::empty())
        .unwrap();
    r_wt.extensions_mut().insert(ConnectInfo(peer));
    assert_eq!(app.oneshot(r_wt).await.unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn pwa_manifest_serves_without_auth_with_security_headers_and_html_link() {
    struct UsersConfiguredControl;
    #[async_trait]
    impl ControlPlane for UsersConfiguredControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({ "users_total": 1, "setup_required": false }))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            if token == "requester-session" {
                Ok(json!({
                    "valid": true,
                    "user": {
                        "id": "u-req",
                        "username": "requester",
                        "role": "user",
                        "is_admin": false
                    }
                }))
            } else {
                Ok(json!({ "valid": false }))
            }
        }
    }

    let token_app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("secret-token")),
                enable_ui: true,
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let users_app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: None,
                enable_ui: true,
                ..Default::default()
            },
            control: Arc::new(UsersConfiguredControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let check_manifest_resp = |resp: Response| async move {
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/manifest+json; charset=utf-8")
        );
        assert_eq!(
            resp.headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            resp.headers()
                .get(header::X_FRAME_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("DENY")
        );
        assert_eq!(
            resp.headers()
                .get(header::REFERRER_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        let csp = resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(csp.contains("default-src 'self'"));
        assert!(csp.contains("manifest-src 'self'"));
        assert!(csp.contains("frame-ancestors 'none'"));

        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let manifest: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(manifest["name"], "Monarr");
        assert_eq!(manifest["short_name"], "Monarr");
        assert_eq!(manifest["start_url"], "/");
        assert_eq!(manifest["scope"], "/");
        assert_eq!(manifest["display"], "standalone");
        assert_eq!(manifest["theme_color"], "#0c0c0c");
        assert_eq!(manifest["background_color"], "#0c0c0c");
        let icons = manifest["icons"].as_array().expect("manifest icons array");
        assert_eq!(icons.len(), 3);
        assert_eq!(icons[0]["src"], "/requests/icon-192.png");
        assert_eq!(icons[0]["type"], "image/png");
        assert_eq!(icons[1]["src"], "/requests/icon-512.png");
        assert_eq!(icons[1]["type"], "image/png");
        assert_eq!(icons[2]["src"], "/favicon.ico");
        assert_eq!(icons[2]["sizes"], "any");
        assert_eq!(icons[2]["type"], "image/svg+xml");
    };

    // 1. Unauthenticated request with configured auth_token succeeds.
    let r_token = token_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/manifest.webmanifest")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    check_manifest_resp(r_token).await;

    // 2. Unauthenticated request when DB users exist succeeds.
    let r_unauth = users_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/manifest.webmanifest")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    check_manifest_resp(r_unauth).await;

    // 3. Authenticated non-admin requester session succeeds.
    let r_requester = users_app
        .oneshot(
            Request::builder()
                .uri("/manifest.webmanifest")
                .header(header::COOKIE, "monarr_session=requester-session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    check_manifest_resp(r_requester).await;

    // 4. GET / and GET /requests HTML shells include rel="manifest".
    for route in ["/", "/requests"] {
        let resp = token_app
            .clone()
            .oneshot(Request::builder().uri(route).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "route={route}");
        let csp = resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(csp.contains("manifest-src 'self'"), "route={route}");
        let bytes = axum::body::to_bytes(resp.into_body(), 128 * 1024)
            .await
            .unwrap();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        let expected_manifest = if route == "/requests" {
            r#"<link rel="manifest" href="/requests/manifest.webmanifest" />"#
        } else {
            r#"<link rel="manifest" href="/manifest.webmanifest" />"#
        };
        assert!(
            html.contains(expected_manifest),
            "missing manifest link on {route}"
        );
    }
}

#[tokio::test]
async fn b025_module_unavailable_503_excluded_from_5xx_telemetry_while_real_500_is_recorded() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct TelemetryRegressionControl {
        fail_internal: AtomicBool,
    }
    #[async_trait]
    impl ControlPlane for TelemetryRegressionControl {
        async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
            if id == ModuleId::LiveTv {
                return Err(MonarrError::ModuleUnavailable(
                    "module disabled: livetv".into(),
                ));
            }
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "m".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn guardian_audit(&self) -> Result<Value> {
            if self.fail_internal.load(Ordering::Relaxed) {
                Err(MonarrError::Internal("simulated guardian panic".into()))
            } else {
                Ok(json!({ "ok": true }))
            }
        }
    }

    let control = Arc::new(TelemetryRegressionControl {
        fail_internal: AtomicBool::new(true),
    });
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("b025-secret")),
                ..Default::default()
            },
            control,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // Disabled/unavailable module route returns 503 with x-monarr-module-unavailable
    // and must NOT count toward status_5xx, errors_5xx, or recent_http_errors.
    for path in ["/api/v1/livetv/channels", "/api/v1/storage/stats"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header(header::AUTHORIZATION, "Bearer b025-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert!(
            resp.headers().contains_key("x-monarr-module-unavailable"),
            "expected module unavailable header for {path}"
        );
    }

    let tel_before = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/web/telemetry")
                .header(header::AUTHORIZATION, "Bearer b025-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tel_before.status(), StatusCode::OK);
    let body_before: Value = serde_json::from_slice(
        &axum::body::to_bytes(tel_before.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body_before["http"]["status_5xx"], 0);
    assert_eq!(body_before["http"]["status_503_module_unavailable"], 2);
    assert!(body_before["recent_http_errors"]
        .as_array()
        .unwrap()
        .is_empty());
    let routes_before = body_before["routes"].as_array().unwrap();
    assert!(!routes_before.iter().any(|r| r["route"] == "other"));
    let storage_route = routes_before
        .iter()
        .find(|r| r["route"] == "GET /api/v1/storage/stats")
        .unwrap();
    assert_eq!(storage_route["errors_5xx"], 0);

    // A genuine unexpected 500 MUST still increment status_5xx, route errors_5xx,
    // and recent_http_errors.
    let err_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/guardian/audit")
                .header(header::AUTHORIZATION, "Bearer b025-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(err_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let tel_after = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/web/telemetry")
                .header(header::AUTHORIZATION, "Bearer b025-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tel_after.status(), StatusCode::OK);
    let body_after: Value = serde_json::from_slice(
        &axum::body::to_bytes(tel_after.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body_after["http"]["status_5xx"], 1);
    assert_eq!(body_after["http"]["status_503_module_unavailable"], 2);
    let recent = body_after["recent_http_errors"].as_array().unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0]["status"], 500);
    assert_eq!(recent[0]["path"], "/api/v1/guardian/audit");
    let guardian_route = body_after["routes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["route"] == "GET /api/v1/guardian/audit")
        .unwrap();
    assert_eq!(guardian_route["errors_5xx"], 1);
}

#[tokio::test]
async fn b016_and_b005_plex_drift_and_sonarr_episode_routes_use_read_cache_and_invalidate() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CacheHitControl {
        drift_calls: AtomicUsize,
        episode_calls: AtomicUsize,
        episode_file_calls: AtomicUsize,
    }
    #[async_trait]
    impl ControlPlane for CacheHitControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "c".into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn plex_drift(&self) -> Result<Value> {
            let n = self.drift_calls.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(json!({ "call": n, "counts": { "missing_in_plex": 0 } }))
        }
        async fn plex_sync(&self) -> Result<Value> {
            Ok(json!({ "synced": 1 }))
        }
        async fn sonarr_compat_episodes(
            &self,
            _series_id: Option<u64>,
            _episode_ids: Option<Vec<u64>>,
            _episode_file_id: Option<u64>,
            include_episode_file: bool,
        ) -> Result<Value> {
            let n = self.episode_calls.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(json!([{ "id": 101, "call": n, "withFile": include_episode_file }]))
        }
        async fn sonarr_compat_episode_files(
            &self,
            _series_id: Option<u64>,
            _file_ids: Option<Vec<u64>>,
        ) -> Result<Value> {
            let n = self.episode_file_calls.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(json!([{ "id": 999, "call": n }]))
        }
    }

    let control = Arc::new(CacheHitControl {
        drift_calls: AtomicUsize::new(0),
        episode_calls: AtomicUsize::new(0),
        episode_file_calls: AtomicUsize::new(0),
    });
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("cache-secret")),
                enable_sonarr_compat: true,
                ..Default::default()
            },
            control: control.clone(),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // Two consecutive /api/v1/plex/drift calls hit ControlPlane once.
    for _ in 0..2 {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/drift")
                    .header(header::AUTHORIZATION, "Bearer cache-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    assert_eq!(control.drift_calls.load(Ordering::Relaxed), 1);

    // Unfiltered Sonarr episode & episodefile routes stream directly without WebReadCache
    // (avoiding 150-220 MiB DOM + cache OOM pressure on 256 MiB containers).
    for path in [
        "/sonarr/api/v3/episode",
        "/sonarr/api/v3/episode",
        "/sonarr/api/v3/episode?includeEpisodeFile=true",
        "/sonarr/api/v3/episode?includeEpisodeFile=true",
        "/sonarr/api/v3/episodefile",
        "/sonarr/api/v3/episodefile",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header("X-Api-Key", "cache-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
    }
    assert_eq!(control.episode_calls.load(Ordering::Relaxed), 4);
    assert_eq!(control.episode_file_calls.load(Ordering::Relaxed), 2);

    // POST /api/v1/plex/sync invalidates plex drift and library/arr compat caches.
    let sync_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/plex/sync")
                .header(header::AUTHORIZATION, "Bearer cache-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sync_resp.status(), StatusCode::OK);

    let drift_after = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/plex/drift")
                .header(header::AUTHORIZATION, "Bearer cache-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(drift_after.status(), StatusCode::OK);
    assert_eq!(control.drift_calls.load(Ordering::Relaxed), 2);

    let ep_after = app
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/episode")
                .header("X-Api-Key", "cache-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ep_after.status(), StatusCode::OK);
    assert_eq!(control.episode_calls.load(Ordering::Relaxed), 5);
}

struct TransferObsTestControl {
    torrent_count: usize,
}

impl TransferObsTestControl {
    fn new(torrent_count: usize) -> Self {
        Self { torrent_count }
    }
}

#[async_trait]
impl ControlPlane for TransferObsTestControl {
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
        Ok(json!({}))
    }
    async fn patch_config(&self, _patch: Value) -> Result<Value> {
        Ok(json!({}))
    }
    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        let mut out = Vec::with_capacity(self.torrent_count);
        for i in 0..self.torrent_count {
            out.push(make_transfer(
                &format!("{i:040x}"),
                &format!("Torrent.{i:04}"),
                Some("tv"),
                &[],
                if i % 3 == 0 { "downloading" } else { "seeding" },
                Some("tracker.example"),
            ));
        }
        Ok(out)
    }
    async fn diagnose_transfer(&self, info_hash: &str) -> Result<Value> {
        Ok(json!({
            "info_hash": info_hash,
            "cause": "zero_peers",
            "summary": "Transfer has zero connected peers while attempting to download."
        }))
    }
}

fn parse_and_validate_openmetrics(body: &str) -> usize {
    let mut series_count = 0usize;
    let mut saw_help = std::collections::HashSet::new();
    let mut saw_type = std::collections::HashSet::new();
    let mut saw_eof = false;

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "# EOF" {
            saw_eof = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("# HELP ") {
            let name = rest.split_whitespace().next().unwrap_or("");
            assert!(!name.is_empty(), "empty HELP metric name");
            saw_help.insert(name.to_string());
            continue;
        }
        if let Some(rest) = line.strip_prefix("# TYPE ") {
            let mut parts = rest.split_whitespace();
            let name = parts.next().unwrap_or("");
            let kind = parts.next().unwrap_or("");
            assert!(
                matches!(kind, "gauge" | "counter"),
                "invalid TYPE '{kind}' for {name}"
            );
            saw_type.insert(name.to_string());
            continue;
        }
        assert!(!line.starts_with('#'), "unexpected comment line: {line}");
        let mut parts = line.split_whitespace();
        let sample_id = parts.next().expect("metric sample name");
        let val_str = parts.next().expect("metric sample value");
        assert!(parts.next().is_none(), "unexpected trailing token: {line}");
        assert!(
            val_str.parse::<f64>().is_ok_and(|v| v.is_finite()),
            "non-finite metric value '{val_str}' in {line}"
        );
        let metric_name = sample_id.split('{').next().unwrap_or(sample_id);
        assert!(
            saw_help.contains(metric_name) && saw_type.contains(metric_name),
            "metric '{metric_name}' missing # HELP or # TYPE"
        );
        assert!(
            metric_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':'),
            "invalid metric name '{metric_name}'"
        );
        assert!(
            !sample_id.contains("info_hash=") && !sample_id.contains("peer_ip="),
            "high-cardinality label leaked into OpenMetrics: {sample_id}"
        );
        series_count += 1;
    }
    assert!(saw_eof, "OpenMetrics output must end with # EOF");
    series_count
}

#[tokio::test]
async fn api_transfer_diagnose_legacy_bt_gone_and_bounded_openmetrics() {
    let ctrl_small = Arc::new(TransferObsTestControl::new(5));
    let cfg = WebConfig {
        auth_token: Some(SecretString::new("metrics-secret")),
        ..Default::default()
    };
    let app_small = build_router(
        WebAppState {
            cfg: cfg.clone(),
            control: ctrl_small,
            mcp: None,
            events: EventBus::new(16),
        },
        None,
    );

    // 1. Legacy /api/v1/transfers/bt-* routes return 410 Gone with structured message (and 401 unauth).
    let unauth_gone = app_small
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/transfers/bt-telemetry")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_gone.status(), StatusCode::UNAUTHORIZED);

    for (method, uri) in [
        ("GET", "/api/v1/transfers/bt-telemetry"),
        ("GET", "/api/v1/transfers/bt-telemetry/windows"),
        ("GET", "/api/v1/transfers/bt-diagnose"),
        ("POST", "/api/v1/transfers/bt-rl"),
        ("GET", "/api/v1/transfers/bt-dials"),
        ("POST", "/api/v1/transfers/bt-strict-mode"),
        ("GET", "/api/v1/transfers/bt-unknown-legacy"),
    ] {
        let resp = app_small
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer metrics-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::GONE, "{method} {uri} must 410");
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["error"], transfer_ops::NATIVE_BT_GONE_MESSAGE);
    }

    // 2. GET /api/v1/transfers/{hash}/diagnose still works via ControlPlane::diagnose_transfer
    let tdiag_resp = app_small
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/transfers/0000000000000000000000000000000000000000/diagnose")
                .header(header::AUTHORIZATION, "Bearer metrics-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tdiag_resp.status(), StatusCode::OK);
    let tdiag_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(tdiag_resp.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(tdiag_body["cause"], "zero_peers");

    // 3. GET /api/v1/metrics requires auth
    let unauth = app_small
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 4. GET /api/v1/metrics returns valid OpenMetrics & bounded series (zero monarr_bt_*)
    let m_small = app_small
        .oneshot(
            Request::builder()
                .uri("/api/v1/metrics")
                .header(header::AUTHORIZATION, "Bearer metrics-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(m_small.status(), StatusCode::OK);
    assert_eq!(
        m_small
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; version=0.0.4; charset=utf-8")
    );
    let small_text = String::from_utf8(
        axum::body::to_bytes(m_small.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!small_text.contains("monarr_bt_"));
    let small_series = parse_and_validate_openmetrics(&small_text);
    assert!((10..=64).contains(&small_series), "series={small_series}");

    // Repeat with 1,000 torrents and verify exact same bounded series count!
    let ctrl_big = Arc::new(TransferObsTestControl::new(1000));
    let app_big = build_router(
        WebAppState {
            cfg,
            control: ctrl_big,
            mcp: None,
            events: EventBus::new(16),
        },
        None,
    );
    let m_big = app_big
        .oneshot(
            Request::builder()
                .uri("/api/v1/metrics")
                .header(header::AUTHORIZATION, "Bearer metrics-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(m_big.status(), StatusCode::OK);
    let big_text = String::from_utf8(
        axum::body::to_bytes(m_big.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let big_series = parse_and_validate_openmetrics(&big_text);
    assert_eq!(
        small_series, big_series,
        "OpenMetrics cardinality must remain invariant across 5 vs 1,000 torrents"
    );
    assert!(big_text.contains("monarr_transfers_count{state=\"downloading\"} 334"));
}

#[tokio::test]
async fn discover_detail_enriches_library_status_and_validates_kind() {
    let ctrl = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let now = chrono::Utc::now();
    ctrl.library.write().await.push(monarr_core::CatalogItem {
        id: "cat-fight-club".to_string(),
        kind: MediaKind::Movie,
        title: "Fight Club".to_string(),
        year: Some(1999),
        external_id: Some("tmdb:550".to_string()),
        monitored: true,
        quality_profile: "HD-1080p".to_string(),
        root_path: std::path::PathBuf::from("/movies/Fight Club (1999)"),
        status: "available".to_string(),
        metadata_json: json!({ "tmdb_id": 550 }),
        created_at: now,
        updated_at: now,
    });
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("disc-secret")),
                ..Default::default()
            },
            control: ctrl,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/discover/movie/550")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let bad_kind = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/discover/invalid_kind/550")
                .header(header::AUTHORIZATION, "Bearer disc-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_kind.status(), StatusCode::BAD_REQUEST);

    let ok = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/discover/movie/550")
                .header(header::AUTHORIZATION, "Bearer disc-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&axum::body::to_bytes(ok.into_body(), 65536).await.unwrap())
            .unwrap();
    assert_eq!(body["tmdb_id"], 550);
    assert_eq!(body["title"], "Fight Club");
    assert_eq!(body["in_library"], true);
    assert_eq!(body["catalog_item_id"], "cat-fight-club");
    assert_eq!(body["availability_status"], "available");
    assert_eq!(body["imdb_id"], "tt0137523");
}

#[tokio::test]
async fn mcp_audit_endpoint_enforces_auth_and_clamps_limit() {
    struct AuditControl {
        seen_limits: std::sync::Mutex<Vec<usize>>,
    }
    #[async_trait::async_trait]
    impl ControlPlane for AuditControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "status": "ok" }))
        }
        async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(
            &self,
            id: ModuleId,
            _enabled: bool,
        ) -> Result<monarr_core::ModuleDescriptor> {
            Err(MonarrError::ModuleNotCompiled(id))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn mcp_audit_list(&self, limit: usize) -> Result<Value> {
            self.seen_limits.lock().unwrap().push(limit);
            Ok(json!({
                "items": [{
                    "id": 1,
                    "tool": "monarr_library_search",
                    "action": "search",
                    "dry_run": true,
                    "confirmed": false,
                    "outcome": "ok",
                    "detail": "limit checked"
                }]
            }))
        }
    }

    let ctrl = Arc::new(AuditControl {
        seen_limits: std::sync::Mutex::new(Vec::new()),
    });
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("audit-secret")),
                ..Default::default()
            },
            control: ctrl.clone(),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/mcp/audit")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let def_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/mcp/audit")
                .header(header::AUTHORIZATION, "Bearer audit-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(def_resp.status(), StatusCode::OK);
    let def_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(def_resp.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(def_json["items"][0]["tool"], "monarr_library_search");

    let clamped_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/mcp/audit?limit=999")
                .header(header::AUTHORIZATION, "Bearer audit-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(clamped_resp.status(), StatusCode::OK);
    assert_eq!(*ctrl.seen_limits.lock().unwrap(), vec![50, 200]);
}

#[tokio::test]
async fn indexer_post_patch_and_flaresolverr_policy_errors_map_cleanly() {
    struct IndexerPolicyMock;
    #[async_trait::async_trait]
    impl ControlPlane for IndexerPolicyMock {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "status": "ok" }))
        }
        async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(
            &self,
            id: ModuleId,
            _enabled: bool,
        ) -> Result<monarr_core::ModuleDescriptor> {
            Err(MonarrError::ModuleNotCompiled(id))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn upsert_native_indexer(&self, req: Value) -> Result<Value> {
            let kind = req.get("kind").and_then(Value::as_str).unwrap_or("");
            let fs = req
                .get("flaresolverr_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if fs && matches!(kind, "btn_json_rpc" | "ptp") {
                return Err(MonarrError::Policy(
                    "FlareSolverr forbidden on BTN/PTP".into(),
                ));
            }
            Ok(json!({ "ok": true, "indexer": req }))
        }
        async fn patch_runtime_indexer(&self, id: &str, patch: Value) -> Result<Value> {
            Ok(json!({ "id": id, "patched": patch }))
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("idx-pol-secret")),
                ..Default::default()
            },
            control: Arc::new(IndexerPolicyMock),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let rejected = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/indexers")
                .header(header::AUTHORIZATION, "Bearer idx-pol-secret")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"preset_id":"ptp","kind":"ptp","url":"https://passthepopcorn.me","flaresolverr_enabled":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::FORBIDDEN);

    let ok_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/indexers")
                .header(header::AUTHORIZATION, "Bearer idx-pol-secret")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"name":"Generic","kind":"torznab","url":"https://example.org/api","seed_ratio":2.0,"seed_time_mins":1440,"flaresolverr_enabled":true,"credentials":{"api_key":"secret-1"}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_post.status(), StatusCode::OK);

    let ok_patch = app
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/v1/indexers/generic")
                .header(header::AUTHORIZATION, "Bearer idx-pol-secret")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"burst":8,"seed_ratio":3.0,"flaresolverr_enabled":false}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_patch.status(), StatusCode::OK);
}

#[tokio::test]
async fn w3c_crossseed_requester_rbac_returns_403_and_no_auth_with_users_fails_closed_401() {
    struct CrossSeedRbacControl {
        has_webhook_secret: bool,
    }
    #[async_trait]
    impl ControlPlane for CrossSeedRbacControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            if self.has_webhook_secret {
                Ok(json!({ "crossseed": { "webhook_secret": "[REDACTED]" } }))
            } else {
                Ok(json!({ "crossseed": { "webhook_secret": null } }))
            }
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({ "users_total": 2, "setup_required": false }))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            match token {
                "req-sess" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-req", "username": "alice", "role": "requester", "is_admin": false }
                })),
                "adm-sess" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-adm", "username": "admin", "role": "admin", "is_admin": true }
                })),
                _ => Ok(json!({ "valid": false })),
            }
        }
        async fn list_requests(&self) -> Result<Value> {
            Ok(json!([]))
        }
        async fn crossseed_webhook(&self, payload: Value) -> Result<Value> {
            if payload.get("_auth_token").and_then(Value::as_str) == Some("wrong-secret") {
                return Err(MonarrError::Policy("unauthorized webhook secret".into()));
            }
            Ok(json!({ "webhook_ok": true, "payload": payload }))
        }
        async fn crossseed_announce(&self, payload: Value) -> Result<Value> {
            if payload.get("_auth_token").and_then(Value::as_str) == Some("wrong-secret") {
                return Err(MonarrError::Policy("unauthorized webhook secret".into()));
            }
            Ok(json!({ "announce_ok": true, "payload": payload }))
        }
    }

    // 1. Configured auth_token, no webhook_secret: requester session must get 403 (never 200).
    let app_tok = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("adm-tok")),
                ..Default::default()
            },
            control: Arc::new(CrossSeedRbacControl {
                has_webhook_secret: false,
            }),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    for uri in ["/api/v1/crossseed/webhook", "/api/v1/crossseed/announce"] {
        let req_resp = app_tok
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::COOKIE, "monarr_session=req-sess")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"Release.Test"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            req_resp.status(),
            StatusCode::FORBIDDEN,
            "requester session must be 403 on {uri}"
        );

        let adm_resp = app_tok
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::COOKIE, "monarr_session=adm-sess")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"Release.Test"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            adm_resp.status(),
            StatusCode::OK,
            "admin session should be 200 on {uri}"
        );
    }

    // Requester session still works on portal routes (/api/v1/requests).
    let portal_ok = app_tok
        .oneshot(
            Request::builder()
                .uri("/api/v1/requests")
                .header(header::COOKIE, "monarr_session=req-sess")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(portal_ok.status(), StatusCode::OK);

    // 2. No auth_token, no webhook_secret, DB users exist: unauthenticated -> 401, requester -> 403, admin -> 200.
    let app_users_no_tok = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: None,
                ..Default::default()
            },
            control: Arc::new(CrossSeedRbacControl {
                has_webhook_secret: false,
            }),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    for uri in ["/api/v1/crossseed/webhook", "/api/v1/crossseed/announce"] {
        let unauth = app_users_no_tok
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"Release.Test"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            unauth.status(),
            StatusCode::UNAUTHORIZED,
            "unauthenticated must fail closed 401 when DB users exist on {uri}"
        );

        let req_resp = app_users_no_tok
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::COOKIE, "monarr_session=req-sess")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"Release.Test"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(req_resp.status(), StatusCode::FORBIDDEN);

        let adm_resp = app_users_no_tok
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::COOKIE, "monarr_session=adm-sess")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"Release.Test"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(adm_resp.status(), StatusCode::OK);
    }

    // 3. Webhook secret configured: requester without secret -> 403, requester with valid secret -> 200.
    let app_wh = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("adm-tok")),
                ..Default::default()
            },
            control: Arc::new(CrossSeedRbacControl {
                has_webhook_secret: true,
            }),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let req_no_sec = app_wh
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/crossseed/webhook")
                .header(header::COOKIE, "monarr_session=req-sess")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"name":"Release.Test"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(req_no_sec.status(), StatusCode::FORBIDDEN);

    let req_with_sec = app_wh
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/crossseed/webhook?apikey=wh-secret-ok")
                .header(header::COOKIE, "monarr_session=req-sess")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"name":"Release.Test"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(req_with_sec.status(), StatusCode::OK);
}

#[tokio::test]
async fn w3c_auth_ip_rate_limit_blocks_plex_pin_without_xff_and_handles_trusted_hops() {
    struct PinControl;
    #[async_trait]
    impl ControlPlane for PinControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn plex_auth_pin_create(&self) -> Result<Value> {
            Ok(json!({ "id": 42, "code": "ABCD" }))
        }
    }

    // 1. /auth/plex/pin x25 with NO XFF and NO ConnectInfo -> sentinel 0.0.0.0 locks at 429.
    let app_no_ci = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::new(PinControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let mut saw_429 = false;
    for _ in 0..25 {
        let resp = app_no_ci
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/plex/pin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            saw_429 = true;
            break;
        }
        assert_eq!(resp.status(), StatusCode::OK);
    }
    assert!(
        saw_429,
        "/api/v1/auth/plex/pin x25 without XFF must trigger 429"
    );

    // 2. trusted_proxy_hops=0 ignores rotating spoofed X-Forwarded-For headers.
    let app_hops0 = build_router(
        WebAppState {
            cfg: WebConfig {
                trusted_proxy_hops: 0,
                ..Default::default()
            },
            control: Arc::new(PinControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let peer_addr: SocketAddr = "203.0.113.55:4444".parse().unwrap();
    let mut spoof_429 = false;
    for idx in 0..15 {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/plex/pin")
            .header("x-forwarded-for", format!("198.51.100.{}", idx + 1))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(peer_addr));
        let resp = app_hops0.clone().oneshot(req).await.unwrap();
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            spoof_429 = true;
            break;
        }
    }
    assert!(
        spoof_429,
        "spoofed XFF rotation with trusted_proxy_hops=0 must still trigger 429"
    );

    // 3. trusted_proxy_hops=1 on loopback parses right-to-left XFF (ignoring client-prepended left hops).
    let app_hops1 = build_router(
        WebAppState {
            cfg: WebConfig {
                trusted_proxy_hops: 1,
                auth_token: Some(SecretString::new("tok")),
                auth_max_failures: 3,
                auth_ban_secs: 60,
                ..Default::default()
            },
            control: Arc::new(PinControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let loopback: SocketAddr = "127.0.0.1:41000".parse().unwrap();
    for idx in 0..10 {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/plex/pin")
            .header(
                "x-forwarded-for",
                format!("10.0.0.{}, 198.51.100.10", idx + 1),
            )
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(loopback));
        let resp = app_hops1.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    let mut locked_xff = Request::builder()
        .method("POST")
        .uri("/api/v1/auth/plex/pin")
        .header("x-forwarded-for", "9.9.9.9, 198.51.100.10")
        .body(Body::empty())
        .unwrap();
    locked_xff.extensions_mut().insert(ConnectInfo(loopback));
    let locked_resp = app_hops1.clone().oneshot(locked_xff).await.unwrap();
    assert_eq!(locked_resp.status(), StatusCode::TOO_MANY_REQUESTS);

    // Distinct rightmost client IP behind trusted loopback proxy is not locked out.
    let mut other_xff = Request::builder()
        .method("POST")
        .uri("/api/v1/auth/plex/pin")
        .header("x-forwarded-for", "198.51.100.11")
        .body(Body::empty())
        .unwrap();
    other_xff.extensions_mut().insert(ConnectInfo(loopback));
    assert_eq!(
        app_hops1.clone().oneshot(other_xff).await.unwrap().status(),
        StatusCode::OK
    );

    // Non-loopback peer ignores XFF even when trusted_proxy_hops=1.
    let non_loopback: SocketAddr = "203.0.113.88:5555".parse().unwrap();
    let mut non_lb_429 = false;
    for idx in 0..15 {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/plex/pin")
            .header("x-forwarded-for", format!("198.51.100.{}", idx + 50))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(non_loopback));
        if app_hops1.clone().oneshot(req).await.unwrap().status() == StatusCode::TOO_MANY_REQUESTS {
            non_lb_429 = true;
            break;
        }
    }
    assert!(non_lb_429, "non-loopback ConnectInfo must never trust XFF");

    // AuthRateLimiter in local_lan_auth_middleware also respects right-to-left XFF on trusted loopback.
    for idx in 0..3 {
        let mut bad_auth = Request::builder()
            .uri("/api/v1/status")
            .header(
                "x-forwarded-for",
                format!("1.2.3.{}, 198.51.100.77", idx + 1),
            )
            .header(header::AUTHORIZATION, "Bearer wrong")
            .body(Body::empty())
            .unwrap();
        bad_auth.extensions_mut().insert(ConnectInfo(loopback));
        assert_eq!(
            app_hops1.clone().oneshot(bad_auth).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let mut banned_client = Request::builder()
        .uri("/api/v1/status")
        .header("x-forwarded-for", "8.8.8.8, 198.51.100.77")
        .header(header::AUTHORIZATION, "Bearer tok")
        .body(Body::empty())
        .unwrap();
    banned_client.extensions_mut().insert(ConnectInfo(loopback));
    assert_eq!(
        app_hops1
            .clone()
            .oneshot(banned_client)
            .await
            .unwrap()
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let mut clean_client = Request::builder()
        .uri("/api/v1/status")
        .header("x-forwarded-for", "198.51.100.78")
        .header(header::AUTHORIZATION, "Bearer tok")
        .body(Body::empty())
        .unwrap();
    clean_client.extensions_mut().insert(ConnectInfo(loopback));
    assert_eq!(
        app_hops1.oneshot(clean_client).await.unwrap().status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn w3c_torznab_fails_closed_without_keys_unless_explicit_opt_out_or_direct_loopback_zero_users(
) {
    struct TorznabControl {
        users_total: u64,
    }
    #[async_trait]
    impl ControlPlane for TorznabControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({
                "users_total": self.users_total,
                "setup_required": self.users_total == 0
            }))
        }
        async fn torznab_proxy_request(
            &self,
            _indexer_id: Option<&str>,
            _params: std::collections::BTreeMap<String, String>,
        ) -> Result<Value> {
            Ok(json!({
                "status_code": 200,
                "content_type": "application/xml; charset=utf-8",
                "body": "<rss/>"
            }))
        }
    }

    let app_zero_users = build_router(
        WebAppState {
            cfg: WebConfig {
                enable_torznab_proxy: true,
                torznab_api_key: None,
                auth_token: None,
                ..Default::default()
            },
            control: Arc::new(TorznabControl { users_total: 0 }),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // Missing ConnectInfo -> fail closed 401.
    let no_ci = app_zero_users
        .clone()
        .oneshot(
            Request::builder()
                .uri("/torznab/all/api?t=caps")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_ci.status(), StatusCode::UNAUTHORIZED);

    // Non-loopback ConnectInfo -> fail closed 401.
    let mut remote_req = Request::builder()
        .uri("/torznab/all/api?t=caps")
        .body(Body::empty())
        .unwrap();
    remote_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 10], 5555))));
    assert_eq!(
        app_zero_users
            .clone()
            .oneshot(remote_req)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Proxied loopback ConnectInfo -> fail closed 401.
    let mut proxied_lb = Request::builder()
        .uri("/torznab/all/api?t=caps")
        .header("x-forwarded-for", "198.51.100.2")
        .body(Body::empty())
        .unwrap();
    proxied_lb
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
    assert_eq!(
        app_zero_users
            .clone()
            .oneshot(proxied_lb)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Direct non-proxied loopback with zero DB users -> 200 OK.
    let mut direct_lb = Request::builder()
        .uri("/torznab/all/api?t=caps")
        .body(Body::empty())
        .unwrap();
    direct_lb
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
    assert_eq!(
        app_zero_users.oneshot(direct_lb).await.unwrap().status(),
        StatusCode::OK
    );

    // Direct non-proxied loopback with DB users present -> fail closed 401.
    let app_with_users = build_router(
        WebAppState {
            cfg: WebConfig {
                enable_torznab_proxy: true,
                torznab_api_key: None,
                auth_token: None,
                ..Default::default()
            },
            control: Arc::new(TorznabControl { users_total: 1 }),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let mut direct_lb_users = Request::builder()
        .uri("/torznab/all/api?t=caps")
        .body(Body::empty())
        .unwrap();
    direct_lb_users
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
    assert_eq!(
        app_with_users
            .oneshot(direct_lb_users)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Explicit allow_unauthenticated_non_loopback=true permits unauthenticated access.
    let app_opt_out = build_router(
        WebAppState {
            cfg: WebConfig {
                enable_torznab_proxy: true,
                torznab_api_key: None,
                auth_token: None,
                allow_unauthenticated_non_loopback: true,
                ..Default::default()
            },
            control: Arc::new(TorznabControl { users_total: 1 }),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    assert_eq!(
        app_opt_out
            .oneshot(
                Request::builder()
                    .uri("/torznab/all/api?t=caps")
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn w3c_sidecar_proxy_blocks_302_redirect_and_rejects_metadata_urls() {
    use axum::routing::{any, get};

    let trap_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let trap_hits_srv = Arc::clone(&trap_hits);
    let trap_app = Router::new().route(
        "/{*rest}",
        any(move || {
            let hits = Arc::clone(&trap_hits_srv);
            async move {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (StatusCode::OK, Json(json!({ "secret": "imds-leaked" })))
            }
        }),
    );
    let trap_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_addr = trap_listener.local_addr().unwrap();
    let trap_handle = tokio::spawn(async move {
        let _ = axum::serve(trap_listener, trap_app).await;
    });

    let redirect_app = Router::new().route(
        "/{*rest}",
        any(move || async move {
            (
                StatusCode::FOUND,
                [(
                    header::LOCATION,
                    format!("http://{trap_addr}/latest/meta-data"),
                )],
                "",
            )
        }),
    );
    let redir_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redir_addr = redir_listener.local_addr().unwrap();
    let redir_handle = tokio::spawn(async move {
        let _ = axum::serve(redir_listener, redirect_app).await;
    });

    let imds_redir_app = Router::new().route(
        "/health",
        get(|| async {
            (
                StatusCode::FOUND,
                [(
                    header::LOCATION,
                    "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
                )],
                "",
            )
        }),
    );
    let imds_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let imds_addr = imds_listener.local_addr().unwrap();
    let imds_handle = tokio::spawn(async move {
        let _ = axum::serve(imds_listener, imds_redir_app).await;
    });

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("sidecar-tok")),
                assistant_url: Some(format!("http://{imds_addr}")),
                tv_gateway_url: Some(format!("http://{redir_addr}")),
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let status_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/assistant/status")
                .header(header::AUTHORIZATION, "Bearer sidecar-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_bytes = axum::body::to_bytes(status_resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    let status_json: Value = serde_json::from_slice(&status_bytes).unwrap();
    assert_eq!(status_json["assistant_ok"], false);
    assert_eq!(status_json["tv_alerts_ok"], false);
    assert_eq!(
        trap_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "sidecar proxy must NEVER follow 302 redirect"
    );

    let alert_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/tv-alerts")
                .header(header::AUTHORIZATION, "Bearer sidecar-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"title":"Test"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alert_resp.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        trap_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "POST sidecar proxy must NEVER follow 302 redirect"
    );

    // Extended metadata / link-local / port-0 targets blocked by validate_outbound_service_url.
    for bad_url in [
        "http://100.100.100.200/latest/meta-data",
        "http://[fe80::1]:8788/",
        "http://[fd00:ec2::254]/",
        "http://127.0.0.1:0/",
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/config")
                    .header(header::AUTHORIZATION, "Bearer sidecar-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "web": { "assistant_url": bad_url } }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad_url}");
    }

    trap_handle.abort();
    redir_handle.abort();
    imds_handle.abort();
}

#[tokio::test]
async fn w3c_mcp_body_limit_24mib_and_cap1_capability_token_auth() {
    struct CapMockBridge {
        static_tok: Option<SecretString>,
    }
    #[async_trait]
    impl monarr_kernel::McpHttpBridge for CapMockBridge {
        fn auth_token(&self) -> Option<&SecretString> {
            self.static_tok.as_ref()
        }
        async fn handle_jsonrpc_bytes(&self, body: &[u8]) -> Option<Value> {
            let req: Value = serde_json::from_slice(body).ok()?;
            Some(json!({
                "jsonrpc": "2.0",
                "id": req.get("id").cloned().unwrap_or(Value::Null),
                "result": { "cap_auth": false, "bytes": body.len() }
            }))
        }
        async fn authorize_http_token(
            &self,
            token: &str,
        ) -> std::result::Result<
            Option<monarr_kernel::McpHttpAuthContext>,
            monarr_kernel::McpHttpAuthError,
        > {
            match token {
                "cap1.denied" => Err(monarr_kernel::McpHttpAuthError::ScopeDenied(
                    "missing mcp:write scope".into(),
                )),
                "cap1.invalid" => Err(monarr_kernel::McpHttpAuthError::Unauthorized(
                    "expired capability token".into(),
                )),
                "cap1.valid" => Ok(Some(monarr_kernel::McpHttpAuthContext::new(
                    "cap1-policy-ctx",
                ))),
                _ => Ok(None),
            }
        }
        async fn handle_jsonrpc_bytes_with_auth(
            &self,
            body: &[u8],
            auth: Option<monarr_kernel::McpHttpAuthContext>,
        ) -> Option<Value> {
            let req: Value = serde_json::from_slice(body).ok()?;
            let cap_ok = auth.as_ref().and_then(|c| c.downcast_ref::<&'static str>())
                == Some(&"cap1-policy-ctx");
            Some(json!({
                "jsonrpc": "2.0",
                "id": req.get("id").cloned().unwrap_or(Value::Null),
                "result": { "cap_auth": cap_ok, "bytes": body.len() }
            }))
        }
    }

    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let bridge: Arc<dyn monarr_kernel::McpHttpBridge> = Arc::new(CapMockBridge {
        static_tok: Some(SecretString::new("mcp-static")),
    });
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("web-static")),
                enable_mcp_http: true,
                ..Default::default()
            },
            control: Arc::clone(&control),
            mcp: Some(bridge),
            events: EventBus::default(),
        },
        None,
    );

    // 1. 3 MiB JSON payload passes Axum DefaultBodyLimit (> 2 MiB default, <= 24 MiB).
    let pad_3mib = "a".repeat(3 * 1024 * 1024);
    let body_3mib =
        format!(r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{"pad":"{pad_3mib}"}}}}"#);
    let ok_3mib = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer mcp-static")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body_3mib))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_3mib.status(), StatusCode::OK);

    // 2. 25 MiB payload returns 413 Payload Too Large.
    let body_25mib = vec![b' '; 25 * 1024 * 1024];
    let err_25mib = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer mcp-static")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body_25mib))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(err_25mib.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 3. cap1.* capability token hooks: ScopeDenied -> 403, Unauthorized -> 401, Ok(ctx) -> 200.
    let cap_denied = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer cap1.denied")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cap_denied.status(), StatusCode::FORBIDDEN);

    let cap_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer cap1.invalid")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cap_unauth.status(), StatusCode::UNAUTHORIZED);

    let cap_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer cap1.valid")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cap_ok.status(), StatusCode::OK);
    let cap_bytes = axum::body::to_bytes(cap_ok.into_body(), 64 * 1024)
        .await
        .unwrap();
    let cap_json: Value = serde_json::from_slice(&cap_bytes).unwrap();
    assert_eq!(cap_json["result"]["cap_auth"], true);

    // Even when static web/mcp auth_tokens are None, Bearer cap1.* still routes through authorize_http_token.
    let app_no_static = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: None,
                enable_mcp_http: true,
                ..Default::default()
            },
            control,
            mcp: Some(Arc::new(CapMockBridge { static_tok: None })),
            events: EventBus::default(),
        },
        None,
    );
    let cap_no_static_denied = app_no_static
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer cap1.denied")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cap_no_static_denied.status(), StatusCode::FORBIDDEN);

    // 4. Cross-plane rejection: `scap1.*` and `svch1.*` always return 401 on `/mcp`,
    // even when static tokens or admin credentials exist.
    for (hdr_name, hdr_val) in [
        (header::AUTHORIZATION, "Bearer scap1.abc123"),
        (header::AUTHORIZATION, "Bearer svch1.xyz789"),
        (header::HeaderName::from_static("x-api-key"), "scap1.abc123"),
        (header::HeaderName::from_static("x-api-key"), "svch1.xyz789"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(hdr_name, hdr_val)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn w3c_security_headers_enforce_coop_corp_and_validated_host_connect_src() {
    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(MonarrConfig::default()));
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("hdr-tok")),
                allowed_hosts: vec!["monarr.home.arpa".to_string()],
                ..Default::default()
            },
            control,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // 1. Valid domain Host -> COOP, CORP, connect-src scoped to ws/wss://{host}, style-src preserved.
    let ok_dom = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .header(header::HOST, "monarr.home.arpa:8787")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_dom.status(), StatusCode::OK);
    assert_eq!(
        ok_dom
            .headers()
            .get("cross-origin-opener-policy")
            .and_then(|v| v.to_str().ok()),
        Some("same-origin")
    );
    assert_eq!(
        ok_dom
            .headers()
            .get("cross-origin-resource-policy")
            .and_then(|v| v.to_str().ok()),
        Some("same-origin")
    );
    let csp_dom = ok_dom
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .unwrap();
    assert!(csp_dom.contains("style-src 'self';"));
    assert!(!csp_dom.contains("'unsafe-inline'"));
    assert!(csp_dom
        .contains("connect-src 'self' ws://monarr.home.arpa:8787 wss://monarr.home.arpa:8787;"));
    assert!(!csp_dom.contains("ws: wss:"));

    // 2. Valid IPv6 Host -> scoped ws/wss://[::1]:8787.
    let ok_v6 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .header(header::HOST, "[::1]:8787")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_v6.status(), StatusCode::OK);
    let csp_v6 = ok_v6
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .unwrap();
    assert!(csp_v6.contains("connect-src 'self' ws://[::1]:8787 wss://[::1]:8787;"));

    // 3. Missing Host -> falls back to connect-src 'self'.
    let no_host = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_host.status(), StatusCode::OK);
    let csp_none = no_host
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .unwrap();
    assert!(csp_none.contains("connect-src 'self';"));

    // 4. Disallowed / hostile Host returning 403 -> falls back to connect-src 'self' (no reflection).
    for bad_host in ["evil.attacker.com:8787", "evil.com;script-src"] {
        let bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .header(header::HOST, bad_host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::FORBIDDEN);
        let csp_bad = bad
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert!(
            csp_bad.contains("connect-src 'self';"),
            "403 Host '{bad_host}' must fall back to connect-src 'self'; got: {csp_bad}"
        );
        assert!(!csp_bad.contains("evil."));
    }
}

#[tokio::test]
async fn w2b_portal_assets_manager_rbac_and_shared_request_pii_redaction() {
    struct PortalRbacControl;
    #[async_trait]
    impl ControlPlane for PortalRbacControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({ "users_total": 3, "setup_required": false }))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            match token {
                "req-sess" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-alice", "username": "alice", "role": "requester" }
                })),
                "mgr-sess" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-mgr", "username": "morgan", "role": "manager" }
                })),
                "adm-sess" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-adm", "username": "admin", "role": "admin" }
                })),
                _ => Ok(json!({ "valid": false })),
            }
        }
        async fn list_requests(&self) -> Result<Value> {
            Ok(json!({
                "requests": [
                    {
                        "id": "r-own",
                        "title": "Dune",
                        "status": "pending",
                        "user_id": "u-alice",
                        "email": "alice@example.com",
                        "requested_by": "alice"
                    },
                    {
                        "id": "r-other",
                        "title": "Arrival",
                        "status": "approved",
                        "user_id": "u-bob",
                        "requested_by_user_id": "u-bob",
                        "email": "bob@example.com",
                        "user_email": "bob@example.com",
                        "requested_by_email": "bob@example.com",
                        "requested_by": "bob@example.com",
                        "user": { "id": "u-bob", "email": "bob@example.com", "username": "bob" }
                    }
                ]
            }))
        }
        async fn seerr_approve_request_rich(&self, id: &str, opts: Value) -> Result<Value> {
            assert_eq!(opts["moderator_user_id"], "u-mgr");
            assert_eq!(opts["approved_by"], "u-mgr");
            Ok(json!({ "id": id, "status": "approved" }))
        }
        async fn decline_request(&self, id: &str) -> Result<Value> {
            Ok(json!({ "id": id, "status": "declined" }))
        }
        async fn seerr_list_users(&self) -> Result<Value> {
            Ok(json!({ "users": [] }))
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::new(PortalRbacControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // 1. Authenticated requester gets 200 (not 403) on /assets/*, /favicon.ico, /manifest.webmanifest.
    for path in [
        "/assets/monarr-ui.css",
        "/assets/monarr-ui.js",
        "/favicon.ico",
        "/manifest.webmanifest",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header(header::COOKIE, "monarr_session=req-sess")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "requester cookie must be allowed on {path}"
        );
    }

    // 2. Manager session passes session_rbac_middleware for approve/decline but stays blocked from admin-only /api/v1/users.
    let mgr_approve = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/request/r-other/approve")
                .header(header::COOKIE, "monarr_session=mgr-sess")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mgr_approve.status(), StatusCode::OK);

    let mgr_decline = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/requests/r-other/decline")
                .header(header::COOKIE, "monarr_session=mgr-sess")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mgr_decline.status(), StatusCode::OK);

    let mgr_users = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/users")
                .header(header::COOKIE, "monarr_session=mgr-sess")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mgr_users.status(), StatusCode::FORBIDDEN);

    let req_approve = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/request/r-other/approve")
                .header(header::COOKIE, "monarr_session=req-sess")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(req_approve.status(), StatusCode::FORBIDDEN);

    // 3. Q10: Shared feed keeps titles/status for requester while redacting other users' emails & internal IDs.
    for list_path in ["/api/v1/request", "/api/v1/requests"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(list_path)
                    .header(header::COOKIE, "monarr_session=req-sess")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let reqs = body["requests"].as_array().unwrap();
        assert_eq!(reqs.len(), 2);
        // Own entry preserved
        assert_eq!(reqs[0]["title"], "Dune");
        assert_eq!(reqs[0]["user_id"], "u-alice");
        assert_eq!(reqs[0]["email"], "alice@example.com");
        // Other user's entry keeps title/status, strips email & internal IDs
        assert_eq!(reqs[1]["title"], "Arrival");
        assert_eq!(reqs[1]["status"], "approved");
        assert!(reqs[1].get("user_id").is_none());
        assert!(reqs[1].get("requested_by_user_id").is_none());
        assert!(reqs[1].get("email").is_none());
        assert!(reqs[1].get("user_email").is_none());
        assert!(reqs[1].get("requested_by_email").is_none());
        assert_eq!(reqs[1]["requested_by"], "member");
        assert!(reqs[1]["user"].get("id").is_none());
        assert!(reqs[1]["user"].get("email").is_none());
        assert!(!reqs[1].to_string().contains("bob@example.com"));
        assert!(!reqs[1].to_string().contains("u-bob"));
    }

    // Manager & Admin still see full unredacted fields.
    for sess in ["mgr-sess", "adm-sess"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/request")
                    .header(header::COOKIE, format!("monarr_session={sess}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["requests"][1]["user_id"], "u-bob");
        assert_eq!(body["requests"][1]["email"], "bob@example.com");
    }
}

#[tokio::test]
async fn w2b_fail_closed_db_auth_and_delete_request() {
    struct DbErrorControl {
        auth_check_fails: AtomicBool,
        list_requests_fails: AtomicBool,
        delete_calls: AtomicU64,
    }
    #[async_trait]
    impl ControlPlane for DbErrorControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            if self.auth_check_fails.load(Ordering::SeqCst) {
                Err(MonarrError::Database("sqlite locked".into()))
            } else {
                Ok(json!({ "users_total": 1, "setup_required": false }))
            }
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            if token == "req-sess" {
                Ok(json!({
                    "valid": true,
                    "user": { "id": "u-alice", "username": "alice", "role": "requester" }
                }))
            } else {
                Ok(json!({ "valid": false }))
            }
        }
        async fn list_requests(&self) -> Result<Value> {
            if self.list_requests_fails.load(Ordering::SeqCst) {
                Err(MonarrError::Database("requests query failed".into()))
            } else {
                Ok(json!({ "requests": [] }))
            }
        }
        async fn delete_request(&self, id: &str) -> Result<Value> {
            self.delete_calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "deleted": id }))
        }
    }

    let ctrl = Arc::new(DbErrorControl {
        auth_check_fails: AtomicBool::new(true),
        list_requests_fails: AtomicBool::new(true),
        delete_calls: AtomicU64::new(0),
    });
    let app = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // 1. Transient DB error in seerr_auth_check fails closed with 503 (never grants admin_token!).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    // 2. Transient DB error in list_requests fails closed and never falls through to delete_request.
    ctrl.auth_check_fails.store(false, Ordering::SeqCst);
    let del_err = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/request/r-victim")
                .header(header::COOKIE, "monarr_session=req-sess")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_err.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(ctrl.delete_calls.load(Ordering::SeqCst), 0);

    // 3. Unknown request id for non-admin fails closed with 404 (never invokes delete_request).
    ctrl.list_requests_fails.store(false, Ordering::SeqCst);
    let del_missing = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/request/r-missing")
                .header(header::COOKIE, "monarr_session=req-sess")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(ctrl.delete_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn w2b_auth_rate_limiter_no_public_reset_safe_eviction_and_plex_pin_guards() {
    struct PinGuardControl {
        apply_called: AtomicBool,
    }
    #[async_trait]
    impl ControlPlane for PinGuardControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn plex_auth_pin_check(
            &self,
            pin_id: u64,
            apply: bool,
            _server_url: Option<String>,
        ) -> Result<Value> {
            if apply {
                self.apply_called.store(true, Ordering::SeqCst);
            }
            Ok(json!({ "id": pin_id, "authenticated": false, "applied": apply }))
        }
    }

    // 1. AuthRateLimiter safe eviction never wipes active bans at 4,096+ IPs.
    let lim = AuthRateLimiter::new(2, 600);
    let banned_ip = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 1));
    lim.record_failure(banned_ip);
    lim.record_failure(banned_ip);
    assert!(lim.check_banned(banned_ip).is_some());
    for i in 0..4200u32 {
        let ip = IpAddr::V4(std::net::Ipv4Addr::new(
            10,
            ((i >> 16) & 0xff) as u8,
            ((i >> 8) & 0xff) as u8,
            (i & 0xff) as u8,
        ));
        lim.record_failure(ip);
    }
    assert!(
        lim.check_banned(banned_ip).is_some(),
        "active ban must never be evicted by table pressure"
    );

    // 2. Public 2xx routes (/healthz, /api/v1/auth/me) must NEVER reset AuthRateLimiter failures.
    let ctrl = Arc::new(PinGuardControl {
        apply_called: AtomicBool::new(false),
    });
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("good-tok")),
                auth_max_failures: 3,
                auth_ban_secs: 120,
                ..Default::default()
            },
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let attacker = SocketAddr::from(([198, 51, 100, 99], 5555));
    for _ in 0..2 {
        let mut req = Request::builder()
            .uri("/api/v1/status")
            .header(header::AUTHORIZATION, "Bearer wrong")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(attacker));
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    for pub_path in ["/healthz", "/api/v1/auth/me"] {
        let mut pub_req = Request::builder()
            .uri(pub_path)
            .header(header::AUTHORIZATION, "Bearer wrong")
            .body(Body::empty())
            .unwrap();
        pub_req.extensions_mut().insert(ConnectInfo(attacker));
        assert_eq!(
            app.clone().oneshot(pub_req).await.unwrap().status(),
            StatusCode::OK
        );
    }
    // 3rd failure locks out immediately -> 4th request gets 429!
    let mut third_bad = Request::builder()
        .uri("/api/v1/status")
        .header(header::AUTHORIZATION, "Bearer wrong")
        .body(Body::empty())
        .unwrap();
    third_bad.extensions_mut().insert(ConnectInfo(attacker));
    assert_eq!(
        app.clone().oneshot(third_bad).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let mut locked = Request::builder()
        .uri("/api/v1/status")
        .header(header::AUTHORIZATION, "Bearer good-tok")
        .body(Body::empty())
        .unwrap();
    locked.extensions_mut().insert(ConnectInfo(attacker));
    assert_eq!(
        app.clone().oneshot(locked).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    // 3. GET /api/v1/auth/plex/pin/{id}?apply=true rejects unauthenticated caller without mutating config.
    let pin_peer = SocketAddr::from(([203, 0, 113, 12], 3333));
    let mut unauth_apply = Request::builder()
        .uri("/api/v1/auth/plex/pin/42?apply=true")
        .body(Body::empty())
        .unwrap();
    unauth_apply.extensions_mut().insert(ConnectInfo(pin_peer));
    assert_eq!(
        app.clone().oneshot(unauth_apply).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(!ctrl.apply_called.load(Ordering::SeqCst));

    // Admin GET ?apply=true is rejected (405 Method Not Allowed; apply must use POST).
    let mut admin_apply = Request::builder()
        .uri("/api/v1/auth/plex/pin/42?apply=true")
        .header(header::AUTHORIZATION, "Bearer good-tok")
        .body(Body::empty())
        .unwrap();
    admin_apply.extensions_mut().insert(ConnectInfo(pin_peer));
    assert_eq!(
        app.clone().oneshot(admin_apply).await.unwrap().status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert!(!ctrl.apply_called.load(Ordering::SeqCst));

    // GET /api/v1/auth/plex/pin/{id} uses dedicated PlexPinPollLimiter (60 polls / 300s per (ip, pin_id)),
    // allowing 40 polls without locking out and returning 429 once the poll cap is exceeded.
    let spam_peer = SocketAddr::from(([203, 0, 113, 13], 4444));
    let mut got_429 = false;
    for i in 0..65 {
        let mut req = Request::builder()
            .uri("/api/v1/auth/plex/pin/99")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(spam_peer));
        let status = app.clone().oneshot(req).await.unwrap().status();
        if i < 60 {
            assert_ne!(
                status,
                StatusCode::TOO_MANY_REQUESTS,
                "poll #{i} must not hit 429 prematurely"
            );
        } else if status == StatusCode::TOO_MANY_REQUESTS {
            got_429 = true;
            break;
        }
    }
    assert!(
        got_429,
        "GET /api/v1/auth/plex/pin/{{id}} must enforce PlexPinPollLimiter after 60 attempts"
    );

    // Walking PIN ids from one address is cut off as well.
    let walker = SocketAddr::from(([203, 0, 113, 14], 4444));
    for i in 0..21u64 {
        let mut req = Request::builder()
            .uri(format!("/api/v1/auth/plex/pin/{}", 1000 + i))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(walker));
        let status = app.clone().oneshot(req).await.unwrap().status();
        let expected = if i < 20 {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::TOO_MANY_REQUESTS
        };
        assert_eq!(status, expected, "distinct PIN id #{i}");
    }
}

#[tokio::test]
async fn w2b_mcp_self_auth_with_users_no_web_token() {
    struct UsersControl;
    #[async_trait]
    impl ControlPlane for UsersControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![ModuleDescriptor {
                id: ModuleId::Mcp,
                display_name: "MCP".into(),
                description: String::new(),
                compiled: true,
                enabled: true,
                state: ModuleState::Running,
                last_error: None,
            }]
        }
        async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
            if id == ModuleId::Mcp {
                Ok(())
            } else {
                Err(MonarrError::ModuleNotCompiled(id))
            }
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({ "users_total": 2, "setup_required": false }))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            if token == "req-sess" {
                Ok(json!({
                    "valid": true,
                    "user": { "id": "u-1", "username": "alice", "role": "requester" }
                }))
            } else {
                Ok(json!({ "valid": false }))
            }
        }
    }

    struct CapBridge {
        static_tok: Option<SecretString>,
    }
    #[async_trait]
    impl McpHttpBridge for CapBridge {
        fn auth_token(&self) -> Option<&SecretString> {
            self.static_tok.as_ref()
        }
        async fn handle_jsonrpc_bytes(&self, _body: &[u8]) -> Option<Value> {
            Some(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }))
        }
        async fn authorize_http_token(
            &self,
            token: &str,
        ) -> std::result::Result<Option<McpHttpAuthContext>, McpHttpAuthError> {
            if token == "cap1.allowed" {
                Ok(Some(McpHttpAuthContext::new("cap-ok".to_string())))
            } else {
                Ok(None)
            }
        }
    }

    let ping_body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

    // A. web.auth_token = None, local users exist, dedicated mcp.auth_token set.
    let app_mcp_tok = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: None,
                enable_mcp_http: true,
                ..Default::default()
            },
            control: Arc::new(UsersControl),
            mcp: Some(Arc::new(CapBridge {
                static_tok: Some(SecretString::new("mcp-only-tok")),
            })),
            events: EventBus::default(),
        },
        None,
    );
    let ok_static = app_mcp_tok
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer mcp-only-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(ping_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_static.status(), StatusCode::OK);

    let unauth_static = app_mcp_tok
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(ping_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_static.status(), StatusCode::UNAUTHORIZED);

    // B. web.auth_token = None, mcp.auth_token = None, local users exist: cap1.* allowed, unauth=401, requester=403.
    let app_cap = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: None,
                enable_mcp_http: true,
                ..Default::default()
            },
            control: Arc::new(UsersControl),
            mcp: Some(Arc::new(CapBridge { static_tok: None })),
            events: EventBus::default(),
        },
        None,
    );
    let ok_cap = app_cap
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer cap1.allowed")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(ping_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_cap.status(), StatusCode::OK);

    let unauth_cap = app_cap
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(ping_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_cap.status(), StatusCode::UNAUTHORIZED);

    let req_cookie_cap = app_cap
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::COOKIE, "monarr_session=req-sess")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(ping_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(req_cookie_cap.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn w2b_strict_origin_csrf_media_cookie_live_cfg_and_assistant_bearer() {
    struct SessionMediaControl;
    #[async_trait]
    impl ControlPlane for SessionMediaControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![ModuleDescriptor {
                id: ModuleId::MediaServer,
                display_name: "MediaServer".into(),
                description: String::new(),
                compiled: true,
                enabled: true,
                state: ModuleState::Running,
                last_error: None,
            }]
        }
        async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
            if id == ModuleId::MediaServer {
                Ok(())
            } else {
                Err(MonarrError::ModuleNotCompiled(id))
            }
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            match token {
                "adm-cookie" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-adm", "username": "admin", "role": "admin" }
                })),
                "adm-cookie-2" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-adm-2", "username": "admin", "role": "admin" }
                })),
                "adm-bad-id" => Ok(json!({
                    "valid": true,
                    "user": { "id": "../bad", "username": "admin", "role": "admin" }
                })),
                "req-cookie" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-req", "username": "guest", "role": "requester" }
                })),
                _ => Ok(json!({ "valid": false })),
            }
        }
    }

    // 1. Strict full-origin (scheme + host + port) CSRF checks.
    assert!(is_same_origin_header(
        "http://127.0.0.1:7878",
        "127.0.0.1:7878",
        "http"
    ));
    assert!(is_same_origin_header(
        "http://[::1]:7878",
        "[::1]:7878",
        "http"
    ));
    assert!(is_same_origin_header(
        "https://monarr.home.arpa",
        "monarr.home.arpa:443",
        "https"
    ));
    assert!(!is_same_origin_header(
        "http://127.0.0.1:9999",
        "127.0.0.1:7878",
        "http"
    ));
    assert!(!is_same_origin_header(
        "https://127.0.0.1:7878",
        "127.0.0.1:7878",
        "http"
    ));

    // 2. is_request_secure_for_cfg trusts X-Forwarded-Proto ONLY when trusted_proxy_hops > 0 on loopback.
    let mut xfp_hdrs = HeaderMap::new();
    xfp_hdrs.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    let cfg_hops0 = WebConfig {
        trusted_proxy_hops: 0,
        cookie_secure: false,
        ..Default::default()
    };
    let lb_ip: IpAddr = "127.0.0.1".parse().unwrap();
    let ext_ip: IpAddr = "203.0.113.5".parse().unwrap();
    assert!(!auth::is_request_secure_for_cfg(
        &xfp_hdrs,
        &cfg_hops0,
        Some(lb_ip)
    ));
    let cfg_hops1 = WebConfig {
        trusted_proxy_hops: 1,
        cookie_secure: false,
        ..Default::default()
    };
    assert!(auth::is_request_secure_for_cfg(
        &xfp_hdrs,
        &cfg_hops1,
        Some(lb_ip)
    ));
    assert!(!auth::is_request_secure_for_cfg(
        &xfp_hdrs,
        &cfg_hops1,
        Some(ext_ip)
    ));

    // 3. resolve_request_client_ip fails closed to 0.0.0.0 (never 127.0.0.1) on missing/malformed XFF with trusted_proxy_hops > 0.
    let lb_sa = SocketAddr::from(([127, 0, 0, 1], 51234));
    assert_eq!(
        auth::resolve_request_client_ip(Some(lb_sa), &HeaderMap::new(), 1),
        IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
    );
    let mut bad_xff = HeaderMap::new();
    bad_xff.insert("x-forwarded-for", HeaderValue::from_static("not-an-ip"));
    assert_eq!(
        auth::resolve_request_client_ip(Some(lb_sa), &bad_xff, 1),
        IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
    );

    // 4. Media cookie auth + trusted internal header forwarding + live_web_cfg token rotation.
    let (sess_hdr_name, sess_hdr_nonce) = internal_session_auth_header();
    let (lan_hdr_name, lan_hdr_nonce) = internal_lan_bypass_header();
    assert!(!sess_hdr_nonce.is_empty());
    assert!(!lan_hdr_nonce.is_empty());
    assert_eq!(sess_hdr_name, "x-monarr-internal-session-ok");
    assert_eq!(lan_hdr_name, "x-monarr-internal-lan-bypass");

    let media_router = Router::new().route(
        "/test.mkv",
        get(move |headers: HeaderMap| async move {
            let trusted =
                headers.get(sess_hdr_name).and_then(|v| v.to_str().ok()) == Some(sess_hdr_nonce);
            if trusted {
                let uid = headers
                    .get("x-monarr-user")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                (StatusCode::OK, uid).into_response()
            } else {
                StatusCode::FORBIDDEN.into_response()
            }
        }),
    );
    let media_router = media_router.route(
        "/Videos/{file}/{*resource}",
        get(move |headers: HeaderMap| async move {
            if headers.get(sess_hdr_name).and_then(|v| v.to_str().ok()) == Some(sess_hdr_nonce) {
                let uid = headers
                    .get("x-monarr-user")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                (StatusCode::OK, uid).into_response()
            } else {
                StatusCode::FORBIDDEN.into_response()
            }
        }),
    );
    let boot_cfg = WebConfig {
        auth_token: Some(SecretString::new("old-tok")),
        allowed_hosts: vec!["monarr.home.arpa".to_string()],
        trusted_proxy_hops: 1,
        ..Default::default()
    };
    let live_cfg = Arc::new(RwLock::new(boot_cfg.clone()));
    let app = build_router_with_live_config(
        WebAppState {
            cfg: boot_cfg,
            control: Arc::new(SessionMediaControl),
            mcp: None,
            events: EventBus::default(),
        },
        Some(media_router),
        Arc::clone(&live_cfg),
    );

    // Cross-port POST blocked with 403.
    let xport = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/guardian/prune")
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::ORIGIN, "http://127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer old-tok")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(xport.status(), StatusCode::FORBIDDEN);

    // Admin monarr_session cookie authorizes non-loopback /media/test.mkv and injects trusted internal header.
    let mut media_adm = Request::builder()
        .uri("/media/test.mkv")
        .header(header::COOKIE, "monarr_session=adm-cookie")
        .body(Body::empty())
        .unwrap();
    media_adm
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 6000))));
    let media_adm_resp = app.clone().oneshot(media_adm).await.unwrap();
    assert_eq!(media_adm_resp.status(), StatusCode::OK);
    let media_adm_uid = axum::body::to_bytes(media_adm_resp.into_body(), 4096)
        .await
        .unwrap();
    assert_eq!(media_adm_uid.as_ref(), b"u-adm");

    // Second admin session with identical username ("admin") but different ID binds to its own user_id.
    let mut media_adm2 = Request::builder()
        .uri("/media/test.mkv")
        .header(header::COOKIE, "monarr_session=adm-cookie-2")
        .body(Body::empty())
        .unwrap();
    media_adm2
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 6002))));
    let media_adm2_resp = app.clone().oneshot(media_adm2).await.unwrap();
    assert_eq!(media_adm2_resp.status(), StatusCode::OK);
    let media_adm2_uid = axum::body::to_bytes(media_adm2_resp.into_body(), 4096)
        .await
        .unwrap();
    assert_eq!(media_adm2_uid.as_ref(), b"u-adm-2");

    // Attempted user-id override via any alias header is rejected fail-closed.
    for (hdr_name, hdr_val) in [
        ("x-monarr-user", "u-adm"),
        ("x-user-id", "u-adm"),
        ("x-emby-user-id", "u-adm"),
        (
            "x-emby-authorization",
            "MediaBrowser Client=\"Test\", UserId=\"u-adm\"",
        ),
    ] {
        let mut override_req = Request::builder()
            .uri("/media/test.mkv")
            .header(header::COOKIE, "monarr_session=adm-cookie-2")
            .header(hdr_name, hdr_val)
            .body(Body::empty())
            .unwrap();
        override_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 6003))));
        assert_eq!(
            app.clone().oneshot(override_req).await.unwrap().status(),
            StatusCode::FORBIDDEN,
            "override via {hdr_name}"
        );
    }

    // Multiple user headers on /media fail closed.
    let mut multi_hdr_req = Request::builder()
        .uri("/media/test.mkv")
        .header(header::COOKIE, "monarr_session=adm-cookie-2")
        .header("x-monarr-user", "u-adm-2")
        .header("x-monarr-user", "u-adm-2")
        .body(Body::empty())
        .unwrap();
    multi_hdr_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 6004))));
    assert_eq!(
        app.clone().oneshot(multi_hdr_req).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );

    // Invalid session user_id fails closed on /media while non-/media routes remain unaffected.
    let mut bad_id_media = Request::builder()
        .uri("/media/test.mkv")
        .header(header::COOKIE, "monarr_session=adm-bad-id")
        .body(Body::empty())
        .unwrap();
    bad_id_media
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 6005))));
    assert_eq!(
        app.clone().oneshot(bad_id_media).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    let mut bad_id_api = Request::builder()
        .uri("/api/v1/status")
        .header(header::COOKIE, "monarr_session=adm-bad-id")
        .body(Body::empty())
        .unwrap();
    bad_id_api
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 6006))));
    assert_eq!(
        app.clone().oneshot(bad_id_api).await.unwrap().status(),
        StatusCode::OK
    );

    // Direct service token client preserves explicit profile header behavior on /media.
    let svc_prof_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/media/test.mkv")
                .header(header::AUTHORIZATION, "Bearer old-tok")
                .header("x-monarr-user", "custom-prof")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(svc_prof_resp.status(), StatusCode::OK);
    let svc_prof_uid = axum::body::to_bytes(svc_prof_resp.into_body(), 4096)
        .await
        .unwrap();
    assert_eq!(svc_prof_uid.as_ref(), b"custom-prof");

    // Non-admin monarr_session cookie is rejected on /media/test.mkv with 403.
    let mut media_req = Request::builder()
        .uri("/media/test.mkv")
        .header(header::COOKIE, "monarr_session=req-cookie")
        .body(Body::empty())
        .unwrap();
    media_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 6001))));
    assert_eq!(
        app.clone().oneshot(media_req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    // A bearer-only dashboard may grant its native media element reads of one file.
    let info = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/media/Videos/sonarr:ef:42/media-info")
                .header(header::AUTHORIZATION, "Bearer old-tok")
                .header("x-monarr-playback", "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(info.status(), StatusCode::OK);
    let set_cookie = info
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    assert!(set_cookie.contains("Path=/media/Videos/sonarr:ef:42/"));
    assert!(!set_cookie.contains("old-tok"));
    let cookie = set_cookie.split(';').next().unwrap();
    let media_request = |method: &str, path: &str| {
        Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap()
    };
    for (method, path, status) in [
        ("GET", "/media/Videos/sonarr:ef:42/stream", StatusCode::OK),
        ("HEAD", "/media/Videos/sonarr:ef:42/stream", StatusCode::OK),
        (
            "GET",
            "/media/Videos/sonarr:ef:42/subtitles/0",
            StatusCode::OK,
        ),
        (
            "GET",
            "/media/Videos/sonarr:ef:42/hls/seg_001.ts",
            StatusCode::OK,
        ),
        (
            "GET",
            "/media/Videos/sonarr:ef:43/stream",
            StatusCode::UNAUTHORIZED,
        ),
        (
            "GET",
            "/media/Videos/sonarr:ef:42/media-info",
            StatusCode::UNAUTHORIZED,
        ),
        (
            "POST",
            "/media/Videos/sonarr:ef:42/hls/start",
            StatusCode::UNAUTHORIZED,
        ),
        ("GET", "/media/test.mkv", StatusCode::UNAUTHORIZED),
        ("GET", "/api/v1/status", StatusCode::UNAUTHORIZED),
    ] {
        let resp = app
            .clone()
            .oneshot(media_request(method, path))
            .await
            .unwrap();
        assert_eq!(resp.status(), status, "{method} {path}");
    }

    // File-ticket-only monarr_play cookie cannot assert a different user than default.
    for (hdr_name, hdr_val) in [
        ("x-monarr-user", "u-adm"),
        ("x-user-id", "u-adm"),
        ("x-emby-user-id", "u-adm"),
        ("x-emby-authorization", "MediaBrowser UserId=\"u-adm\""),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/media/Videos/sonarr:ef:42/stream")
                    .header(header::COOKIE, cookie)
                    .header(hdr_name, hdr_val)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "file-ticket-only conflict via {hdr_name}"
        );
    }
    let ticket_default_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/media/Videos/sonarr:ef:42/stream")
                .header(header::COOKIE, cookie)
                .header("x-monarr-user", "default")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ticket_default_resp.status(), StatusCode::OK);
    let ticket_default_uid = axum::body::to_bytes(ticket_default_resp.into_body(), 4096)
        .await
        .unwrap();
    assert_eq!(ticket_default_uid.as_ref(), b"");

    // Rotating auth_token in live_web_cfg rejects old-tok and accepts new-tok immediately.
    {
        let mut w = live_cfg.write().await;
        w.auth_token = Some(SecretString::new("new-tok"));
    }
    let revoked = app
        .clone()
        .oneshot(media_request("GET", "/media/Videos/sonarr:ef:42/stream"))
        .await
        .unwrap();
    assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);
    let old_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .header(header::AUTHORIZATION, "Bearer old-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(old_resp.status(), StatusCode::UNAUTHORIZED);

    let new_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .header(header::AUTHORIZATION, "Bearer new-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(new_resp.status(), StatusCode::OK);

    // 5. proxy_json_post_with_auth attaches Authorization: Bearer when token is provided.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mock_srv = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let raw = String::from_utf8_lossy(&buf[..n]);
            let authed = raw
                .lines()
                .any(|l| l.eq_ignore_ascii_case("authorization: bearer assist-sec-99"));
            let body = if authed {
                r#"{"ok":true}"#
            } else {
                r#"{"ok":false,"error":"unauthorized"}"#
            };
            let status_line = if authed {
                "HTTP/1.1 200 OK"
            } else {
                "HTTP/1.1 401 Unauthorized"
            };
            let resp = format!(
                "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    let (st_code, payload) = proxy_json_post_with_auth(
        format!("http://{addr}/v1/config"),
        json!({ "auto_triage_enabled": true }),
        5,
        Some("assist-sec-99"),
    )
    .await;
    assert_eq!(st_code, StatusCode::OK);
    assert_eq!(payload["ok"], true);
    let _ = mock_srv.await;
}

#[tokio::test]
async fn w2b_healthz_probes_control_plane_and_ws_idle_ping_reaps() {
    struct HealthControl {
        mode: std::sync::atomic::AtomicU8, // 0 = ok (wal), 1 = db error, 2 = journal unknown
    }
    #[async_trait]
    impl ControlPlane for HealthControl {
        async fn status_json(&self) -> Result<Value> {
            match self.mode.load(Ordering::SeqCst) {
                0 => Ok(json!({ "db_journal_mode": "wal" })),
                1 => Err(MonarrError::Database("sqlite closed".into())),
                _ => Ok(json!({ "db_journal_mode": "unknown" })),
            }
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
    }

    // 1. /healthz and /api/v1/health reflect live ControlPlane/DB health (200 ok vs 503 degraded).
    let ctrl = Arc::new(HealthControl {
        mode: std::sync::atomic::AtomicU8::new(0),
    });
    let app_ok = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    for ep in ["/healthz", "/api/v1/health"] {
        let r = app_ok
            .clone()
            .oneshot(Request::builder().uri(ep).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    ctrl.mode.store(1, Ordering::SeqCst);
    let app_err = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let r_err = app_err
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_err.status(), StatusCode::SERVICE_UNAVAILABLE);

    ctrl.mode.store(2, Ordering::SeqCst);
    let app_unk = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let r_unk = app_unk
        .oneshot(
            Request::builder()
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_unk.status(), StatusCode::SERVICE_UNAVAILABLE);

    // 2. handle_ws_with_keepalive emits server Ping (0x89) and reaps silent peer after idle_timeout.
    let events = EventBus::default();
    let tel = Arc::new(WebTelemetryState::with_runtime(
        events.clone(),
        "http://127.0.0.1:8788".into(),
    ));
    let tel_route = Arc::clone(&tel);
    let events_route = events.clone();
    let ws_app = Router::new().route(
        "/ws/test",
        get(move |ws: WebSocketUpgrade| {
            let tel_c = Arc::clone(&tel_route);
            let ev_c = events_route.clone();
            async move {
                let permit = tel_c.try_acquire_ws_permit().unwrap();
                ws.on_upgrade(move |socket| {
                    handle_ws_with_keepalive(
                        socket,
                        ev_c,
                        tel_c,
                        permit,
                        // A busy computer can pause this task. The gap leaves
                        // room for a ping before the silent peer is dropped.
                        Duration::from_millis(25),
                        Duration::from_secs(1),
                    )
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, ws_app).await;
    });

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET /ws/test HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 1024];
    let mut saw_ping = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(300), stream.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                if buf[..n].windows(2).any(|w| w == [0x89, 0x00]) {
                    saw_ping = true;
                }
                if tel.ws_events_active.load(Ordering::Relaxed) == 0 && saw_ping {
                    break;
                }
            }
            _ => {
                if tel.ws_events_active.load(Ordering::Relaxed) == 0 {
                    break;
                }
            }
        }
    }
    assert!(saw_ping, "server must emit RFC 6455 Ping keepalive frame");
    assert_eq!(
        tel.ws_events_active.load(Ordering::Relaxed),
        0,
        "silent idle WS peer must be reaped and release WsActiveGuard slot"
    );
    srv.abort();
}

#[tokio::test]
async fn w2b_transfer_limits_get_returns_unsupported_200_only_when_no_limits_backend_configured() {
    struct LimitsProbeControl {
        registered_backends: RwLock<Vec<String>>,
    }
    #[async_trait]
    impl ControlPlane for LimitsProbeControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({ "users_total": 0, "admins_total": 0, "setup_required": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn transfer_global_limits_for_instance(
            &self,
            instance_id: Option<&str>,
            _update: Option<Value>,
        ) -> Result<Value> {
            if let Some(id) = instance_id {
                Err(MonarrError::Transfer {
                    backend: id.into(),
                    message: "connection refused".into(),
                })
            } else {
                Err(MonarrError::Transfer {
                    backend: "router".into(),
                    message: "no transfer backend supports global speed limits".into(),
                })
            }
        }
        async fn transfer_routing_status(&self) -> Result<Value> {
            let backends = self.registered_backends.read().await.clone();
            Ok(json!({ "registered_backends": backends }))
        }
    }

    let ctrl = Arc::new(LimitsProbeControl {
        registered_backends: RwLock::new(Vec::new()),
    });
    let app = build_router(
        WebAppState {
            cfg: WebConfig::default(),
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // 1. Fresh zero-client install -> 200 OK { supported: false, zeroed limit fields }
    let r0 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/transfers/limits")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r0.status(), StatusCode::OK);
    let j0: Value = serde_json::from_slice(
        &axum::body::to_bytes(r0.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(j0["supported"], false);
    assert_eq!(j0["download_limit_bps"], 0);
    assert_eq!(j0["upload_limit_bps"], 0);
    assert_eq!(j0["alt_speed_enabled"], false);
    assert_eq!(j0["current_dl_rate_bps"], 0);
    assert_eq!(j0["current_ul_rate_bps"], 0);
    assert_eq!(j0["instance_id"], "");

    // 2. Usenet-only install (no qBit configured) -> 200 OK { supported: false }
    *ctrl.registered_backends.write().await = vec!["usenet".into()];
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/transfers/limits")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);

    // 3. Configured qBit backend experiencing outage -> STILL 502 Bad Gateway!
    *ctrl.registered_backends.write().await = vec!["qbittorrent".into()];
    let r2 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/transfers/limits")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::BAD_GATEWAY);

    // 4. Explicit ?instance_id= error -> STILL 502 Bad Gateway even when 0 backends registered!
    ctrl.registered_backends.write().await.clear();
    let r3 = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/transfers/limits?instance_id=qbit-main")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn p13a_public_library_cached_metadata_artwork_and_auth_invalidation_isolate_restricted_records(
) {
    const PUBLIC_ARTWORK_BYTES: &[u8] = b"SYNTHETIC_PUBLIC_ARTWORK_BYTES_V1";
    const RESTRICTED_ARTWORK_BYTES: &[u8] = b"SYNTHETIC_RESTRICTED_ARTWORK_BYTES_V1";
    const SHARED_TITLE: &str = "Shared Fixture Title";
    const PUBLIC_ID: &str = "pub-movie-1";
    const HIDDEN_ID: &str = "hidden-restricted-1";
    const ABSENT_ID: &str = "absent-item-1";
    const PUBLIC_FILE_ID: &str = "file-pub-1";
    const HIDDEN_FILE_ID: &str = "file-hidden-1";
    const ABSENT_FILE_ID: &str = "file-absent-1";

    struct RestrictedIsolationControl {
        include_restricted: AtomicBool,
        operator_session_demoted: AtomicBool,
        operator_session_revoked: AtomicBool,
        list_library_calls: AtomicU64,
        mutation_attempts: AtomicU64,
        writer_calls: AtomicU64,
    }

    impl RestrictedIsolationControl {
        fn synthetic_item(id: &str, kind: MediaKind, external_id: &str, path: &str) -> CatalogItem {
            let now = chrono::Utc::now();
            CatalogItem {
                id: id.to_string(),
                kind,
                title: SHARED_TITLE.to_string(),
                year: Some(2024),
                external_id: Some(external_id.to_string()),
                monitored: true,
                quality_profile: "default".to_string(),
                root_path: std::path::PathBuf::from(path),
                status: "available".to_string(),
                metadata_json: json!({
                    "release_date": "2024-06-01",
                    "poster_url": format!("/api/v1/artwork/{id}?exp=9999999999&sig={id}-sig"),
                }),
                created_at: now,
                updated_at: now,
            }
        }
    }

    #[async_trait]
    impl ControlPlane for RestrictedIsolationControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "instance_name": "monarr-p13a", "db_journal_mode": "wal" }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: if enabled {
                    ModuleState::Running
                } else {
                    ModuleState::Disabled
                },
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({ "users_total": 2, "setup_required": false }))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            match token {
                "ordinary-sess" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-ordinary", "username": "ordinary", "role": "requester" }
                })),
                "operator-sess" => {
                    if self.operator_session_revoked.load(Ordering::SeqCst) {
                        return Ok(json!({ "valid": false }));
                    }
                    let role = if self.operator_session_demoted.load(Ordering::SeqCst) {
                        "requester"
                    } else {
                        "admin"
                    };
                    Ok(json!({
                        "valid": true,
                        "user": { "id": "u-operator", "username": "operator", "role": role }
                    }))
                }
                _ => Ok(json!({ "valid": false })),
            }
        }
        async fn list_library(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
            self.list_library_calls.fetch_add(1, Ordering::SeqCst);
            let mut items = Vec::new();
            if kind.is_none_or(|k| k == MediaKind::Movie) {
                items.push(Self::synthetic_item(
                    PUBLIC_ID,
                    MediaKind::Movie,
                    "tmdb:1001",
                    "/synthetic/public/shared-fixture-title",
                ));
            }
            if self.include_restricted.load(Ordering::SeqCst)
                && kind.is_none_or(|k| k == MediaKind::Adult)
            {
                items.push(Self::synthetic_item(
                    HIDDEN_ID,
                    MediaKind::Adult,
                    "restricted:9001",
                    "/synthetic/restricted/shared-fixture-title",
                ));
            }
            Ok(items)
        }
        async fn library_artwork_enrichment(&self) -> Result<Value> {
            let mut items = serde_json::Map::new();
            items.insert(
                PUBLIC_ID.to_string(),
                json!({
                    "matched": true,
                    "poster_source": "synthetic-public",
                    "signed_poster_url": "/api/v1/artwork/pub-movie-1?exp=9999999999&sig=pub-sig",
                }),
            );
            if self.include_restricted.load(Ordering::SeqCst) {
                items.insert(
                    HIDDEN_ID.to_string(),
                    json!({
                        "matched": true,
                        "poster_source": "synthetic-restricted",
                        "signed_poster_url": "/api/v1/artwork/hidden-restricted-1?exp=9999999999&sig=hidden-sig",
                    }),
                );
            }
            Ok(json!({ "artwork_mode": "prefer_plex", "items": items }))
        }
        async fn metadata_lookup(
            &self,
            kind: &str,
            query: &str,
            _year: Option<i32>,
        ) -> Result<Value> {
            if MediaKind::parse(kind).is_some_and(MediaKind::is_restricted) {
                return Err(MonarrError::Policy("catalog scope unavailable".into()));
            }
            let results = vec![json!({
                "id": PUBLIC_ID,
                "kind": "movie",
                "title": SHARED_TITLE,
                "query": query,
            })];
            Ok(json!({ "total": results.len(), "results": results }))
        }
        async fn movie_detail(&self, item_id: &str) -> Result<Value> {
            if item_id == PUBLIC_ID {
                Ok(json!({ "id": PUBLIC_ID, "kind": "movie", "title": SHARED_TITLE }))
            } else {
                Err(MonarrError::Policy("catalog scope unavailable".into()))
            }
        }
        async fn tv_series_detail(&self, _item_id: &str) -> Result<Value> {
            Err(MonarrError::Policy("catalog scope unavailable".into()))
        }
        async fn artwork_candidates(&self, item_id: &str, _kind: &str) -> Result<Value> {
            if item_id == PUBLIC_ID {
                Ok(json!({
                    "item_id": PUBLIC_ID,
                    "candidates": [{
                        "source": "synthetic-public",
                        "url": "/api/v1/artwork/pub-movie-1?exp=9999999999&sig=pub-sig",
                    }],
                }))
            } else {
                Err(MonarrError::Policy("catalog scope unavailable".into()))
            }
        }
        async fn artwork_signed(
            &self,
            item_id: &str,
            _kind: &str,
            _season: i32,
            _source: Option<&str>,
            exp: i64,
            sig: &str,
        ) -> Result<(Vec<u8>, String)> {
            if item_id == PUBLIC_ID && (sig == "pub-sig" || (exp == 0 && sig.is_empty())) {
                Ok((
                    PUBLIC_ARTWORK_BYTES.to_vec(),
                    "application/octet-stream".to_string(),
                ))
            } else {
                Err(MonarrError::Policy("catalog scope unavailable".into()))
            }
        }
        async fn library_item_provenance(&self, item_id: &str) -> Result<Value> {
            if item_id == PUBLIC_ID {
                Ok(json!({
                    "item": { "id": PUBLIC_ID, "title": SHARED_TITLE },
                    "overall_safety": { "safe_to_delete_file": false },
                }))
            } else {
                Err(MonarrError::Policy("catalog scope unavailable".into()))
            }
        }
        async fn probe_media_file(&self, item_id: &str, file_id: &str) -> Result<Value> {
            if item_id == PUBLIC_ID && file_id == PUBLIC_FILE_ID {
                Ok(json!({ "ok": true, "item_id": PUBLIC_ID, "file_id": PUBLIC_FILE_ID }))
            } else {
                Err(MonarrError::Policy("catalog scope unavailable".into()))
            }
        }
        async fn delete_media_file(
            &self,
            item_id: &str,
            file_id: &str,
            _opts: Value,
        ) -> Result<Value> {
            self.mutation_attempts.fetch_add(1, Ordering::SeqCst);
            if item_id == PUBLIC_ID && file_id == PUBLIC_FILE_ID {
                self.writer_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "deleted": true, "item_id": PUBLIC_ID, "file_id": PUBLIC_FILE_ID }))
            } else {
                Err(MonarrError::Policy("catalog scope unavailable".into()))
            }
        }
        async fn library_item_nodes(&self, item_id: &str) -> Result<Value> {
            if item_id == PUBLIC_ID {
                Ok(json!({
                    "item_id": PUBLIC_ID,
                    "nodes": [{ "id": "node-1", "title": SHARED_TITLE, "monitored": true }],
                }))
            } else {
                Err(MonarrError::Policy("catalog scope unavailable".into()))
            }
        }
        async fn interactive_search(&self, item_id: &str, _req: Value) -> Result<Value> {
            if item_id == PUBLIC_ID {
                Ok(json!({
                    "item_id": PUBLIC_ID,
                    "results": [{ "title": SHARED_TITLE, "indexer": "synthetic" }],
                }))
            } else {
                Err(MonarrError::Policy("catalog scope unavailable".into()))
            }
        }
        async fn rename_preview(&self, item_id: &str) -> Result<Value> {
            if item_id == PUBLIC_ID {
                Ok(json!({
                    "item_id": PUBLIC_ID,
                    "changes": [{
                        "existing_path": "/synthetic/public/shared.mkv",
                        "new_path": "/synthetic/public/Shared Fixture Title (2024).mkv",
                    }],
                }))
            } else {
                Err(MonarrError::Policy("catalog scope unavailable".into()))
            }
        }
        async fn artwork_pin(&self, item_id: &str, _req: Value) -> Result<Value> {
            self.mutation_attempts.fetch_add(1, Ordering::SeqCst);
            if item_id == PUBLIC_ID {
                self.writer_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": true, "item_id": PUBLIC_ID, "pinned": true }))
            } else {
                Err(MonarrError::Policy("catalog scope unavailable".into()))
            }
        }
        async fn update_library_item(&self, item_id: &str, _req: Value) -> Result<Value> {
            self.mutation_attempts.fetch_add(1, Ordering::SeqCst);
            if item_id == PUBLIC_ID {
                self.writer_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "id": PUBLIC_ID, "title": SHARED_TITLE, "monitored": false }))
            } else {
                Err(MonarrError::Policy("catalog scope unavailable".into()))
            }
        }
        async fn wanted_missing(&self, _kind: Option<MediaKind>) -> Result<Value> {
            let mut items = vec![json!({
                "id": PUBLIC_ID,
                "kind": "movie",
                "title": SHARED_TITLE,
            })];
            if self.include_restricted.load(Ordering::SeqCst) {
                items.push(json!({
                    "id": HIDDEN_ID,
                    "kind": "adult",
                    "title": SHARED_TITLE,
                }));
            }
            Ok(json!({ "total": items.len(), "count": items.len(), "items": items }))
        }
        async fn calendar_events(
            &self,
            _start: Option<&str>,
            _end: Option<&str>,
            _include_unmonitored: bool,
            _horizon_overlay: Option<&str>,
        ) -> Result<Value> {
            let mut items = vec![json!({
                "id": PUBLIC_ID,
                "kind": "movie",
                "title": SHARED_TITLE,
                "release_date": "2024-06-01",
            })];
            if self.include_restricted.load(Ordering::SeqCst) {
                items.push(json!({
                    "id": HIDDEN_ID,
                    "kind": "adult",
                    "title": SHARED_TITLE,
                    "release_date": "2024-06-01",
                }));
            }
            Ok(json!({ "count": items.len(), "items": items }))
        }
        async fn sonarr_compat_series_list(&self, _tvdb_id: Option<u64>) -> Result<Value> {
            let mut items = vec![json!({ "id": 1, "kind": "tv", "title": SHARED_TITLE })];
            if self.include_restricted.load(Ordering::SeqCst) {
                items.push(json!({ "id": 2, "kind": "adult", "title": SHARED_TITLE }));
            }
            Ok(Value::Array(items))
        }
        async fn radarr_compat_movie_list(&self, _tmdb_id: Option<u64>) -> Result<Value> {
            let mut items = vec![json!({ "id": 1, "kind": "movie", "title": SHARED_TITLE })];
            if self.include_restricted.load(Ordering::SeqCst) {
                items.push(json!({ "id": 2, "kind": "adult", "title": SHARED_TITLE }));
            }
            Ok(Value::Array(items))
        }
    }

    let ctrl = Arc::new(RestrictedIsolationControl {
        include_restricted: AtomicBool::new(false),
        operator_session_demoted: AtomicBool::new(false),
        operator_session_revoked: AtomicBool::new(false),
        list_library_calls: AtomicU64::new(0),
        mutation_attempts: AtomicU64::new(0),
        writer_calls: AtomicU64::new(0),
    });
    let boot_cfg = WebConfig {
        auth_token: Some(SecretString::new("op-token-1")),
        auth_max_failures: 100,
        ..Default::default()
    };
    let live_cfg = Arc::new(RwLock::new(boot_cfg.clone()));
    let state = WebAppState {
        cfg: boot_cfg,
        control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router_with_live_config(state.clone(), None, Arc::clone(&live_cfg));

    #[derive(Clone, Copy)]
    enum Caller<'a> {
        Anonymous,
        Ordinary,
        OperatorBearer(&'a str),
        OperatorSession,
    }

    let send = |caller: Caller<'_>, method: &str, uri: &str, body: Option<&str>| {
        let mut builder = Request::builder().method(method).uri(uri);
        match caller {
            Caller::Anonymous => {}
            Caller::Ordinary => {
                builder = builder.header(header::COOKIE, "monarr_session=ordinary-sess");
            }
            Caller::OperatorBearer(tok) => {
                builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
            }
            Caller::OperatorSession => {
                builder = builder.header(header::COOKIE, "monarr_session=operator-sess");
            }
        }
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let req = builder
            .body(Body::from(body.unwrap_or("").to_string()))
            .unwrap();
        app.clone().oneshot(req)
    };

    let assert_no_restricted_disclosure = |bytes: &[u8], ctx: &str| {
        assert!(
            !bytes
                .windows(RESTRICTED_ARTWORK_BYTES.len())
                .any(|w| w == RESTRICTED_ARTWORK_BYTES),
            "restricted artwork bytes leaked in {ctx}"
        );
        let text = String::from_utf8_lossy(bytes);
        for forbidden in [
            HIDDEN_ID,
            HIDDEN_FILE_ID,
            "restricted:9001",
            "synthetic-restricted",
            "hidden-sig",
        ] {
            assert!(
                !text.contains(forbidden),
                "restricted marker '{forbidden}' disclosed in {ctx}: {text}"
            );
        }
    };

    // Compare anonymous, ordinary, and operator outcomes without and with restricted same-name records.
    for with_restricted in [false, true] {
        ctrl.include_restricted
            .store(with_restricted, Ordering::SeqCst);
        if with_restricted {
            // Trigger in-process cache invalidation through module toggle route.
            let inv = send(
                Caller::OperatorBearer("op-token-1"),
                "POST",
                "/api/v1/modules/media-movies/toggle",
                Some(r#"{"enabled":true}"#),
            )
            .await
            .unwrap();
            assert_eq!(inv.status(), StatusCode::OK);
        }

        let calls_before = ctrl.list_library_calls.load(Ordering::SeqCst);

        // 1. Public library outcomes & counts.
        assert_eq!(
            send(Caller::Anonymous, "GET", "/api/v1/library", None)
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send(Caller::Ordinary, "GET", "/api/v1/library", None)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let op_lib_1 = send(
            Caller::OperatorBearer("op-token-1"),
            "GET",
            "/api/v1/library",
            None,
        )
        .await
        .unwrap();
        assert_eq!(op_lib_1.status(), StatusCode::OK);
        let lib_bytes = axum::body::to_bytes(op_lib_1.into_body(), 64 * 1024)
            .await
            .unwrap();
        let lib_str = String::from_utf8_lossy(&lib_bytes);
        assert!(!lib_str.contains(HIDDEN_ID));
        assert!(!lib_str.contains("restricted:9001"));
        assert!(!lib_str.contains("synthetic-restricted"));
        let lib_json: Value = serde_json::from_slice(&lib_bytes).unwrap();
        assert_eq!(lib_json["total"], 1);
        assert_eq!(lib_json["items"].as_array().unwrap().len(), 1);
        assert_eq!(lib_json["items"][0]["id"], PUBLIC_ID);
        assert_eq!(lib_json["items"][0]["title"], SHARED_TITLE);
        assert_eq!(
            ctrl.list_library_calls.load(Ordering::SeqCst),
            calls_before + 1
        );

        // 2. Cached metadata outcomes (second library call hits WebReadCache; filtered search & lookup).
        let op_lib_cached = send(Caller::OperatorSession, "GET", "/api/v1/library", None)
            .await
            .unwrap();
        assert_eq!(op_lib_cached.status(), StatusCode::OK);
        let cached_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(op_lib_cached.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cached_json["total"], 1);
        assert_eq!(cached_json["items"][0]["id"], PUBLIC_ID);
        assert_eq!(
            cached_json["items"][0]["metadata_json"]["poster_url"],
            "/api/v1/artwork/pub-movie-1?exp=9999999999&sig=pub-sig"
        );
        assert_eq!(
            ctrl.list_library_calls.load(Ordering::SeqCst),
            calls_before + 1,
            "second library read should be served from WebReadCache"
        );

        assert_eq!(
            send(
                Caller::Anonymous,
                "GET",
                "/api/v1/metadata/lookup?kind=movie&q=Shared%20Fixture%20Title",
                None
            )
            .await
            .unwrap()
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send(
                Caller::Ordinary,
                "GET",
                "/api/v1/metadata/lookup?kind=movie&q=Shared%20Fixture%20Title",
                None
            )
            .await
            .unwrap()
            .status(),
            StatusCode::FORBIDDEN
        );
        let op_lookup = send(
            Caller::OperatorBearer("op-token-1"),
            "GET",
            "/api/v1/metadata/lookup?kind=movie&q=Shared%20Fixture%20Title",
            None,
        )
        .await
        .unwrap();
        assert_eq!(op_lookup.status(), StatusCode::OK);
        let lookup_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(op_lookup.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(lookup_json["total"], 1);
        assert_eq!(lookup_json["results"][0]["id"], PUBLIC_ID);

        // 3. Artwork outcomes for public ID vs hidden ID across anonymous, ordinary, and operator.
        for caller in [
            Caller::Anonymous,
            Caller::Ordinary,
            Caller::OperatorBearer("op-token-1"),
        ] {
            let pub_art = send(
                caller,
                "GET",
                "/api/v1/artwork/pub-movie-1?exp=9999999999&sig=pub-sig",
                None,
            )
            .await
            .unwrap();
            assert_eq!(pub_art.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(pub_art.into_body(), 16 * 1024)
                .await
                .unwrap();
            assert_eq!(bytes.as_ref(), PUBLIC_ARTWORK_BYTES);

            let hidden_art = send(
                caller,
                "GET",
                "/api/v1/artwork/hidden-restricted-1?exp=9999999999&sig=hidden-sig",
                None,
            )
            .await
            .unwrap();
            assert_eq!(hidden_art.status(), StatusCode::FORBIDDEN);
            let hidden_bytes = axum::body::to_bytes(hidden_art.into_body(), 16 * 1024)
                .await
                .unwrap();
            assert_ne!(hidden_bytes.as_ref(), RESTRICTED_ARTWORK_BYTES);
        }

        assert_eq!(
            send(
                Caller::Anonymous,
                "GET",
                "/api/v1/library/pub-movie-1/artwork/candidates",
                None
            )
            .await
            .unwrap()
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send(
                Caller::Ordinary,
                "GET",
                "/api/v1/library/pub-movie-1/artwork/candidates",
                None
            )
            .await
            .unwrap()
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(
                Caller::OperatorBearer("op-token-1"),
                "GET",
                "/api/v1/library/pub-movie-1/artwork/candidates",
                None
            )
            .await
            .unwrap()
            .status(),
            StatusCode::OK
        );

        // 4. Access refusal for hidden ID across detail and artwork candidate endpoints,
        //    matching hidden against absent IDs with no restricted disclosure.
        for (hidden_uri, absent_uri) in [
            (
                "/api/v1/movies/hidden-restricted-1",
                "/api/v1/movies/absent-item-1",
            ),
            ("/api/v1/tv/hidden-restricted-1", "/api/v1/tv/absent-item-1"),
            (
                "/api/v1/library/hidden-restricted-1/artwork/candidates",
                "/api/v1/library/absent-item-1/artwork/candidates",
            ),
        ] {
            assert_eq!(
                send(Caller::Anonymous, "GET", hidden_uri, None)
                    .await
                    .unwrap()
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                send(Caller::Ordinary, "GET", hidden_uri, None)
                    .await
                    .unwrap()
                    .status(),
                StatusCode::FORBIDDEN
            );
            let op_hidden = send(
                Caller::OperatorBearer("op-token-1"),
                "GET",
                hidden_uri,
                None,
            )
            .await
            .unwrap();
            let op_absent = send(
                Caller::OperatorBearer("op-token-1"),
                "GET",
                absent_uri,
                None,
            )
            .await
            .unwrap();
            assert_eq!(op_hidden.status(), StatusCode::FORBIDDEN);
            assert_eq!(op_absent.status(), StatusCode::FORBIDDEN);
            let h_bytes = axum::body::to_bytes(op_hidden.into_body(), 16 * 1024)
                .await
                .unwrap();
            let a_bytes = axum::body::to_bytes(op_absent.into_body(), 16 * 1024)
                .await
                .unwrap();
            assert_eq!(
                h_bytes, a_bytes,
                "hidden vs absent mismatch on {hidden_uri}"
            );
            assert_no_restricted_disclosure(&h_bytes, hidden_uri);
        }

        // 4b. /api/v1/posters/{id}: portal-allowed for Ordinary on public ID, identical refusal
        //     for hidden vs absent IDs across Ordinary and Operator, 401 for Anonymous.
        for uri in [
            format!("/api/v1/posters/{PUBLIC_ID}"),
            format!("/api/v1/posters/{HIDDEN_ID}"),
            format!("/api/v1/posters/{ABSENT_ID}"),
        ] {
            let anon = send(Caller::Anonymous, "GET", &uri, None).await.unwrap();
            assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);
            let anon_bytes = axum::body::to_bytes(anon.into_body(), 16 * 1024)
                .await
                .unwrap();
            assert_no_restricted_disclosure(&anon_bytes, &uri);
        }
        for caller in [Caller::Ordinary, Caller::OperatorBearer("op-token-1")] {
            let pub_poster = send(caller, "GET", &format!("/api/v1/posters/{PUBLIC_ID}"), None)
                .await
                .unwrap();
            assert_eq!(pub_poster.status(), StatusCode::OK);
            let pub_bytes = axum::body::to_bytes(pub_poster.into_body(), 16 * 1024)
                .await
                .unwrap();
            assert_eq!(pub_bytes.as_ref(), PUBLIC_ARTWORK_BYTES);

            let hid_poster = send(caller, "GET", &format!("/api/v1/posters/{HIDDEN_ID}"), None)
                .await
                .unwrap();
            let abs_poster = send(caller, "GET", &format!("/api/v1/posters/{ABSENT_ID}"), None)
                .await
                .unwrap();
            assert_eq!(hid_poster.status(), StatusCode::FORBIDDEN);
            assert_eq!(abs_poster.status(), StatusCode::FORBIDDEN);
            let hid_bytes = axum::body::to_bytes(hid_poster.into_body(), 16 * 1024)
                .await
                .unwrap();
            let abs_bytes = axum::body::to_bytes(abs_poster.into_body(), 16 * 1024)
                .await
                .unwrap();
            assert_eq!(hid_bytes, abs_bytes);
            assert_no_restricted_disclosure(&hid_bytes, "/api/v1/posters/{hidden}");
        }

        // 4c. Native library read/probe routes: provenance, files/{file_id}/probe, nodes,
        //     interactive-search, rename-preview.
        for (method, pub_uri, hid_uri, abs_uri, body, expected_key) in [
            (
                "GET",
                format!("/api/v1/library/{PUBLIC_ID}/provenance"),
                format!("/api/v1/library/{HIDDEN_ID}/provenance"),
                format!("/api/v1/library/{ABSENT_ID}/provenance"),
                None,
                "item",
            ),
            (
                "POST",
                format!("/api/v1/library/{PUBLIC_ID}/files/{PUBLIC_FILE_ID}/probe"),
                format!("/api/v1/library/{HIDDEN_ID}/files/{HIDDEN_FILE_ID}/probe"),
                format!("/api/v1/library/{ABSENT_ID}/files/{ABSENT_FILE_ID}/probe"),
                None,
                "file_id",
            ),
            (
                "GET",
                format!("/api/v1/library/{PUBLIC_ID}/nodes"),
                format!("/api/v1/library/{HIDDEN_ID}/nodes"),
                format!("/api/v1/library/{ABSENT_ID}/nodes"),
                None,
                "nodes",
            ),
            (
                "POST",
                format!("/api/v1/library/{PUBLIC_ID}/interactive-search"),
                format!("/api/v1/library/{HIDDEN_ID}/interactive-search"),
                format!("/api/v1/library/{ABSENT_ID}/interactive-search"),
                Some("{}"),
                "results",
            ),
            (
                "GET",
                format!("/api/v1/library/{PUBLIC_ID}/rename-preview"),
                format!("/api/v1/library/{HIDDEN_ID}/rename-preview"),
                format!("/api/v1/library/{ABSENT_ID}/rename-preview"),
                None,
                "changes",
            ),
        ] {
            let anon = send(Caller::Anonymous, method, &pub_uri, body)
                .await
                .unwrap();
            assert_eq!(
                anon.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {pub_uri}"
            );
            let anon_bytes = axum::body::to_bytes(anon.into_body(), 16 * 1024)
                .await
                .unwrap();
            assert_no_restricted_disclosure(&anon_bytes, &pub_uri);

            let ord = send(Caller::Ordinary, method, &pub_uri, body)
                .await
                .unwrap();
            assert_eq!(ord.status(), StatusCode::FORBIDDEN, "{method} {pub_uri}");
            let ord_bytes = axum::body::to_bytes(ord.into_body(), 16 * 1024)
                .await
                .unwrap();
            assert_no_restricted_disclosure(&ord_bytes, &pub_uri);

            let op_pub = send(Caller::OperatorBearer("op-token-1"), method, &pub_uri, body)
                .await
                .unwrap();
            assert_eq!(op_pub.status(), StatusCode::OK, "{method} {pub_uri}");
            let pub_bytes = axum::body::to_bytes(op_pub.into_body(), 64 * 1024)
                .await
                .unwrap();
            assert_no_restricted_disclosure(&pub_bytes, &pub_uri);
            let pub_json: Value = serde_json::from_slice(&pub_bytes).unwrap();
            assert!(
                pub_json.get(expected_key).is_some(),
                "expected '{expected_key}' in {pub_uri}: {pub_json}"
            );

            let op_hid = send(Caller::OperatorBearer("op-token-1"), method, &hid_uri, body)
                .await
                .unwrap();
            let op_abs = send(Caller::OperatorBearer("op-token-1"), method, &abs_uri, body)
                .await
                .unwrap();
            assert_eq!(op_hid.status(), StatusCode::FORBIDDEN, "{method} {hid_uri}");
            assert_eq!(op_abs.status(), StatusCode::FORBIDDEN, "{method} {abs_uri}");
            let hid_bytes = axum::body::to_bytes(op_hid.into_body(), 16 * 1024)
                .await
                .unwrap();
            let abs_bytes = axum::body::to_bytes(op_abs.into_body(), 16 * 1024)
                .await
                .unwrap();
            assert_eq!(
                hid_bytes, abs_bytes,
                "hidden vs absent mismatch on {method} {hid_uri}"
            );
            assert_no_restricted_disclosure(&hid_bytes, &hid_uri);
        }

        // 4d. Refused mutations (/artwork/pin, /files/{file_id} DELETE, /library/{id} PATCH):
        //     verify role gates, hidden-vs-absent equivalence, no disclosure, and zero writer calls.
        for (method, pub_uri, hid_uri, abs_uri, body) in [
            (
                "POST",
                format!("/api/v1/library/{PUBLIC_ID}/artwork/pin"),
                format!("/api/v1/library/{HIDDEN_ID}/artwork/pin"),
                format!("/api/v1/library/{ABSENT_ID}/artwork/pin"),
                Some(r#"{"kind":"poster","source":"tmdb"}"#),
            ),
            (
                "DELETE",
                format!("/api/v1/library/{PUBLIC_ID}/files/{PUBLIC_FILE_ID}"),
                format!("/api/v1/library/{HIDDEN_ID}/files/{HIDDEN_FILE_ID}"),
                format!("/api/v1/library/{ABSENT_ID}/files/{ABSENT_FILE_ID}"),
                None,
            ),
            (
                "PATCH",
                format!("/api/v1/library/{PUBLIC_ID}"),
                format!("/api/v1/library/{HIDDEN_ID}"),
                format!("/api/v1/library/{ABSENT_ID}"),
                Some(r#"{"monitored":false}"#),
            ),
        ] {
            let attempts_before = ctrl.mutation_attempts.load(Ordering::SeqCst);
            let writes_before = ctrl.writer_calls.load(Ordering::SeqCst);

            let anon = send(Caller::Anonymous, method, &hid_uri, body)
                .await
                .unwrap();
            assert_eq!(
                anon.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {hid_uri}"
            );
            let anon_bytes = axum::body::to_bytes(anon.into_body(), 16 * 1024)
                .await
                .unwrap();
            assert_no_restricted_disclosure(&anon_bytes, &hid_uri);

            let ord = send(Caller::Ordinary, method, &pub_uri, body)
                .await
                .unwrap();
            assert_eq!(ord.status(), StatusCode::FORBIDDEN, "{method} {pub_uri}");
            let ord_bytes = axum::body::to_bytes(ord.into_body(), 16 * 1024)
                .await
                .unwrap();
            assert_no_restricted_disclosure(&ord_bytes, &pub_uri);
            assert_eq!(
                ctrl.mutation_attempts.load(Ordering::SeqCst),
                attempts_before,
                "unauthenticated/ordinary callers must not reach ControlPlane writer on {method} {pub_uri}"
            );

            let op_hid = send(Caller::OperatorBearer("op-token-1"), method, &hid_uri, body)
                .await
                .unwrap();
            let op_abs = send(Caller::OperatorBearer("op-token-1"), method, &abs_uri, body)
                .await
                .unwrap();
            assert_eq!(op_hid.status(), StatusCode::FORBIDDEN, "{method} {hid_uri}");
            assert_eq!(op_abs.status(), StatusCode::FORBIDDEN, "{method} {abs_uri}");
            let hid_bytes = axum::body::to_bytes(op_hid.into_body(), 16 * 1024)
                .await
                .unwrap();
            let abs_bytes = axum::body::to_bytes(op_abs.into_body(), 16 * 1024)
                .await
                .unwrap();
            assert_eq!(
                hid_bytes, abs_bytes,
                "hidden vs absent mismatch on {method} {hid_uri}"
            );
            assert_no_restricted_disclosure(&hid_bytes, &hid_uri);
            assert_eq!(
                ctrl.writer_calls.load(Ordering::SeqCst),
                writes_before,
                "refused mutation {method} {hid_uri} must not invoke writer"
            );
        }
    }

    // 5. Cache invalidation / refusal when authorization changes (token rotation & session demotion/revocation).
    live_cfg.write().await.auth_token = Some(SecretString::new("op-token-2"));
    assert_eq!(
        send(
            Caller::OperatorBearer("op-token-1"),
            "GET",
            "/api/v1/library",
            None
        )
        .await
        .unwrap()
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(
            Caller::OperatorBearer("op-token-2"),
            "GET",
            "/api/v1/library",
            None
        )
        .await
        .unwrap()
        .status(),
        StatusCode::OK
    );

    ctrl.operator_session_demoted.store(true, Ordering::SeqCst);
    assert_eq!(
        send(Caller::OperatorSession, "GET", "/api/v1/library", None)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    ctrl.operator_session_revoked.store(true, Ordering::SeqCst);
    assert_eq!(
        send(Caller::OperatorSession, "GET", "/api/v1/library", None)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // 6. WebReadCache strips restricted items from wanted/calendar/arr-compat caches and invalidates cleanly.
    let cache = WebReadCache::new();
    let wanted_val = cache.get_wanted_missing(&state, None).await.unwrap();
    assert_eq!(wanted_val["total"], 1);
    assert_eq!(wanted_val["count"], 1);
    assert_eq!(wanted_val["items"].as_array().unwrap().len(), 1);
    assert_eq!(wanted_val["items"][0]["id"], PUBLIC_ID);

    let cal_bytes = cache
        .get_calendar_json(&state, None, None, false, None)
        .await
        .unwrap();
    let cal_val: Value = serde_json::from_slice(cal_bytes.as_ref()).unwrap();
    assert_eq!(cal_val["count"], 1);
    assert_eq!(cal_val["items"].as_array().unwrap().len(), 1);
    assert_eq!(cal_val["items"][0]["id"], PUBLIC_ID);

    let sonarr_bytes = cache.get_sonarr_series_all_json(&state).await.unwrap();
    let sonarr_val: Value = serde_json::from_slice(sonarr_bytes.as_ref()).unwrap();
    assert_eq!(sonarr_val.as_array().unwrap().len(), 1);

    let radarr_bytes = cache.get_radarr_movies_all_json(&state).await.unwrap();
    let radarr_val: Value = serde_json::from_slice(radarr_bytes.as_ref()).unwrap();
    assert_eq!(radarr_val.as_array().unwrap().len(), 1);

    let calls_before_inv = ctrl.list_library_calls.load(Ordering::SeqCst);
    let _ = cache.get_library_all(&state).await.unwrap();
    assert_eq!(
        ctrl.list_library_calls.load(Ordering::SeqCst),
        calls_before_inv + 1
    );
    let _ = cache.get_library_all(&state).await.unwrap();
    assert_eq!(
        ctrl.list_library_calls.load(Ordering::SeqCst),
        calls_before_inv + 1
    );
    cache.invalidate_all().await;
    let _ = cache.get_library_all(&state).await.unwrap();
    assert_eq!(
        ctrl.list_library_calls.load(Ordering::SeqCst),
        calls_before_inv + 2
    );
}

fn dashboard_token_sha256_hex(token: &str) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;

    let digest = Sha256::digest(token.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[tokio::test]
async fn dashboard_token_health_and_metrics_scope_and_rotation() {
    let token_1 = format!("monarr_dash_{}", "a".repeat(64));
    let digest_1 = dashboard_token_sha256_hex(&token_1);
    let token_2 = format!("monarr_dash_{}", "b".repeat(64));
    let digest_2 = dashboard_token_sha256_hex(&token_2);
    let wrong_token = format!("monarr_dash_{}", "c".repeat(64));
    let upper_token = format!("monarr_dash_{}", "A".repeat(64));

    let mut cfg = MonarrConfig::default();
    cfg.web.auth_token = Some(SecretString::new("admin-secret"));
    cfg.web.auth_bypass_local_lan = false;
    cfg.web.dashboard_token_sha256 = Some(digest_1);

    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(cfg.clone()));
    let live_cfg = Arc::new(RwLock::new(cfg.web.clone()));
    let state = WebAppState {
        cfg: cfg.web,
        control,
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router_with_live_config(state, None, Arc::clone(&live_cfg));

    let send_bearer = |uri: &str, token: Option<&str>| {
        let mut builder = Request::builder().method("GET").uri(uri);
        if let Some(tok) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        app.clone().oneshot(builder.body(Body::empty()).unwrap())
    };

    // Missing or admin token cannot access /api/v1/dashboard/health.
    for tok in [None, Some("admin-secret")] {
        let resp = send_bearer("/api/v1/dashboard/health", tok).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
    }

    // Valid dashboard token succeeds on /api/v1/dashboard/health with no-store and redacted payload.
    let health_resp = send_bearer("/api/v1/dashboard/health", Some(&token_1))
        .await
        .unwrap();
    assert_eq!(health_resp.status(), StatusCode::OK);
    assert_eq!(
        health_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let health_bytes = axum::body::to_bytes(health_resp.into_body(), 16 * 1024)
        .await
        .unwrap();
    let health_json: Value = serde_json::from_slice(&health_bytes).unwrap();
    assert_eq!(
        health_json,
        json!({
            "status": "ok",
            "service": "monarr",
            "jobs": { "known": false }
        })
    );
    let health_text = String::from_utf8_lossy(&health_bytes);
    assert!(!health_text.contains("monarr-test"));
    assert!(!health_text.contains("running_modules"));

    // Valid dashboard token succeeds on /api/v1/metrics with no-store.
    let metrics_resp = send_bearer("/api/v1/metrics", Some(&token_1))
        .await
        .unwrap();
    assert_eq!(metrics_resp.status(), StatusCode::OK);
    let metrics_cc = metrics_resp
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        metrics_cc.contains("no-store"),
        "expected no-store on /api/v1/metrics, got '{metrics_cc}'"
    );
    let metrics_bytes = axum::body::to_bytes(metrics_resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    let metrics_text = String::from_utf8_lossy(&metrics_bytes);
    assert!(metrics_text.contains("monarr_runtime_up 1"));
    assert!(metrics_text.contains("monarr_metrics_source_known{source=\"jobs\"} 0"));

    // Wrong or non-canonical dashboard tokens fail closed.
    for bad in [&wrong_token, &upper_token, "monarr_dash_short"] {
        for path in ["/api/v1/dashboard/health", "/api/v1/metrics"] {
            let resp = send_bearer(path, Some(bad)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path} {bad}");
        }
    }

    // Live rotation invalidates old token and accepts new token.
    live_cfg.write().await.dashboard_token_sha256 = Some(digest_2.clone());
    for path in ["/api/v1/dashboard/health", "/api/v1/metrics"] {
        assert_eq!(
            send_bearer(path, Some(&token_1)).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send_bearer(path, Some(&token_2)).await.unwrap().status(),
            StatusCode::OK
        );
    }

    // Removing the digest disables dashboard token access.
    live_cfg.write().await.dashboard_token_sha256 = None;
    for path in ["/api/v1/dashboard/health", "/api/v1/metrics"] {
        assert_eq!(
            send_bearer(path, Some(&token_2)).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    // Empty or absent web.auth_token disables dashboard token even when digest is configured.
    {
        let mut cfg_guard = live_cfg.write().await;
        cfg_guard.dashboard_token_sha256 = Some(digest_2.clone());
        cfg_guard.auth_token = Some(SecretString::new(""));
    }
    for path in ["/api/v1/dashboard/health", "/api/v1/metrics"] {
        assert_eq!(
            send_bearer(path, Some(&token_2)).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    live_cfg.write().await.auth_token = None;
    for path in ["/api/v1/dashboard/health", "/api/v1/metrics"] {
        assert_eq!(
            send_bearer(path, Some(&token_2)).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    // Normal admin bearer token continues to work for status, metrics, and module toggle.
    live_cfg.write().await.auth_token = Some(SecretString::new("admin-secret"));
    assert_eq!(
        send_bearer("/api/v1/status", Some("admin-secret"))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        send_bearer("/api/v1/metrics", Some("admin-secret"))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let toggle_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/modules/indexers/toggle")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"enabled":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(toggle_resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn dashboard_token_refuses_admin_mutations_ambiguous_headers_and_lan_bypass() {
    let token = format!("monarr_dash_{}", "d".repeat(64));
    let digest = dashboard_token_sha256_hex(&token);

    let mut cfg = MonarrConfig::default();
    cfg.web.auth_token = Some(SecretString::new("admin-secret"));
    cfg.web.auth_bypass_local_lan = false;
    cfg.web.dashboard_token_sha256 = Some(digest.clone());
    cfg.web.enable_sonarr_compat = true;
    cfg.web.sonarr_compat_api_key = Some(SecretString::new("sonarr-compat-key"));

    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(cfg.clone()));
    let state = WebAppState {
        cfg: cfg.web.clone(),
        control: Arc::clone(&control),
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router(state, None);

    // Admin status, config, modules, compat, and mutations are refused for dashboard token.
    for (method, uri, body) in [
        ("GET", "/api/v1/status", None),
        ("GET", "/api/v1/config", None),
        ("GET", "/api/v1/modules", None),
        ("GET", "/sonarr/api/v3/series", None),
        (
            "POST",
            "/api/v1/modules/indexers/toggle",
            Some(r#"{"enabled":false}"#),
        ),
        (
            "PATCH",
            "/api/v1/config",
            Some(r#"{"bind_addr":"0.0.0.0:8484"}"#),
        ),
        ("POST", "/api/v1/dashboard/health", None),
        ("POST", "/api/v1/metrics", None),
    ] {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let resp = app
            .clone()
            .oneshot(builder.body(Body::from(body.unwrap_or(""))).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {uri}");
    }

    // Reserved dashboard token in x-api-key is rejected on compat routes.
    let compat_x_api_key = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/sonarr/api/v3/series")
                .header("x-api-key", &token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(compat_x_api_key.status(), StatusCode::UNAUTHORIZED);

    // Multiple Authorization headers are rejected on both dashboard endpoints.
    for path in ["/api/v1/dashboard/health", "/api/v1/metrics"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(path)
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::AUTHORIZATION, "Bearer admin-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
    }

    // Query params, cookies, upgrade headers, and conflicting credential headers are refused.
    for path in ["/api/v1/dashboard/health", "/api/v1/metrics"] {
        let with_query = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("{path}?foo=1"))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(with_query.status(), StatusCode::FORBIDDEN, "{path} query");

        for (hdr_name, hdr_val) in [
            (header::COOKIE.as_str(), "monarr_session=sess-tok"),
            ("x-api-key", "sonarr-compat-key"),
            (header::PROXY_AUTHORIZATION.as_str(), "Basic dGVzdDp0ZXN0"),
            ("x-emby-authorization", "MediaBrowser UserId=\"1\""),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(path)
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(hdr_name, hdr_val)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path} {hdr_name}");
        }

        let upgrade_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(path)
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::UPGRADE, "websocket")
                    .header(header::CONNECTION, "Upgrade")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            upgrade_resp.status(),
            StatusCode::FORBIDDEN,
            "{path} upgrade"
        );
    }

    // With LAN bypass enabled, dashboard token is disabled and /api/v1/dashboard/health stays protected.
    let mut lan_cfg = cfg.web;
    lan_cfg.auth_bypass_local_lan = true;
    lan_cfg.dashboard_token_sha256 = Some(digest);
    let lan_app = build_router(
        WebAppState {
            cfg: lan_cfg,
            control,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let send_lan = |uri: &str, auth_header: Option<&str>| {
        let mut builder = Request::builder().method("GET").uri(uri);
        if let Some(h) = auth_header {
            builder = builder.header(header::AUTHORIZATION, h);
        }
        let mut req = builder.body(Body::empty()).unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 50], 43210))));
        lan_app.clone().oneshot(req)
    };

    assert_eq!(
        send_lan("/api/v1/dashboard/health", None)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let bearer_val = format!("Bearer {token}");
    for path in [
        "/api/v1/dashboard/health",
        "/api/v1/metrics",
        "/api/v1/status",
    ] {
        assert_eq!(
            send_lan(path, Some(&bearer_val)).await.unwrap().status(),
            StatusCode::UNAUTHORIZED,
            "LAN bypass must not allow dashboard token on {path}"
        );
    }
    assert_eq!(
        send_lan("/api/v1/status", None).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        send_lan("/api/v1/status", Some("Bearer admin-secret"))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn ingress_prefix_retained_stripping_proxy_enforces_exact_prefix_and_auth() {
    let valid_token = "edge-admin-secret";

    let mut cfg = MonarrConfig::default();
    cfg.web.auth_token = Some(SecretString::new(valid_token));
    cfg.web.auth_bypass_local_lan = false;

    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(cfg.clone()));
    let state = WebAppState {
        cfg: cfg.web,
        control,
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router(state, None);
    let edge_app = Router::new().nest("/edge", app);

    let send_edge = |uri: &str, auth_header: Option<&str>| {
        let mut builder = Request::builder().method("GET").uri(uri);
        if let Some(hdr) = auth_header {
            builder = builder.header(header::AUTHORIZATION, hdr);
        }
        edge_app
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
    };

    // Exact versioned status path with valid bearer token returns real JSON from api_status.
    let valid_auth = format!("Bearer {valid_token}");
    let ok_resp = send_edge("/edge/api/v1/status", Some(&valid_auth))
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let ok_ct = ok_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ok_ct.contains("application/json"),
        "expected application/json content-type, got '{ok_ct}'"
    );
    let ok_bytes = axum::body::to_bytes(ok_resp.into_body(), 16 * 1024)
        .await
        .unwrap();
    let ok_json: Value = serde_json::from_slice(&ok_bytes).unwrap();
    assert_eq!(ok_json["instance_name"], "monarr-test");
    assert_eq!(ok_json["running_modules"], 3);

    // Missing, wrong, empty, or non-bearer tokens are denied on the exact prefixed status path.
    for bad_auth in [
        None,
        Some("Bearer wrong-secret"),
        Some("Bearer "),
        Some("Basic ZWRnZQ=="),
    ] {
        let resp = send_edge("/edge/api/v1/status", bad_auth).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "expected 401 for auth={bad_auth:?}"
        );
        let body = axum::body::to_bytes(resp.into_body(), 16 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            !text.contains("monarr-test") && !text.contains("running_modules"),
            "unauthorized request leaked status payload: {text}"
        );
    }

    // Wrong prefix, lookalike prefix, unprefixed, and encoded-ambiguity paths must not reach
    // authenticated handlers even when carrying a valid bearer token.
    for rejected_path in [
        // Wrong prefix
        "/other/api/v1/status",
        "/monarr/api/v1/status",
        "/v1/edge/api/v1/status",
        // Lookalike prefix
        "/edge-admin/api/v1/status",
        "/edge2/api/v1/status",
        "/edges/api/v1/status",
        "/edge_proxy/api/v1/status",
        // Unprefixed
        "/api/v1/status",
        "/api/v1/modules",
        "/api/v1/config",
        // Encoded / path-shape ambiguity
        "/%65dge/api/v1/status",
        "/edge%2fapi/v1/status",
        "/edge/api%2fv1/status",
        "/edge/%2e%2e/api/v1/status",
        "/edge/..%2fapi/v1/status",
        "/edge//api/v1/status",
        "/edge/./api/v1/status",
        "/edge/api/v1/%73tatus",
    ] {
        let resp = send_edge(rejected_path, Some(&valid_auth)).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "expected 404 for rejected path '{rejected_path}'"
        );
        let body = axum::body::to_bytes(resp.into_body(), 16 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            !text.contains("monarr-test") && !text.contains("running_modules"),
            "rejected path '{rejected_path}' reached authenticated status handler"
        );
    }
}

#[tokio::test]
async fn p08_livetv_route_layer_preserves_503_without_hijacking_fallbacks_or_panicking_when_empty()
{
    let mut cfg = MonarrConfig::default();
    cfg.modules.set_enabled(ModuleId::LiveTv, false);
    cfg.modules.set_enabled(ModuleId::MediaMusic, true);
    cfg.web.auth_token = Some(SecretString::new("admin-secret"));
    cfg.web.auth_bypass_local_lan = false;
    cfg.web.enable_lidarr_compat = true;
    cfg.web.lidarr_compat_api_key = Some(SecretString::new("lidarr-secret"));

    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(cfg.clone()));
    let state = WebAppState {
        cfg: cfg.web.clone(),
        control: Arc::clone(&control),
        mcp: None,
        events: EventBus::default(),
    };
    let injected_livetv = Router::new().route("/hdhr/discover.json", get(|| async { "ok" }));
    let app = build_router_with_livetv(state, None, Some(injected_livetv));

    // Matched injected Live TV endpoint still enforces ModuleId::LiveTv -> 503.
    let livetv_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/hdhr/discover.json")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(livetv_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let livetv_bytes = axum::body::to_bytes(livetv_resp.into_body(), 16 * 1024)
        .await
        .unwrap();
    let livetv_json: Value = serde_json::from_slice(&livetv_bytes).unwrap();
    assert_eq!(livetv_json["code"], "module_disabled");
    assert_eq!(livetv_json["module"], "live-tv");
    assert_eq!(livetv_json["state"], "disabled");

    // Unknown Lidarr route falls through to 404 rather than Live TV 503.
    let lidarr_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/lidarr/api/v1/history/999999")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .header("x-api-key", "lidarr-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(lidarr_resp.status(), StatusCode::NOT_FOUND);

    // Unrelated unknown route also returns 404.
    let unknown_resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/unrelated/unknown-route")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unknown_resp.status(), StatusCode::NOT_FOUND);

    // Empty injected Live TV router must not panic on route_layer.
    let empty_app = build_router_with_livetv(
        WebAppState {
            cfg: cfg.web,
            control,
            mcp: None,
            events: EventBus::default(),
        },
        None,
        Some(Router::new()),
    );
    let empty_unknown_resp = empty_app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/unrelated/unknown-route")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_unknown_resp.status(), StatusCode::NOT_FOUND);
}

#[path = "../ui_bundle.rs"]
mod p17b_ui_bundle;

#[tokio::test]
async fn p17b_served_boot_asset_matches_ui_bundle_and_fits_2mib_budget() {
    use flate2::read::GzDecoder;
    use std::io::Read as _;

    // 1. Startup gzipped bundle fits strictly inside 2 MiB (2,097,152 B) and lazy globe fits inside 64 KiB (65,536 B).
    let startup_total_gz = assets::MONARR_UI_WASM_GZ.len()
        + assets::MONARR_UI_JS_GZ.len()
        + assets::MONARR_UI_CSS_GZ.len()
        + assets::MONARR_BOOT_JS_GZ.len();
    assert!(
        startup_total_gz <= 2_097_152,
        "startup gzipped UI bundle ({startup_total_gz} B) exceeds 2 MiB budget"
    );

    let lazy_globe_gz =
        assets::GLOBE_JS_GZ.len() + assets::GEOMETRY_JS_GZ.len() + assets::GEOMETRY_WASM_GZ.len();
    assert!(
        lazy_globe_gz <= 65_536,
        "lazy globe gzipped bundle ({lazy_globe_gz} B) exceeds 64 KiB budget"
    );

    // 2. HTTP GET /assets/monarr-boot.js with Accept-Encoding: gzip serves exact embedded gz bytes + ETag.
    let cfg = MonarrConfig::default();
    let control: Arc<dyn ControlPlane> = Arc::new(TestControl::with_cfg(cfg.clone()));
    let app = build_router(
        WebAppState {
            cfg: cfg.web,
            control,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    let gz_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/assets/monarr-boot.js")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gz_resp.status(), StatusCode::OK);
    assert_eq!(
        gz_resp
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    assert_eq!(
        gz_resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok()),
        Some(assets::MONARR_BOOT_JS_ETAG)
    );
    let served_gz = axum::body::to_bytes(gz_resp.into_body(), 256 * 1024)
        .await
        .unwrap();
    assert_eq!(served_gz.as_ref(), assets::MONARR_BOOT_JS_GZ);

    let mut served_boot = String::new();
    GzDecoder::new(served_gz.as_ref())
        .read_to_string(&mut served_boot)
        .expect("gunzip served /assets/monarr-boot.js");

    // 3. Exact byte parity with ui_bundle::render_boot_with_swarm_css and zero unresolved __*_V__ tokens.
    let raw_boot = include_str!(concat!(env!("OUT_DIR"), "/raw-dist/monarr_boot.js"));
    let expected_boot = p17b_ui_bundle::render_boot_with_swarm_css(
        raw_boot,
        assets::MONARR_UI_JS_ETAG.trim_matches('"'),
        assets::PLAYER_JS_ETAG.trim_matches('"'),
        assets::READER_JS_ETAG.trim_matches('"'),
        assets::BACKLOG_JS_ETAG.trim_matches('"'),
        assets::WORKFLOWS_JS_ETAG.trim_matches('"'),
        assets::MONARR_SWARM_CSS_ETAG.trim_matches('"'),
        assets::MONARR_SWARM_JS_ETAG.trim_matches('"'),
        assets::MONARR_SWARM_WASM_ETAG.trim_matches('"'),
        assets::MONARR_UI_WASM_ETAG.trim_matches('"'),
    );
    assert_eq!(served_boot.as_bytes(), expected_boot.as_bytes());
    assert_eq!(
        p17b_ui_bundle::short_hash(expected_boot.as_bytes()),
        assets::MONARR_BOOT_JS_ETAG.trim_matches('"')
    );
    assert_eq!(
        p17b_ui_bundle::compress_gzip(expected_boot.as_bytes()),
        assets::MONARR_BOOT_JS_GZ
    );
    for token in [
        "__WASM_JS_V__",
        "__PLAYER_V__",
        "__READER_V__",
        "__BACKLOG_V__",
        "__WORKFLOWS_V__",
        "__SWARM_CSS_V__",
        "__SWARM_JS_V__",
        "__SWARM_WASM_V__",
        "__WASM_V__",
        "__CSS_V__",
        "__BOOT_V__",
        "__GLOBE_V__",
        "__GLOBE_JS_V__",
        "__GLOBE_WASM_V__",
    ] {
        assert!(
            !served_boot.contains(token),
            "served /assets/monarr-boot.js still contains unresolved token {token}"
        );
    }
    assert!(
        p17b_ui_bundle::ensure_on_demand_modules_lazy(&served_boot).is_ok(),
        "served /assets/monarr-boot.js must keep all on-demand UI modules strictly lazy"
    );
    assert!(
        served_boot.contains("button[data-workflow]"),
        "served /assets/monarr-boot.js must handle clicks on the Tools menu buttons"
    );
    let eager_mutated = format!(
        "{served_boot}\n(async()=>{{await import('/assets/monarr-workflows.js?v=1234');}})();"
    );
    assert!(
        p17b_ui_bundle::ensure_on_demand_modules_lazy(&eager_mutated).is_err(),
        "ensure_on_demand_modules_lazy must reject eager startup import of workflows.js"
    );

    // 4. Verify on-demand /assets/monarr-workflows.js serves embedded gzipped ES module cleanly.
    let wf_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/assets/monarr-workflows.js")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wf_resp.status(), StatusCode::OK);
    assert_eq!(
        wf_resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok()),
        Some(assets::WORKFLOWS_JS_ETAG)
    );
    let wf_gz = axum::body::to_bytes(wf_resp.into_body(), 256 * 1024)
        .await
        .unwrap();
    assert_eq!(wf_gz.as_ref(), assets::WORKFLOWS_JS_GZ);
    let mut wf_js = String::new();
    GzDecoder::new(wf_gz.as_ref())
        .read_to_string(&mut wf_js)
        .expect("gunzip served /assets/monarr-workflows.js");
    assert!(wf_js.contains("export async function openWorkflow"));
    assert!(!wf_js.contains("innerHTML"));

    // Also verify served globe.js parity with ui_bundle::render_globe and zero unresolved tokens.
    let mut served_globe = String::new();
    GzDecoder::new(assets::GLOBE_JS_GZ)
        .read_to_string(&mut served_globe)
        .expect("gunzip embedded globe.js");
    let expected_globe = p17b_ui_bundle::render_globe(
        globe::UI_GLOBE_JS,
        assets::GEOMETRY_JS_ETAG.trim_matches('"'),
        assets::GEOMETRY_WASM_ETAG.trim_matches('"'),
    );
    assert_eq!(served_globe.as_bytes(), expected_globe.as_bytes());
    assert!(!served_globe.contains("__GLOBE_JS_V__"));
    assert!(!served_globe.contains("__GLOBE_WASM_V__"));
}

#[tokio::test]
async fn w03_modules_ecosystem_provenance_csp_contract() {
    use monarr_core::{
        CatalogItem, MediaKind, ModuleDescriptor, ModuleId, ModuleState, MonarrError,
        ProvenanceFileSummary, ProvenanceTransferSummary, ProvenanceView, SafetyVerdict,
        TransferBinding, TransferBindingState, TransferInfo,
    };

    struct W03Control;
    #[async_trait]
    impl ControlPlane for W03Control {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            ModuleId::ALL
                .iter()
                .map(|&id| {
                    let enabled = !matches!(id, ModuleId::BtExternal | ModuleId::Usenet);
                    ModuleDescriptor {
                        id,
                        display_name: id.as_str().into(),
                        description: "d".into(),
                        compiled: true,
                        enabled,
                        state: if enabled {
                            ModuleState::Running
                        } else {
                            ModuleState::Disabled
                        },
                        last_error: None,
                    }
                })
                .collect()
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            if id == ModuleId::Web && !enabled {
                return Err(MonarrError::Policy(
                    "web listener cannot be stopped at runtime; shut down daemon".into(),
                ));
            }
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: "d".into(),
                compiled: true,
                enabled,
                state: if enabled {
                    ModuleState::Running
                } else {
                    ModuleState::Disabled
                },
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn ecosystem_overview(&self) -> Result<Value> {
            Ok(json!({ "total_modules": 26, "archetypes": [] }))
        }
        async fn library_item_provenance(&self, item_id: &str) -> Result<Value> {
            let now = chrono::Utc::now();
            let mk_item = |id: &str, title: &str| CatalogItem {
                id: id.into(),
                kind: MediaKind::Movie,
                title: title.into(),
                year: Some(2025),
                external_id: Some("tmdb:100".into()),
                monitored: true,
                quality_profile: "default".into(),
                root_path: std::path::PathBuf::from("/media"),
                status: "downloaded".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            };
            let mk_binding = |id: &str, title: &str, hnr: bool| TransferBinding {
                id: id.into(),
                info_hash: format!("{id:0<40}"),
                catalog_item_id: item_id.into(),
                node_ids: vec![],
                indexer_id: Some("btn".into()),
                release_title: title.into(),
                grab_score: Some(1000),
                grab_cf_score: 0,
                grab_explanation: json!({}),
                state: TransferBindingState::Seeding,
                hnr_protected: hnr,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            };
            let mk_live = |id: &str, state: &str, ratio: f64| -> TransferInfo {
                serde_json::from_value(json!({
                    "id": id,
                    "info_hash": format!("{id:0<40}"),
                    "name": format!("{id}.release"),
                    "backend": "qbittorrent",
                    "instance_id": "qbit-main",
                    "state": state,
                    "is_private": true,
                    "tracker_domain": "priv.example",
                    "tracker_status": "working",
                    "category": "movies",
                    "tags": [],
                    "save_path": "/downloads",
                    "total_bytes": 2048,
                    "downloaded_bytes": 2048,
                    "uploaded_bytes": (2048.0 * ratio) as u64,
                    "download_rate_bps": 0,
                    "upload_rate_bps": 1024,
                    "progress": 1.0,
                    "ratio": ratio,
                    "seed_time_secs": 3600,
                    "added_at": now,
                    "completed_at": now,
                    "files": [],
                }))
                .unwrap()
            };

            let view = match item_id {
                "unavailable-inventory" => {
                    return Err(MonarrError::ModuleUnavailable(
                        "transfer inventory unavailable".into(),
                    ));
                }
                "protected-seed" => ProvenanceView {
                    item: mk_item(item_id, "Protected Seed Movie"),
                    external_ids: vec![],
                    nodes: vec![],
                    transfers: vec![ProvenanceTransferSummary {
                        binding: mk_binding("p1", "Protected.Seed.1080p", true),
                        live_transfer: Some(mk_live("p1", "seeding", 0.45)),
                    }],
                    files: vec![ProvenanceFileSummary {
                        media_file_id: "mf-p1".into(),
                        path: std::path::PathBuf::from("/media/Protected.mkv"),
                        size_bytes: 2048,
                        dev: 1,
                        ino: 100,
                        nlink: 2,
                        quality_label: "Bluray-1080p".into(),
                        score: 1000,
                        source_info_hash: Some(format!("{:0<40}", "p1")),
                        sibling_info_hashes: vec![format!("{:0<40}", "p2")],
                        safety: SafetyVerdict {
                            safe_to_delete_file: false,
                            safe_to_transcode_in_place: false,
                            hardlink_count: 2,
                            hnr_locked: true,
                            reasons: vec!["Active HnR lock; 2 hardlinks".into()],
                        },
                    }],
                    file_bindings: vec![],
                    grab_history: vec![],
                    overall_safety: SafetyVerdict {
                        safe_to_delete_file: false,
                        safe_to_transcode_in_place: false,
                        hardlink_count: 2,
                        hnr_locked: true,
                        reasons: vec!["Active HnR lock; 2 hardlinks".into()],
                    },
                    explain_summary: "Protected by HnR rule".into(),
                },
                "ambiguous-mirror" => ProvenanceView {
                    item: mk_item(item_id, "Ambiguous Mirror Movie"),
                    external_ids: vec![],
                    nodes: vec![],
                    transfers: vec![ProvenanceTransferSummary {
                        binding: mk_binding("m1", "Ambiguous.Mirror.1080p", false),
                        live_transfer: Some(mk_live("m1", "seeding", 1.5)),
                    }],
                    files: vec![ProvenanceFileSummary {
                        media_file_id: "mf-m1".into(),
                        path: std::path::PathBuf::from("/media/Ambiguous.mkv"),
                        size_bytes: 2048,
                        dev: 1,
                        ino: 101,
                        nlink: 1,
                        quality_label: "WEB-1080p".into(),
                        score: 900,
                        source_info_hash: Some(format!("{:0<40}", "m1")),
                        sibling_info_hashes: vec![format!("{:0<40}", "m2")],
                        safety: SafetyVerdict {
                            safe_to_delete_file: false,
                            safe_to_transcode_in_place: false,
                            hardlink_count: 1,
                            hnr_locked: false,
                            reasons: vec!["ambiguous mirror ownership".into()],
                        },
                    }],
                    file_bindings: vec![],
                    grab_history: vec![],
                    overall_safety: SafetyVerdict {
                        safe_to_delete_file: false,
                        safe_to_transcode_in_place: false,
                        hardlink_count: 1,
                        hnr_locked: false,
                        reasons: vec!["ambiguous mirror ownership".into()],
                    },
                    explain_summary: "Ambiguous transfer ownership".into(),
                },
                _ => ProvenanceView {
                    item: mk_item(item_id, "Verified Safe Movie"),
                    external_ids: vec![],
                    nodes: vec![],
                    transfers: vec![ProvenanceTransferSummary {
                        binding: mk_binding("s1", "Safe.Release.1080p", false),
                        live_transfer: Some(mk_live("s1", "completed", 2.5)),
                    }],
                    files: vec![ProvenanceFileSummary {
                        media_file_id: "mf-s1".into(),
                        path: std::path::PathBuf::from("/media/Safe.mkv"),
                        size_bytes: 2048,
                        dev: 1,
                        ino: 102,
                        nlink: 1,
                        quality_label: "Bluray-1080p".into(),
                        score: 1100,
                        source_info_hash: Some(format!("{:0<40}", "s1")),
                        sibling_info_hashes: vec![],
                        safety: SafetyVerdict {
                            safe_to_delete_file: true,
                            safe_to_transcode_in_place: true,
                            hardlink_count: 1,
                            hnr_locked: false,
                            reasons: vec![],
                        },
                    }],
                    file_bindings: vec![],
                    grab_history: vec![],
                    overall_safety: SafetyVerdict {
                        safe_to_delete_file: true,
                        safe_to_transcode_in_place: true,
                        hardlink_count: 1,
                        hnr_locked: false,
                        reasons: vec![],
                    },
                    explain_summary: "Verified safe".into(),
                },
            };
            serde_json::to_value(view).map_err(|e| MonarrError::Internal(e.to_string()))
        }
    }

    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("w03-tok")),
                ..Default::default()
            },
            control: Arc::new(W03Control),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // 1. /api/v1/modules returns all 26 modules with lifecycle, dependency & qualification truth.
    let mods_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/modules")
                .header(header::AUTHORIZATION, "Bearer w03-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mods_resp.status(), StatusCode::OK);
    let mods_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(mods_resp.into_body(), 256 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let mods = mods_body["modules"].as_array().unwrap();
    assert_eq!(mods.len(), 27);

    let find_mod = |id: &str| mods.iter().find(|m| m["id"] == id).unwrap().clone();
    let crossseed = find_mod("cross-seed");
    assert_eq!(crossseed["dependency_satisfied"], json!(false));
    assert_eq!(crossseed["blocked_dependencies"], json!(["bt-external"]));
    assert_eq!(crossseed["available_actions"], json!(false));
    let guardian = find_mod("guardian");
    assert_eq!(guardian["dependency_satisfied"], json!(false));
    assert_eq!(guardian["blocked_dependencies"], json!(["bt-external"]));
    let web = find_mod("web");
    assert_eq!(web["runtime_toggleable"], json!(false));
    assert_eq!(web["stop_requires_daemon_shutdown"], json!(true));
    assert_eq!(find_mod("usenet")["operationally_qualified"], json!(false));
    assert_eq!(
        find_mod("media-music")["operationally_qualified"],
        json!(false)
    );
    assert_eq!(
        find_mod("media-books")["operationally_qualified"],
        json!(false)
    );
    assert_eq!(
        find_mod("media-illustrated")["operationally_qualified"],
        json!(false)
    );
    assert_eq!(
        find_mod("retention")["operationally_qualified"],
        json!(false)
    );
    assert_eq!(find_mod("media-tv")["healthy"], json!(true));
    assert_eq!(find_mod("media-tv")["operationally_qualified"], json!(true));

    // Web runtime disable rejected fail-closed.
    let web_stop = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/modules/web/toggle")
                .header(header::AUTHORIZATION, "Bearer w03-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"enabled":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(web_stop.status(), StatusCode::FORBIDDEN);

    // 2. ProvenanceView contract responses for protected seed, ambiguous mirror, unavailable inventory, verified safe.
    for (id, expect_status, expect_del, expect_hnr, expect_reason) in [
        (
            "protected-seed",
            StatusCode::OK,
            false,
            true,
            "Active HnR lock",
        ),
        (
            "ambiguous-mirror",
            StatusCode::OK,
            false,
            false,
            "ambiguous mirror",
        ),
        ("verified-safe", StatusCode::OK, true, false, ""),
        (
            "unavailable-inventory",
            StatusCode::SERVICE_UNAVAILABLE,
            false,
            false,
            "",
        ),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/library/{id}/provenance"))
                    .header(header::AUTHORIZATION, "Bearer w03-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), expect_status);
        if expect_status == StatusCode::OK {
            let v: Value = serde_json::from_slice(
                &axum::body::to_bytes(resp.into_body(), 256 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                v["overall_safety"]["safe_to_delete_file"],
                json!(expect_del)
            );
            assert_eq!(v["overall_safety"]["hnr_locked"], json!(expect_hnr));
            assert!(v["transfers"][0]["binding"]["release_title"].is_string());
            assert!(v["transfers"][0]["live_transfer"]["state"].is_string());
            assert!(v["files"][0]["safety"]["safe_to_delete_file"].is_boolean());
            if !expect_reason.is_empty() {
                assert!(v["overall_safety"]["reasons"][0]
                    .as_str()
                    .unwrap()
                    .contains(expect_reason));
            }
        }
    }

    // 3. Index CSP keeps strict 'wasm-unsafe-eval' and zero inline scripts.
    let idx = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(idx.status(), StatusCode::OK);
    let csp = idx
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(csp.contains("default-src 'self'"));
    assert!(csp.contains("'wasm-unsafe-eval'"));
    assert!(csp.contains("object-src 'none'"));
    assert!(csp.contains("frame-ancestors 'none'"));
    let html = String::from_utf8(
        axum::body::to_bytes(idx.into_body(), 256 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!html.contains("unsafe-inline"));
    assert!(!html.contains("<script>"));
}

#[tokio::test]
async fn oversized_post_burst_and_paced_chunked_receive_clean_413_without_tcp_reset() {
    use monarr_core::Module as _;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_util::sync::CancellationToken;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = WebAppState {
        cfg: WebConfig {
            bind_addr: addr.to_string(),
            auth_token: Some(SecretString::new("f011-tok")),
            ..Default::default()
        },
        control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
        mcp: None,
        events: EventBus::default(),
    };
    let module = WebServerModule::new(state, None).with_listener(Some(listener));
    let cancel = CancellationToken::new();
    let server_cancel = cancel.clone();
    let server_task = tokio::spawn(async move {
        module.run(server_cancel).await.unwrap();
    });

    // Wait briefly until server task is accepting (listener is already bound).
    let read_http_response = |mut stream: tokio::net::TcpStream| async move {
        let mut resp = Vec::new();
        stream
            .read_to_end(&mut resp)
            .await
            .expect("clean EOF after 413 without ECONNRESET");
        let text = String::from_utf8_lossy(&resp);
        let status_line = text.lines().next().unwrap_or_default().to_string();
        assert!(
            status_line.starts_with("HTTP/1.1 413"),
            "expected HTTP/1.1 413, got: {status_line:?} (body_len={})",
            resp.len()
        );
    };

    // 1. Burst >DefaultBodyLimit (3 MiB > 2 MiB default) before reading response.
    {
        let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        let total = 3 * 1024 * 1024;
        let head = format!(
            "POST /api/v1/buckets HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer f011-tok\r\nContent-Type: application/json\r\nContent-Length: {total}\r\n\r\n"
        );
        sock.write_all(head.as_bytes()).await.unwrap();
        let payload = vec![b' '; total];
        sock.write_all(&payload)
            .await
            .expect("burst oversized body write must not hit BrokenPipe/ECONNRESET");
        sock.flush().await.unwrap();
        read_http_response(sock).await;
    }

    // 2. Paced chunked >DefaultBodyLimit (48 x 64 KiB = 3 MiB > 2 MiB default).
    {
        let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST /api/v1/buckets HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer f011-tok\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n"
        );
        sock.write_all(head.as_bytes()).await.unwrap();
        let chunk_data = vec![b' '; 64 * 1024];
        let chunk_hdr = format!("{:x}\r\n", chunk_data.len());
        for i in 0..48 {
            sock.write_all(chunk_hdr.as_bytes())
                .await
                .unwrap_or_else(|e| panic!("chunk {i} header write failed: {e}"));
            sock.write_all(&chunk_data)
                .await
                .unwrap_or_else(|e| panic!("chunk {i} data write failed: {e}"));
            sock.write_all(b"\r\n")
                .await
                .unwrap_or_else(|e| panic!("chunk {i} trailer write failed: {e}"));
            if i % 8 == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        sock.write_all(b"0\r\n\r\n")
            .await
            .expect("terminating chunk write must not hit BrokenPipe/ECONNRESET");
        sock.flush().await.unwrap();
        read_http_response(sock).await;
    }

    // 3. Normal follow-up request still succeeds, and hostile/open socket does not stall shutdown.
    let mut stalled = tokio::net::TcpStream::connect(addr).await.unwrap();
    let total = 3 * 1024 * 1024;
    let head = format!(
        "POST /api/v1/buckets HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer f011-tok\r\nContent-Type: application/json\r\nContent-Length: {total}\r\n\r\n"
    );
    stalled.write_all(head.as_bytes()).await.unwrap();
    stalled
        .write_all(&vec![b' '; 2 * 1024 * 1024 + 4096])
        .await
        .unwrap();
    stalled.flush().await.unwrap();
    // Wait until server sends 413 headers while client intentionally leaves socket open & unfinished.
    let mut probe_buf = [0u8; 256];
    let n = tokio::time::timeout(Duration::from_secs(2), stalled.read(&mut probe_buf))
        .await
        .expect("413 response arrived promptly")
        .unwrap();
    assert!(
        String::from_utf8_lossy(&probe_buf[..n]).starts_with("HTTP/1.1 413"),
        "expected early 413 while body incomplete"
    );

    let mut livez = tokio::net::TcpStream::connect(addr).await.unwrap();
    livez
        .write_all(
            format!("GET /livez HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    let mut livez_resp = Vec::new();
    livez.read_to_end(&mut livez_resp).await.unwrap();
    assert!(String::from_utf8_lossy(&livez_resp).starts_with("HTTP/1.1 200"));

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(1), server_task)
        .await
        .expect("graceful shutdown must not hang on lingering socket")
        .unwrap();
    drop(stalled);
}

#[tokio::test]
async fn lingering_tcp_stream_enforces_byte_and_idle_caps() {
    use crate::{LingerConfig, LingeringTcpStream};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Semaphore;
    use tokio_util::sync::CancellationToken;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cancel = CancellationToken::new();
    let slots = Arc::new(Semaphore::new(4));

    // 1. Byte cap stops draining after max_drain_bytes even if client keeps flooding.
    let cancel1 = cancel.clone();
    let slots1 = Arc::clone(&slots);
    let srv1 = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut lingering = LingeringTcpStream::new(
            stream,
            cancel1,
            slots1,
            LingerConfig {
                max_drain_bytes: 128 * 1024,
                idle_timeout: Duration::from_secs(2),
                max_duration: Duration::from_secs(2),
            },
        );
        lingering.write_all(b"HTTP/1.1 413\r\n\r\n").await.unwrap();
        lingering.flush().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), lingering.shutdown())
            .await
            .expect("byte cap must bound linger")
            .unwrap();
    });
    let mut cli1 = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut head = [0u8; 64];
    let n = cli1.read(&mut head).await.unwrap();
    assert_eq!(&head[..n], b"HTTP/1.1 413\r\n\r\n");
    let big = vec![b'x'; 512 * 1024];
    let _ = cli1.write_all(&big).await;
    srv1.await.unwrap();
    drop(cli1);

    // 2. Idle timeout stops lingering when client stops sending without closing.
    let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let cancel2 = cancel.clone();
    let slots2 = Arc::clone(&slots);
    let srv2 = tokio::spawn(async move {
        let (stream, _) = listener2.accept().await.unwrap();
        let mut lingering = LingeringTcpStream::new(
            stream,
            cancel2,
            slots2,
            LingerConfig {
                max_drain_bytes: 1024 * 1024,
                idle_timeout: Duration::from_millis(50),
                max_duration: Duration::from_secs(2),
            },
        );
        lingering.write_all(b"HTTP/1.1 413\r\n\r\n").await.unwrap();
        lingering.flush().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), lingering.shutdown())
            .await
            .expect("idle timeout must bound linger")
            .unwrap();
    });
    let mut cli2 = tokio::net::TcpStream::connect(addr2).await.unwrap();
    let mut resp2 = Vec::new();
    cli2.read_to_end(&mut resp2).await.unwrap();
    assert_eq!(resp2, b"HTTP/1.1 413\r\n\r\n");
    srv2.await.unwrap();
}

#[tokio::test]
async fn f005_health_probes_exempt_from_auth_ban_and_missing_creds_do_not_lockout() {
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("good-tok")),
                auth_max_failures: 3,
                auth_ban_secs: 120,
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let shared_ip = SocketAddr::from(([198, 51, 100, 42], 51234));

    // 1. Repeated unauthenticated requests with NO credential presented must return 401
    //    and MUST NOT trigger an IP lockout.
    for _ in 0..12 {
        let mut req = Request::builder()
            .uri("/api/v1/status")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(shared_ip));
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let mut valid_after_unauth = Request::builder()
        .uri("/api/v1/status")
        .header(header::AUTHORIZATION, "Bearer good-tok")
        .body(Body::empty())
        .unwrap();
    valid_after_unauth
        .extensions_mut()
        .insert(ConnectInfo(shared_ip));
    assert_eq!(
        app.clone()
            .oneshot(valid_after_unauth)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // 2. Repeated invalid credentials still lock out API routes with 429, while
    //    /livez, /readyz, and /healthz (GET/HEAD) remain 200 OK.
    for _ in 0..3 {
        let mut bad = Request::builder()
            .uri("/api/v1/status")
            .header(header::AUTHORIZATION, "Bearer wrong-tok")
            .body(Body::empty())
            .unwrap();
        bad.extensions_mut().insert(ConnectInfo(shared_ip));
        assert_eq!(
            app.clone().oneshot(bad).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let mut api_banned = Request::builder()
        .uri("/api/v1/status")
        .header(header::AUTHORIZATION, "Bearer good-tok")
        .body(Body::empty())
        .unwrap();
    api_banned.extensions_mut().insert(ConnectInfo(shared_ip));
    assert_eq!(
        app.clone().oneshot(api_banned).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    for method in ["GET", "HEAD"] {
        for probe in ["/livez", "/readyz", "/healthz"] {
            let mut req = Request::builder()
                .method(method)
                .uri(probe)
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(shared_ip));
            assert_eq!(
                app.clone().oneshot(req).await.unwrap().status(),
                StatusCode::OK,
                "{method} {probe} must remain 200 while IP is banned"
            );
        }
    }

    // 3. Body-based login brute force without Authorization header still locks out.
    struct FailingLoginControl;
    #[async_trait]
    impl ControlPlane for FailingLoginControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_authenticate_local(
            &self,
            _username: &str,
            _password: &str,
        ) -> Result<Value> {
            Err(MonarrError::Policy("invalid credentials".into()))
        }
    }
    let login_app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("good-tok")),
                auth_max_failures: 3,
                auth_ban_secs: 120,
                ..Default::default()
            },
            control: Arc::new(FailingLoginControl),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let login_ip = SocketAddr::from(([198, 51, 100, 43], 51235));
    for _ in 0..3 {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"username":"admin","password":"wrong"}"#))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(login_ip));
        assert_eq!(
            login_app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let mut login_banned = Request::builder()
        .method("POST")
        .uri("/api/v1/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"username":"admin","password":"wrong"}"#))
        .unwrap();
    login_banned.extensions_mut().insert(ConnectInfo(login_ip));
    assert_eq!(
        login_app.oneshot(login_banned).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn f014_module_toggle_checks_auth_before_json_deserialization() {
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("secret-tok")),
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    for body in ["", r#"{"__bad__":1}"#, "{not-json"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/modules/indexers/toggle")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "unauthenticated toggle with body {body:?} must return 401"
        );
    }
    let bad_authed = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/modules/indexers/toggle")
                .header(header::AUTHORIZATION, "Bearer secret-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"__bad__":1}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_authed.status(), StatusCode::BAD_REQUEST);
}

#[test]
fn f007_duplicate_catalog_item_policy_error_maps_to_conflict() {
    let err = MonarrError::Policy("duplicate catalog item: 'Dune' already exists (id=1)".into());
    assert_eq!(crate::middleware::err_status(&err), StatusCode::CONFLICT);
    let other = MonarrError::Policy("forbidden".into());
    assert_eq!(crate::middleware::err_status(&other), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn wave_b_core_web_security_csp_pwa_and_scoring_explain_regressions() {
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("secret-tok")),
                auth_bypass_local_lan: false,
                ..Default::default()
            },
            control: Arc::new(TestControl::with_cfg(MonarrConfig::default())),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // WEB-P1-01: Unauthenticated malformed JSON / wrong Content-Type returns 401 before extractors.
    for (uri, ct, body) in [
        ("/api/v1/config", "application/json", "{not-json"),
        ("/api/v1/transfers", "text/plain", "nope"),
        ("/api/v1/config", "text/plain", "nope"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::CONTENT_TYPE, ct)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{uri} ({ct}) must fail auth before extractor deserialization"
        );
    }

    // WEB-P1-05 / UI-21: Strict CSP removes 'unsafe-inline' from style-src; oauth-callback.css is served.
    assert!(!crate::middleware::CONTENT_SECURITY_POLICY_VALUE.contains("'unsafe-inline'"));
    assert!(crate::middleware::CONTENT_SECURITY_POLICY_VALUE.contains("style-src 'self'"));
    let css_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/oauth-callback.css")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(css_resp.status(), StatusCode::OK);
    assert!(css_resp.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .contains("text/css"));

    // AS-76: Unauthenticated YouTube OAuth error callback without valid state returns 400 and omits script.
    let spoof_cb = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/youtube/oauth/callback?error=access_denied&error_description=SPOOF")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(spoof_cb.status(), StatusCode::BAD_REQUEST);
    let spoof_html = String::from_utf8_lossy(
        &axum::body::to_bytes(spoof_cb.into_body(), 65536)
            .await
            .unwrap(),
    )
    .to_string();
    assert!(!spoof_html.contains("oauth-callback.js"));
    assert!(!spoof_html.contains("<style"));
    assert!(!spoof_html.contains("SPOOF"));

    // UI-28: /requests PWA manifest scope isolation, PNG icons, and service worker headers.
    let req_manifest = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/requests/manifest.webmanifest")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(req_manifest.status(), StatusCode::OK);
    let mf: Value = serde_json::from_slice(
        &axum::body::to_bytes(req_manifest.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(mf["scope"], "/requests");
    assert_eq!(mf["start_url"], "/requests");
    for icon_uri in [
        "/requests/icon-192.png",
        "/requests/icon-512.png",
        "/requests/apple-touch-icon.png",
    ] {
        let icon_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(icon_uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(icon_resp.status(), StatusCode::OK);
        assert_eq!(icon_resp.headers()[header::CONTENT_TYPE], "image/png");
    }
    let sw_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/requests/sw.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sw_resp.status(), StatusCode::OK);
    assert_eq!(sw_resp.headers()["service-worker-allowed"], "/requests");

    // UI-29: Unversioned assets omit 'immutable'; mismatched ?v= omits 'immutable'.
    for uri in [
        "/assets/monarr-ui.css",
        "/assets/monarr-ui.css?v=wrong-etag",
    ] {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cc = resp.headers()[header::CACHE_CONTROL].to_str().unwrap();
        assert!(
            !cc.contains("immutable"),
            "{uri} must not be immutable: {cc}"
        );
    }

    // WEB-P1-08 & COMPAT-P1-02: Redact secrets in json_err, preserve prose in Torznab XML.
    let err_resp = crate::middleware::json_err(
        StatusCode::BAD_GATEWAY,
        "fetch failed https://idx.example/api?apikey=TOPSECRET123",
    );
    let err_body = String::from_utf8_lossy(
        &axum::body::to_bytes(err_resp.into_body(), 16384)
            .await
            .unwrap(),
    )
    .to_string();
    assert!(!err_body.contains("TOPSECRET123"));
    let t_resp = crate::middleware::torznab_xml_unavailable_response(&MonarrError::ModuleDisabled(
        monarr_core::ModuleId::Indexers,
    ));
    let t_body = String::from_utf8_lossy(
        &axum::body::to_bytes(t_resp.into_body(), 16384)
            .await
            .unwrap(),
    )
    .to_string();
    assert!(!t_body.contains("[REDACTED_URL]"));
    assert!(t_body.to_ascii_lowercase().contains("indexers"));

    // WEB-P2-01: derive_web_principal ignores unrelated sibling cookies.
    let cfg = WebConfig {
        auth_token: None,
        ..Default::default()
    };
    let mut h1 = HeaderMap::new();
    h1.insert(
        crate::auth::INTERNAL_SESSION_AUTH_HEADER,
        header::HeaderValue::from_str(crate::auth::SESSION_AUTH_NONCE.as_str()).unwrap(),
    );
    h1.insert(
        header::COOKIE,
        header::HeaderValue::from_static("monarr_session=sess123; monarr_play=old"),
    );
    let mut h2 = h1.clone();
    h2.insert(
        header::COOKIE,
        header::HeaderValue::from_static("monarr_session=sess123; monarr_play=new"),
    );
    assert_eq!(
        crate::handlers_transfers::derive_web_principal(&cfg, &h1),
        crate::handlers_transfers::derive_web_principal(&cfg, &h2)
    );

    // WEB-P2-02: api_tv_alerts_clear rejects '.' / '..' / 'a..b'.
    for bad in ["..", "a..b"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/tv-alerts/{bad}/clear"))
                    .header(header::AUTHORIZATION, "Bearer secret-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "bad id {bad:?}");
    }

    // WEB-P2-05: Malformed IPv6 Host header [::1]evil.com is rejected.
    let mut bad_host = Request::builder()
        .uri("/api/v1/health")
        .header(header::HOST, "[::1]evil.com")
        .body(Body::empty())
        .unwrap();
    bad_host
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
    let bh_resp = app.clone().oneshot(bad_host).await.unwrap();
    assert_eq!(bh_resp.status(), StatusCode::FORBIDDEN);

    // AS-43: /api/v1/scoring/explain supports Music/Books/Comics/Manga via Catalog context.
    let explain = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/scoring/explain?kind=music&profile=lossless-flac&title=Pink+Floyd+-+Dark+Side+FLAC")
                .header(header::AUTHORIZATION, "Bearer secret-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(explain.status(), StatusCode::OK);
    let ej: Value = serde_json::from_slice(
        &axum::body::to_bytes(explain.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ej["simulation"]["kind"], "music");
    assert_eq!(ej["simulation"]["format"], "flac");
    assert_eq!(ej["decision"]["approved"], true);
}

#[tokio::test]
async fn slice1_release_hardening_proxy_guard_host_ip_csrf_bind_results_scrub_and_502_sanitization()
{
    use crate::validate_web_bind_security_with_users;

    // 1. Default WebConfig disables HTTP /mcp by default; user-backed 0.0.0.0 bind is permitted only with enabled admin user.
    assert!(!WebConfig::default().enable_mcp_http);
    let non_loop_no_tok = WebConfig {
        bind_addr: "0.0.0.0:8787".into(),
        auth_token: None,
        allow_unauthenticated_non_loopback: false,
        ..Default::default()
    };
    assert!(validate_web_bind_security_with_users(&non_loop_no_tok, false).is_err());
    assert!(validate_web_bind_security_with_users(&non_loop_no_tok, true).is_ok());

    // 2. Zero-user loopback admin & compat/MCP gates fail closed on all 7 proxy headers, non-loopback peers, and trusted_proxy_hops > 0.
    let mut base_cfg = MonarrConfig::default();
    base_cfg.modules.requests = true;
    base_cfg.web.auth_token = None;
    base_cfg.web.enable_mcp_http = true;
    base_cfg.mcp.enable_http = true;
    base_cfg.web.enable_sonarr_compat = true;
    base_cfg.web.enable_seerr_compat = true;
    let ctrl = Arc::new(TestControl::with_cfg(base_cfg.clone()));
    let mcp: Arc<dyn McpHttpBridge> = Arc::new(McpServer::with_config(
        Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
        base_cfg.mcp.clone(),
    ));
    let app = build_router(
        WebAppState {
            cfg: base_cfg.web.clone(),
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: Some(Arc::clone(&mcp)),
            events: EventBus::default(),
        },
        None,
    );

    // Direct loopback without proxy headers -> 200 OK on /api/v1/config and /mcp.
    let mut direct_cfg_req = Request::builder()
        .uri("/api/v1/config")
        .header(header::HOST, "127.0.0.1:8787")
        .body(Body::empty())
        .unwrap();
    direct_cfg_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41000))));
    assert_eq!(
        app.clone().oneshot(direct_cfg_req).await.unwrap().status(),
        StatusCode::OK
    );

    let mut direct_mcp_req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "127.0.0.1:8787")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        ))
        .unwrap();
    direct_mcp_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41001))));
    assert_eq!(
        app.clone().oneshot(direct_mcp_req).await.unwrap().status(),
        StatusCode::OK
    );

    for (proxy_hdr, proxy_val) in [
        ("forwarded", "for=203.0.113.9;proto=https"),
        ("x-forwarded-for", "203.0.113.9"),
        ("x-real-ip", "203.0.113.9"),
        ("cf-connecting-ip", "203.0.113.9"),
        ("true-client-ip", "203.0.113.9"),
        ("x-forwarded-host", "monarr.example.com"),
        ("x-forwarded-proto", "https"),
    ] {
        for (method, uri, body_str) in [
            ("GET", "/api/v1/config", ""),
            ("GET", "/prowlarr/api/v1/indexer", ""),
            ("GET", "/sonarr/api/v3/system/status", ""),
            ("GET", "/seerr/api/v1/request", ""),
            (
                "POST",
                "/mcp",
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
            ),
        ] {
            let mut req = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::HOST, "127.0.0.1:8787")
                .header(proxy_hdr, proxy_val)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body_str))
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41002))));
            let status = app.clone().oneshot(req).await.unwrap().status();
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "proxied zero-user request ({proxy_hdr}) to {method} {uri} must fail closed 401"
            );
        }
    }

    // Non-loopback peer IP also fails closed across /api/v1/config, compat shims, and /mcp.
    for (method, uri, body_str) in [
        ("GET", "/api/v1/config", ""),
        ("GET", "/prowlarr/api/v1/indexer", ""),
        ("GET", "/sonarr/api/v3/system/status", ""),
        ("GET", "/seerr/api/v1/request", ""),
        (
            "POST",
            "/mcp",
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        ),
    ] {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:8787")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body_str))
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 99], 41009))));
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED,
            "non-loopback zero-user request to {method} {uri} must fail closed 401"
        );
    }

    // trusted_proxy_hops > 0 without proxy headers must also disable zero-user implicit loopback admin.
    let mut hops_cfg = base_cfg.web.clone();
    hops_cfg.trusted_proxy_hops = 1;
    let app_hops = build_router(
        WebAppState {
            cfg: hops_cfg,
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: Some(Arc::clone(&mcp)),
            events: EventBus::default(),
        },
        None,
    );
    let mut hops_req = Request::builder()
        .uri("/api/v1/config")
        .header(header::HOST, "127.0.0.1:8787")
        .body(Body::empty())
        .unwrap();
    hops_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41003))));
    assert_eq!(
        app_hops.oneshot(hops_req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // 3. IP-literal Host allowlisting permits loopback/RFC1918/link-local/CGNAT/ULA and blocks unlisted public IPs.
    for allowed_ip_host in [
        "127.0.0.1:8787",
        "[::1]:8787",
        "192.168.1.50:8787",
        "10.0.0.8:8787",
        "169.254.10.20:8787",
        "100.64.10.20:8787",
        "100.127.255.254:8787",
        "[fd12:3456:789a::1]:8787",
        "[fe80::1]:8787",
    ] {
        let mut req = Request::builder()
            .uri("/healthz")
            .header(header::HOST, allowed_ip_host)
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41004))));
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::OK,
            "private/local/CGNAT/ULA IP Host '{allowed_ip_host}' should be permitted"
        );
    }

    for public_ip_host in [
        "203.0.113.10:8787",
        "100.128.0.1:8787",
        "[2001:db8::1]:8787",
    ] {
        let mut req = Request::builder()
            .uri("/healthz")
            .header(header::HOST, public_ip_host)
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41005))));
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::FORBIDDEN,
            "unlisted public IP Host '{public_ip_host}' must be blocked by DNS-rebinding guard"
        );
    }

    let mut allowlisted_pub_cfg = base_cfg.web.clone();
    allowlisted_pub_cfg.allowed_hosts = vec!["203.0.113.10".into(), "2001:db8::1".into()];
    let app_pub_ok = build_router(
        WebAppState {
            cfg: allowlisted_pub_cfg,
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    for explicit_pub in ["203.0.113.10:8787", "[2001:db8::1]:8787"] {
        let resp = app_pub_ok
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .header(header::HOST, explicit_pub)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    // 4. Cookie-authenticated state-mutating requests & WS upgrades reject Sec-Fetch-Site: cross-site and missing/mismatched Origin.
    for bad_req in [
        Request::builder()
            .method("POST")
            .uri("/api/v1/auth/logout")
            .header(header::HOST, "127.0.0.1:8787")
            .header(header::COOKIE, "monarr_session=sess-1")
            .header("sec-fetch-site", "cross-site")
            .header(header::ORIGIN, "http://127.0.0.1:8787")
            .body(Body::empty())
            .unwrap(),
        Request::builder()
            .method("POST")
            .uri("/api/v1/auth/logout")
            .header(header::HOST, "127.0.0.1:8787")
            .header(header::COOKIE, "monarr_session=sess-1")
            .body(Body::empty())
            .unwrap(),
        Request::builder()
            .method("POST")
            .uri("/api/v1/auth/logout")
            .header(header::HOST, "127.0.0.1:8787")
            .header(header::COOKIE, "monarr_session=sess-1")
            .header(header::ORIGIN, "http://127.0.0.1:9090")
            .body(Body::empty())
            .unwrap(),
        Request::builder()
            .method("GET")
            .uri("/api/v1/ws")
            .header(header::HOST, "127.0.0.1:8787")
            .header(header::UPGRADE, "websocket")
            .header(header::COOKIE, "monarr_session=sess-1")
            .body(Body::empty())
            .unwrap(),
    ] {
        assert_eq!(
            app.clone().oneshot(bad_req).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    // 5. scope_requests_feed_for_principal scrubs "results" wrapper arrays symmetrically with "requests" and "items".
    let requester = auth::AuthPrincipal {
        kind: "session".into(),
        user_id: Some("u-alice".into()),
        username: "alice".into(),
        role: "requester".into(),
        is_admin: false,
        movie_quota_limit: None,
        tv_quota_limit: None,
        raw_user: None,
    };
    let mut feed = json!({
        "results": [
            {
                "id": "r-bob",
                "user_id": "u-bob",
                "email": "bob@example.com",
                "requested_by": "bob@example.com",
                "user": { "id": "u-bob", "email": "bob@example.com", "plex_id": "99" }
            },
            {
                "id": "r-alice",
                "user_id": "u-alice",
                "email": "alice@example.com",
                "requested_by": "alice"
            }
        ]
    });
    let st_scrub = WebAppState {
        cfg: base_cfg.web.clone(),
        control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
        mcp: None,
        events: EventBus::default(),
    };
    auth::scope_requests_feed_for_principal(&st_scrub, &mut feed, Some(&requester)).await;
    assert!(feed["results"][0].get("user_id").is_none());
    assert!(feed["results"][0].get("email").is_none());
    assert_eq!(feed["results"][0]["requested_by"], "member");
    assert!(feed["results"][0]["user"].get("email").is_none());
    assert_eq!(feed["results"][1]["user_id"], "u-alice");

    // 6. Sidecar proxy 502 responses never interpolate raw reqwest URL/IP/port errors.
    let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    let target_url = format!("http://127.0.0.1:{closed_port}/v1/chat");
    let (post_status, post_body) =
        proxy_json_post_with_auth(target_url, json!({"q": "ping"}), 2, None).await;
    assert_eq!(post_status, StatusCode::BAD_GATEWAY);
    let post_text = post_body.to_string();
    assert!(
        !post_text.contains("127.0.0.1"),
        "leaked IP in 502: {post_text}"
    );
    assert!(
        !post_text.contains(&closed_port.to_string()),
        "leaked port in 502: {post_text}"
    );
    assert_eq!(post_body["error"], "upstream sidecar unreachable");
}

#[tokio::test]
async fn plex_drift_remediation_routes_require_auth_and_invalidate_cache() {
    use std::sync::atomic::AtomicUsize;

    struct DriftActionControl {
        drift_calls: AtomicUsize,
        actions: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ControlPlane for DriftActionControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::ModuleDisabled(id))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn plex_drift(&self) -> Result<Value> {
            let n = self.drift_calls.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(json!({ "call": n, "counts": { "unmatched_in_plex": 0, "ignored": 0 } }))
        }
        async fn plex_item_matches(
            &self,
            rating_key: &str,
            title: Option<&str>,
            year: Option<u16>,
            _agent: Option<&str>,
        ) -> Result<Value> {
            self.actions
                .lock()
                .unwrap()
                .push(format!("matches:{rating_key}:{:?}:{:?}", title, year));
            Ok(json!({ "rating_key": rating_key, "candidates": [] }))
        }
        async fn plex_item_match_apply(&self, rating_key: &str, req: Value) -> Result<Value> {
            self.actions
                .lock()
                .unwrap()
                .push(format!("match:{rating_key}:{}", req["guid"]));
            Ok(json!({ "ok": true, "rating_key": rating_key }))
        }
        async fn plex_item_refresh(&self, rating_key: &str) -> Result<Value> {
            self.actions
                .lock()
                .unwrap()
                .push(format!("refresh:{rating_key}"));
            Ok(json!({ "ok": true, "rating_key": rating_key }))
        }
        async fn plex_drift_link(&self, req: Value) -> Result<Value> {
            self.actions
                .lock()
                .unwrap()
                .push(format!("link:{}", req["rating_key"]));
            Ok(json!({ "ok": true }))
        }
        async fn plex_drift_ignore(&self, req: Value) -> Result<Value> {
            self.actions
                .lock()
                .unwrap()
                .push(format!("ignore:{}", req["key"]));
            Ok(json!({ "ok": true }))
        }
        async fn plex_section_empty_trash(&self, section_key: &str) -> Result<Value> {
            self.actions
                .lock()
                .unwrap()
                .push(format!("trash:{section_key}"));
            Ok(json!({ "ok": true, "section_key": section_key }))
        }
    }

    let control = Arc::new(DriftActionControl {
        drift_calls: AtomicUsize::new(0),
        actions: std::sync::Mutex::new(Vec::new()),
    });
    let app = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("drift-secret")),
                ..Default::default()
            },
            control: control.clone(),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // Every new route fails closed without auth.
    for (method, uri) in [
        ("GET", "/api/v1/plex/items/42/matches"),
        ("POST", "/api/v1/plex/items/42/match"),
        ("POST", "/api/v1/plex/items/42/refresh"),
        ("POST", "/api/v1/plex/drift/link"),
        ("POST", "/api/v1/plex/drift/ignore"),
        ("POST", "/api/v1/plex/sections/6/empty-trash"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
    }

    // Prime drift cache.
    let r0 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/plex/drift")
                .header(header::AUTHORIZATION, "Bearer drift-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r0.status(), StatusCode::OK);
    assert_eq!(control.drift_calls.load(Ordering::Relaxed), 1);

    // GET matches works with query params without invalidating cache.
    let rm = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/plex/items/42/matches?title=Blippi&year=2022")
                .header(header::AUTHORIZATION, "Bearer drift-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rm.status(), StatusCode::OK);

    // Each mutation hits ControlPlane and invalidates drift cache.
    let mut expected_calls = 1usize;
    for (uri, body) in [
        (
            "/api/v1/plex/items/42/match",
            r#"{"guid":"plex://show/1","name":"Blippi","year":2022}"#,
        ),
        ("/api/v1/plex/items/42/refresh", "{}"),
        (
            "/api/v1/plex/drift/link",
            r#"{"rating_key":"42","catalog_item_id":"sonarr:50","accept_local_agent":true}"#,
        ),
        (
            "/api/v1/plex/drift/ignore",
            r#"{"key":"plex:99","ignore":true,"note":"DVR"}"#,
        ),
        ("/api/v1/plex/sections/6/empty-trash", "{}"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer drift-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");

        let rd = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/drift")
                    .header(header::AUTHORIZATION, "Bearer drift-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rd.status(), StatusCode::OK);
        expected_calls += 1;
        assert_eq!(
            control.drift_calls.load(Ordering::Relaxed),
            expected_calls,
            "cache not invalidated after {uri}"
        );
    }

    let acts = control.actions.lock().unwrap().clone();
    assert_eq!(acts.len(), 6);
    assert!(acts[0].starts_with("matches:42:Some(\"Blippi\"):Some(2022)"));
    assert!(acts[1].starts_with("match:42:"));
    assert_eq!(acts[2], "refresh:42");
    assert_eq!(acts[3], "link:\"42\"");
    assert_eq!(acts[4], "ignore:\"plex:99\"");
    assert_eq!(acts[5], "trash:6");
}
