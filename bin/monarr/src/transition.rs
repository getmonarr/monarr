use crate::runtime::{merge_json_overlay, sanitize_config_patch_for_overlay, MonarrRuntime};
use chrono::Utc;
use monarr_core::{
    mask_secret_hint, validate_secret_key, MediaKind, ModuleId, MonarrConfig, MonarrError, Result,
    SecretString, SecretVault, TransferBackendKind,
};
use monarr_db::{
    Database, NativeIndexerRow, RetentionRuleRow, TransitionSessionRow, TransitionSnapshotRow,
};
#[cfg(any(
    feature = "indexers",
    feature = "media-tv",
    feature = "media-movies",
    feature = "plex",
    feature = "bt-native",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
use monarr_kernel::ControlPlane;
use monarr_transition::{
    analyze_topology, build_artifacts_with_options, build_cutover_patch_with_options,
    build_proxy_snippets_for_target, build_runbooks, build_transition_plan_with_options,
    collect_unresolved_secrets, compute_parity_scorecard, discover_and_harvest,
    is_running_in_container, preferred_default_backend, CutoverDomain, CutoverOptions,
    CutoverReadiness, CutoverRequest, CutoverResult, DiscoverRequest, DiscoveryReport,
    MonarrLiveSnapshot, RollbackResult, TopologyReport, TransitionArtifacts, TransitionPhase,
    TransitionPlan, TransitionPlanOptions,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

fn sanitize_slot_id(raw: &str) -> String {
    let mut s = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' || ch == '-' {
            s.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !s.is_empty() {
            s.push('-');
            prev_dash = true;
        }
    }
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "item".to_string()
    } else {
        trimmed.to_string()
    }
}

async fn open_vault_secret(db: &Database, vault: &SecretVault, key: &str) -> Option<SecretString> {
    let blob = match db.get_vault_secret_blob(key).await {
        Ok(Some(b)) => b,
        Ok(None) => return None,
        Err(err) => {
            tracing::warn!(key = %key, error = %err, "failed reading vault secret blob from database");
            return None;
        }
    };
    let sec = match vault.open(key, &blob.ciphertext, &blob.nonce) {
        Ok(s) => s,
        Err(err) => {
            tracing::error!(
                key = %key,
                error = %err,
                "failed decrypting vault secret (check MONARR_VAULT_KEY_FILE / vault key)"
            );
            return None;
        }
    };
    if sec.expose_secret().trim().is_empty() {
        None
    } else {
        Some(sec)
    }
}

fn is_allowed_transition_secret_key(key: &str) -> bool {
    let Ok(validated) = validate_secret_key(key) else {
        return false;
    };
    let low = validated.to_ascii_lowercase();
    // Explicitly allow only compat-shim / Torznab keys under `web.*` while blocking auth/admin tokens.
    if matches!(
        low.as_str(),
        "web.sonarr_compat_api_key"
            | "web.radarr_compat_api_key"
            | "web.seerr_compat_api_key"
            | "web.torznab_api_key"
    ) {
        return validated == low;
    }
    const BLOCKED_PREFIXES: &[&str] = &[
        "web.", "mcp.", "auth.", "admin.", "system.", "vault.", "ssh.", "tls.", "secret.", "root.",
    ];
    if BLOCKED_PREFIXES.iter().any(|p| low.starts_with(p)) {
        return false;
    }
    if matches!(
        validated.as_str(),
        "plex.token"
            | "jellyfin.api_key"
            | "qbit.password"
            | "prowlarr.api_key"
            | "irc.nickserv_password"
    ) {
        return true;
    }
    const ALLOWED_PREFIXES: &[&str] = &[
        "arr.",
        "arr_sync.",
        "autobrr.",
        "bazarr.",
        "bhd.",
        "bt.",
        "btn.",
        "client.",
        "clients.",
        "crossseed.",
        "filelist.",
        "hdbits.",
        "indexer.",
        "irc.",
        "jellyfin.",
        "jellyseerr.",
        "kometa.",
        "maintainerr.",
        "media.",
        "native_idx.",
        "notif.",
        "notifiarr.",
        "notifications.",
        "nzbget.",
        "overseerr.",
        "plex.",
        "policy.",
        "prowlarr.",
        "ptp.",
        "qbit.",
        "racer.",
        "recyclarr.",
        "rss.",
        "sabnzbd.",
        "seerr.",
        "tautulli.",
        "transition.",
        "transmission.",
        "usenet.",
    ];
    ALLOWED_PREFIXES
        .iter()
        .any(|p| validated.starts_with(p) && validated.len() > p.len())
}

fn should_force_key(force_keys: Option<&HashSet<String>>, keys: &[&str]) -> bool {
    force_keys.is_some_and(|set| keys.iter().any(|k| set.contains(*k)))
}

fn lexical_normalize_path(path: &Path) -> std::result::Result<PathBuf, &'static str> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err("parent traversal '..' is not permitted in write_config_path");
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    if out.as_os_str().is_empty() {
        return Err("write_config_path must not be empty");
    }
    Ok(out)
}

fn canonicalize_with_existing_ancestor(path: &Path) -> std::result::Result<PathBuf, String> {
    let mut existing = path;
    let mut suffix = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent;
    }
    let mut resolved = if existing.exists() {
        std::fs::canonicalize(existing)
            .map_err(|e| format!("failed canonicalizing path '{}': {e}", existing.display()))?
    } else {
        existing.to_path_buf()
    };
    for seg in suffix.into_iter().rev() {
        resolved.push(seg);
    }
    Ok(resolved)
}

fn has_symlink_component_under(root: &Path, target: &Path) -> std::result::Result<bool, String> {
    let Ok(rel) = target.strip_prefix(root) else {
        return Ok(true);
    };
    let mut cur = root.to_path_buf();
    for seg in rel.components() {
        cur.push(seg.as_os_str());
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Ok(true);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(format!(
                    "failed inspecting export path '{}': {e}",
                    cur.display()
                ));
            }
        }
    }
    Ok(false)
}

/// Strictly confine API/MCP `write_config_path` to `{data_dir}/transition/exports/*.toml`,
/// rejecting traversal (`..`), arbitrary absolute paths, non-`.toml` files, and escaping symlinks.
fn resolve_managed_export_path(data_dir: &Path, raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Parse(
            "write_config_path must not be empty".into(),
        ));
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20) {
        return Err(MonarrError::Parse(
            "write_config_path contains invalid control or null characters".into(),
        ));
    }

    let req_path = Path::new(trimmed);
    let normalized = lexical_normalize_path(req_path).map_err(|m| MonarrError::Parse(m.into()))?;
    let is_toml = normalized
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("toml"));
    if !is_toml {
        return Err(MonarrError::Parse(
            "write_config_path must be a .toml file inside transition/exports".into(),
        ));
    }

    let exports_dir = data_dir.join("transition").join("exports");
    let canon_exports = canonicalize_with_existing_ancestor(&exports_dir)
        .map_err(|e| MonarrError::Parse(format!("invalid exports directory: {e}")))?;

    let candidate_raw = if normalized.is_absolute() {
        normalized
    } else {
        exports_dir.join(&normalized)
    };
    let canon_candidate =
        canonicalize_with_existing_ancestor(&candidate_raw).map_err(MonarrError::Parse)?;

    if canon_candidate == canon_exports || !canon_candidate.starts_with(&canon_exports) {
        return Err(MonarrError::Policy(format!(
            "write_config_path '{}' escapes managed export directory '{}'",
            trimmed,
            exports_dir.display()
        )));
    }
    if has_symlink_component_under(&canon_exports, &canon_candidate).map_err(MonarrError::Policy)? {
        return Err(MonarrError::Policy(
            "symlinks inside managed transition export path are forbidden".into(),
        ));
    }

    Ok(canon_candidate)
}

fn write_toml_safely_within_exports(exports_dir: &Path, dest: &Path, content: &str) -> Result<()> {
    let parent = dest.parent().ok_or_else(|| {
        MonarrError::Parse("write_config_path must have a valid parent directory".into())
    })?;
    std::fs::create_dir_all(parent)?;
    let canon_exports = std::fs::canonicalize(exports_dir)?;
    let canon_parent = std::fs::canonicalize(parent)?;
    if !canon_parent.starts_with(&canon_exports) {
        return Err(MonarrError::Policy(
            "resolved export parent directory escapes managed exports directory".into(),
        ));
    }
    if let Ok(meta) = std::fs::symlink_metadata(dest) {
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Policy(
                "refusing to write export through symlink".into(),
            ));
        }
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc_o_nofollow())
            .open(dest)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(dest, content)?;
        Ok(())
    }
}

#[cfg(unix)]
fn libc_o_nofollow() -> i32 {
    // O_NOFOLLOW is 0x0100 on macOS and 0x20000 on Linux x86_64/aarch64;
    // target_os explicit constants avoid adding a direct `libc` crate dependency.
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    {
        0x0100
    }
    #[cfg(target_os = "linux")]
    {
        0x20000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "linux"
    )))]
    {
        0
    }
}

fn is_empty_secret(s: &SecretString) -> bool {
    let v = s.expose_secret().trim();
    v.is_empty() || v == "[REDACTED]" || v.starts_with("VAULT:")
}

fn is_empty_opt_secret(opt: &Option<SecretString>) -> bool {
    opt.as_ref().is_none_or(is_empty_secret)
}

/// Hydrate empty / `"[REDACTED]"` secret fields in `MonarrConfig` from `SecretVault`
/// so secret-free `monarr.toml` and `runtime:config_overlay` stay functional across restarts.
pub(crate) async fn hydrate_vault_secrets_into_config(
    db: &Database,
    vault: &SecretVault,
    cfg: &mut MonarrConfig,
) {
    rehydrate_vault_secrets_with_keys(db, vault, cfg, None).await;
}

pub(crate) async fn rehydrate_vault_secrets_with_keys(
    db: &Database,
    vault: &SecretVault,
    cfg: &mut MonarrConfig,
    force_keys: Option<&HashSet<String>>,
) {
    if is_empty_opt_secret(&cfg.web.sonarr_compat_api_key)
        || should_force_key(force_keys, &["web.sonarr_compat_api_key"])
    {
        if let Some(s) = open_vault_secret(db, vault, "web.sonarr_compat_api_key").await {
            cfg.web.sonarr_compat_api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.web.radarr_compat_api_key)
        || should_force_key(force_keys, &["web.radarr_compat_api_key"])
    {
        if let Some(s) = open_vault_secret(db, vault, "web.radarr_compat_api_key").await {
            cfg.web.radarr_compat_api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.web.seerr_compat_api_key)
        || should_force_key(force_keys, &["web.seerr_compat_api_key"])
    {
        if let Some(s) = open_vault_secret(db, vault, "web.seerr_compat_api_key").await {
            cfg.web.seerr_compat_api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.web.torznab_api_key)
        || should_force_key(force_keys, &["web.torznab_api_key"])
    {
        if let Some(s) = open_vault_secret(db, vault, "web.torznab_api_key").await {
            cfg.web.torznab_api_key = Some(s);
        }
    }
    if (is_empty_opt_secret(&cfg.plex.token) && is_empty_opt_secret(&cfg.media.plex_token))
        || should_force_key(force_keys, &["plex.token"])
    {
        if let Some(s) = open_vault_secret(db, vault, "plex.token").await {
            cfg.plex.token = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.media.opensubtitles_api_key)
        || should_force_key(force_keys, &["media.opensubtitles_api_key"])
    {
        if let Some(s) = open_vault_secret(db, vault, "media.opensubtitles_api_key").await {
            cfg.media.opensubtitles_api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.media.tmdb_api_key)
        || should_force_key(force_keys, &["media.tmdb_api_key"])
    {
        if let Some(s) = open_vault_secret(db, vault, "media.tmdb_api_key").await {
            cfg.media.tmdb_api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.media.tvdb_api_key)
        || should_force_key(force_keys, &["media.tvdb_api_key"])
    {
        if let Some(s) = open_vault_secret(db, vault, "media.tvdb_api_key").await {
            cfg.media.tvdb_api_key = Some(s);
        }
    }
    for src in &mut cfg.arr_sync {
        let slot = format!("arr_sync.{}.api_key", sanitize_slot_id(&src.id));
        if is_empty_secret(&src.api_key) || should_force_key(force_keys, &[&slot]) {
            if let Some(s) = open_vault_secret(db, vault, &slot).await {
                src.api_key = s;
            }
        }
    }
    if let Some(ref mut qb) = cfg.clients.qbittorrent {
        let slot = qb
            .id
            .as_deref()
            .map(|id| format!("clients.qbittorrent.{}.password", sanitize_slot_id(id)))
            .unwrap_or_else(|| "clients.qbittorrent.password".to_string());
        if is_empty_secret(&qb.password)
            || should_force_key(
                force_keys,
                &[&slot, "clients.qbittorrent.password", "qbit.password"],
            )
        {
            if let Some(s) = open_vault_secret(db, vault, &slot).await {
                qb.password = s;
            } else if let Some(s) =
                open_vault_secret(db, vault, "clients.qbittorrent.password").await
            {
                qb.password = s;
            } else if let Some(s) = open_vault_secret(db, vault, "qbit.password").await {
                qb.password = s;
            }
        }
    }
    for qb in &mut cfg.clients.qbittorrent_instances {
        if let Some(ref id) = qb.id {
            let slot = format!("clients.qbittorrent.{}.password", sanitize_slot_id(id));
            if is_empty_secret(&qb.password)
                || should_force_key(
                    force_keys,
                    &[&slot, "clients.qbittorrent.password", "qbit.password"],
                )
            {
                if let Some(s) = open_vault_secret(db, vault, &slot).await {
                    qb.password = s;
                } else if let Some(s) =
                    open_vault_secret(db, vault, "clients.qbittorrent.password").await
                {
                    qb.password = s;
                } else if let Some(s) = open_vault_secret(db, vault, "qbit.password").await {
                    qb.password = s;
                }
            }
        }
    }
    if let Some(ref mut tr) = cfg.clients.transmission {
        if is_empty_opt_secret(&tr.password)
            || should_force_key(force_keys, &["clients.transmission.password"])
        {
            if let Some(s) = open_vault_secret(db, vault, "clients.transmission.password").await {
                tr.password = Some(s);
            }
        }
    }
    for srv in &mut cfg.usenet.servers {
        let slot = format!("usenet.{}.password", sanitize_slot_id(&srv.host));
        if is_empty_opt_secret(&srv.password) || should_force_key(force_keys, &[&slot]) {
            if let Some(s) = open_vault_secret(db, vault, &slot).await {
                srv.password = Some(s);
            }
        }
    }
    for net in &mut cfg.racer.irc_networks {
        let slug = sanitize_slot_id(&net.name);
        let ns_slot = format!("racer.{slug}.nickserv_password");
        if is_empty_opt_secret(&net.nickserv_password) || should_force_key(force_keys, &[&ns_slot])
        {
            if let Some(s) = open_vault_secret(db, vault, &ns_slot).await {
                net.nickserv_password = Some(s);
            }
        }
        let sasl_slot = format!("racer.{slug}.sasl_password");
        if is_empty_opt_secret(&net.sasl_password) || should_force_key(force_keys, &[&sasl_slot]) {
            if let Some(s) = open_vault_secret(db, vault, &sasl_slot).await {
                net.sasl_password = Some(s);
            }
        }
    }
}

fn default_compiled_transfer_backend_with_discovery(
    cfg: &MonarrConfig,
    discovery: Option<&DiscoveryReport>,
) -> TransferBackendKind {
    if cfg!(feature = "bt-native") {
        return cfg.clients.default_backend;
    }
    if cfg.clients.qbittorrent.is_some() || !cfg.clients.qbittorrent_instances.is_empty() {
        TransferBackendKind::Qbittorrent
    } else if cfg.clients.transmission.is_some() {
        TransferBackendKind::Transmission
    } else if cfg!(feature = "usenet") && !cfg.usenet.servers.is_empty() {
        TransferBackendKind::Usenet
    } else if let Some(disc) = discovery {
        let inferred = preferred_default_backend(disc, false);
        if inferred == TransferBackendKind::Usenet && !cfg!(feature = "usenet") {
            TransferBackendKind::Qbittorrent
        } else {
            inferred
        }
    } else {
        TransferBackendKind::Qbittorrent
    }
}

fn default_compiled_transfer_backend(cfg: &MonarrConfig) -> TransferBackendKind {
    default_compiled_transfer_backend_with_discovery(cfg, None)
}

fn normalize_cutover_domain_list(domains: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in domains {
        let canonical = CutoverDomain::parse(raw)
            .map(|d| d.as_str().to_string())
            .unwrap_or_else(|| raw.trim().to_ascii_lowercase());
        if !canonical.is_empty() && !out.contains(&canonical) {
            out.push(canonical);
        }
    }
    out
}

fn parse_cutover_request(req_val: Value) -> Result<CutoverRequest> {
    if req_val.is_null() || req_val == json!({}) {
        return Ok(CutoverRequest::default());
    }
    let mut normalized = req_val;
    if let Some(arr) = normalized.get_mut("domains").and_then(Value::as_array_mut) {
        let mut parsed_domains = Vec::with_capacity(arr.len());
        for item in arr.iter() {
            let raw = item.as_str().ok_or_else(|| {
                MonarrError::Parse("cutover `domains` entries must be strings".into())
            })?;
            let dom = CutoverDomain::parse(raw)
                .ok_or_else(|| MonarrError::Parse(format!("unsupported cutover domain '{raw}'")))?;
            parsed_domains.push(serde_json::to_value(dom).map_err(|e| {
                MonarrError::Parse(format!("failed serializing cutover domain: {e}"))
            })?);
        }
        *arr = parsed_domains;
    }
    serde_json::from_value(normalized)
        .map_err(|e| MonarrError::Parse(format!("invalid transition cutover request: {e}")))
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
struct SnapshotDbState {
    native_indexers: Vec<NativeIndexerRow>,
    retention_rules: Vec<RetentionRuleRow>,
    tracker_routes_kv: Option<Value>,
    default_backend_kv: Option<Value>,
    plex_runtime_kv: Option<Value>,
    #[serde(default)]
    racer_network_ids: Vec<String>,
    #[serde(default = "default_true_flag")]
    racer_listen_only: bool,
    #[serde(default)]
    notification_channel_ids: Vec<String>,
}

fn default_true_flag() -> bool {
    true
}

impl MonarrRuntime {
    async fn compiled_module_ids(&self) -> Vec<ModuleId> {
        self.registry
            .list()
            .await
            .into_iter()
            .filter(|m| m.compiled)
            .map(|m| m.id)
            .collect()
    }

    async fn transition_plan_options(&self) -> TransitionPlanOptions {
        let bind_addr = self.config.read().await.web.bind_addr.clone();
        TransitionPlanOptions {
            bt_native_compiled: cfg!(feature = "bt-native"),
            compiled_modules: Some(self.compiled_module_ids().await),
            bind_addr: Some(bind_addr),
            container_mode: Some(is_running_in_container()),
        }
    }

    async fn transition_cutover_options(&self) -> CutoverOptions {
        CutoverOptions {
            bt_native_compiled: cfg!(feature = "bt-native"),
            compiled_modules: Some(self.compiled_module_ids().await),
        }
    }

    async fn list_decryptable_vault_keys(&self) -> Result<Vec<String>> {
        let metas = self.db.list_vault_secrets_meta().await?;
        let mut keys = Vec::new();
        for meta in metas {
            if let Ok(Some(blob)) = self.db.get_vault_secret_blob(&meta.key).await {
                if self
                    .vault
                    .open(&meta.key, &blob.ciphertext, &blob.nonce)
                    .is_ok()
                {
                    keys.push(meta.key);
                } else {
                    tracing::warn!(
                        key = %meta.key,
                        "vault secret failed decryption check; treating as unresolved"
                    );
                }
            }
        }
        Ok(keys)
    }

    async fn restore_optional_kv(&self, key: &str, val: Option<&Value>) -> Result<()> {
        match val {
            Some(v) => self.db.set_kv(key, v).await,
            None => {
                let k = key.to_string();
                self.db
                    .with_conn(move |conn| {
                        conn.execute("DELETE FROM kv_settings WHERE key = ?1", [k])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        Ok(())
                    })
                    .await
            }
        }
    }

    pub(crate) async fn transition_status_impl(&self) -> Result<Value> {
        let sess = self.db.get_latest_transition_session().await?;
        let snapshots = if let Some(ref s) = sess {
            self.db.list_transition_snapshots(&s.id).await?
        } else {
            Vec::new()
        };
        let vault_count = self.db.list_vault_secrets_meta().await?.len();
        let catalog_count =
            usize::try_from(self.db.count_all_catalog_items().await?.max(0)).unwrap_or(0);
        let native_idx_count = self.db.list_native_indexers().await?.len();
        let has_configured_subsystems = {
            let cfg = self.config.read().await;
            !cfg.arr_sync.is_empty()
                || !cfg.indexers.is_empty()
                || cfg.clients.qbittorrent.is_some()
                || !cfg.clients.qbittorrent_instances.is_empty()
                || cfg.clients.transmission.is_some()
                || cfg.effective_plex_config().enabled
        };
        let first_boot_recommended = catalog_count == 0
            && native_idx_count == 0
            && !has_configured_subsystems
            && sess.is_none();

        let (phase, discovery, topology, plan, parity, cutover_domains, session_id, updated_at) =
            if let Some(s) = sess {
                (
                    s.phase,
                    Some(s.discovery_json),
                    Some(s.topology_json),
                    Some(s.plan_json),
                    Some(s.parity_json),
                    normalize_cutover_domain_list(&s.cutover_domains),
                    Some(s.id),
                    Some(s.updated_at.to_rfc3339()),
                )
            } else {
                (
                    TransitionPhase::Idle.as_str().to_string(),
                    None,
                    None,
                    None,
                    None,
                    Vec::new(),
                    None,
                    None,
                )
            };

        Ok(json!({
            "session_id": session_id,
            "phase": phase,
            "first_boot_recommended": first_boot_recommended,
            "vault_secrets_count": vault_count,
            "vault_persistent": self.vault_persistent,
            "vault_key_source": self.vault_key_source,
            "discovery": discovery,
            "topology": topology,
            "plan": plan,
            "parity": parity,
            "cutover_domains": cutover_domains,
            "snapshots": snapshots,
            "updated_at": updated_at,
        }))
    }

    pub(crate) async fn transition_discover_impl(&self, req_val: Value) -> Result<Value> {
        let req: DiscoverRequest = if req_val.is_null() || req_val == json!({}) {
            DiscoverRequest::default()
        } else {
            serde_json::from_value(req_val).map_err(|e| {
                MonarrError::Parse(format!("invalid transition discover request: {e}"))
            })?
        };

        let existing = self.db.get_latest_transition_session().await?;
        if existing
            .as_ref()
            .is_some_and(|s| s.phase == TransitionPhase::CutOver.as_str())
        {
            return Err(MonarrError::Policy(
                "transition is currently cut_over; rollback before running a fresh discover".into(),
            ));
        }

        let mut bundle = discover_and_harvest(&req).await;

        // Seal all harvested plaintext secrets immediately into AES-256-GCM SecretVault
        let mut sealed_now = 0usize;
        for entry in &bundle.secrets {
            match validate_secret_key(&entry.vault_key) {
                Ok(valid_key) => {
                    let raw = entry.value.expose_secret();
                    let hint = mask_secret_hint(raw);
                    let (ct, nonce) = self.vault.seal(&valid_key, raw)?;
                    self.db
                        .upsert_vault_secret(&valid_key, &ct, &nonce, &entry.label, &hint)
                        .await?;
                    sealed_now += 1;
                }
                Err(err) => {
                    tracing::warn!(
                        key = %entry.vault_key,
                        key_len = entry.vault_key.len(),
                        error = %err,
                        "skipped harvested secret with invalid/oversized vault key"
                    );
                }
            }
        }
        bundle.report.secrets_sealed_count = sealed_now;

        let sealed_keys = self.list_decryptable_vault_keys().await?;
        bundle.report.unresolved_secrets = collect_unresolved_secrets(&bundle.report, &sealed_keys);

        let topology = analyze_topology(&bundle.report);
        let plan_opts = self.transition_plan_options().await;
        let plan = build_transition_plan_with_options(&bundle.report, &topology, &plan_opts);

        let now = Utc::now();
        let (session_id, created_at) = existing
            .map(|s| (s.id, s.created_at))
            .unwrap_or_else(|| (Uuid::new_v4().to_string(), now));

        let row = TransitionSessionRow {
            id: session_id.clone(),
            phase: TransitionPhase::Discovered.as_str().to_string(),
            discovery_json: serde_json::to_value(&bundle.report).unwrap_or_default(),
            topology_json: serde_json::to_value(&topology).unwrap_or_default(),
            plan_json: serde_json::to_value(&plan).unwrap_or_default(),
            parity_json: json!({}),
            cutover_domains: Vec::new(),
            last_error: None,
            created_at,
            updated_at: now,
        };
        self.db.upsert_transition_session(&row).await?;

        Ok(json!({
            "session_id": session_id,
            "phase": row.phase,
            "discovery": bundle.report,
            "topology": topology,
            "plan": plan,
        }))
    }

    pub(crate) async fn transition_submit_secrets_impl(&self, req_val: Value) -> Result<Value> {
        self.ensure_mutations_allowed("transition_submit_secrets")
            .await?;
        let items = req_val
            .get("secrets")
            .and_then(Value::as_array)
            .ok_or_else(|| MonarrError::Parse("expected `{ \"secrets\": [...] }`".into()))?;

        let mut sealed = Vec::new();
        let mut submitted_keys = HashSet::new();
        for item in items {
            let key_raw = item
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| MonarrError::Parse("missing secret `key`".into()))?;
            let val = item
                .get("value")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Parse(format!("empty `value` for secret '{key_raw}'"))
                })?;
            let key = validate_secret_key(key_raw)?;
            if !is_allowed_transition_secret_key(&key) {
                return Err(MonarrError::Policy(format!(
                    "secret key '{key}' is not permitted via transition secret submission"
                )));
            }
            let label = item
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&key);
            let hint = mask_secret_hint(val);
            let (ct, nonce) = self.vault.seal(&key, val)?;
            self.db
                .upsert_vault_secret(&key, &ct, &nonce, label, &hint)
                .await?;
            submitted_keys.insert(key.clone());
            sealed.push(json!({ "key": key, "hint": hint }));
        }

        // Force re-hydration of submitted secrets & sync all live subsystems without holding config lock
        let cfg_snap = if !submitted_keys.is_empty() {
            let mut cfg = self.config.write().await;
            rehydrate_vault_secrets_with_keys(
                &self.db,
                &self.vault,
                &mut cfg,
                Some(&submitted_keys),
            )
            .await;
            cfg.clone()
        } else {
            self.config.read().await.clone()
        };
        self.sync_live_subsystems_from_config(&cfg_snap).await;
        let _ = self.load_native_indexers_from_db().await;

        let mut remaining_unresolved = Vec::new();
        if let Some(mut sess) = self.db.get_latest_transition_session().await? {
            if let Ok(mut disc) =
                serde_json::from_value::<DiscoveryReport>(sess.discovery_json.clone())
            {
                let sealed_keys = self.list_decryptable_vault_keys().await?;
                disc.unresolved_secrets = collect_unresolved_secrets(&disc, &sealed_keys);
                remaining_unresolved = disc.unresolved_secrets.clone();
                sess.discovery_json = serde_json::to_value(&disc).unwrap_or_default();
                if sess.parity_json.get("dimensions").is_some() {
                    if let Ok(topo) =
                        serde_json::from_value::<TopologyReport>(sess.topology_json.clone())
                    {
                        if let Ok(live) = self.collect_live_snapshot().await {
                            let scorecard = compute_parity_scorecard(&disc, &topo, &live);
                            sess.parity_json = serde_json::to_value(&scorecard).unwrap_or_default();
                        }
                    }
                }
                sess.updated_at = Utc::now();
                self.db.upsert_transition_session(&sess).await?;
            }
        }

        Ok(json!({
            "ok": true,
            "sealed_count": sealed.len(),
            "sealed": sealed,
            "unresolved_secrets": remaining_unresolved,
        }))
    }

    pub(crate) async fn transition_shadow_sync_impl(&self, req_val: Value) -> Result<Value> {
        self.ensure_mutations_allowed("transition_shadow_sync")
            .await?;
        let dry_run = req_val
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let data_dir = self.config.read().await.general.data_dir.clone();
        let exports_dir = data_dir.join("transition").join("exports");
        let validated_export_path = match req_val
            .get("write_config_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(resolve_managed_export_path(&data_dir, raw)?),
            None => None,
        };

        let mut sess = self
            .db
            .get_latest_transition_session()
            .await?
            .ok_or_else(|| {
                MonarrError::Config(
                    "no transition discovery session found; run transition discover first".into(),
                )
            })?;
        let discovery: DiscoveryReport = serde_json::from_value(sess.discovery_json.clone())
            .map_err(|e| MonarrError::Parse(format!("corrupt discovery_json: {e}")))?;
        let topology: TopologyReport = serde_json::from_value(sess.topology_json.clone())
            .map_err(|e| MonarrError::Parse(format!("corrupt topology_json: {e}")))?;
        let plan: TransitionPlan = serde_json::from_value(sess.plan_json.clone())
            .map_err(|e| MonarrError::Parse(format!("corrupt plan_json: {e}")))?;

        if dry_run {
            return Ok(json!({
                "dry_run": true,
                "session_id": sess.id,
                "recommended_modules": plan.recommended_modules,
                "native_indexers_planned": plan.native_indexers.len(),
                "shadow_config_patch": plan.shadow_config_patch,
                "summary_notes": plan.summary_notes,
            }));
        }

        // 1. Take pre-shadow snapshot + online SQLite backup
        let snap_id = self
            .capture_transition_snapshot(&sess.id, "pre-shadow")
            .await?;

        // 2. Apply shadow_config_patch (read_only / dry_run / listen_only) & hydrate secrets from vault
        let mut effective_shadow_patch = plan.shadow_config_patch.clone();
        let cfg_snap = {
            let mut cfg = self.config.write().await;
            cfg.apply_json_patch(&effective_shadow_patch)?;
            hydrate_vault_secrets_into_config(&self.db, &self.vault, &mut cfg).await;
            if !cfg!(feature = "bt-native")
                && cfg.clients.default_backend == TransferBackendKind::NativeBt
            {
                let compiled_default =
                    default_compiled_transfer_backend_with_discovery(&cfg, Some(&discovery));
                cfg.clients.default_backend = compiled_default;
                if let Some(clients_map) = effective_shadow_patch
                    .get_mut("clients")
                    .and_then(Value::as_object_mut)
                {
                    clients_map.insert("default_backend".into(), json!(compiled_default));
                }
            }
            cfg.clone()
        };
        self.sync_live_subsystems_from_config(&cfg_snap).await;
        self.persist_overlay_patch(&effective_shadow_patch).await;

        // 3. Persist harvested native indexers & reload IndexerHub
        let now = Utc::now();
        let mut upserted_indexers = 0usize;
        for ni in &plan.native_indexers {
            let row = NativeIndexerRow {
                id: ni.id.clone(),
                name: ni.name.clone(),
                preset_id: ni.preset_id.clone(),
                kind: ni.kind.clone(),
                url: ni.url.clone(),
                enabled: ni.enabled,
                priority: ni.priority,
                categories: ni.categories.clone(),
                requests_per_minute: ni.requests_per_minute,
                burst: ni.burst,
                max_queries_per_hour: ni.max_queries_per_hour,
                interactive_reserve: ni.interactive_reserve,
                hunt_enabled: ni.hunt_enabled,
                privacy: ni.privacy.clone(),
                api_key_slot: ni.api_key_slot.clone(),
                api_user_slot: ni.api_user_slot.clone(),
                passkey_slot: ni.passkey_slot.clone(),
                cookie_slot: ni.cookie_slot.clone(),
                extra_params: ni.extra_params.clone(),
                created_at: now,
                updated_at: now,
                seed_ratio: None,
                seed_time_mins: None,
                flaresolverr_enabled: false,
            };
            self.db.upsert_native_indexer(&row).await?;
            upserted_indexers += 1;
        }
        let loaded_native = self.load_native_indexers_from_db().await.unwrap_or(0);

        // 4. Persist Maintainerr retention rules safely as dry_run = true
        let mut retention_imported = 0usize;
        for rr in &discovery.ecosystem.retention_rules {
            let id = format!("tx-{}", sanitize_slot_id(&rr.name));
            let row = RetentionRuleRow {
                id,
                name: rr.name.clone(),
                media_kind: MediaKind::Movie,
                min_unwatched_days: rr.min_unwatched_days.unwrap_or(60),
                grace_days: 7,
                respect_hnr_lock: true,
                respect_hardlinks: true,
                dry_run: true,
                enabled: rr.enabled,
                updated_at: now,
            };
            if self.db.upsert_retention_rule(&row).await.is_ok() {
                retention_imported += 1;
            }
        }

        // 5. Optional secret-free monarr.toml output (strictly confined inside {data_dir}/transition/exports)
        let mut wrote_config_file: Option<String> = None;
        if let Some(path) = validated_export_path {
            write_toml_safely_within_exports(&exports_dir, &path, &plan.artifacts.monarr_toml)?;
            wrote_config_file = Some(path.display().to_string());
        }

        // 6. Trigger strictly read-only upstream syncs
        #[cfg(feature = "indexers")]
        let indexers_sync = match self.sync_indexers().await {
            Ok(v) => v,
            Err(e) => json!({ "error": e.to_string() }),
        };
        #[cfg(not(feature = "indexers"))]
        let indexers_sync = json!({ "available": false });

        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        let library_sync = match self
            .discover_library(json!({
                "roots": [],
                "sync_arr": true,
                "dry_run": false,
            }))
            .await
        {
            Ok(v) => v,
            Err(e) => json!({ "error": e.to_string() }),
        };
        #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
        let library_sync = json!({ "available": false });

        #[cfg(feature = "plex")]
        let plex_sync = if self.config.read().await.effective_plex_config().enabled {
            match self.plex_sync().await {
                Ok(v) => Some(v),
                Err(e) => Some(json!({ "error": e.to_string() })),
            }
        } else {
            None
        };
        #[cfg(not(feature = "plex"))]
        let plex_sync: Option<Value> = None;

        // 7. Compute parity scorecard & update session
        let live = self.collect_live_snapshot().await?;
        let scorecard = compute_parity_scorecard(&discovery, &topology, &live);

        sess.phase = TransitionPhase::ShadowSynced.as_str().to_string();
        sess.parity_json = serde_json::to_value(&scorecard).unwrap_or_default();
        sess.updated_at = Utc::now();
        self.db.upsert_transition_session(&sess).await?;

        Ok(json!({
            "dry_run": false,
            "session_id": sess.id,
            "snapshot_id": snap_id,
            "phase": sess.phase,
            "native_indexers_upserted": upserted_indexers,
            "native_indexers_loaded": loaded_native,
            "retention_rules_imported": retention_imported,
            "wrote_config_file": wrote_config_file,
            "indexers_sync": indexers_sync,
            "library_sync": library_sync,
            "plex_sync": plex_sync,
            "parity": scorecard,
        }))
    }

    pub(crate) async fn transition_parity_impl(&self) -> Result<Value> {
        let mut sess = self
            .db
            .get_latest_transition_session()
            .await?
            .ok_or_else(|| {
                MonarrError::Config(
                    "no transition session found; run transition discover first".into(),
                )
            })?;
        let discovery: DiscoveryReport = serde_json::from_value(sess.discovery_json.clone())
            .map_err(|e| MonarrError::Parse(format!("corrupt discovery_json: {e}")))?;
        let topology: TopologyReport = serde_json::from_value(sess.topology_json.clone())
            .map_err(|e| MonarrError::Parse(format!("corrupt topology_json: {e}")))?;

        let live = self.collect_live_snapshot().await?;
        let scorecard = compute_parity_scorecard(&discovery, &topology, &live);

        let next_phase = if sess.phase == TransitionPhase::CutOver.as_str() {
            TransitionPhase::CutOver
        } else {
            match scorecard.readiness {
                CutoverReadiness::Ready | CutoverReadiness::ReadyWithWarnings => {
                    TransitionPhase::CutoverReady
                }
                CutoverReadiness::Blocked => TransitionPhase::ParityVerified,
            }
        };

        sess.phase = next_phase.as_str().to_string();
        sess.parity_json = serde_json::to_value(&scorecard).unwrap_or_default();
        sess.updated_at = Utc::now();
        self.db.upsert_transition_session(&sess).await?;

        Ok(json!({
            "session_id": sess.id,
            "phase": sess.phase,
            "parity": scorecard,
        }))
    }

    pub(crate) async fn transition_cutover_impl(&self, req_val: Value) -> Result<Value> {
        let req = parse_cutover_request(req_val)?;
        if !req.dry_run {
            self.ensure_mutations_allowed("transition_cutover").await?;
        }

        let mut sess = self
            .db
            .get_latest_transition_session()
            .await?
            .ok_or_else(|| {
                MonarrError::Config(
                    "no transition session found; run transition discover + shadow sync first"
                        .into(),
                )
            })?;
        let discovery: DiscoveryReport = serde_json::from_value(sess.discovery_json.clone())
            .map_err(|e| MonarrError::Parse(format!("corrupt discovery_json: {e}")))?;

        if !req.dry_run {
            if sess.phase == TransitionPhase::Idle.as_str()
                || sess.phase == TransitionPhase::Discovered.as_str()
            {
                return Err(MonarrError::Policy(
                    "cannot apply cutover before shadow sync; run transition shadow first".into(),
                ));
            }
            let topology: TopologyReport = serde_json::from_value(sess.topology_json.clone())
                .map_err(|e| MonarrError::Parse(format!("corrupt topology_json: {e}")))?;
            let live = self.collect_live_snapshot().await?;
            let scorecard = compute_parity_scorecard(&discovery, &topology, &live);
            sess.parity_json = serde_json::to_value(&scorecard).unwrap_or_default();
            if scorecard.readiness == CutoverReadiness::Blocked {
                let reason = scorecard
                    .blockers
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "parity scorecard is blocked".into());
                return Err(MonarrError::Policy(format!(
                    "cutover preflight blocked: {reason}"
                )));
            }
        }

        let cut_opts = self.transition_cutover_options().await;
        let mut cut_plan = build_cutover_patch_with_options(&discovery, &req, &cut_opts);
        let bind_port = self
            .config
            .read()
            .await
            .web
            .bind_addr
            .rsplit_once(':')
            .and_then(|(_, p)| p.parse::<u16>().ok())
            .unwrap_or(8787);
        cut_plan.proxy_snippets =
            build_proxy_snippets_for_target(&format!("127.0.0.1:{bind_port}"));

        if req.dry_run {
            let res = CutoverResult {
                dry_run: true,
                snapshot_id: None,
                domains: cut_plan.domains,
                enabled_modules: cut_plan.enable_modules,
                stop_commands: cut_plan.stop_commands,
                proxy_snippets: cut_plan.proxy_snippets,
                transfer_migration: None,
                warnings: cut_plan.warnings,
            };
            return serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()));
        }

        let snap_id = self
            .capture_transition_snapshot(&sess.id, "pre-cutover")
            .await?;

        let mut effective_patch = cut_plan.config_patch.clone();
        let cfg_after_patch = {
            let mut cfg = self.config.write().await;

            // Guard against partial `clients.qbittorrent` / `clients.transmission` merge when client is absent
            if let Some(clients_patch) = effective_patch
                .get_mut("clients")
                .and_then(Value::as_object_mut)
            {
                if clients_patch.contains_key("qbittorrent") && cfg.clients.qbittorrent.is_none() {
                    clients_patch.remove("qbittorrent");
                    if cfg.clients.qbittorrent_instances.is_empty() {
                        cut_plan.warnings.push(
                            "Skipped setting clients.qbittorrent.read_only=false because no qBittorrent client is configured."
                                .into(),
                        );
                    }
                }
                if clients_patch.contains_key("transmission") && cfg.clients.transmission.is_none()
                {
                    clients_patch.remove("transmission");
                    cut_plan.warnings.push(
                        "Skipped setting clients.transmission.read_only=false because no Transmission client is configured."
                            .into(),
                    );
                }
                if cut_plan.domains.contains(&CutoverDomain::Transfers)
                    && !cfg.clients.qbittorrent_instances.is_empty()
                {
                    for qb in &mut cfg.clients.qbittorrent_instances {
                        qb.read_only = false;
                    }
                    if let Ok(instances_val) =
                        serde_json::to_value(&cfg.clients.qbittorrent_instances)
                    {
                        clients_patch.insert("qbittorrent_instances".into(), instances_val);
                    }
                }
            }

            cfg.apply_json_patch(&effective_patch)?;
            hydrate_vault_secrets_into_config(&self.db, &self.vault, &mut cfg).await;
            if !cfg!(feature = "bt-native")
                && cfg.clients.default_backend == TransferBackendKind::NativeBt
            {
                let compiled_default = default_compiled_transfer_backend(&cfg);
                cfg.clients.default_backend = compiled_default;
            }
            for &m in &cut_plan.enable_modules {
                cfg.modules.set_enabled(m, true);
            }
            cfg.clone()
        };

        // Enable compiled modules in registry outside the config write lock
        let mut enabled_modules = Vec::new();
        let mut unavailable_modules = Vec::new();
        for &m in &cut_plan.enable_modules {
            match self.registry.set_enabled(m, true).await {
                Ok(_) => enabled_modules.push(m),
                Err(MonarrError::ModuleNotCompiled(id)) => {
                    unavailable_modules.push(m);
                    cut_plan.warnings.push(format!(
                        "Module '{}' not compiled in this build ({id}); skipped.",
                        m.as_str()
                    ));
                }
                Err(MonarrError::ModuleUnavailable(msg)) => {
                    unavailable_modules.push(m);
                    cut_plan.warnings.push(format!(
                        "Module '{}' not compiled in this build ({msg}); skipped.",
                        m.as_str()
                    ));
                }
                Err(err) => return Err(err),
            }
        }

        let final_cfg = if unavailable_modules.is_empty() {
            cfg_after_patch
        } else {
            let mut cfg = self.config.write().await;
            for &m in &unavailable_modules {
                cfg.modules.set_enabled(m, false);
            }
            if let Some(mods_map) = effective_patch
                .get_mut("modules")
                .and_then(Value::as_object_mut)
            {
                for m in &unavailable_modules {
                    mods_map.remove(monarr_transition::module_config_key(*m));
                }
            }
            cfg.clone()
        };

        self.sync_live_subsystems_from_config(&final_cfg).await;
        self.persist_overlay_patch(&effective_patch).await;

        // Optional non-whitelist transfer migration (requires both bt-native and bt-external)
        let transfer_migration = if req.migrate_non_whitelist_transfers {
            #[cfg(all(feature = "bt-native", feature = "bt-external"))]
            {
                let mig_req = monarr_core::TransferMigrationRequest {
                    source_backend: monarr_core::TransferBackendKind::Qbittorrent,
                    target_backend: monarr_core::TransferBackendKind::NativeBt,
                    tracker_filter: None,
                    info_hashes: Vec::new(),
                    remove_source: false,
                    start_paused: false,
                    skip_hash_check: true,
                    flip_tracker_route: false,
                    settle_ms: 250,
                    dry_run: false,
                };
                match monarr_clients::migrate::migrate_transfers(&self.transfers, &mig_req).await {
                    Ok(rep) => serde_json::to_value(rep).ok(),
                    Err(e) => Some(json!({ "error": e.to_string() })),
                }
            }
            #[cfg(not(all(feature = "bt-native", feature = "bt-external")))]
            {
                Some(
                    json!({ "skipped": "transfer migration requires both bt-native and bt-external features" }),
                )
            }
        } else {
            None
        };

        sess.phase = TransitionPhase::CutOver.as_str().to_string();
        let mut combined_domains = sess.cutover_domains.clone();
        for d in &cut_plan.domains {
            combined_domains.push(d.as_str().to_string());
        }
        sess.cutover_domains = normalize_cutover_domain_list(&combined_domains);
        sess.updated_at = Utc::now();
        self.db.upsert_transition_session(&sess).await?;

        let res = CutoverResult {
            dry_run: false,
            snapshot_id: Some(snap_id),
            domains: cut_plan.domains,
            enabled_modules,
            stop_commands: cut_plan.stop_commands,
            proxy_snippets: cut_plan.proxy_snippets,
            transfer_migration,
            warnings: cut_plan.warnings,
        };
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(crate) async fn transition_rollback_impl(&self, req_val: Value) -> Result<Value> {
        let dry_run = req_val
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let requested_snap_id = req_val
            .get("snapshot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if !dry_run {
            self.ensure_mutations_allowed("transition_rollback").await?;
        }

        let mut sess = self
            .db
            .get_latest_transition_session()
            .await?
            .ok_or_else(|| MonarrError::Config("no transition session found".into()))?;
        let discovery: DiscoveryReport = serde_json::from_value(sess.discovery_json.clone())
            .unwrap_or(DiscoveryReport {
                discovered_at: Utc::now(),
                docker_available: false,
                docker_error: None,
                apps: Vec::new(),
                ecosystem: Default::default(),
                secrets_sealed_count: 0,
                unresolved_secrets: Vec::new(),
                warnings: Vec::new(),
            });

        let snap = if let Some(sid) = requested_snap_id {
            self.db.get_transition_snapshot(sid).await?
        } else {
            self.db
                .list_transition_snapshots(&sess.id)
                .await?
                .into_iter()
                .next()
        }
        .ok_or_else(|| MonarrError::NotFound("no transition rollback snapshot found".into()))?;

        let (_, restart_commands) = build_runbooks(&discovery.apps);
        let restored_modules: Vec<String> = snap
            .modules_json
            .as_object()
            .map(|m| {
                m.iter()
                    .filter(|(_, v)| v.as_bool() == Some(true))
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default();

        if dry_run {
            let res = RollbackResult {
                dry_run: true,
                snapshot_id: snap.id,
                snapshot_label: snap.label,
                restored_modules,
                restart_commands,
                note: "Dry-run: would restore config overlay, affected DB/KV tables, and reset automation flags + compat shims to safe defaults.".into(),
            };
            return serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()));
        }

        // 1. Restore overlay & load captured DB/KV snapshot bundle
        self.db
            .set_kv("runtime:config_overlay", &snap.config_overlay_json)
            .await?;
        let snap_state_key = format!("transition:snapshot_state:{}", snap.id);
        let snap_state: Option<SnapshotDbState> = self
            .db
            .get_kv(&snap_state_key)
            .await
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_value(v).ok());

        if let Some(ref st) = snap_state {
            // Restore native_indexers rows & prune deleted runtime indexers
            let keep_idx_ids: HashSet<String> =
                st.native_indexers.iter().map(|r| r.id.clone()).collect();
            for existing_row in self.db.list_native_indexers().await.unwrap_or_default() {
                if !keep_idx_ids.contains(&existing_row.id) {
                    let _ = self.db.delete_native_indexer(&existing_row.id).await;
                    #[cfg(feature = "indexers")]
                    let _ = self.indexers.remove_runtime_indexer(&existing_row.id).await;
                }
            }
            for row in &st.native_indexers {
                let _ = self.db.upsert_native_indexer(row).await;
            }

            // Restore retention_rules rows
            let keep_ret_ids: HashSet<String> =
                st.retention_rules.iter().map(|r| r.id.clone()).collect();
            for existing_rule in self.db.list_retention_rules().await.unwrap_or_default() {
                if !keep_ret_ids.contains(&existing_rule.id) {
                    let _ = self.db.delete_retention_rule(&existing_rule.id).await;
                }
            }
            for row in &st.retention_rules {
                let _ = self.db.upsert_retention_rule(row).await;
            }

            // Restore KV client/plex settings
            let _ = self
                .restore_optional_kv("clients:tracker_routes", st.tracker_routes_kv.as_ref())
                .await;
            let _ = self
                .restore_optional_kv("clients:default_backend", st.default_backend_kv.as_ref())
                .await;
            let _ = self
                .restore_optional_kv("plex:runtime_config", st.plex_runtime_kv.as_ref())
                .await;

            #[cfg(feature = "racer")]
            {
                let keep_net_ids: HashSet<&str> =
                    st.racer_network_ids.iter().map(String::as_str).collect();
                for row in self.racer_store.list_networks().await.unwrap_or_default() {
                    if !keep_net_ids.contains(row.id.as_str()) {
                        let _ = self.racer_store.delete_network(&row.id).await;
                    }
                }
                let _ = self.racer_store.set_listen_only(st.racer_listen_only).await;
            }

            #[cfg(feature = "notifications")]
            {
                let keep_notif_ids: HashSet<&str> = st
                    .notification_channel_ids
                    .iter()
                    .map(String::as_str)
                    .collect();
                for ch in self.notifiarr.list_db_channels().await.unwrap_or_default() {
                    if ch.id.starts_with("cfg-live-") && !keep_notif_ids.contains(ch.id.as_str()) {
                        let _ = self.notifiarr.delete_db_channel(&ch.id).await;
                    }
                }
            }
        }

        // 2. Rebuild live config from immutable base_config + snapshot overlay + safe reset flags
        let safe_reset_patch = json!({
            "media": {
                "tv_automation_enabled": false,
                "tv_automation_dry_run": true,
                "movie_automation_enabled": false,
                "movie_automation_dry_run": true,
                "auto_import_on_complete": false,
            },
            "racer": { "listen_only": true },
            "guardian": { "dry_run": true },
            "crossseed": { "enabled_on_complete": false },
            "arr": {
                "requests": { "enabled": false },
                "retention": { "enabled": false, "dry_run": true },
            },
            "web": {
                "enable_sonarr_compat": false,
                "enable_radarr_compat": false,
                "enable_qbit_compat": false,
            }
        });

        let next_cfg = {
            let mut next = self.base_config.clone();
            if snap.config_overlay_json.is_object() {
                let prepared_overlay =
                    crate::runtime::prepare_overlay_for_apply(&snap.config_overlay_json, &next);
                next.apply_json_patch(&prepared_overlay)?;
            }
            if let Some(ref st) = snap_state {
                if let Some(ref routes_val) = st.tracker_routes_kv {
                    if let Ok(routes) = serde_json::from_value(routes_val.clone()) {
                        next.clients.tracker_routes = routes;
                    }
                }
                if let Some(ref def_val) = st.default_backend_kv {
                    if let Ok(def_kind) = serde_json::from_value(def_val.clone()) {
                        next.clients.default_backend = def_kind;
                    }
                }
            }
            next.apply_json_patch(&safe_reset_patch)?;
            if let Some(ref mut qb) = next.clients.qbittorrent {
                qb.read_only = true;
            }
            for qb in &mut next.clients.qbittorrent_instances {
                qb.read_only = true;
            }
            if let Some(ref mut tr) = next.clients.transmission {
                tr.read_only = true;
            }
            if let Ok(restored_mods) = serde_json::from_value::<monarr_core::config::ModulesConfig>(
                snap.modules_json.clone(),
            ) {
                next.modules = restored_mods;
            }
            if !cfg!(feature = "bt-native")
                && next.clients.default_backend == TransferBackendKind::NativeBt
            {
                next.clients.default_backend = default_compiled_transfer_backend(&next);
            }
            hydrate_vault_secrets_into_config(&self.db, &self.vault, &mut next).await;

            let mut cfg_guard = self.config.write().await;
            *cfg_guard = next.clone();
            next
        };

        // 3. Synchronize module registry, live subsystems & indexers without holding config lock
        for &m in ModuleId::ALL {
            let en = next_cfg.modules.is_enabled(m);
            let _ = self.registry.set_enabled(m, en).await;
        }
        self.sync_live_subsystems_from_config(&next_cfg).await;
        let _ = self.load_native_indexers_from_db().await;

        sess.phase = TransitionPhase::RolledBack.as_str().to_string();
        sess.cutover_domains.clear();
        sess.updated_at = Utc::now();
        self.db.upsert_transition_session(&sess).await?;

        let res = RollbackResult {
            dry_run: false,
            snapshot_id: snap.id,
            snapshot_label: snap.label,
            restored_modules,
            restart_commands,
            note: "Rolled back Monarr to pre-cutover shadow/safe state (config overlay, DB tables, KV state, and live subsystems restored).".into(),
        };
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(crate) async fn transition_artifacts_impl(&self) -> Result<Value> {
        let sess = self
            .db
            .get_latest_transition_session()
            .await?
            .ok_or_else(|| {
                MonarrError::Config(
                    "no transition session found; run transition discover first".into(),
                )
            })?;
        let plan: TransitionPlan = serde_json::from_value(sess.plan_json)
            .map_err(|e| MonarrError::Parse(format!("corrupt plan_json: {e}")))?;
        let artifacts: TransitionArtifacts = match (
            serde_json::from_value::<DiscoveryReport>(sess.discovery_json),
            serde_json::from_value::<TopologyReport>(sess.topology_json),
        ) {
            (Ok(discovery), Ok(topology)) => {
                let opts = self.transition_plan_options().await;
                build_artifacts_with_options(
                    &discovery,
                    &topology,
                    &plan.recommended_modules,
                    &plan.shadow_config_patch,
                    &opts,
                )
            }
            _ => plan.artifacts,
        };
        serde_json::to_value(artifacts).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn capture_transition_snapshot(&self, session_id: &str, label: &str) -> Result<String> {
        let snap_id = Uuid::new_v4().to_string();
        let overlay = self
            .db
            .get_kv("runtime:config_overlay")
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));
        let modules_json = {
            let cfg = self.config.read().await;
            serde_json::to_value(&cfg.modules).unwrap_or_else(|_| json!({}))
        };

        let db_state = SnapshotDbState {
            native_indexers: self.db.list_native_indexers().await.unwrap_or_default(),
            retention_rules: self.db.list_retention_rules().await.unwrap_or_default(),
            tracker_routes_kv: self
                .db
                .get_kv("clients:tracker_routes")
                .await
                .ok()
                .flatten(),
            default_backend_kv: self
                .db
                .get_kv("clients:default_backend")
                .await
                .ok()
                .flatten(),
            plex_runtime_kv: self.db.get_kv("plex:runtime_config").await.ok().flatten(),
            #[cfg(feature = "racer")]
            racer_network_ids: self
                .racer_store
                .list_networks()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|r| r.id)
                .collect(),
            #[cfg(not(feature = "racer"))]
            racer_network_ids: Vec::new(),
            racer_listen_only: self.config.read().await.racer.listen_only,
            #[cfg(feature = "notifications")]
            notification_channel_ids: self
                .notifiarr
                .list_db_channels()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|c| c.id)
                .collect(),
            #[cfg(not(feature = "notifications"))]
            notification_channel_ids: Vec::new(),
        };
        if let Ok(state_val) = serde_json::to_value(&db_state) {
            let _ = self
                .db
                .set_kv(&format!("transition:snapshot_state:{snap_id}"), &state_val)
                .await;
        }

        let db_backup_path = {
            let data_dir = self.config.read().await.general.data_dir.clone();
            let backup_dir = data_dir.join("backups");
            if std::fs::create_dir_all(&backup_dir).is_ok() {
                let ts = Utc::now().format("%Y%m%dT%H%M%SZ");
                let dest = backup_dir.join(format!("transition-{label}-{ts}-{}.db", &snap_id[..8]));
                if self.db.backup_into(&dest).await.is_ok() {
                    Some(dest.display().to_string())
                } else {
                    None
                }
            } else {
                None
            }
        };

        self.db
            .insert_transition_snapshot(&TransitionSnapshotRow {
                id: snap_id.clone(),
                session_id: session_id.to_string(),
                label: label.to_string(),
                config_overlay_json: overlay,
                modules_json,
                db_backup_path,
                created_at: Utc::now(),
            })
            .await?;
        Ok(snap_id)
    }

    async fn persist_overlay_patch(&self, patch: &Value) {
        let sanitized_patch = sanitize_config_patch_for_overlay(patch);
        if sanitized_patch.as_object().is_some_and(|m| !m.is_empty()) {
            let mut overlay = self
                .db
                .get_kv("runtime:config_overlay")
                .await
                .ok()
                .flatten()
                .filter(|v| v.is_object())
                .unwrap_or_else(|| json!({}));
            merge_json_overlay(&mut overlay, &sanitized_patch);
            let _ = self.db.set_kv("runtime:config_overlay", &overlay).await;
        }
    }

    async fn push_live_arr_sources(&self, cfg: &MonarrConfig) {
        let _ = cfg;
        #[cfg(feature = "indexers")]
        self.indexers.set_arr_sources(cfg.arr_sync.clone()).await;
        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        self.media.set_arr_sources(cfg.arr_sync.clone());
    }

    pub(crate) async fn sync_live_subsystems_from_config(&self, cfg: &MonarrConfig) {
        // 1. Live Web / compat shim flags & compat keys
        *self.live_web_cfg.write().await = cfg.web.clone();

        // 2. Arr sync sources & indexers hub / vault-backed trackers
        self.push_live_arr_sources(cfg).await;
        #[cfg(feature = "indexers")]
        {
            self.indexers
                .configure_proxy(cfg.indexers_proxy.clone())
                .await;
            self.indexers
                .set_torznab_proxy_enabled(cfg.web.enable_torznab_proxy);
            if let Err(err) = self.wire_btn_secret().await {
                tracing::warn!(error = %err, "failed wiring btn secret during subsystem sync");
            }
            if let Err(err) = self.wire_ptp_secret().await {
                tracing::warn!(error = %err, "failed wiring ptp secret during subsystem sync");
            }
        }

        // 3. Media automation & TMDB key
        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        {
            self.media.update_media_config(cfg.media.clone());
            self.media
                .set_mutation_policy(cfg.general.mutation_policy());
            self.media.set_tmdb_api_key(cfg.media.tmdb_api_key.clone());
            #[cfg(feature = "plex")]
            self.media
                .set_plex_handled_externally(cfg.modules.is_enabled(ModuleId::Plex));
        }

        // 4. Guardian & Cleanuperr
        #[cfg(feature = "guardian")]
        {
            self.guardian.update_config(cfg.guardian.clone());
            self.guardian
                .set_mutation_policy(cfg.general.mutation_policy());
            self.cleanuperr_runner.update_config(
                cfg.guardian.cleanuperr.clone(),
                cfg.general.mutation_policy(),
            );
        }

        // 5. CrossSeed
        #[cfg(feature = "crossseed")]
        self.crossseed.update_config(cfg.crossseed.clone()).await;

        // 6. Racer listen_only, DB networks & supervisor
        #[cfg(feature = "racer")]
        {
            self.racer.set_listen_only(cfg.racer.listen_only);
            let _ = self
                .racer_store
                .set_listen_only(cfg.racer.listen_only)
                .await;
            if cfg.modules.is_enabled(ModuleId::Racer) {
                let _ = self
                    .racer_store
                    .migrate_toml_networks_if_empty(&cfg.racer.irc_networks)
                    .await;
                let _ = self.reconcile_racer_networks().await;
            } else {
                self.racer_supervisor.stop_all().await;
            }
        }

        // 7. TransferRouter default backend, tracker routes (pruned + updated), approved trackers, and external clients
        let compiled_default = default_compiled_transfer_backend(cfg);
        #[cfg(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        {
            self.transfers.set_default_backend(compiled_default);
            let desired_domains: HashSet<String> = cfg
                .clients
                .tracker_routes
                .keys()
                .map(|k| k.trim().to_ascii_lowercase())
                .filter(|k| !k.is_empty())
                .collect();
            let (_, existing_routes) = self.transfers.routing_snapshot();
            for existing_domain in existing_routes.keys() {
                if !desired_domains.contains(&existing_domain.trim().to_ascii_lowercase()) {
                    let _ = self.transfers.remove_tracker_route(existing_domain);
                }
            }
            for (domain, backend) in &cfg.clients.tracker_routes {
                self.transfers.set_tracker_route(domain.clone(), *backend);
            }
            self.transfers
                .set_approved_native_trackers(cfg.bt_native.approved_private_trackers.clone());
        }

        #[cfg(feature = "bt-external")]
        {
            let mut next_ext: Vec<std::sync::Arc<dyn monarr_core::TransferBackend>> = Vec::new();
            if let Some(ref qb_cfg) = cfg.clients.qbittorrent {
                if let Ok(qb) = monarr_clients::QbittorrentBackend::new(qb_cfg.clone()) {
                    next_ext.push(std::sync::Arc::new(qb));
                }
            }
            for qb_cfg in &cfg.clients.qbittorrent_instances {
                if let Ok(qb) = monarr_clients::QbittorrentBackend::new(qb_cfg.clone()) {
                    next_ext.push(std::sync::Arc::new(qb));
                }
            }
            if let Some(ref tr_cfg) = cfg.clients.transmission {
                if let Ok(tr) = monarr_clients::TransmissionBackend::new(tr_cfg.clone()) {
                    next_ext.push(std::sync::Arc::new(tr));
                }
            }
            *self.bt_external_backends.write().await = next_ext.clone();
            self.transfers
                .unregister_backend_kind(monarr_core::TransferBackendKind::Qbittorrent)
                .await;
            self.transfers
                .unregister_backend_kind(monarr_core::TransferBackendKind::Transmission)
                .await;
            if self.registry.is_enabled_sync(ModuleId::BtExternal) {
                for b in next_ext {
                    self.transfers.register_backend(b).await;
                }
            }
        }

        // Persist client routing state to KV for restart consistency
        if let Ok(def_val) = serde_json::to_value(compiled_default) {
            let _ = self.db.set_kv("clients:default_backend", &def_val).await;
        }
        if let Ok(routes_val) = serde_json::to_value(&cfg.clients.tracker_routes) {
            let _ = self.db.set_kv("clients:tracker_routes", &routes_val).await;
        }

        // 8. Plex & companion ecosystem engines
        #[cfg(feature = "plex")]
        {
            self.plex.update_config(cfg);
            let plex_rt = json!({
                "enabled": cfg.plex.enabled,
                "url": cfg.plex.url,
                "machine_id": cfg.plex.machine_id,
                "sections": cfg.plex.sections,
                "path_mappings": cfg.plex.path_mappings,
                "artwork_mode": cfg.plex.artwork_mode,
                "defer_maintenance_during_streams": cfg.plex.defer_maintenance_during_streams,
            });
            let _ = self.db.set_kv("plex:runtime_config", &plex_rt).await;
        }

        #[cfg(feature = "requests")]
        self.seerr.update_config(cfg.arr.requests.clone());
        #[cfg(feature = "retention")]
        self.maintainerr.update_config(cfg.arr.retention.clone());
        #[cfg(feature = "collections")]
        self.kometa.update_cfg(cfg.arr.collections.clone());
        #[cfg(feature = "policy-sync")]
        self.recyclarr.update_config(cfg.arr.policy_sync.clone());
        #[cfg(feature = "media-subtitles")]
        self.bazarr.update_config(
            cfg.media.subtitle_languages.clone(),
            cfg.media
                .opensubtitles_api_key
                .as_ref()
                .map(|s| s.expose_secret().to_string()),
        );

        // 9. Notifications channels (sync config-declared channels to DB channels when missing/updated)
        // TODO(integrator): add `NotificationsEngine::update_config` in monarr-arr so static settings like `dry_run` also live-reload cleanly.
        #[cfg(feature = "notifications")]
        {
            let existing = self.notifiarr.list_db_channels().await.unwrap_or_default();
            for ch in &cfg.arr.notifications.channels {
                let sync_id = format!("cfg-live-{}", sanitize_slot_id(&ch.name));
                let already_named = existing
                    .iter()
                    .any(|r| r.id != sync_id && r.name.eq_ignore_ascii_case(ch.name.trim()));
                if already_named {
                    continue;
                }
                let input = monarr_arr::ops::notifiarr::UpsertNotificationChannelInput {
                    id: Some(sync_id),
                    name: ch.name.clone(),
                    kind: ch.kind.clone(),
                    target: ch.target.clone(),
                    enabled: ch.enabled,
                    events: Vec::new(),
                    secret: ch.webhook_secret.clone(),
                    config_json: json!({ "allow_local": ch.allow_local }),
                    rate_limit_rpm: 30,
                    min_severity: Default::default(),
                    include_tags: Vec::new(),
                };
                let _ = self.notifiarr.upsert_db_channel(input).await;
            }
        }
    }

    async fn collect_live_snapshot(&self) -> Result<MonarrLiveSnapshot> {
        let (tv_cnt, movie_cnt) = self.db.count_catalog_items().await?;
        let total_cnt = self.db.count_all_catalog_items().await?;
        let catalog_items = usize::try_from(total_cnt.max(0)).unwrap_or(0);
        let tv_items = usize::try_from(tv_cnt.max(0)).unwrap_or(0);
        let movie_items = usize::try_from(movie_cnt.max(0)).unwrap_or(0);

        let quality_profiles = self.db.list_quality_profiles(None).await?.len();
        let custom_formats = self.db.list_custom_formats(None).await?.len();
        let native_indexers = self.db.list_native_indexers().await?.len();
        let sealed_vault_keys = self.list_decryptable_vault_keys().await?;

        #[cfg(feature = "indexers")]
        let indexers_total = self.indexers.list_status().await.len().max(native_indexers);
        #[cfg(not(feature = "indexers"))]
        let indexers_total = native_indexers;

        #[cfg(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        let (transfers_total, qbit_reachable) = {
            let t = self.list_transfers().await.map(|v| v.len()).unwrap_or(0);
            let q =
                self.transfers.client_versions().await.into_iter().any(|c| {
                    c.backend == monarr_core::TransferBackendKind::Qbittorrent && c.reachable
                });
            (t, q)
        };
        #[cfg(not(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        )))]
        let (transfers_total, qbit_reachable) = (0usize, false);

        #[cfg(feature = "plex")]
        let plex_connected = if matches!(
            self.plex.status_snapshot().await.health,
            monarr_plex::PlexHealth::Connected { .. }
        ) {
            true
        } else if self.config.read().await.effective_plex_config().enabled {
            match self.plex.build_client() {
                Ok(client) => matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(2), client.identity(),)
                        .await,
                    Ok(Ok(_))
                ),
                Err(_) => false,
            }
        } else {
            false
        };
        #[cfg(not(feature = "plex"))]
        let plex_connected = false;

        let tracker_routes = self.config.read().await.clients.tracker_routes.clone();

        Ok(MonarrLiveSnapshot {
            catalog_items,
            tv_items,
            movie_items,
            quality_profiles,
            custom_formats,
            indexers_total,
            native_indexers,
            transfers_total,
            qbit_reachable,
            plex_connected,
            sealed_vault_keys,
            tracker_routes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_kernel::ControlPlane;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct TempCleanup(PathBuf);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_monarr_config(dir: &Path) -> MonarrConfig {
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.to_path_buf();
        cfg.bt_native.listen_addr = "127.0.0.1:0".to_string();
        cfg
    }

    #[tokio::test]
    async fn runtime_transition_lifecycle_discover_shadow_parity_cutover_and_rollback() {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("monarr-data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let media_tv = base_tmp.join("media/tv");
        std::fs::create_dir_all(&media_tv).unwrap();

        // Mock live Sonarr HTTP server
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = if req.contains("GET /ping") {
                        r#"{"status":"OK"}"#
                    } else if req.contains("GET /api/v3/series") {
                        r#"[{"id":1,"title":"Severance","year":2022,"tvdbId":371980,"imdbId":"tt11280740","monitored":true,"path":"/media/tv/Severance","statistics":{"episodeFileCount":0,"episodeCount":9}}]"#
                    } else if req.contains("GET /api/v3/blocklist") {
                        r#"{"records":[]}"#
                    } else if req.contains("GET /api/v3/config/naming") {
                        "{}"
                    } else {
                        "[]"
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        // Fixture Sonarr directory with config.xml pointing to our mock HTTP port
        let sonarr_dir = base_tmp.join("apps/sonarr");
        std::fs::create_dir_all(&sonarr_dir).unwrap();
        std::fs::write(
            sonarr_dir.join("config.xml"),
            format!(
                "<Config><Port>{}</Port><ApiKey>sonarr-fixture-key</ApiKey><InstanceName>Sonarr</InstanceName></Config>",
                addr.port()
            ),
        )
        .unwrap();

        let cfg = test_monarr_config(&data_dir);
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        // 1. Status starts Idle + first_boot_recommended
        let st0 = rt.transition_status().await.unwrap();
        assert_eq!(st0["phase"], "idle");
        assert_eq!(st0["first_boot_recommended"], true);

        // 2. Discover seals secrets in vault & never leaks API key in response
        let disc = rt
            .transition_discover(json!({
                "search_roots": [base_tmp.join("apps")],
                "probe_localhost": false,
                "use_default_paths": false
            }))
            .await
            .unwrap();
        assert_eq!(disc["phase"], "discovered");
        assert!(!disc.to_string().contains("sonarr-fixture-key"));

        // 3. Shadow sync hydrates secrets, writes optional secret-free TOML, and runs parity
        let gen_toml = data_dir
            .join("transition")
            .join("exports")
            .join("monarr.generated.toml");
        let sh = rt
            .transition_shadow_sync(json!({
                "dry_run": false,
                "write_config_path": gen_toml
            }))
            .await
            .unwrap();
        assert_eq!(sh["phase"], "shadow_synced");
        assert!(gen_toml.exists());
        let toml_text = std::fs::read_to_string(&gen_toml).unwrap();
        assert!(!toml_text.contains("sonarr-fixture-key"));
        assert!(rt.config.read().await.media.tv_automation_dry_run);

        // 4. Parity check advances phase
        let par = rt.transition_parity().await.unwrap();
        assert!(matches!(
            par["phase"].as_str(),
            Some("cutover_ready") | Some("parity_verified")
        ));

        // 5. Cutover dry-run leaves dry_run=true, apply flips TV active + creates snapshot
        let dry_cut = rt
            .transition_cutover(json!({ "domains": ["tv"], "dry_run": true }))
            .await
            .unwrap();
        assert_eq!(dry_cut["dry_run"], true);
        assert!(rt.config.read().await.media.tv_automation_dry_run);

        let live_cut = rt
            .transition_cutover(json!({ "domains": ["tv"], "dry_run": false }))
            .await
            .unwrap();
        assert_eq!(live_cut["dry_run"], false);
        assert!(!rt.config.read().await.media.tv_automation_dry_run);
        assert!(rt.config.read().await.web.enable_sonarr_compat);

        // 6. Rollback restores safe shadow defaults
        let rb = rt
            .transition_rollback(json!({ "dry_run": false }))
            .await
            .unwrap();
        assert_eq!(rb["dry_run"], false);
        assert!(rt.config.read().await.media.tv_automation_dry_run);
        assert!(!rt.config.read().await.web.enable_sonarr_compat);

        server.abort();
    }

    #[tokio::test]
    async fn transition_write_config_path_rejects_traversal_absolute_symlinks_and_non_toml() {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-path-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let cfg = test_monarr_config(&data_dir);
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        rt.transition_discover(json!({
            "search_roots": [base_tmp.join("none")],
            "probe_localhost": false,
            "use_default_paths": false
        }))
        .await
        .unwrap();

        let outside_abs = base_tmp.join("escaped.toml");
        for bad in [
            "../escaped.toml",
            "sub/../../escaped.toml",
            "exports/notes.txt",
            outside_abs.to_string_lossy().as_ref(),
        ] {
            assert!(
                rt.transition_shadow_sync(json!({
                    "dry_run": true,
                    "write_config_path": bad
                }))
                .await
                .is_err(),
                "must reject unsafe write_config_path: {bad}"
            );
            assert!(!outside_abs.exists());
        }

        #[cfg(unix)]
        {
            let exports = data_dir.join("transition").join("exports");
            std::fs::create_dir_all(&exports).unwrap();
            let symlink_dest = exports.join("symlinked.toml");
            std::os::unix::fs::symlink(&outside_abs, &symlink_dest).unwrap();
            assert!(
                rt.transition_shadow_sync(json!({
                    "dry_run": false,
                    "write_config_path": "symlinked.toml"
                }))
                .await
                .is_err(),
                "must reject symlink escaping exports dir"
            );
            assert!(!outside_abs.exists());
        }

        // Valid relative .toml inside transition/exports succeeds cleanly
        let ok = rt
            .transition_shadow_sync(json!({
                "dry_run": false,
                "write_config_path": "nested/monarr.generated.toml"
            }))
            .await
            .unwrap();
        let written = PathBuf::from(ok["wrote_config_file"].as_str().unwrap());
        assert!(written.exists());
        let exports_canon =
            std::fs::canonicalize(data_dir.join("transition").join("exports")).unwrap();
        assert!(written.starts_with(&exports_canon));
    }

    #[tokio::test]
    async fn transition_submit_secrets_enforces_lock_allowlist_and_live_sync() {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-sec-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let mut cfg = test_monarr_config(&data_dir);
        cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
            id: Some("qbittorrent".into()),
            url: "http://127.0.0.1:8080".into(),
            username: "admin".into(),
            password: SecretString::new("old-pw"),
            default_category: None,
            read_only: true,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 4,
        });
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        // Disallowed keys must fail loudly without touching vault
        for bad_key in [
            "web.auth_token",
            "mcp.auth_token",
            "invalid:colon",
            "",
            "system.root_password",
        ] {
            let err = rt
                .transition_submit_secrets(json!({
                    "secrets": [{ "key": bad_key, "value": "SENTINEL-BAD-KEY-123" }]
                }))
                .await;
            assert!(err.is_err(), "expected key '{bad_key}' to be rejected");
        }

        // Lock mutations guard must reject submit_secrets
        {
            let mut g = rt.config.write().await;
            g.general.lock_runtime_mutations = true;
        }
        let locked_err = rt
            .transition_submit_secrets(json!({
                "secrets": [{ "key": "clients.qbittorrent.password", "value": "SENTINEL-LOCKED" }]
            }))
            .await;
        assert!(locked_err.is_err());

        {
            let mut g = rt.config.write().await;
            g.general.lock_runtime_mutations = false;
        }

        let res = rt
            .transition_submit_secrets(json!({
                "secrets": [
                    { "key": "clients.qbittorrent.password", "value": "SENTINEL-QBIT-9988" },
                    { "key": "web.sonarr_compat_api_key", "value": "SENTINEL-SONARR-7766" }
                ]
            }))
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["sealed_count"], 2);
        // Zero-leakage check
        let serialized = res.to_string();
        assert!(!serialized.contains("SENTINEL-QBIT-9988"));
        assert!(!serialized.contains("SENTINEL-SONARR-7766"));

        // Forced re-hydration + live web config sync happened immediately
        assert_eq!(
            rt.config
                .read()
                .await
                .clients
                .qbittorrent
                .as_ref()
                .unwrap()
                .password
                .expose_secret(),
            "SENTINEL-QBIT-9988"
        );
        assert_eq!(
            rt.live_web_cfg
                .read()
                .await
                .sonarr_compat_api_key
                .as_ref()
                .unwrap()
                .expose_secret(),
            "SENTINEL-SONARR-7766"
        );
    }

    #[tokio::test]
    async fn vault_key_persists_across_restart_and_explicit_missing_file_fails_loudly() {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-vault-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        // 1. Explicit invalid MONARR_VAULT_KEY_FILE fails loudly (no silent ephemeral fallback!)
        let missing_key_path = base_tmp.join("does-not-exist/vault.key");
        let missing_err = crate::runtime::init_persistent_vault(
            &data_dir,
            Some(missing_key_path.to_str().unwrap()),
            None,
        );
        assert!(missing_err.is_err());

        let bad_hex_err = crate::runtime::init_persistent_vault(&data_dir, None, Some("not-hex"));
        assert!(bad_hex_err.is_err());

        // 2. Without env vars, auto-generated key persists cleanly across restart
        {
            let cfg1 = test_monarr_config(&data_dir);
            let db1 = Database::open(&cfg1.resolved_db_path()).unwrap();
            let (vault1, src1) =
                crate::runtime::init_persistent_vault(&data_dir, None, None).unwrap();
            assert_eq!(src1, "data_dir");
            assert!(data_dir.join(".vault.key").is_file());

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(data_dir.join(".vault.key"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600);
            }

            let (ct, nonce) = vault1
                .seal("web.radarr_compat_api_key", "SENTINEL-PERSIST-KEY-4455")
                .unwrap();
            db1.upsert_vault_secret(
                "web.radarr_compat_api_key",
                &ct,
                &nonce,
                "Radarr Compat",
                "SENT...4455",
            )
            .await
            .unwrap();
        }

        // Simulated restart with fresh MonarrRuntime::build on same data_dir
        let cfg2 = test_monarr_config(&data_dir);
        let rt2 = MonarrRuntime::build(cfg2).await.unwrap();
        assert!(rt2.vault_persistent);
        assert_eq!(rt2.vault_key_source, "data_dir");
        assert_eq!(
            rt2.config
                .read()
                .await
                .web
                .radarr_compat_api_key
                .as_ref()
                .map(|s| s.expose_secret().to_string())
                .as_deref(),
            Some("SENTINEL-PERSIST-KEY-4455")
        );
    }

    #[tokio::test]
    async fn transition_cutover_preflight_progressive_domains_and_true_db_rollback() {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-rb-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let sonarr_dir = base_tmp.join("apps/sonarr");
        std::fs::create_dir_all(&sonarr_dir).unwrap();
        std::fs::write(
            sonarr_dir.join("config.xml"),
            "<Config><Port>8989</Port><ApiKey>fixture-rb-key</ApiKey><InstanceName>Sonarr</InstanceName></Config>",
        )
        .unwrap();

        let mut cfg = test_monarr_config(&data_dir);
        cfg.clients
            .tracker_routes
            .insert("custom-before.org".into(), TransferBackendKind::Qbittorrent);
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        rt.transition_discover(json!({
            "search_roots": [base_tmp.join("apps")],
            "probe_localhost": false,
            "use_default_paths": false
        }))
        .await
        .unwrap();

        // Preflight blocks cutover before shadow sync
        assert!(rt
            .transition_cutover(json!({ "domains": ["tv"], "dry_run": false }))
            .await
            .is_err());

        rt.transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();

        // Progressive cutover across "tv", then "cross_seed" + "compat_shims"
        rt.transition_cutover(json!({ "domains": ["tv"], "dry_run": false }))
            .await
            .unwrap();
        rt.transition_cutover(json!({
            "domains": ["cross_seed", "compat_shims"],
            "dry_run": false
        }))
        .await
        .unwrap();

        // Add post-cutover DB indexer + retention rule to prove rollback reverts DB & KV too
        let extra_row = NativeIndexerRow {
            id: "post-shadow-extra".into(),
            name: "Extra".into(),
            preset_id: None,
            kind: "torznab".into(),
            url: "http://127.0.0.1:9696/1".into(),
            enabled: true,
            priority: 50,
            categories: vec![5000],
            requests_per_minute: 10,
            burst: 2,
            max_queries_per_hour: None,
            interactive_reserve: None,
            hunt_enabled: true,
            privacy: "private".into(),
            api_key_slot: None,
            api_user_slot: None,
            passkey_slot: None,
            cookie_slot: None,
            extra_params: std::collections::BTreeMap::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            seed_ratio: None,
            seed_time_mins: None,
            flaresolverr_enabled: false,
        };
        rt.db.upsert_native_indexer(&extra_row).await.unwrap();
        rt.db
            .upsert_retention_rule(&RetentionRuleRow {
                id: "post-shadow-rule".into(),
                name: "Temp".into(),
                media_kind: MediaKind::Movie,
                min_unwatched_days: 30,
                grace_days: 7,
                respect_hnr_lock: true,
                respect_hardlinks: true,
                dry_run: false,
                enabled: true,
                updated_at: Utc::now(),
            })
            .await
            .unwrap();

        let status_mid = rt.transition_status().await.unwrap();
        let doms: Vec<&str> = status_mid["cutover_domains"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(doms.contains(&"tv"));
        assert!(doms.contains(&"crossseed"));
        assert!(doms.contains(&"compat_shims"));
        assert!(rt.live_web_cfg.read().await.enable_sonarr_compat);
        assert!(rt.config.read().await.crossseed.enabled_on_complete);

        // Rollback reverts config overlay, compat shims, DB rows, KV state, and safety flags
        rt.transition_rollback(json!({ "dry_run": false }))
            .await
            .unwrap();
        let status_after = rt.transition_status().await.unwrap();
        assert_eq!(status_after["phase"], "rolled_back");
        assert!(status_after["cutover_domains"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(!rt.live_web_cfg.read().await.enable_sonarr_compat);
        assert!(!rt.config.read().await.crossseed.enabled_on_complete);
        assert!(rt.config.read().await.guardian.dry_run);
        assert!(rt.config.read().await.racer.listen_only);
        assert!(rt
            .db
            .list_native_indexers()
            .await
            .unwrap()
            .into_iter()
            .all(|r| r.id != "post-shadow-extra"));
        assert!(rt
            .db
            .list_retention_rules()
            .await
            .unwrap()
            .into_iter()
            .all(|r| r.id != "post-shadow-rule"));
    }

    #[test]
    fn transition_secret_key_allowlist_covers_all_harvester_and_transition_keys_and_blocks_auth() {
        // 1. Every KNOWN_SECRETS entry except explicit admin/auth tokens must be allowed.
        for spec in monarr_core::KNOWN_SECRETS {
            let valid = validate_secret_key(spec.key).is_ok();
            assert!(
                valid,
                "KNOWN_SECRETS key '{}' must pass validate_secret_key",
                spec.key
            );
            if matches!(spec.key, "web.auth_token" | "mcp.auth_token") {
                assert!(
                    !is_allowed_transition_secret_key(spec.key),
                    "auth token '{}' must be blocked",
                    spec.key
                );
            } else {
                assert!(
                    is_allowed_transition_secret_key(spec.key),
                    "KNOWN_SECRETS key '{}' must be allowed via transition intake",
                    spec.key
                );
            }
        }

        // 2. Every key family emitted by harvesters.rs / plan.rs / parity.rs + Cardigann extraFieldData + autobrr SASL/NickServ
        let valid_keys = [
            "arr_sync.sonarr.api_key",
            "arr_sync.sonarr-4k.api_key",
            "arr_sync.radarr.api_key",
            "arr_sync.prowlarr.api_key",
            "arr_sync.jackett.api_key",
            "arr_sync.cross-seed.api_key",
            "arr_sync.kapowarr.api_key",
            "arr_sync.maintainerr.api_key",
            "arr_sync.tautulli.api_key",
            "arr_sync.overseerr.api_key",
            "arr.sonarr.api_key",
            "client.qbittorrent.password",
            "clients.qbittorrent.password",
            "clients.qbittorrent.qbit-4k.password",
            "clients.transmission.password",
            "clients.nzbget.password",
            "native_idx.prowlarr-btn-1.api_key",
            "native_idx.prowlarr-ptp-2.api_user",
            "native_idx.prowlarr-hdb-3.passkey",
            "native_idx.prowlarr-avistaz-4.cookie",
            "native_idx.prowlarr-cardigann-5.totp_secret",
            "native_idx.prowlarr-cardigann-5.extra_token",
            "indexer.custom.api_key",
            "prowlarr.api_key",
            "prowlarr.extra.api_key",
            "irc.nickserv_password",
            "irc.btn.sasl_password",
            "racer.btn.nickserv_password",
            "racer.btn.sasl_password",
            "usenet.news-example-com.password",
            "plex.token",
            "plex.secondary_token",
            "jellyfin.api_key",
            "qbit.password",
            "media.opensubtitles_api_key",
            "media.tmdb_api_key",
            "web.sonarr_compat_api_key",
            "web.radarr_compat_api_key",
            "web.torznab_api_key",
            "notif.discord.webhook",
            "notifiarr.api_key",
            "notifications.slack.webhook",
            "sabnzbd.api_key",
            "nzbget.password",
            "autobrr.api_key",
            "seerr.api_key",
            "bazarr.api_key",
            "maintainerr.api_key",
            "tautulli.api_key",
            "transition.custom_slot",
        ];
        for key in valid_keys {
            assert!(
                validate_secret_key(key).is_ok(),
                "transition key '{key}' must pass validate_secret_key"
            );
            assert!(
                is_allowed_transition_secret_key(key),
                "transition key '{key}' must pass is_allowed_transition_secret_key"
            );
        }

        // 3. Harvest real fixture directories (Sonarr, Radarr, SABnzbd, NZBGet, Plex, cross-seed)
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-keys-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let sonarr_dir = base_tmp.join("sonarr");
        std::fs::create_dir_all(&sonarr_dir).unwrap();
        std::fs::write(
            sonarr_dir.join("config.xml"),
            "<Config><Port>8989</Port><ApiKey>sonarr-k1</ApiKey></Config>",
        )
        .unwrap();

        let sab_dir = base_tmp.join("sabnzbd");
        std::fs::create_dir_all(&sab_dir).unwrap();
        std::fs::write(
            sab_dir.join("sabnzbd.ini"),
            "[misc]\napi_key = sab-k1\n[servers]\n[[news.example.com]]\nhost = news.example.com\nport = 563\npassword = nzb-pw\n",
        )
        .unwrap();

        let nzb_dir = base_tmp.join("nzbget");
        std::fs::create_dir_all(&nzb_dir).unwrap();
        std::fs::write(
            nzb_dir.join("nzbget.conf"),
            "ControlPassword=ctrl-pw\nServer1.Host=usenet.example.org\nServer1.Password=srv-pw\n",
        )
        .unwrap();

        let cs_dir = base_tmp.join("cross-seed");
        std::fs::create_dir_all(&cs_dir).unwrap();
        std::fs::write(
            cs_dir.join("config.js"),
            "module.exports = { apiKey: \"cs-api-1\" };",
        )
        .unwrap();

        let mk_app = |id: &str, kind: monarr_transition::UpstreamAppKind, dir: PathBuf| {
            monarr_transition::DiscoveredApp {
                id: id.into(),
                kind,
                name: id.into(),
                family: kind.family(),
                sources: vec![monarr_transition::DiscoverySource::LocalFilesystem],
                url: None,
                candidate_urls: Vec::new(),
                url_base: None,
                port: Some(kind.default_port()),
                reachable: false,
                container_id: None,
                container_name: None,
                container_image: None,
                container_running: None,
                compose_file: None,
                compose_service: None,
                unraid_template: None,
                config_dir: Some(dir),
                config_file: None,
                db_file: None,
                mounts: Vec::new(),
                root_folders: Vec::new(),
                download_dirs: Vec::new(),
                username: None,
                vault_slots: Vec::new(),
                auth_status: monarr_transition::AuthHarvestStatus::NoAuthRequired,
                recommended_modules: kind.recommended_modules().to_vec(),
                notes: Vec::new(),
                metadata: std::collections::BTreeMap::new(),
            }
        };
        let mut apps = vec![
            mk_app(
                "sonarr",
                monarr_transition::UpstreamAppKind::Sonarr,
                sonarr_dir,
            ),
            mk_app(
                "sabnzbd",
                monarr_transition::UpstreamAppKind::Sabnzbd,
                sab_dir,
            ),
            mk_app(
                "nzbget",
                monarr_transition::UpstreamAppKind::Nzbget,
                nzb_dir,
            ),
            mk_app(
                "cross_seed",
                monarr_transition::UpstreamAppKind::CrossSeed,
                cs_dir,
            ),
        ];
        let harvest = monarr_transition::harvesters::harvest_all_apps(&mut apps);
        assert!(!harvest.secrets.is_empty());
        for entry in &harvest.secrets {
            assert!(
                validate_secret_key(&entry.vault_key).is_ok(),
                "harvested key '{}' must pass validate_secret_key",
                entry.vault_key
            );
            assert!(
                is_allowed_transition_secret_key(&entry.vault_key),
                "harvested key '{}' must pass is_allowed_transition_secret_key",
                entry.vault_key
            );
        }

        // 4. Auth/admin/arbitrary/case-bypass/prefix-only keys MUST be rejected
        for blocked in [
            "web.auth_token",
            "WEB.auth_token",
            "web.sonarr_compat_api_key.extra",
            "WEB.sonarr_compat_api_key",
            "web.arbitrary",
            "mcp.auth_token",
            "MCP.auth_token",
            "mcp.secret",
            "auth.jwt_secret",
            "admin.password",
            "system.root_password",
            "vault.master_key",
            "ssh.private_key",
            "tls.private_key",
            "arbitrary_unprefixed",
            "irc.",
            "indexer.",
            "arr_sync.",
            "bad:colon",
            "",
        ] {
            assert!(
                !is_allowed_transition_secret_key(blocked),
                "key '{blocked}' must be rejected by is_allowed_transition_secret_key"
            );
        }
    }

    #[tokio::test]
    async fn transition_wiring_uses_catalog_counts_options_bind_addr_and_docker_bootstrap_contract()
    {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-wire-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("config");
        std::fs::create_dir_all(&data_dir).unwrap();

        // Contract C: verify Dockerfile's 64-hex vault.key + bootstrap TOML work seamlessly
        let vault_key_path = data_dir.join("vault.key");
        let hex_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        std::fs::write(&vault_key_path, format!("{hex_key}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&vault_key_path, std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
        let (vault_loaded, src) = crate::runtime::init_persistent_vault(
            &data_dir,
            Some(vault_key_path.to_str().unwrap()),
            None,
        )
        .unwrap();
        assert_eq!(src, "env:MONARR_VAULT_KEY_FILE");
        let (ct, nonce) = vault_loaded.seal("plex.token", "tx-contract-c").unwrap();
        assert_eq!(
            vault_loaded
                .open("plex.token", &ct, &nonce)
                .unwrap()
                .expose_secret(),
            "tx-contract-c"
        );

        let bootstrap_toml = format!(
            r#"
[general]
data_dir = "{data}"
shutdown_timeout_secs = 15

[web]
bind_addr = "0.0.0.0:9797"
enable_ui = true
enable_mcp_http = true
auth_bypass_local_lan = false
allow_unauthenticated_non_loopback = true

[storage]
download_roots = ["/data/downloads"]
media_roots = ["/data/media"]
staging_dir = "{data}/staging"

[bt_native]
download_dir = "/data/downloads/bt"
resume_dir = "{data}/bt-resume"

[usenet]
download_dir = "/data/downloads/usenet"

[unpack]
staging_dir = "{data}/unpack-staging"

[crossseed]
link_dir = "/data/cross-seeds"

[media]
tv_root = "/data/media/tv"
movie_root = "/data/media/movies"
music_root = "/data/media/music"
book_root = "/data/media/books"

[arr.adult]
root_path = "/data/media/adult"

[arr.comics]
root_path = "/data/media/comics"

[arr.manga]
root_path = "/data/media/manga"

[arr.feeds]
root_path = "/data/media/feeds"
"#,
            data = data_dir.display()
        );
        let cfg_path = data_dir.join("monarr.toml");
        std::fs::write(&cfg_path, &bootstrap_toml).unwrap();
        let mut cfg =
            MonarrConfig::load_from_path(&cfg_path).expect("Dockerfile bootstrap TOML parses");
        cfg.bt_native.listen_addr = "127.0.0.1:0".to_string();
        assert_eq!(cfg.web.bind_addr, "0.0.0.0:9797");
        assert!(cfg.web.allow_unauthenticated_non_loopback);

        let rt = MonarrRuntime::build(cfg).await.unwrap();

        // Empty catalog -> first_boot_recommended = true
        let st_empty = rt.transition_status().await.unwrap();
        assert_eq!(st_empty["first_boot_recommended"], true);

        // Non-TV/Movie catalog item (Music) still clears first_boot_recommended via count_all_catalog_items()
        let now = Utc::now();
        rt.db
            .upsert_catalog_item(&monarr_core::CatalogItem {
                id: "music-1".into(),
                kind: MediaKind::Music,
                title: "Discovery".into(),
                year: Some(2001),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: PathBuf::from("/data/media/music"),
                status: "wanted".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        let st_populated = rt.transition_status().await.unwrap();
        assert_eq!(st_populated["first_boot_recommended"], false);

        // Discover & Artifacts wire live web.bind_addr (9797) and Contract C vault.key path
        let sonarr_dir = base_tmp.join("apps/sonarr");
        std::fs::create_dir_all(&sonarr_dir).unwrap();
        std::fs::write(
            sonarr_dir.join("config.xml"),
            "<Config><Port>8989</Port><ApiKey>wire-key</ApiKey></Config>",
        )
        .unwrap();
        let disc = rt
            .transition_discover(json!({
                "search_roots": [base_tmp.join("apps")],
                "probe_localhost": false,
                "use_default_paths": false
            }))
            .await
            .unwrap();
        assert!(disc["plan"]["artifacts"]["docker_compose_yml"]
            .as_str()
            .unwrap()
            .contains("9797:9797"));
        let artifacts = rt.transition_artifacts().await.unwrap();
        let compose = artifacts["docker_compose_yml"].as_str().unwrap();
        assert!(compose.contains("9797:9797"));
        assert!(compose.contains("/config/vault.key"));
        assert!(artifacts["caddy_snippet"]
            .as_str()
            .unwrap()
            .contains("127.0.0.1:9797"));
        assert!(artifacts["monarr_toml"]
            .as_str()
            .unwrap()
            .contains("bind_addr = \"0.0.0.0:9797\""));
    }
}
