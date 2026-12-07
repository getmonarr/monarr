use crate::config::{
    host_matches_domain, normalize_blocked_host, CapMailConfig, StandaloneBtConfig,
};
use async_trait::async_trait;
use chrono::Utc;
use monarr_bt::metainfo::TorrentMetainfo;
use monarr_bt::policy::{check_tracker_policy, check_tracker_url_policy};
use monarr_bt::queue::QueuePriorityOp;
use monarr_bt::resume::validate_info_hash_hex;
use monarr_bt::storage_io::ensure_no_symlink_escape;
use monarr_bt::NativeBtEngine;
use monarr_core::config::PrivateTrackerMode;
use monarr_core::{
    AddTransferRequest, DeletePolicy, EventBus, Module, ModuleDescriptor, ModuleId, MonarrError,
    Result, TransferAction, TransferBackend, TransferBackendKind, TransferFilePriority,
    TransferInfo, TransferSource, TransferTuningPatch,
};
use monarr_db::Database;
use monarr_kernel::{ControlPlane, ModuleRegistry};
use monarr_storage::StorageEngine;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// Lightweight module lifecycle marker for MCP in standalone mode (avoids `Arc` cycles with `McpServer`).
struct McpLifecycleModule;

#[async_trait]
impl Module for McpLifecycleModule {
    fn id(&self) -> ModuleId {
        ModuleId::Mcp
    }

    fn display_name(&self) -> &'static str {
        "Native MCP Server"
    }

    fn description(&self) -> &'static str {
        "Model Context Protocol server (stdio + Streamable HTTP) for standalone private-tracker BT control"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!("standalone MCP lifecycle marker active");
        cancel.cancelled().await;
        Ok(())
    }
}

/// Standalone `ControlPlane` backed directly by `NativeBtEngine`, `Database`, and `StandaloneBtConfig`.
pub struct StandaloneBtControlPlane {
    pub config: Arc<RwLock<StandaloneBtConfig>>,
    pub capmail_cfg: Arc<std::sync::RwLock<CapMailConfig>>,
    pub bt: NativeBtEngine,
    pub db: Database,
    pub events: EventBus,
    pub registry: ModuleRegistry,
}

impl StandaloneBtControlPlane {
    pub async fn new(
        mut cfg: StandaloneBtConfig,
        db: Database,
        storage: StorageEngine,
        events: EventBus,
        root_cancel: CancellationToken,
    ) -> Result<Arc<Self>> {
        cfg.validate()?;
        let capmail_cfg = Arc::new(std::sync::RwLock::new(cfg.capmail.clone()));
        let bt = NativeBtEngine::new(cfg.bt.clone(), db.clone(), storage.clone(), events.clone())?;
        let registry = ModuleRegistry::new(events.clone(), root_cancel);
        registry.register(Arc::new(bt.clone()), true).await;
        registry.register(Arc::new(McpLifecycleModule), true).await;

        Ok(Arc::new(Self {
            config: Arc::new(RwLock::new(cfg)),
            capmail_cfg,
            bt,
            db,
            events,
            registry,
        }))
    }

    pub fn require_bt_enabled(&self) -> Result<()> {
        self.registry.require_enabled(ModuleId::BtNative)
    }

    async fn check_not_blocklisted(&self, info_hash: &str) -> Result<()> {
        let key = format!("bt:blocklist:{}", info_hash.to_ascii_lowercase());
        if self.db.get_kv(&key).await.ok().flatten().is_some() {
            return Err(MonarrError::Policy(format!(
                "transfer '{info_hash}' is blocklisted and cannot be re-added"
            )));
        }
        Ok(())
    }
}

fn ensure_standalone_module(id: ModuleId) -> Result<()> {
    match id {
        ModuleId::BtNative | ModuleId::Mcp => Ok(()),
        other => Err(MonarrError::ModuleNotCompiled(other)),
    }
}

fn is_strict_whitelist_domain_entry(raw: &str) -> bool {
    monarr_bt::policy::STRICT_WHITELIST_TRACKER_DOMAINS
        .iter()
        .any(|restricted| host_matches_domain(raw, restricted))
}

/// Validate a tracker or remote `.torrent` download URL against both `[daemon].blocked_trackers`
/// and `monarr_bt::policy::check_tracker_url_policy`.
pub fn check_tracker_and_daemon_url_policy(raw_url: &str, cfg: &StandaloneBtConfig) -> Result<()> {
    check_blocked_trackers_urls(&[raw_url.to_string()], &cfg.daemon.blocked_trackers)?;
    check_tracker_url_policy(raw_url, &cfg.bt)
}

fn check_blocked_trackers_urls(urls: &[String], blocked_trackers: &[String]) -> Result<()> {
    if blocked_trackers.is_empty() {
        return Ok(());
    }
    for raw in urls {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let host_opt = url::Url::parse(trimmed)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string));
        let candidate = host_opt.as_deref().unwrap_or(trimmed);
        for blocked in blocked_trackers {
            let norm = normalize_blocked_host(blocked);
            if !norm.is_empty() && host_matches_domain(candidate, &norm) {
                return Err(MonarrError::Policy(format!(
                    "tracker host '{candidate}' is blocked by [daemon].blocked_trackers ('{norm}')"
                )));
            }
        }
    }
    Ok(())
}

fn validate_config_patch_policy(
    current: &StandaloneBtConfig,
    candidate: &mut StandaloneBtConfig,
    patch: &Value,
) -> Result<()> {
    if current.daemon.deployment_mode != candidate.daemon.deployment_mode
        || patch.pointer("/daemon/deployment_mode").is_some_and(|v| {
            v.as_str()
                .is_none_or(|s| s != current.daemon.deployment_mode.as_str())
        })
    {
        return Err(MonarrError::Policy(
            "cannot change daemon.deployment_mode via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    let mcp_tok_changed = candidate.mcp.auth_token.as_ref().map(|s| s.expose_secret())
        != current.mcp.auth_token.as_ref().map(|s| s.expose_secret());
    let mcp_tok_probed = patch
        .pointer("/mcp/auth_token")
        .is_some_and(|v| v.as_str() != Some("[REDACTED]"));
    if mcp_tok_changed || mcp_tok_probed {
        return Err(MonarrError::Policy(
            "cannot modify, clear, or probe mcp.auth_token via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if current.mcp.fence_untrusted_data
        && (!candidate.mcp.fence_untrusted_data
            || patch
                .pointer("/mcp/fence_untrusted_data")
                .and_then(Value::as_bool)
                == Some(false))
    {
        return Err(MonarrError::Policy(
            "cannot weaken mcp.fence_untrusted_data from true to false via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if candidate.mcp.http_path != current.mcp.http_path
        || patch
            .pointer("/mcp/http_path")
            .is_some_and(|v| v.as_str() != Some(current.mcp.http_path.as_str()))
    {
        return Err(MonarrError::Policy(
            "cannot modify mcp.http_path via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if current.mcp.read_only && !candidate.mcp.read_only {
        return Err(MonarrError::Policy(
            "cannot weaken mcp.read_only from true to false via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if current.mcp.require_explicit_confirm_for_destructive
        && !candidate.mcp.require_explicit_confirm_for_destructive
    {
        return Err(MonarrError::Policy(
            "cannot weaken mcp.require_explicit_confirm_for_destructive from true to false via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if current.daemon.require_private_torrents && !candidate.daemon.require_private_torrents {
        return Err(MonarrError::Policy(
            "cannot weaken daemon.require_private_torrents from true to false via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if current.bt.require_private_torrents
        && (!candidate.bt.require_private_torrents
            || patch
                .pointer("/bt/require_private_torrents")
                .and_then(Value::as_bool)
                == Some(false))
    {
        return Err(MonarrError::Policy(
            "cannot weaken bt.require_private_torrents from true to false via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if current.bt.use_default_strict_whitelist && !candidate.bt.use_default_strict_whitelist {
        return Err(MonarrError::Policy(
            "cannot weaken bt.use_default_strict_whitelist from true to false via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }

    let candidate_blocked: Vec<String> = candidate
        .daemon
        .blocked_trackers
        .iter()
        .map(|s| normalize_blocked_host(s))
        .filter(|s| !s.is_empty())
        .collect();
    for existing in &current.daemon.blocked_trackers {
        let norm = normalize_blocked_host(existing);
        if !norm.is_empty() && !candidate_blocked.iter().any(|c| c == &norm) {
            return Err(MonarrError::Policy(format!(
                "cannot remove '{norm}' from daemon.blocked_trackers via runtime config patch; edit monarr-bt.toml directly and restart"
            )));
        }
    }

    let candidate_bt_blocked: Vec<String> = candidate
        .bt
        .blocked_trackers
        .iter()
        .map(|s| normalize_blocked_host(s))
        .filter(|s| !s.is_empty())
        .collect();
    let patch_bt_blocked: Option<Vec<String>> = patch
        .pointer("/bt/blocked_trackers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(normalize_blocked_host)
                .filter(|s| !s.is_empty())
                .collect()
        });
    for existing in &current.bt.blocked_trackers {
        let norm = normalize_blocked_host(existing);
        if !norm.is_empty()
            && (!candidate_bt_blocked.iter().any(|c| c == &norm)
                || patch_bt_blocked
                    .as_ref()
                    .is_some_and(|list| !list.iter().any(|c| c == &norm)))
        {
            return Err(MonarrError::Policy(format!(
                "cannot remove '{norm}' from bt.blocked_trackers via runtime config patch; edit monarr-bt.toml directly and restart"
            )));
        }
    }

    if let Some(raw_list) = patch
        .pointer("/bt/approved_private_trackers")
        .and_then(Value::as_array)
    {
        for entry in raw_list {
            if let Some(s) = entry.as_str() {
                if is_strict_whitelist_domain_entry(s) {
                    return Err(MonarrError::Policy(format!(
                        "cannot add strict-whitelist tracker '{s}' to bt.approved_private_trackers via runtime config patch; edit monarr-bt.toml directly and restart"
                    )));
                }
            }
        }
    }
    if candidate.bt.approved_private_trackers != current.bt.approved_private_trackers {
        if let Some(strict) = candidate
            .bt
            .approved_private_trackers
            .iter()
            .find(|d| is_strict_whitelist_domain_entry(d))
        {
            return Err(MonarrError::Policy(format!(
                "cannot add strict-whitelist tracker '{strict}' to bt.approved_private_trackers via runtime config patch; edit monarr-bt.toml directly and restart"
            )));
        }
        return Err(MonarrError::Policy(
            "modifying bt.approved_private_trackers via runtime config patch is forbidden; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }

    if current.bt.private_tracker_mode == PrivateTrackerMode::AlwaysStrict
        && candidate.bt.private_tracker_mode != PrivateTrackerMode::AlwaysStrict
    {
        return Err(MonarrError::Policy(
            "cannot weaken bt.private_tracker_mode away from always_strict via runtime config patch"
                .into(),
        ));
    }
    if candidate.bt.enable_dht_public
        || candidate.bt.enable_pex_public
        || candidate.bt.enable_lsd_public
        || candidate.bt.enable_webseeds_public
    {
        return Err(MonarrError::Policy(
            "enabling public discovery flags (DHT/PEX/LSD/WebSeeds) in standalone monarr-bt is forbidden"
                .into(),
        ));
    }

    if patch.pointer("/bt/user_agent").is_some()
        || patch.pointer("/bt/peer_id_prefix").is_some()
        || candidate.bt.user_agent != current.bt.user_agent
        || candidate.bt.peer_id_prefix != current.bt.peer_id_prefix
    {
        return Err(MonarrError::Policy(
            "modifying bt.user_agent or bt.peer_id_prefix via runtime config patch is forbidden; wire identity is compile-time immutable"
                .into(),
        ));
    }

    let qbit_pw_changed = candidate.qbit.password.as_ref().map(|s| s.expose_secret())
        != current.qbit.password.as_ref().map(|s| s.expose_secret());
    let qbit_pw_probed = patch
        .pointer("/qbit/password")
        .is_some_and(|v| v.as_str() != Some("[REDACTED]"));
    if candidate.qbit.enabled != current.qbit.enabled
        || candidate.qbit.username != current.qbit.username
        || candidate.qbit.url_base != current.qbit.url_base
        || qbit_pw_changed
        || qbit_pw_probed
    {
        return Err(MonarrError::Policy(
            "modifying qbit.enabled, qbit.username, qbit.password, or qbit.url_base via runtime config patch is forbidden; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }

    if candidate.daemon.download_roots != current.daemon.download_roots
        || candidate.daemon.http_bind != current.daemon.http_bind
        || candidate.daemon.data_dir != current.daemon.data_dir
    {
        return Err(MonarrError::Policy(
            "cannot modify daemon.download_roots, daemon.http_bind, or daemon.data_dir via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if candidate.bt.resume_dir != current.bt.resume_dir
        || candidate.bt.listen_addr != current.bt.listen_addr
    {
        return Err(MonarrError::Policy(
            "cannot modify bt.resume_dir or bt.listen_addr via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    let proxy_probed = patch.pointer("/bt/proxy_url").is_some_and(|v| {
        v.as_str() != Some("[REDACTED]") && !(v.is_null() && current.bt.proxy_url.is_none())
    });
    if candidate.bt.proxy_url != current.bt.proxy_url || proxy_probed {
        return Err(MonarrError::Policy(
            "cannot modify, clear, or probe bt.proxy_url via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    let iface_probed = patch
        .pointer("/bt/bind_interface")
        .is_some_and(|v| v.as_str() != current.bt.bind_interface.as_deref());
    if candidate.bt.bind_interface != current.bt.bind_interface || iface_probed {
        return Err(MonarrError::Policy(
            "cannot modify or clear bt.bind_interface via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if current.bt.ssrf_mitigation
        && (!candidate.bt.ssrf_mitigation
            || patch
                .pointer("/bt/ssrf_mitigation")
                .and_then(Value::as_bool)
                == Some(false))
    {
        return Err(MonarrError::Policy(
            "cannot weaken bt.ssrf_mitigation from true to false via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if candidate.bt.download_dir != current.bt.download_dir
        || patch.pointer("/bt/download_dir").is_some()
    {
        let roots = candidate.effective_download_roots();
        let resolved = validate_and_resolve_transfer_location(
            &candidate.bt.download_dir.to_string_lossy(),
            &roots,
        )
        .map_err(|e| {
            MonarrError::Policy(format!(
                "cannot set bt.download_dir outside configured download_roots via runtime config patch ({e}); edit monarr-bt.toml directly and restart"
            ))
        })?;
        candidate.bt.download_dir = resolved;
    }

    if current.capmail.enabled
        && (!candidate.capmail.enabled
            || patch.pointer("/capmail/enabled").and_then(Value::as_bool) == Some(false))
    {
        return Err(MonarrError::Policy(
            "cannot weaken capmail.enabled from true to false via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if candidate.capmail.trusted_approvers != current.capmail.trusted_approvers
        || patch.pointer("/capmail/trusted_approvers").is_some()
    {
        return Err(MonarrError::Policy(
            "modifying or clearing capmail.trusted_approvers via runtime config patch is forbidden; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    let cap_tok_changed = candidate
        .capmail
        .muddle_capability_token_json
        .as_ref()
        .map(|s| s.expose_secret())
        != current
            .capmail
            .muddle_capability_token_json
            .as_ref()
            .map(|s| s.expose_secret());
    let cap_tok_probed = patch
        .pointer("/capmail/muddle_capability_token_json")
        .is_some_and(|v| v.as_str() != Some("[REDACTED]"));
    if cap_tok_changed || cap_tok_probed {
        return Err(MonarrError::Policy(
            "cannot modify, clear, or probe capmail.muddle_capability_token_json via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    let cap_pubkey_probed = patch
        .pointer("/capmail/muddle_server_pubkey_b64")
        .is_some_and(|v| v.as_str() != current.capmail.muddle_server_pubkey_b64.as_deref());
    if candidate.capmail.muddle_server_pubkey_b64 != current.capmail.muddle_server_pubkey_b64
        || cap_pubkey_probed
    {
        return Err(MonarrError::Policy(
            "cannot modify, clear, or probe capmail.muddle_server_pubkey_b64 via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    let cap_url_probed = patch
        .pointer("/capmail/muddle_base_url")
        .is_some_and(|v| v.as_str() != current.capmail.muddle_base_url.as_deref());
    if candidate.capmail.muddle_base_url != current.capmail.muddle_base_url || cap_url_probed {
        return Err(MonarrError::Policy(
            "cannot modify, clear, or probe capmail.muddle_base_url via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if current.capmail.require_remote_approval_for_destructive
        && (!candidate.capmail.require_remote_approval_for_destructive
            || patch
                .pointer("/capmail/require_remote_approval_for_destructive")
                .and_then(Value::as_bool)
                == Some(false))
    {
        return Err(MonarrError::Policy(
            "cannot weaken capmail.require_remote_approval_for_destructive from true to false via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if current.capmail.require_webauthn_for_approval
        && (!candidate.capmail.require_webauthn_for_approval
            || patch
                .pointer("/capmail/require_webauthn_for_approval")
                .and_then(Value::as_bool)
                == Some(false))
    {
        return Err(MonarrError::Policy(
            "cannot weaken capmail.require_webauthn_for_approval from true to false via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }
    if !current.capmail.allow_private_endpoints
        && (candidate.capmail.allow_private_endpoints
            || patch
                .pointer("/capmail/allow_private_endpoints")
                .and_then(Value::as_bool)
                == Some(true))
    {
        return Err(MonarrError::Policy(
            "cannot weaken capmail.allow_private_endpoints from false to true via runtime config patch; edit monarr-bt.toml directly and restart"
                .into(),
        ));
    }

    Ok(())
}

fn lexical_normalize_location(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(MonarrError::Policy(
                    "location path must not contain '..' traversal segments".into(),
                ));
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    Ok(out)
}

fn canonicalize_with_existing_ancestor(path: &Path) -> Result<PathBuf> {
    let normalized = lexical_normalize_location(path)?;
    let abs = if normalized.is_absolute() {
        normalized
    } else {
        std::env::current_dir()
            .map_err(|_| MonarrError::Policy("failed to resolve working directory".into()))?
            .join(&normalized)
    };
    let mut existing = abs.as_path();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let target = std::fs::canonicalize(existing).map_err(|_| {
                        MonarrError::Policy(
                            "location path traverses a broken or unresolvable symlink".into(),
                        )
                    })?;
                    let mut resolved = target;
                    for seg in suffix.into_iter().rev() {
                        resolved.push(seg);
                    }
                    return Ok(resolved);
                }
                break;
            }
            Err(_) => {
                let Some(name) = existing.file_name() else {
                    break;
                };
                suffix.push(name.to_os_string());
                let Some(parent) = existing.parent() else {
                    break;
                };
                existing = parent;
            }
        }
    }
    let mut resolved = if existing.exists() {
        std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf())
    } else {
        existing.to_path_buf()
    };
    for seg in suffix.into_iter().rev() {
        resolved.push(seg);
    }
    Ok(resolved)
}

/// Resolve and verify that `raw` stays strictly inside one of `download_roots` with zero
/// `..` traversal or symlink escapes.
pub fn validate_and_resolve_transfer_location(
    raw: &str,
    download_roots: &[PathBuf],
) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Config("location path cannot be empty".into()));
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20) {
        return Err(MonarrError::Policy(
            "location path contains invalid control or null characters".into(),
        ));
    }
    let req_path = Path::new(trimmed);
    let _ = lexical_normalize_location(req_path)?;

    let mut resolved_roots: Vec<PathBuf> = Vec::with_capacity(download_roots.len());
    for root in download_roots {
        if let Ok(r) = canonicalize_with_existing_ancestor(root) {
            resolved_roots.push(r);
        }
    }
    if resolved_roots.is_empty() {
        return Err(MonarrError::Policy(
            "no configured download directories available".into(),
        ));
    }

    let candidate = if req_path.is_absolute() {
        canonicalize_with_existing_ancestor(req_path)?
    } else if let Ok(direct) = canonicalize_with_existing_ancestor(req_path) {
        if resolved_roots.iter().any(|root| direct.starts_with(root)) {
            direct
        } else {
            canonicalize_with_existing_ancestor(&download_roots[0].join(req_path))?
        }
    } else {
        canonicalize_with_existing_ancestor(&download_roots[0].join(req_path))?
    };

    let Some(matching_root) = resolved_roots
        .iter()
        .find(|root| candidate.starts_with(root))
    else {
        return Err(MonarrError::Policy(
            "location path is outside configured download_roots".into(),
        ));
    };

    ensure_no_symlink_escape(matching_root, &candidate)?;
    Ok(candidate)
}

#[async_trait]
impl ControlPlane for StandaloneBtControlPlane {
    async fn status_json(&self) -> Result<Value> {
        let cfg = self.config.read().await.clone();
        let mods = self.list_modules().await;
        let compiled_count = mods.iter().filter(|m| m.compiled).count();
        let running_count = mods
            .iter()
            .filter(|m| m.state == monarr_core::ModuleState::Running)
            .count();
        let journal = self
            .db
            .journal_mode()
            .await
            .unwrap_or_else(|_| "unknown".into());
        let summary = self.bt.engine_summary_metrics().await;
        let snap = self.bt.telemetry_snapshot().await;
        let client = self.bt.client_version().await;

        Ok(json!({
            "service": "monarr-bt",
            "instance_name": "monarr-bt",
            "version": env!("CARGO_PKG_VERSION"),
            "public_discovery_compiled": monarr_bt::PUBLIC_DISCOVERY_COMPILED,
            "require_private_torrents": cfg.daemon.require_private_torrents,
            "private_tracker_mode": cfg.bt.private_tracker_mode,
            "strict_private_mode_active": snap.strict_private_mode_active,
            "compiled_modules": compiled_count,
            "running_modules": running_count,
            "db_journal_mode": journal,
            "uptime_secs": summary.uptime_secs,
            "active_torrents": summary.active_torrents,
            "downloading_torrents": summary.downloading_torrents,
            "seeding_torrents": summary.seeding_torrents,
            "listen_port": snap.listen_port,
            "listener_running": snap.listener_running,
            "recent_events_count": self.events.recent(16).len(),
            "clients": client.into_iter().collect::<Vec<_>>(),
            "sampled_at": Utc::now(),
        }))
    }

    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        self.registry
            .list()
            .await
            .into_iter()
            .filter(|m| matches!(m.id, ModuleId::BtNative | ModuleId::Mcp))
            .collect()
    }

    async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
        ensure_standalone_module(id)?;
        self.registry.set_enabled(id, enabled).await
    }

    async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
        ensure_standalone_module(id)?;
        self.registry.require_enabled(id)
    }

    async fn require_any_module_enabled(&self, ids: &[ModuleId]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let filtered: Vec<ModuleId> = ids
            .iter()
            .copied()
            .filter(|id| matches!(id, ModuleId::BtNative | ModuleId::Mcp))
            .collect();
        if filtered.is_empty() {
            return Err(MonarrError::ModuleNotCompiled(ids[0]));
        }
        self.registry.require_any_enabled(&filtered)
    }

    async fn get_redacted_config(&self) -> Result<Value> {
        self.config.read().await.to_redacted_json()
    }

    async fn live_mcp_config(&self) -> Option<monarr_core::config::McpConfig> {
        Some(self.config.read().await.mcp.clone())
    }

    async fn patch_config(&self, patch: Value) -> Result<Value> {
        let mut guard = self.config.write().await;
        let mut candidate = guard.clone();
        candidate.apply_json_patch(&patch)?;
        validate_config_patch_policy(&guard, &mut candidate, &patch)?;
        let redacted = candidate.to_redacted_json()?;
        *self.capmail_cfg.write().unwrap_or_else(|e| e.into_inner()) = candidate.capmail.clone();
        *guard = candidate;
        self.bt.update_runtime_config(
            guard.bt.download_dir.clone(),
            guard.bt.max_peers_per_torrent,
            guard.bt.blocked_trackers.clone(),
        );
        Ok(redacted)
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        self.require_bt_enabled()?;
        self.bt.list_transfers().await
    }

    async fn add_transfer(&self, mut req: AddTransferRequest) -> Result<TransferInfo> {
        self.require_bt_enabled()?;
        let cfg = self.config.read().await.clone();

        if let Some(ref hint) = req.tracker_hint {
            check_tracker_and_daemon_url_policy(hint, &cfg)?;
        }

        match &req.source {
            TransferSource::Magnet(_) => {
                if cfg.daemon.require_private_torrents {
                    return Err(MonarrError::Policy(
                        "magnet links are rejected: [daemon].require_private_torrents = true requires a private=1 .torrent file"
                            .into(),
                    ));
                }
            }
            TransferSource::NzbBytes(_) => {
                return Err(MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: "NZB source cannot be added to standalone monarr-bt".into(),
                });
            }
            TransferSource::TorrentBytes(raw) => {
                let meta = TorrentMetainfo::from_bytes(raw)?;
                if cfg.daemon.require_private_torrents && !meta.is_private {
                    return Err(MonarrError::Policy(format!(
                        "torrent '{}' rejected: private=1 flag is required ([daemon].require_private_torrents = true)",
                        meta.name
                    )));
                }
                self.check_not_blocklisted(&meta.info_hash_v1_hex).await?;
                let urls = meta.all_announce_urls();
                check_blocked_trackers_urls(&urls, &cfg.daemon.blocked_trackers)?;
                check_tracker_policy(&meta, &cfg.bt)?;
            }
        }

        let download_roots = cfg.effective_download_roots();
        if let Some(ref sp) = req.save_path {
            if !sp.as_os_str().is_empty() {
                let resolved =
                    validate_and_resolve_transfer_location(&sp.to_string_lossy(), &download_roots)?;
                req.save_path = Some(resolved);
            } else {
                req.save_path = None;
            }
        }
        if req.auto_tmm == Some(true) {
            if let Some(ref cat_name) = req.category {
                let trimmed = cat_name.trim();
                if !trimmed.is_empty() {
                    if let Ok(cats) = self.bt.list_categories().await {
                        if let Some(cat) = cats.into_iter().find(|c| c.name == trimmed) {
                            let _ = validate_and_resolve_transfer_location(
                                &cat.save_path,
                                &download_roots,
                            )?;
                        }
                    }
                }
            }
        }

        self.bt.add_transfer(req).await
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.require_bt_enabled()?;
        self.bt
            .control_transfer(info_hash, action, delete_policy)
            .await
    }

    async fn blocklist_transfer(&self, info_hash: &str, reason: &str) -> Result<Value> {
        self.require_bt_enabled()?;
        let ih = validate_info_hash_hex(info_hash)?;
        let updated = self
            .db
            .mark_transfer_binding_blocklisted(&ih, reason)
            .await
            .unwrap_or(0);
        self.db
            .set_kv(
                &format!("bt:blocklist:{ih}"),
                &json!({
                    "info_hash": ih,
                    "reason": reason,
                    "at": Utc::now(),
                }),
            )
            .await?;
        Ok(json!({
            "ok": true,
            "info_hash": ih,
            "updated_bindings": updated,
            "reason": reason,
        }))
    }

    async fn inspect_transfer(&self, info_hash: &str) -> Result<Value> {
        self.require_bt_enabled()?;
        let detail = self.bt.inspect_transfer(info_hash).await?;
        serde_json::to_value(&detail).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn tune_transfer(&self, info_hash: &str, patch: Value) -> Result<Value> {
        self.require_bt_enabled()?;
        let parsed: TransferTuningPatch = serde_json::from_value(patch)
            .map_err(|e| MonarrError::Parse(format!("invalid transfer tune patch: {e}")))?;
        if parsed.category.is_some() || parsed.auto_tmm == Some(true) {
            let detail = self.bt.inspect_transfer(info_hash).await?;
            let effective_auto_tmm = parsed.auto_tmm.unwrap_or(detail.auto_tmm);
            if effective_auto_tmm {
                let effective_cat = match parsed.category.as_deref() {
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed.to_string())
                        }
                    }
                    None => detail
                        .info
                        .category
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                };
                let download_roots = self.config.read().await.effective_download_roots();
                if let Some(cat_name) = effective_cat {
                    if let Ok(cats) = self.bt.list_categories().await {
                        if let Some(cat) = cats.into_iter().find(|c| c.name == cat_name) {
                            let _ = validate_and_resolve_transfer_location(
                                &cat.save_path,
                                &download_roots,
                            )?;
                        }
                    }
                } else {
                    let dl_dir = self.config.read().await.bt.download_dir.clone();
                    let _ = validate_and_resolve_transfer_location(
                        &dl_dir.to_string_lossy(),
                        &download_roots,
                    )?;
                }
            }
        }
        self.bt.tune_transfer(info_hash, &parsed).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    async fn set_transfer_location(&self, info_hash: &str, path: &str) -> Result<Value> {
        self.require_bt_enabled()?;
        let download_roots = self.config.read().await.effective_download_roots();
        let resolved = validate_and_resolve_transfer_location(path, &download_roots)?;
        self.bt.set_location(info_hash, &resolved).await?;
        Ok(json!({
            "ok": true,
            "info_hash": info_hash,
            "location": resolved.display().to_string(),
        }))
    }

    async fn set_transfer_file_priority(
        &self,
        info_hash: &str,
        file_ids: Vec<usize>,
        priority: u8,
    ) -> Result<Value> {
        self.require_bt_enabled()?;
        let prio = TransferFilePriority::from_u8(priority).ok_or_else(|| {
            MonarrError::Config(format!(
                "invalid file priority {priority}; expected 0 (skip), 1 (normal), 6 (high), or 7 (maximal)"
            ))
        })?;
        self.bt
            .set_file_priority(info_hash, &file_ids, prio)
            .await?;
        Ok(json!({
            "ok": true,
            "info_hash": info_hash,
            "file_ids": file_ids,
            "priority": priority,
        }))
    }

    async fn edit_transfer_trackers(&self, info_hash: &str, req: Value) -> Result<Value> {
        self.require_bt_enabled()?;
        let add: Vec<String> = req
            .get("add")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let remove: Vec<String> = req
            .get("remove")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let replace_pair = req
            .get("replace")
            .and_then(Value::as_object)
            .and_then(|obj| {
                let orig = obj.get("orig")?.as_str()?;
                let new_u = obj.get("new")?.as_str()?;
                Some((orig, new_u))
            });

        let cfg = self.config.read().await.clone();
        check_blocked_trackers_urls(&add, &cfg.daemon.blocked_trackers)?;
        if let Some((_, new_u)) = replace_pair {
            check_blocked_trackers_urls(&[new_u.to_string()], &cfg.daemon.blocked_trackers)?;
            check_tracker_url_policy(new_u, &cfg.bt)?;
        }
        for url in &add {
            check_tracker_url_policy(url, &cfg.bt)?;
        }

        self.bt
            .edit_trackers(info_hash, &add, &remove, replace_pair)
            .await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    async fn ban_transfer_peers(&self, peers: Vec<String>) -> Result<Value> {
        self.require_bt_enabled()?;
        let count = self.bt.ban_peers_counted(&peers).await?;
        Ok(json!({ "ok": true, "banned_count": count }))
    }

    async fn transfer_global_limits(&self, update: Option<Value>) -> Result<Value> {
        self.require_bt_enabled()?;
        let limits = match update {
            None => self.bt.get_global_limits().await?,
            Some(v) => {
                let dl = v.get("download_limit_bps").and_then(Value::as_u64);
                let ul = v.get("upload_limit_bps").and_then(Value::as_u64);
                let alt = v.get("alt_speed_enabled").and_then(Value::as_bool);
                self.bt.set_global_limits(dl, ul, alt).await?
            }
        };
        serde_json::to_value(limits).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn transfer_routing_status(&self) -> Result<Value> {
        self.require_bt_enabled()?;
        let versions: Vec<_> = self.bt.client_version().await.into_iter().collect();
        Ok(json!({
            "default_backend": TransferBackendKind::NativeBt,
            "tracker_routes": BTreeMap::<String, TransferBackendKind>::new(),
            "registered_backends": [TransferBackendKind::NativeBt],
            "clients": versions,
        }))
    }

    async fn update_transfer_route(&self, req: Value) -> Result<Value> {
        self.require_bt_enabled()?;
        if let Some(def_val) = req.get("default_backend") {
            let kind: TransferBackendKind = serde_json::from_value(def_val.clone())
                .map_err(|e| MonarrError::Parse(format!("invalid default_backend: {e}")))?;
            if kind != TransferBackendKind::NativeBt {
                return Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal));
            }
        }
        if let Some(backend_val) = req.get("backend") {
            let kind: TransferBackendKind = serde_json::from_value(backend_val.clone())
                .map_err(|e| MonarrError::Parse(format!("invalid backend: {e}")))?;
            if kind != TransferBackendKind::NativeBt {
                return Err(MonarrError::ModuleNotCompiled(ModuleId::BtExternal));
            }
        }
        self.transfer_routing_status().await
    }

    async fn bt_native_telemetry(&self) -> Result<Value> {
        self.require_bt_enabled()?;
        let snap = self.bt.telemetry_snapshot().await;
        serde_json::to_value(snap).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn bt_native_set_strict_mode(&self, enabled: bool) -> Result<Value> {
        self.require_bt_enabled()?;
        if !enabled {
            let cfg = self.config.read().await;
            if cfg.bt.private_tracker_mode == PrivateTrackerMode::AlwaysStrict {
                return Err(MonarrError::Policy(
                    "cannot disable strict private-tracker mode while [bt].private_tracker_mode = always_strict"
                        .into(),
                ));
            }
        }
        let snap = self.bt.set_strict_private_mode(enabled).await;
        serde_json::to_value(snap).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn bt_native_dials_get(&self) -> Result<Value> {
        self.require_bt_enabled()?;
        Ok(self.bt.dials_status())
    }

    async fn bt_native_dials_patch(&self, req: Value) -> Result<Value> {
        self.require_bt_enabled()?;
        let patch: BTreeMap<String, u64> = match req.get("patch") {
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|e| MonarrError::Config(format!("invalid 'patch' dial map: {e}")))?,
            None => BTreeMap::new(),
        };
        let canary_ttl_secs = req.get("canary_ttl_secs").and_then(Value::as_u64);
        let reason = req
            .get("reason")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let auto_tune = req.get("auto_tune_enabled").and_then(Value::as_bool);
        if patch.is_empty() && auto_tune.is_none() {
            return Err(MonarrError::Config(
                "bt-dials patch requires non-empty 'patch' map or 'auto_tune_enabled'".into(),
            ));
        }
        self.bt
            .patch_dials(patch, canary_ttl_secs, reason, auto_tune)
    }

    async fn bt_native_dials_commit(&self) -> Result<Value> {
        self.require_bt_enabled()?;
        self.bt.commit_dials_canary()
    }

    async fn bt_native_dials_rollback(&self) -> Result<Value> {
        self.require_bt_enabled()?;
        self.bt.rollback_dials_canary()
    }

    async fn bt_native_telemetry_windows(&self) -> Result<Value> {
        self.require_bt_enabled()?;
        Ok(self.bt.telemetry_windows())
    }

    async fn bt_native_diagnose(&self) -> Result<Value> {
        self.require_bt_enabled()?;
        Ok(self.bt.diagnose().await)
    }

    async fn bt_native_diagnose_torrent(&self, info_hash: &str) -> Result<Value> {
        self.require_bt_enabled()?;
        let needle = info_hash.trim();
        if needle.is_empty() {
            return Err(MonarrError::Parse("missing 'info_hash'".into()));
        }
        let diag = self.bt.diagnose_torrent(needle)?;
        serde_json::to_value(diag)
            .map_err(|e| MonarrError::Internal(format!("serialize torrent diagnosis: {e}")))
    }

    async fn bt_banned_ips(&self) -> Result<Value> {
        self.require_bt_enabled()?;
        let snap = self.bt.telemetry_snapshot().await;
        let recent_ban_events: Vec<Value> = snap
            .recent_security_events
            .iter()
            .filter(|ev| {
                let event = ev.event.to_ascii_lowercase();
                let reason = ev.reason.to_ascii_lowercase();
                event.contains("ban") || reason.contains("ban")
            })
            .filter_map(|ev| serde_json::to_value(ev).ok())
            .collect();
        Ok(json!({
            "banned_ips_count": snap.banned_ips_count,
            "inbound_connections_rejected_banned": snap.counters.inbound_connections_rejected_banned,
            "corrupt_auto_bans": snap.counters.corrupt_auto_bans,
            "recent_ban_events": recent_ban_events,
        }))
    }

    async fn bt_native_rl_control(&self, req: Value) -> Result<Value> {
        self.require_bt_enabled()?;
        self.bt.rl_bandit_control(&req)
    }

    async fn bt_piece_states(&self, info_hash: &str) -> Result<Value> {
        self.require_bt_enabled()?;
        let pieces = self.bt.piece_states(info_hash).await?;
        Ok(json!({ "info_hash": info_hash, "pieces": pieces }))
    }

    async fn bt_list_categories(&self) -> Result<Value> {
        self.require_bt_enabled()?;
        let cats = self.bt.list_categories().await?;
        Ok(json!({ "count": cats.len(), "categories": cats }))
    }

    async fn bt_upsert_category(
        &self,
        name: &str,
        save_path: &str,
        download_path: Option<&str>,
    ) -> Result<Value> {
        self.require_bt_enabled()?;
        let download_roots = self.config.read().await.effective_download_roots();
        let resolved_save = validate_and_resolve_transfer_location(save_path, &download_roots)?;
        let resolved_dl = match download_path {
            Some(dp) if !dp.trim().is_empty() => Some(
                validate_and_resolve_transfer_location(dp, &download_roots)?
                    .display()
                    .to_string(),
            ),
            _ => None,
        };
        let save_str = resolved_save.display().to_string();
        let rec = self
            .bt
            .upsert_category(name, &save_str, resolved_dl.as_deref())
            .await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn bt_remove_categories(&self, names: Vec<String>) -> Result<Value> {
        self.require_bt_enabled()?;
        let removed = self.bt.remove_categories(&names).await?;
        Ok(json!({ "removed": removed }))
    }

    async fn bt_list_tags(&self) -> Result<Value> {
        self.require_bt_enabled()?;
        let tags = self.bt.list_tags().await?;
        Ok(json!({ "count": tags.len(), "tags": tags }))
    }

    async fn bt_create_tags(&self, tags: Vec<String>) -> Result<Value> {
        self.require_bt_enabled()?;
        self.bt.create_tags(&tags).await?;
        Ok(json!({ "ok": true, "tags": tags }))
    }

    async fn bt_delete_tags(&self, tags: Vec<String>) -> Result<Value> {
        self.require_bt_enabled()?;
        let deleted = self.bt.delete_tags(&tags).await?;
        Ok(json!({ "deleted": deleted }))
    }

    async fn bt_set_queue_priority(&self, info_hash: &str, op: &str) -> Result<Value> {
        self.require_bt_enabled()?;
        let parsed = match op.trim().to_ascii_lowercase().as_str() {
            "top" | "topprio" => QueuePriorityOp::Top,
            "bottom" | "bottomprio" => QueuePriorityOp::Bottom,
            "increase" | "increaseprio" | "up" => QueuePriorityOp::Increase,
            "decrease" | "decreaseprio" | "down" => QueuePriorityOp::Decrease,
            other => {
                return Err(MonarrError::Parse(format!(
                    "unknown queue priority op '{other}'"
                )));
            }
        };
        self.bt.set_queue_priority(info_hash, parsed).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash, "op": op }))
    }

    async fn bt_rename_file(
        &self,
        info_hash: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<Value> {
        self.require_bt_enabled()?;
        self.bt.rename_file(info_hash, old_path, new_path).await?;
        Ok(json!({
            "ok": true,
            "info_hash": info_hash,
            "old_path": old_path,
            "new_path": new_path,
        }))
    }

    async fn bt_rename_folder(
        &self,
        info_hash: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<Value> {
        self.require_bt_enabled()?;
        self.bt.rename_folder(info_hash, old_path, new_path).await?;
        Ok(json!({
            "ok": true,
            "info_hash": info_hash,
            "old_path": old_path,
            "new_path": new_path,
        }))
    }

    async fn bt_reannounce(&self, info_hash: &str) -> Result<Value> {
        self.require_bt_enabled()?;
        self.bt.reannounce_transfer(info_hash).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    async fn bt_export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
        self.require_bt_enabled()?;
        self.bt.export_torrent(info_hash).await
    }

    async fn bt_set_share_limits(
        &self,
        info_hash: &str,
        ratio_limit: Option<f64>,
        seed_time_mins: Option<i64>,
    ) -> Result<Value> {
        self.require_bt_enabled()?;
        let patch = TransferTuningPatch {
            ratio_limit,
            seeding_time_limit_mins: seed_time_mins,
            ..Default::default()
        };
        self.bt.tune_transfer(info_hash, &patch).await?;
        Ok(json!({ "ok": true, "info_hash": info_hash }))
    }

    async fn bt_set_file_priority(
        &self,
        info_hash: &str,
        file_indices: Vec<usize>,
        prio: u8,
    ) -> Result<Value> {
        self.require_bt_enabled()?;
        let mapped = TransferFilePriority::from_u8(prio).ok_or_else(|| {
            MonarrError::Config(format!(
                "invalid file priority {prio}; expected 0 (skip), 1 (normal), 6 (high), or 7 (maximal)"
            ))
        })?;
        self.bt
            .set_file_priority(info_hash, &file_indices, mapped)
            .await?;
        Ok(json!({
            "ok": true,
            "info_hash": info_hash,
            "file_indices": file_indices,
            "priority": prio,
        }))
    }

    async fn bt_toggle_sequential(&self, info_hash: &str) -> Result<Value> {
        self.require_bt_enabled()?;
        let detail = self.bt.inspect_transfer(info_hash).await?;
        let next = !detail.sequential_download;
        let patch = TransferTuningPatch {
            sequential_download: Some(next),
            ..Default::default()
        };
        self.bt.tune_transfer(info_hash, &patch).await?;
        Ok(json!({
            "ok": true,
            "info_hash": info_hash,
            "sequential_download": next,
        }))
    }

    async fn bt_toggle_first_last(&self, info_hash: &str) -> Result<Value> {
        self.require_bt_enabled()?;
        let detail = self.bt.inspect_transfer(info_hash).await?;
        let next = !detail.first_last_piece_prio;
        let patch = TransferTuningPatch {
            first_last_piece_prio: Some(next),
            ..Default::default()
        };
        self.bt.tune_transfer(info_hash, &patch).await?;
        Ok(json!({
            "ok": true,
            "info_hash": info_hash,
            "first_last_piece_prio": next,
        }))
    }

    async fn bt_queue_prefs_get(&self) -> Result<Value> {
        self.require_bt_enabled()?;
        let prefs = self.bt.get_queue_prefs().await?;
        serde_json::to_value(prefs).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn bt_queue_prefs_save(&self, prefs: Value) -> Result<Value> {
        self.require_bt_enabled()?;
        let parsed: monarr_bt::queue::BtQueueConfig = serde_json::from_value(prefs)
            .map_err(|e| MonarrError::Parse(format!("invalid queue prefs payload: {e}")))?;
        self.bt.save_queue_prefs(&parsed).await?;
        serde_json::to_value(parsed).map_err(|e| MonarrError::Internal(e.to_string()))
    }
}
