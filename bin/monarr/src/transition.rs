use crate::runtime::{
    merge_json_overlay, primary_transmission_binding, sanitize_config_patch_for_overlay,
    MonarrRuntime, PRIMARY_TRANSMISSION_BINDING_KEY, PRIMARY_TRANSMISSION_PASSWORD_SLOT,
};
use chrono::Utc;
use monarr_core::{
    mask_secret_hint, validate_secret_key, MediaKind, ModuleId, MonarrConfig, MonarrError, Result,
    SecretString, SecretVault,
};
use monarr_db::{
    Database, NativeIndexerRow, RetentionRuleRow, TransitionSessionRow, TransitionSnapshotRow,
};
#[cfg(any(
    feature = "indexers",
    feature = "media-library",
    feature = "plex",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
use monarr_kernel::ControlPlane;
use monarr_kernel::{
    read_bounded_json, validate_http_url_with_policy, HttpClientPool, IpScopePolicy,
};
use monarr_transition::{
    analyze_topology, build_cutover_patch_with_options, build_runbooks,
    build_transition_plan_with_options, catalog_proxy_snippets, collect_protected_resources,
    collect_unresolved_secrets, compute_fence_fingerprints, compute_parity_scorecard,
    compute_plan_digest, discover_and_harvest, evaluate_cutover_exclusivity, instance_capabilities,
    is_running_in_container, join_url_base, probe_local_arr_quiescence,
    required_writer_ids_for_cutover, required_writer_ids_for_journal, revalidate_journal_for_write,
    revalidate_journal_static_checks, scrub_url_secrets, validate_fence_observer_evidence,
    CutoverDomain, CutoverOptions, CutoverReadiness, CutoverRequest, CutoverResult,
    DiscoverRequest, DiscoveredApp, DiscoveryReport, ExclusivityCheckInput, ExclusivityVerdict,
    ExpectedPriorValues, ExternalHighWaterMark, FenceEvidenceInput, FenceFingerprints,
    FenceValidationContext, MonarrLiveSnapshot, ObservedFenceRecord, ProtectedResourceClaim,
    ProtectedResourceGraph, ReadbackVerification, RollbackResult, StepOutcome, StepStatus,
    TopologyReport, TransitionPhase, TransitionPlanOptions, UpstreamAppKind, WriterFenceJournal,
    WriterOwnershipState, DEFAULT_LOCAL_QUIESCENCE_REFRESH_SECONDS, WRITER_FENCE_JOURNAL_KV_KEY,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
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

/// Opens the vault slots that configuration hydration consults. A slot with
/// no stored row stays optional. A stored row that cannot be read or
/// decrypted is recorded so callers that must not run without it can refuse.
struct VaultSlotReader<'a> {
    db: &'a Database,
    vault: &'a SecretVault,
    unreadable: Vec<String>,
}

impl<'a> VaultSlotReader<'a> {
    fn new(db: &'a Database, vault: &'a SecretVault) -> Self {
        Self {
            db,
            vault,
            unreadable: Vec::new(),
        }
    }

    async fn open(&mut self, key: &str) -> Option<SecretString> {
        let blob = match self.db.get_vault_secret_blob(key).await {
            Ok(Some(b)) => b,
            Ok(None) => return None,
            Err(err) => {
                tracing::warn!(key = %key, error = %err, "failed reading vault secret blob from database");
                self.unreadable.push(key.to_string());
                return None;
            }
        };
        self.decrypt(key, &blob.ciphertext, &blob.nonce)
    }

    // Read the endpoint binding and ciphertext in one SQLite snapshot. A
    // restored file or a transition may select a different URL or username
    // from the one that sealed the primary password. Never hydrate it there,
    // and reject legacy vault records that lack an explicit endpoint binding.
    async fn open_transmission(
        &mut self,
        tr: &monarr_core::config::TransmissionConfig,
    ) -> Option<SecretString> {
        let key = PRIMARY_TRANSMISSION_PASSWORD_SLOT;
        let tr_clone = tr.clone();
        let result = self
            .db
            .with_conn(move |conn| {
                let (raw, ciphertext, nonce): (
                    Option<String>,
                    Option<Vec<u8>>,
                    Option<Vec<u8>>,
                ) = conn
                    .query_row(
                        "SELECT (SELECT value_json FROM kv_settings WHERE key='runtime:config_overlay'),
                                (SELECT ciphertext FROM secrets_vault WHERE key=?1),
                                (SELECT nonce FROM secrets_vault WHERE key=?1)",
                        [key],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let overlay = raw
                    .map(|v| serde_json::from_str::<Value>(&v))
                    .transpose()
                    .map_err(|_| {
                        MonarrError::Database("invalid stored configuration overlay".into())
                    })?
                    .unwrap_or_else(|| json!({}));
                if !overlay.is_object() {
                    return Err(MonarrError::Policy(
                        "Transmission password binding mismatch".into(),
                    ));
                }
                let blob = ciphertext.zip(nonce);
                tr_clone.validate_vault_password_binding(
                    overlay.get(PRIMARY_TRANSMISSION_BINDING_KEY),
                    blob.is_some(),
                )?;
                Ok(blob)
            })
            .await;
        match result {
            Ok(Some((ciphertext, nonce))) => self.decrypt(key, &ciphertext, &nonce),
            Ok(None) => None,
            Err(err) => {
                self.unreadable.push(key.to_owned());
                tracing::warn!(
                    error = %err,
                    "held primary Transmission password because its binding could not be verified"
                );
                None
            }
        }
    }

    // Read a named Transmission instance's endpoint binding and ciphertext in
    // one SQLite snapshot. Legacy unbound vault records and mismatched endpoints
    // or usernames fail closed without leaking credentials across instances.
    async fn open_named_transmission(
        &mut self,
        row: &monarr_core::config::NamedTransmissionConfig,
    ) -> Option<SecretString> {
        let key = row.vault_password_key()?;
        let id_key = row.id.trim().to_ascii_lowercase();
        let tr_clone = row.config.clone();
        let key_for_db = key.clone();
        let bindings_kv_key = monarr_core::config::NamedTransmissionConfig::VAULT_BINDINGS_KV_KEY;
        let result = self
            .db
            .with_conn(move |conn| {
                let (raw, ciphertext, nonce): (Option<String>, Option<Vec<u8>>, Option<Vec<u8>>) =
                    conn.query_row(
                        "SELECT (SELECT value_json FROM kv_settings WHERE key=?1),
                                (SELECT ciphertext FROM secrets_vault WHERE key=?2),
                                (SELECT nonce FROM secrets_vault WHERE key=?2)",
                        [bindings_kv_key, key_for_db.as_str()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let bindings = raw
                    .map(|v| serde_json::from_str::<Value>(&v))
                    .transpose()
                    .map_err(|_| {
                        MonarrError::Database("invalid stored named Transmission bindings".into())
                    })?
                    .unwrap_or_else(|| json!({}));
                if !bindings.is_object() {
                    return Err(MonarrError::Policy(
                        "Transmission password binding mismatch".into(),
                    ));
                }
                let blob = ciphertext.zip(nonce);
                tr_clone.validate_vault_password_binding(bindings.get(&id_key), blob.is_some())?;
                Ok(blob)
            })
            .await;
        match result {
            Ok(Some((ciphertext, nonce))) => self.decrypt(&key, &ciphertext, &nonce),
            Ok(None) => None,
            Err(err) => {
                self.unreadable.push(key);
                tracing::warn!(
                    instance_id = %row.id,
                    error = %err,
                    "held named Transmission password because its binding could not be verified"
                );
                None
            }
        }
    }

    fn decrypt(&mut self, key: &str, ciphertext: &[u8], nonce: &[u8]) -> Option<SecretString> {
        let sec = match self.vault.open(key, ciphertext, nonce) {
            Ok(s) => s,
            Err(err) => {
                tracing::error!(
                    key = %key,
                    error = %err,
                    "failed decrypting vault secret (check MONARR_VAULT_KEY_FILE / vault key)"
                );
                self.unreadable.push(key.to_string());
                return None;
            }
        };
        if sec.expose_secret().trim().is_empty() {
            None
        } else {
            Some(sec)
        }
    }
}

fn is_allowed_transition_secret_key(key: &str) -> bool {
    let Ok(validated) = validate_secret_key(key) else {
        return false;
    };
    if monarr_core::reserved_usenet_archive_key(&validated) {
        return false;
    }
    let low = validated.to_ascii_lowercase();
    // Explicitly allow only compat-shim / Torznab keys under `web.*` while blocking auth/admin tokens.
    if matches!(
        low.as_str(),
        "web.sonarr_compat_api_key"
            | "web.radarr_compat_api_key"
            | "web.seerr_compat_api_key"
            | "web.usenet_compat.api_key"
            | "web.torznab_api_key"
    ) {
        return validated == low;
    }
    const BLOCKED_PREFIXES: &[&str] = &[
        "web.", "mcp.", "auth.", "admin.", "system.", "vault.", "ssh.", "tls.", "secret.", "root.",
        "swarm.",
    ];
    if BLOCKED_PREFIXES.iter().any(|p| low.starts_with(p)) {
        return false;
    }
    if matches!(
        validated.as_str(),
        "plex.token"
            | "jellyfin.api_key"
            | "qbit.password"
            | "qbit.api_key"
            | "prowlarr.api_key"
            | "irc.nickserv_password"
    ) {
        return true;
    }
    const ALLOWED_PREFIXES: &[&str] = &[
        "aither.",
        "ant.",
        "arr.",
        "arr_sync.",
        "autobrr.",
        "bazarr.",
        "bhd.",
        "blu.",
        "bt.",
        "btn.",
        "client.",
        "clients.",
        "crossseed.",
        "filelist.",
        "ggn.",
        "hdbits.",
        "indexer.",
        "ipt.",
        "irc.",
        "jellyfin.",
        "jellyseerr.",
        "kometa.",
        "maintainerr.",
        "mam.",
        "media.",
        "mtv.",
        "native_idx.",
        "notif.",
        "notifiarr.",
        "notifications.",
        "nzbget.",
        "ops.",
        "overseerr.",
        "plex.",
        "policy.",
        "prowlarr.",
        "ptp.",
        "qbit.",
        "racer.",
        "recyclarr.",
        "red.",
        "rss.",
        "sabnzbd.",
        "seerr.",
        "tautulli.",
        "tl.",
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
    rustix::fs::OFlags::NOFOLLOW.bits() as i32
}

fn is_empty_secret(s: &SecretString) -> bool {
    let v = s.expose_secret().trim();
    v.is_empty() || v == "[REDACTED]" || v.starts_with("VAULT:") || v.starts_with("${secret:")
}

fn is_empty_opt_secret(opt: &Option<SecretString>) -> bool {
    opt.as_ref().is_none_or(is_empty_secret)
}

/// Read before resolving placeholders. A literal or a different Vault slot will
/// take precedence over a change to the default web.auth_token slot on startup.
pub(crate) fn web_token_has_startup_override(token: &Option<SecretString>) -> bool {
    if let Some(key) = token.as_ref().and_then(|s| {
        s.expose_secret()
            .trim()
            .strip_prefix("${secret:")
            .and_then(|s| s.strip_suffix('}'))
    }) {
        return key.trim() != "web.auth_token";
    }
    !is_empty_opt_secret(token)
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
    rehydrate_vault_secrets_with_keys_and_base(db, vault, cfg, force_keys, None).await;
}

pub(crate) async fn rehydrate_vault_secrets_with_keys_and_base(
    db: &Database,
    vault: &SecretVault,
    cfg: &mut MonarrConfig,
    force_keys: Option<&HashSet<String>>,
    base_usenet: Option<&[monarr_core::config::NntpServerConfig]>,
) {
    let mut vs = VaultSlotReader::new(db, vault);
    rehydrate_from_vault_slots(&mut vs, cfg, force_keys, base_usenet).await;
}

/// Strict startup rehydration for `RuntimeBuildMode::Serve`: rehydrates all Vault slots
/// and fails closed if any stored inbound authentication credential (`web.auth_token`,
/// `mcp.auth_token`, compat API keys) exists in `secrets_vault` but cannot be decrypted.
pub(crate) async fn rehydrate_vault_secrets_for_serve(
    db: &Database,
    vault: &SecretVault,
    cfg: &mut MonarrConfig,
    base_usenet: Option<&[monarr_core::config::NntpServerConfig]>,
) -> Result<()> {
    let mut vs = VaultSlotReader::new(db, vault);
    rehydrate_from_vault_slots(&mut vs, cfg, None, base_usenet).await;
    let mut unreadable_auth: Vec<String> = vs
        .unreadable
        .into_iter()
        .filter(|key| {
            matches!(
                key.as_str(),
                "web.auth_token"
                    | "mcp.auth_token"
                    | "web.sonarr_compat_api_key"
                    | "web.radarr_compat_api_key"
                    | "web.lidarr_compat_api_key"
                    | "web.seerr_compat_api_key"
                    | "web.torznab_api_key"
                    | "web.usenet_compat.api_key"
            )
        })
        .collect();
    if !unreadable_auth.is_empty() {
        unreadable_auth.sort();
        unreadable_auth.dedup();
        return Err(MonarrError::Config(format!(
            "refusing to start with unreadable vault authentication secret(s): {}",
            unreadable_auth.join(", ")
        )));
    }
    Ok(())
}

/// Rollback hydration. Every slot the restored configuration resolves from
/// the vault must be readable when a row is stored for it. Otherwise the
/// rollback would silently restore a configuration without that credential.
/// Slots without a stored row stay optional, and no other slot is read.
async fn hydrate_rollback_vault_secrets(
    db: &Database,
    vault: &SecretVault,
    cfg: &mut MonarrConfig,
) -> Result<()> {
    let require_sonarr_compat = cfg.web.enable_sonarr_compat
        || extract_secret_template_key(&cfg.web.sonarr_compat_api_key).is_some();
    let require_radarr_compat = cfg.web.enable_radarr_compat
        || extract_secret_template_key(&cfg.web.radarr_compat_api_key).is_some();
    let mut vs = VaultSlotReader::new(db, vault);
    rehydrate_from_vault_slots(&mut vs, cfg, None, None).await;
    let mut unreadable = vs.unreadable;
    unreadable.retain(|key| {
        (require_radarr_compat || key != "web.radarr_compat_api_key")
            && (require_sonarr_compat || key != "web.sonarr_compat_api_key")
    });
    if unreadable.is_empty() {
        return Ok(());
    }
    unreadable.sort();
    unreadable.dedup();
    Err(MonarrError::Config(format!(
        "Rollback needs stored vault secrets that the current vault key cannot read ({}). Nothing was changed",
        unreadable.join(", ")
    )))
}

fn extract_secret_template_key(opt: &Option<SecretString>) -> Option<&str> {
    let raw = opt.as_ref()?.expose_secret().trim();
    raw.strip_prefix("${secret:")?.strip_suffix('}')
}

fn matching_base_usenet_template<'a>(
    idx: usize,
    srv: &monarr_core::config::NntpServerConfig,
    base_servers: Option<&'a [monarr_core::config::NntpServerConfig]>,
) -> Option<&'a str> {
    let base_list = base_servers?;
    if let Some(base) = base_list.get(idx) {
        if base.name == srv.name
            && base.host == srv.host
            && base.port == srv.port
            && base.username == srv.username
        {
            return extract_secret_template_key(&base.password);
        }
    }
    let mut matches = base_list.iter().filter(|base| {
        base.name == srv.name
            && base.host == srv.host
            && base.port == srv.port
            && base.username == srv.username
    });
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    extract_secret_template_key(&first.password)
}

async fn rehydrate_usenet_servers(
    vs: &mut VaultSlotReader<'_>,
    servers: &mut [monarr_core::config::NntpServerConfig],
    base_servers: Option<&[monarr_core::config::NntpServerConfig]>,
    force_keys: Option<&HashSet<String>>,
) {
    let mut host_slot_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for srv in servers.iter() {
        let trimmed_host = srv.host.trim();
        if !trimmed_host.is_empty() {
            *host_slot_counts
                .entry(sanitize_slot_id(trimmed_host))
                .or_insert(0) += 1;
        }
    }

    for (idx, srv) in servers.iter_mut().enumerate() {
        let explicit_template = extract_secret_template_key(&srv.password)
            .map(str::to_owned)
            .or_else(|| matching_base_usenet_template(idx, srv, base_servers).map(str::to_owned));
        if let Some(raw_key) = explicit_template {
            let Ok(key) = validate_secret_key(&raw_key) else {
                tracing::warn!(
                    "invalid vault secret placeholder key for NNTP server; skipping implicit fallback"
                );
                continue;
            };
            if monarr_core::reserved_usenet_archive_key(&key) {
                tracing::warn!(
                    key = %key,
                    "reserved archive vault key cannot be used for NNTP server"
                );
                continue;
            }
            if is_empty_opt_secret(&srv.password) || should_force_key(force_keys, &[&key]) {
                if let Some(s) = vs.open(&key).await {
                    srv.password = Some(s);
                }
            }
            continue;
        }

        let trimmed_host = srv.host.trim();
        if trimmed_host.is_empty() {
            continue;
        }
        let sanitized = sanitize_slot_id(trimmed_host);
        if host_slot_counts.get(&sanitized).copied() != Some(1) {
            continue;
        }
        let slot = format!("usenet.{sanitized}.password");
        if is_empty_opt_secret(&srv.password) || should_force_key(force_keys, &[&slot]) {
            if let Some(s) = vs.open(&slot).await {
                srv.password = Some(s);
            }
        }
    }
}

async fn rehydrate_from_vault_slots(
    vs: &mut VaultSlotReader<'_>,
    cfg: &mut MonarrConfig,
    force_keys: Option<&HashSet<String>>,
    base_usenet: Option<&[monarr_core::config::NntpServerConfig]>,
) {
    if is_empty_opt_secret(&cfg.web.auth_token) || should_force_key(force_keys, &["web.auth_token"])
    {
        if let Some(s) = vs.open("web.auth_token").await {
            cfg.web.auth_token = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.mcp.auth_token) || should_force_key(force_keys, &["mcp.auth_token"])
    {
        if let Some(s) = vs.open("mcp.auth_token").await {
            cfg.mcp.auth_token = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.web.lidarr_compat_api_key)
        || should_force_key(force_keys, &["web.lidarr_compat_api_key"])
    {
        if let Some(s) = vs.open("web.lidarr_compat_api_key").await {
            cfg.web.lidarr_compat_api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.horizon.curator.api_key)
        || should_force_key(force_keys, &["horizon.curator.api_key"])
    {
        if let Some(s) = vs.open("horizon.curator.api_key").await {
            cfg.horizon.curator.api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.web.sonarr_compat_api_key)
        || should_force_key(force_keys, &["web.sonarr_compat_api_key"])
    {
        if let Some(s) = vs.open("web.sonarr_compat_api_key").await {
            cfg.web.sonarr_compat_api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.web.radarr_compat_api_key)
        || should_force_key(force_keys, &["web.radarr_compat_api_key"])
    {
        if let Some(s) = vs.open("web.radarr_compat_api_key").await {
            cfg.web.radarr_compat_api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.web.seerr_compat_api_key)
        || should_force_key(force_keys, &["web.seerr_compat_api_key"])
    {
        if let Some(s) = vs.open("web.seerr_compat_api_key").await {
            cfg.web.seerr_compat_api_key = Some(s);
        }
    }
    // A provider password must never become an incoming queue credential.
    // Boot uses the explicit config reference. At runtime only a deliberate
    // submission of this exact key may change it, without changing grants.
    if should_force_key(force_keys, &["web.usenet_compat.api_key"]) {
        if let Some(s) = vs.open("web.usenet_compat.api_key").await {
            cfg.web.usenet_compat.api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.web.torznab_api_key)
        || should_force_key(force_keys, &["web.torznab_api_key"])
    {
        if let Some(s) = vs.open("web.torznab_api_key").await {
            cfg.web.torznab_api_key = Some(s);
        }
    }
    if (is_empty_opt_secret(&cfg.plex.token) && is_empty_opt_secret(&cfg.media.plex_token))
        || should_force_key(force_keys, &["plex.token"])
    {
        if let Some(s) = vs.open("plex.token").await {
            cfg.plex.token = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.media.opensubtitles_api_key)
        || should_force_key(force_keys, &["media.opensubtitles_api_key"])
    {
        if let Some(s) = vs.open("media.opensubtitles_api_key").await {
            cfg.media.opensubtitles_api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.media.tmdb_api_key)
        || should_force_key(force_keys, &["media.tmdb_api_key"])
    {
        if let Some(s) = vs.open("media.tmdb_api_key").await {
            cfg.media.tmdb_api_key = Some(s);
        }
    }
    if is_empty_opt_secret(&cfg.media.tvdb_api_key)
        || should_force_key(force_keys, &["media.tvdb_api_key"])
    {
        if let Some(s) = vs.open("media.tvdb_api_key").await {
            cfg.media.tvdb_api_key = Some(s);
        }
    }
    for src in &mut cfg.arr_sync {
        if matches!(
            src.kind,
            monarr_core::config::ArrAppKind::Sonarr | monarr_core::config::ArrAppKind::Radarr
        ) {
            continue;
        }
        let slot = format!("arr_sync.{}.api_key", sanitize_slot_id(&src.id));
        if is_empty_secret(&src.api_key) || should_force_key(force_keys, &[&slot]) {
            if let Some(s) = vs.open(&slot).await {
                src.api_key = s;
            }
        }
    }
    if let Some(ref mut qb) = cfg.clients.qbittorrent {
        let keys = qb.vault_password_keys();
        let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        if is_empty_secret(&qb.password) || should_force_key(force_keys, &key_refs) {
            for k in &keys {
                if let Some(s) = vs.open(k).await {
                    qb.password = s;
                    break;
                }
            }
        }
        let mut api_keys = qb.vault_api_key_keys();
        let explicit_api = format!("clients.qbittorrent.{}.api_key", qb.effective_instance_id());
        if !api_keys.iter().any(|k| k == &explicit_api) {
            api_keys.push(explicit_api);
        }
        let api_key_refs: Vec<&str> = api_keys.iter().map(String::as_str).collect();
        if is_empty_opt_secret(&qb.api_key) || should_force_key(force_keys, &api_key_refs) {
            for k in &api_keys {
                if let Some(s) = vs.open(k).await {
                    qb.api_key = Some(s);
                    break;
                }
            }
        }
    }
    for qb in &mut cfg.clients.qbittorrent_instances {
        let keys = qb.vault_password_keys();
        let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        if is_empty_secret(&qb.password) || should_force_key(force_keys, &key_refs) {
            for k in &keys {
                if let Some(s) = vs.open(k).await {
                    qb.password = s;
                    break;
                }
            }
        }
        let mut api_keys = qb.vault_api_key_keys();
        let explicit_api = format!("clients.qbittorrent.{}.api_key", qb.effective_instance_id());
        if !api_keys.iter().any(|k| k == &explicit_api) {
            api_keys.push(explicit_api);
        }
        let api_key_refs: Vec<&str> = api_keys.iter().map(String::as_str).collect();
        if is_empty_opt_secret(&qb.api_key) || should_force_key(force_keys, &api_key_refs) {
            for k in &api_keys {
                if let Some(s) = vs.open(k).await {
                    qb.api_key = Some(s);
                    break;
                }
            }
        }
    }
    if let Some(ref mut tr) = cfg.clients.transmission {
        if is_empty_opt_secret(&tr.password)
            || should_force_key(force_keys, &[PRIMARY_TRANSMISSION_PASSWORD_SLOT])
        {
            if let Some(s) = vs.open_transmission(tr).await {
                tr.password = Some(s);
            }
        }
    }
    for row in &mut cfg.clients.transmission_instances {
        let Some(slot) = row.vault_password_key() else {
            continue;
        };
        if is_empty_opt_secret(&row.config.password)
            || should_force_key(force_keys, &[slot.as_str()])
        {
            if let Some(s) = vs.open_named_transmission(row).await {
                row.config.password = Some(s);
            }
        }
    }
    rehydrate_usenet_servers(vs, &mut cfg.usenet.servers, base_usenet, force_keys).await;
    for net in &mut cfg.racer.irc_networks {
        let slug = sanitize_slot_id(&net.name);
        let ns_slot = format!("racer.{slug}.nickserv_password");
        if is_empty_opt_secret(&net.nickserv_password) || should_force_key(force_keys, &[&ns_slot])
        {
            if let Some(s) = vs.open(&ns_slot).await {
                net.nickserv_password = Some(s);
            }
        }
        let sasl_slot = format!("racer.{slug}.sasl_password");
        if is_empty_opt_secret(&net.sasl_password) || should_force_key(force_keys, &[&sasl_slot]) {
            if let Some(s) = vs.open(&sasl_slot).await {
                net.sasl_password = Some(s);
            }
        }
    }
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

pub(crate) fn compute_unfenced_dual_writer_warnings(
    cfg: &MonarrConfig,
    journal: Option<&WriterFenceJournal>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(j) = journal {
        if j.ownership_state == WriterOwnershipState::UnresolvedHoldBothStopped {
            if let Some(reason) = j.invalidation_reason.as_deref() {
                if reason.contains("split-brain") || reason.contains("actively unfenced") {
                    warnings.push(reason.to_string());
                }
            }
        }
    }
    let live_tv_writes =
        cfg.modules.media_tv && cfg.media.tv_automation_enabled && !cfg.media.tv_automation_dry_run;
    let live_movie_writes = cfg.modules.media_movies
        && cfg.media.movie_automation_enabled
        && !cfg.media.movie_automation_dry_run;
    let live_auto_import =
        cfg.media.auto_import_on_complete && (cfg.modules.media_tv || cfg.modules.media_movies);
    let enabled_arr_sources: Vec<&monarr_core::config::ArrSourceConfig> =
        cfg.arr_sync.iter().filter(|s| s.enabled).collect();
    if enabled_arr_sources.is_empty()
        || !(live_tv_writes || live_movie_writes || live_auto_import)
        || cfg.storage.media_roots.is_empty()
    {
        return warnings;
    }
    let fence_active = journal.is_some_and(|j| {
        matches!(
            j.ownership_state,
            WriterOwnershipState::SuccessorActive | WriterOwnershipState::FencedVerified
        )
    });
    if fence_active {
        return warnings;
    }
    let source_ids: Vec<&str> = enabled_arr_sources.iter().map(|s| s.id.as_str()).collect();
    warnings.push(format!(
        "active *arr source(s) [{}] configured alongside writable Monarr media roots without an active transition:writer_fence_journal; fence or stop legacy *arr writers before enabling live imports/automation to prevent dual-writer races",
        source_ids.join(", ")
    ));
    warnings
}

// One journal authorizes the entire session. Replacing it with proofs for only
// the newest domain would leave earlier writers running without observation.
fn check_cutover_coverage(
    session: &TransitionSessionRow,
    claims: &[ProtectedResourceClaim],
) -> std::result::Result<(), String> {
    for name in &session.cutover_domains {
        let domain = CutoverDomain::parse(name)
            .ok_or_else(|| format!("Unknown active cutover domain '{name}'"))?;
        // Compatibility routes use the underlying catalog's writer.
        if domain != CutoverDomain::CompatShims
            && !claims.iter().any(|claim| claim.domain == Some(domain))
        {
            return Err(format!(
                "Writer fence omits active domain '{}'. Include every active domain and verify all former writers again",
                domain.as_str()
            ));
        }
    }
    Ok(())
}

fn check_session_fence(
    journal: &WriterFenceJournal,
    current: &FenceFingerprints,
    session: Option<&TransitionSessionRow>,
) -> std::result::Result<(), String> {
    let session = session.ok_or("Writer fence has no transition session")?;
    revalidate_journal_static_checks(journal, current, Some(&session.id))?;
    check_cutover_coverage(session, &journal.protected_resources)
}

fn check_cutover_progression(
    session: &TransitionSessionRow,
    journal: Option<&WriterFenceJournal>,
    next: &ExclusivityVerdict,
) -> std::result::Result<(), String> {
    check_cutover_coverage(session, &next.protected_resources)?;
    let Some(active) = journal.filter(|j| {
        next.allowed
            && j.session_id == session.id
            && j.ownership_state == WriterOwnershipState::SuccessorActive
    }) else {
        return Ok(());
    };
    let (Some(fence), Some(before), Some(after)) = (
        &active.observed_fence,
        &active.external_high_water_mark,
        &next.external_high_water_mark,
    ) else {
        return Err("Cannot verify continuity of the active writer fence".into());
    };
    // The new observation has already passed digest, generation and freshness
    // checks. Compare only previously claimed writers, including separate worker
    // IDs. New domains and Monarr's own snapshot can legitimately add marks.
    let apps: HashSet<_> = active
        .protected_resources
        .iter()
        .map(|c| c.app_id.trim())
        .collect();
    let workers = fence
        .writer_statuses
        .iter()
        .filter(|status| apps.contains(status.app_id.trim()))
        .map(|status| status.writer_id.as_str());
    for id in apps.iter().copied().chain(workers) {
        if let Some(mark) = before.writer_marks.get(id) {
            if after.writer_marks.get(id) != Some(mark) {
                return Err(format!(
                    "External writer high-water mark changed or disappeared for '{id}'. Reconcile the prior writer before expanding cutover"
                ));
            }
        }
    }
    Ok(())
}

// Browser review is optional for existing CLI/API callers. If supplied, bind
// the request to the scan and the effective plan before writing anything.
#[derive(Debug, Default)]
struct MigrationReview {
    session: Option<String>,
    plan: Option<String>,
}

impl MigrationReview {
    fn parse(payload: &Value) -> Result<Self> {
        let field = |key: &str| -> Result<Option<String>> {
            payload
                .get(key)
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| MonarrError::Parse(format!("{key} must be a string")))
                })
                .transpose()
        };
        let review = Self {
            session: field("reviewed_session_id")?,
            plan: field("reviewed_plan_digest")?,
        };
        if review.plan.is_some() && review.session.is_none() {
            return Err(MonarrError::Parse(
                "A reviewed plan must identify the migration session".into(),
            ));
        }
        Ok(review)
    }

    fn check_session(&self, current: Option<&TransitionSessionRow>) -> Result<()> {
        if self
            .session
            .as_deref()
            .is_some_and(|id| id != current.map_or("", |s| s.id.as_str()))
        {
            return Err(MonarrError::Policy(
                "The migration changed. Refresh and review the current scan before continuing."
                    .into(),
            ));
        }
        Ok(())
    }

    fn check_plan(&self, current: &str) -> Result<()> {
        if self.session.is_some() && self.plan.as_deref() != Some(current) {
            return Err(MonarrError::Policy(
                "The plan changed or has not been reviewed. Preview it again before applying."
                    .into(),
            ));
        }
        Ok(())
    }
}

// Check the exact records used for staging, even if a backup was replaced at
// the same path. Existing callers can still stage without a browser preview.
fn offline_preview_digest(
    app: &str,
    path: &Path,
    instance: &str,
    preview: &Value,
    reviewed: Option<&Value>,
) -> Result<String> {
    let bytes = serde_json::to_vec(&(app, path, instance, preview))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    let digest = hex::encode(ring::digest::digest(&ring::digest::SHA256, &bytes));
    if reviewed.is_some_and(|prior| prior.as_str() != Some(digest.as_str())) {
        return Err(MonarrError::Policy(
            "The backup or the selected source changed. Preview it again before saving.".into(),
        ));
    }
    Ok(digest)
}

fn parse_cutover_request(req_val: Value) -> Result<CutoverRequest> {
    if req_val.is_null() || req_val == json!({}) {
        return Ok(CutoverRequest::default());
    }
    // Serde would otherwise discard a requested root, category or item filter
    // and apply the request to the entire domain. Preview and apply must agree.
    let fields = req_val.as_object().ok_or_else(|| {
        MonarrError::Parse("expected an object for the transition cutover".into())
    })?;
    // Otherwise apply could validate one source and save a different observer
    // for all subsequent writes.
    if fields.contains_key("observer_url") && fields.contains_key("fence_evidence") {
        return Err(MonarrError::Parse(
            "Choose one source of fence evidence.".into(),
        ));
    }
    for (key, value) in fields {
        match key.as_str() {
            "domains"
            | "dry_run"
            | "enable_compat_shims"
            | "migrate_non_whitelist_transfers"
            | "fence_evidence" => {}
            "generation" if value.is_u64() => {}
            "actor"
            | "intended_owner"
            | "observer_url"
            | "reviewed_plan_digest"
            | "reviewed_session_id"
                if value.as_str().is_some_and(|s| !s.trim().is_empty()) => {}
            _ => {
                return Err(MonarrError::Parse(
                    "Invalid or unsupported cutover field. Cutover covers whole domains. Folder, category and item filters are unavailable.".into(),
                ));
            }
        }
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

// The rendered patch can be identical for two different source inventories.
// Tie admission to the inputs of a completed shadow run and its exact backup.
fn shadow_plan(
    session: &TransitionSessionRow,
    snapshot_id: &str,
    plan: &monarr_transition::TransitionPlan,
) -> Result<Value> {
    let inputs = serde_json::to_vec(&(
        &session.id,
        snapshot_id,
        &session.discovery_json,
        &session.topology_json,
    ))
    .map_err(|e| MonarrError::Internal(e.to_string()))?;
    let mut value = serde_json::to_value(plan).map_err(|e| MonarrError::Internal(e.to_string()))?;
    value["shadow_snapshot_id"] = json!(snapshot_id);
    value["shadow_inputs_sha256"] = json!(hex::encode(ring::digest::digest(
        &ring::digest::SHA256,
        &inputs
    )));
    Ok(value)
}

impl MonarrRuntime {
    pub(crate) fn try_acquire_transition_read_gate(
        &self,
        action: &str,
    ) -> Result<tokio::sync::OwnedRwLockReadGuard<()>> {
        self.transition_mutation_gate
            .clone()
            .try_read_owned()
            .map_err(|_| {
                MonarrError::Policy(format!(
                "transition cutover or rollback in progress; retry '{action}' after it completes"
            ))
            })
    }

    pub(crate) fn try_acquire_transition_write_gate(
        &self,
        action: &str,
    ) -> Result<tokio::sync::RwLockWriteGuard<'_, ()>> {
        self.transition_mutation_gate.try_write().map_err(|_| {
            MonarrError::Policy(format!(
                "another configuration, secret, module, or transition mutation is in progress; retry '{action}' after it completes"
            ))
        })
    }

    async fn compiled_module_ids(&self) -> Vec<ModuleId> {
        self.registry
            .list()
            .await
            .into_iter()
            .filter(|m| m.compiled)
            .map(|m| m.id)
            .collect()
    }

    /// Rejects module targets the live registry can never reach. Call it
    /// before the first edit so an impossible plan changes nothing.
    fn preflight_transition_modules(&self, targets: &[(ModuleId, bool)]) -> Result<()> {
        if targets.iter().any(|&(id, enabled)| {
            id == ModuleId::Web && !enabled && self.registry.is_enabled_sync(id)
        }) {
            return Err(MonarrError::Policy(
                "The selected state disables the Web module, which can only change at restart. Nothing was changed".into(),
            ));
        }
        Ok(())
    }

    /// Moves modules to their targets through the shared runtime toggle, so
    /// side effects such as Usenet transfer routes follow the registry.
    /// Disables run before enables. On failure every module this call opened
    /// and that is still enabled is fenced again, and disabled modules stay
    /// off. Modules changed concurrently are left alone. Earlier caller edits
    /// to configuration or rows are not undone, so a failure is not atomic.
    async fn reconcile_transition_modules(&self, targets: &[(ModuleId, bool)]) -> Result<()> {
        let ordered = targets
            .iter()
            .filter(|(_, enabled)| !enabled)
            .chain(targets.iter().filter(|(_, enabled)| *enabled));
        let mut opened: Vec<ModuleId> = Vec::new();
        for &(id, enabled) in ordered {
            if self.registry.is_enabled_sync(id) == enabled {
                continue;
            }
            if let Err(err) = self.apply_module_toggle(id, enabled).await {
                if enabled {
                    opened.push(id);
                }
                for &prev in opened.iter().rev() {
                    if !self.registry.is_enabled_sync(prev) {
                        continue;
                    }
                    if let Err(fence_err) = self.apply_module_toggle(prev, false).await {
                        tracing::warn!(
                            module = ?prev,
                            error = %fence_err,
                            "could not fence module after a failed transition toggle"
                        );
                    }
                }
                return Err(err);
            }
            if enabled {
                opened.push(id);
            }
        }
        Ok(())
    }

    async fn transition_plan_options(&self) -> TransitionPlanOptions {
        let bind_addr = self.config.read().await.web.bind_addr.clone();
        TransitionPlanOptions {
            compiled_modules: Some(self.compiled_module_ids().await),
            bind_addr: Some(bind_addr),
            container_mode: Some(is_running_in_container()),
        }
    }

    async fn transition_cutover_options(&self) -> CutoverOptions {
        CutoverOptions {
            compiled_modules: Some(self.compiled_module_ids().await),
        }
    }

    async fn transition_capabilities(
        &self,
        discovery: &DiscoveryReport,
    ) -> Vec<monarr_transition::InstanceCapability> {
        let modules = self.registry.list().await;
        let cfg = self.config.read().await;
        instance_capabilities(discovery, &modules, &cfg)
    }

    fn transition_scorecard(
        &self,
        discovery: &DiscoveryReport,
        topology: &TopologyReport,
        live: &MonarrLiveSnapshot,
    ) -> monarr_transition::ParityScorecard {
        let mut score = compute_parity_scorecard(discovery, topology, live);
        for app in &discovery.apps {
            for &id in app.kind.recommended_modules() {
                if !self.registry.is_compiled_sync(id) {
                    score.blockers.push(format!(
                        "{} requires {} which is absent from this build",
                        app.id,
                        id.as_str()
                    ));
                }
            }
        }
        if !score.blockers.is_empty() {
            score.readiness = CutoverReadiness::Blocked;
            score.overall_score = score.overall_score.min(99);
        }
        score
    }

    async fn list_decryptable_vault_keys(&self) -> Result<Vec<String>> {
        let metas = self.db.list_vault_secrets_meta().await?;
        let mut keys = Vec::new();
        for meta in metas {
            if monarr_core::reserved_usenet_archive_key(&meta.key) {
                continue;
            }
            if let Some(blob) = self.db.get_vault_secret_blob(&meta.key).await? {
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

    /// Reverts only in-memory config, module registry states, and live subsystems.
    /// Returns `true` if `self.config` still matched `expected_candidate_json` (or no
    /// candidate check was requested) and was reverted; returns `false` if `self.config`
    /// changed concurrently and was left untouched.
    async fn revert_transition_memory_state(
        &self,
        prev_cfg: &MonarrConfig,
        expected_candidate_json: Option<&Value>,
        prev_module_targets: &[(ModuleId, bool)],
        context: &str,
    ) -> bool {
        let should_revert = {
            let mut cfg = self.config.write().await;
            let matches_candidate = match expected_candidate_json {
                Some(expected) => serde_json::to_value(&*cfg).ok().as_ref() == Some(expected),
                None => true,
            };
            if matches_candidate {
                *cfg = prev_cfg.clone();
            }
            matches_candidate
        };
        if !should_revert {
            tracing::warn!(
                context = %context,
                "skipping in-memory transition revert because config changed concurrently"
            );
            return false;
        }
        if let Err(e) = self.reconcile_transition_modules(prev_module_targets).await {
            tracing::warn!(context = %context, error = %e, "failed restoring module states after transition error");
        }
        if let Err(e) = self.sync_live_subsystems_memory_only(prev_cfg).await {
            tracing::warn!(context = %context, error = %e, "failed restoring live subsystems after transition error");
        }
        #[cfg(feature = "racer")]
        if prev_cfg.modules.is_enabled(ModuleId::Racer) {
            if let Err(e) = self.reconcile_racer_networks().await {
                tracing::warn!(context = %context, error = %e, "failed reconciling racer networks after transition error");
            }
        } else {
            self.racer_supervisor.stop_all().await;
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    async fn revert_failed_transition_apply_with_candidate(
        &self,
        prev_cfg: &MonarrConfig,
        expected_candidate_json: Option<&Value>,
        prev_overlay: Option<&Value>,
        prev_tracker_routes_kv: Option<&Value>,
        prev_default_backend_kv: Option<&Value>,
        prev_plex_runtime_kv: Option<&Value>,
        prev_module_targets: &[(ModuleId, bool)],
        context: &str,
    ) {
        if !self
            .revert_transition_memory_state(
                prev_cfg,
                expected_candidate_json,
                prev_module_targets,
                context,
            )
            .await
        {
            return;
        }
        if let Err(e) = self
            .restore_optional_kv("runtime:config_overlay", prev_overlay)
            .await
        {
            tracing::warn!(context = %context, error = %e, "failed restoring config overlay after transition error");
        }
        if let Err(e) = self
            .restore_optional_kv("clients:tracker_routes", prev_tracker_routes_kv)
            .await
        {
            tracing::warn!(context = %context, error = %e, "failed restoring tracker routes KV after transition error");
        }
        if let Err(e) = self
            .restore_optional_kv("clients:default_backend", prev_default_backend_kv)
            .await
        {
            tracing::warn!(context = %context, error = %e, "failed restoring default backend KV after transition error");
        }
        if let Err(e) = self
            .restore_optional_kv("plex:runtime_config", prev_plex_runtime_kv)
            .await
        {
            tracing::warn!(context = %context, error = %e, "failed restoring plex runtime config KV after transition error");
        }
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

    fn read_optional_kv_tx(
        tx: &monarr_db::rusqlite::Transaction<'_>,
        key: &str,
        invalid_msg: &str,
    ) -> Result<Option<Value>> {
        use monarr_db::rusqlite::OptionalExtension;
        let db_error = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        let raw: Option<String> = tx
            .query_row(
                "SELECT value_json FROM kv_settings WHERE key = ?1",
                monarr_db::rusqlite::params![key],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_error)?;
        raw.map(|s| serde_json::from_str::<Value>(&s))
            .transpose()
            .map_err(|_| MonarrError::Database(invalid_msg.into()))
    }

    fn restore_optional_kv_tx(
        tx: &monarr_db::rusqlite::Transaction<'_>,
        key: &str,
        val: Option<&Value>,
        now_s: &str,
    ) -> Result<()> {
        let db_error = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        match val {
            Some(v) => {
                let value_json =
                    serde_json::to_string(v).map_err(|e| MonarrError::Internal(e.to_string()))?;
                tx.execute(
                    "INSERT INTO kv_settings(key,value_json,updated_at) VALUES(?1,?2,?3)
                     ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json, updated_at=excluded.updated_at",
                    monarr_db::rusqlite::params![key, value_json, now_s],
                )
                .map_err(db_error)?;
            }
            None => {
                tx.execute(
                    "DELETE FROM kv_settings WHERE key = ?1",
                    monarr_db::rusqlite::params![key],
                )
                .map_err(db_error)?;
            }
        }
        Ok(())
    }
}

pub(crate) const FENCE_OBSERVER_URL_KV_KEY: &str = "transition:fence_observer_url";
pub(crate) const STRICT_WRITER_FENCE_KV_KEY: &str = "transition:require_fence";

#[async_trait::async_trait]
pub(crate) trait IndependentFenceObserver: Send + Sync {
    fn observer_id(&self) -> &str;
    async fn observe_former_writers(
        &self,
        apps: &[DiscoveredApp],
        session_id: &str,
    ) -> Result<FenceEvidenceInput>;
}

static FENCE_OBSERVER_HOOKS: std::sync::OnceLock<
    std::sync::RwLock<
        std::collections::HashMap<PathBuf, std::sync::Arc<dyn IndependentFenceObserver>>,
    >,
> = std::sync::OnceLock::new();

fn fence_observer_hooks() -> &'static std::sync::RwLock<
    std::collections::HashMap<PathBuf, std::sync::Arc<dyn IndependentFenceObserver>>,
> {
    FENCE_OBSERVER_HOOKS.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()))
}

struct LocalQuiescenceRuntimeCache {
    verified_binding: std::sync::RwLock<Option<(String, u64, std::time::Instant)>>,
    refresh_inflight: std::sync::atomic::AtomicBool,
    consecutive_read_timeouts: std::sync::atomic::AtomicUsize,
    split_brain_reason: std::sync::RwLock<Option<(String, u64, String)>>,
    refresh_interval: std::sync::RwLock<std::time::Duration>,
    monitor_token: std::sync::Mutex<Option<tokio_util::sync::CancellationToken>>,
}

impl LocalQuiescenceRuntimeCache {
    fn new() -> Self {
        Self {
            verified_binding: std::sync::RwLock::new(None),
            refresh_inflight: std::sync::atomic::AtomicBool::new(false),
            consecutive_read_timeouts: std::sync::atomic::AtomicUsize::new(0),
            split_brain_reason: std::sync::RwLock::new(None),
            refresh_interval: std::sync::RwLock::new(std::time::Duration::from_secs(
                DEFAULT_LOCAL_QUIESCENCE_REFRESH_SECONDS as u64,
            )),
            monitor_token: std::sync::Mutex::new(None),
        }
    }

    fn record_verified(&self, session_id: &str, generation: u64) {
        if let Ok(mut guard) = self.verified_binding.write() {
            *guard = Some((
                session_id.to_string(),
                generation,
                std::time::Instant::now(),
            ));
        }
        self.consecutive_read_timeouts
            .store(0, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut sb) = self.split_brain_reason.write() {
            *sb = None;
        }
    }

    fn record_split_brain(&self, session_id: &str, generation: u64, reason: String) {
        if let Ok(mut sb) = self.split_brain_reason.write() {
            *sb = Some((session_id.to_string(), generation, reason));
        }
    }

    fn clear_for_reset(&self) {
        if let Ok(mut guard) = self.verified_binding.write() {
            *guard = None;
        }
        self.consecutive_read_timeouts
            .store(0, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut sb) = self.split_brain_reason.write() {
            *sb = None;
        }
    }

    fn split_brain_for(&self, session_id: &str, generation: u64) -> Option<String> {
        self.split_brain_reason
            .read()
            .ok()
            .and_then(|g| g.as_ref().cloned())
            .and_then(|(s, gen, reason)| (s == session_id && gen == generation).then_some(reason))
    }

    fn current_interval(&self) -> std::time::Duration {
        self.refresh_interval
            .read()
            .map(|g| *g)
            .unwrap_or_else(|_| {
                std::time::Duration::from_secs(DEFAULT_LOCAL_QUIESCENCE_REFRESH_SECONDS as u64)
            })
    }

    fn is_refresh_due(&self, journal: &WriterFenceJournal) -> bool {
        let interval = self.current_interval();
        if let Ok(guard) = self.verified_binding.read() {
            if let Some((ref s, gen, ts)) = *guard {
                if s == &journal.session_id && gen == journal.generation {
                    if ts.elapsed() < interval {
                        // Also check persisted `verified_at` so simulated/backdated clocks trigger refresh.
                        if let Some(ref obs) = journal.observed_fence {
                            let age = (Utc::now() - obs.verified_at).num_milliseconds();
                            if age >= 0 && (age as u128) < interval.as_millis() {
                                return false;
                            }
                        } else {
                            return false;
                        }
                    }
                    return true;
                }
            }
        }
        true
    }
}

struct QuiescenceRefreshInflightGuard(std::sync::Arc<LocalQuiescenceRuntimeCache>);

impl Drop for QuiescenceRefreshInflightGuard {
    fn drop(&mut self) {
        self.0
            .refresh_inflight
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

static LOCAL_QUIESCENCE_CACHES: std::sync::OnceLock<
    std::sync::RwLock<
        std::collections::HashMap<PathBuf, std::sync::Arc<LocalQuiescenceRuntimeCache>>,
    >,
> = std::sync::OnceLock::new();

fn local_quiescence_cache_for(data_dir: &Path) -> std::sync::Arc<LocalQuiescenceRuntimeCache> {
    let lock = LOCAL_QUIESCENCE_CACHES
        .get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()));
    if let Ok(read_map) = lock.read() {
        if let Some(existing) = read_map.get(data_dir) {
            return std::sync::Arc::clone(existing);
        }
    }
    let mut write_map = lock.write().unwrap_or_else(|e| e.into_inner());
    std::sync::Arc::clone(
        write_map
            .entry(data_dir.to_path_buf())
            .or_insert_with(|| std::sync::Arc::new(LocalQuiescenceRuntimeCache::new())),
    )
}

#[derive(Clone)]
struct DetachedQuiescenceContext {
    db: Database,
    vault: SecretVault,
    config: std::sync::Arc<tokio::sync::RwLock<MonarrConfig>>,
    live_web_cfg: std::sync::Arc<tokio::sync::RwLock<monarr_core::config::WebConfig>>,
    registry: monarr_kernel::ModuleRegistry,
    cache: std::sync::Arc<LocalQuiescenceRuntimeCache>,
    #[cfg(feature = "media-library")]
    media: std::sync::Arc<monarr_media::MediaManager>,
    #[cfg(feature = "crossseed")]
    crossseed: monarr_crossseed::CrossSeedEngine,
    #[cfg(feature = "racer")]
    racer: monarr_racer::RacerEngine,
    #[cfg(feature = "racer")]
    racer_store: std::sync::Arc<monarr_racer::RacerStore>,
    #[cfg(feature = "racer")]
    racer_supervisor: std::sync::Arc<monarr_racer::RacerNetworkSupervisor>,
}

fn is_own_servarr_api_key_slot(kind: UpstreamAppKind, slot: &str) -> bool {
    let low = slot.trim().to_ascii_lowercase();
    match kind {
        UpstreamAppKind::Sonarr => {
            low == "web.sonarr_compat_api_key"
                || (low.starts_with("web.sonarr_compat.") && low.ends_with(".api_key"))
                || (low.starts_with("arr_sync.") && low.ends_with(".api_key"))
        }
        UpstreamAppKind::Radarr => {
            low == "web.radarr_compat_api_key"
                || (low.starts_with("web.radarr_compat.") && low.ends_with(".api_key"))
                || (low.starts_with("arr_sync.") && low.ends_with(".api_key"))
        }
        UpstreamAppKind::Lidarr => {
            low == "web.lidarr_compat_api_key"
                || (low.starts_with("arr_sync.") && low.ends_with(".api_key"))
        }
        UpstreamAppKind::Prowlarr => {
            low == "prowlarr.api_key" || (low.starts_with("arr_sync.") && low.ends_with(".api_key"))
        }
        _ => low.starts_with("arr_sync.") && low.ends_with(".api_key"),
    }
}

fn scoped_hold_domains(
    disc: Option<&DiscoveryReport>,
    claims: Option<&[ProtectedResourceClaim]>,
    intended_owner: Option<&str>,
    strict: bool,
) -> (bool, bool, bool, bool) {
    let mut tv = false;
    let mut movies = false;
    let mut crossseed = false;
    let mut racer = false;
    if let Some(d) = disc {
        for a in &d.apps {
            match a.kind {
                UpstreamAppKind::Sonarr => tv = true,
                UpstreamAppKind::Radarr => movies = true,
                UpstreamAppKind::CrossSeed => crossseed = true,
                UpstreamAppKind::Autobrr => racer = true,
                _ => {}
            }
        }
    }
    if let Some(list) = claims {
        for r in list {
            let app = r.app_id.to_ascii_lowercase();
            let cat = r.resource.category.to_ascii_lowercase();
            if app.contains("sonarr") || cat == "tv" {
                tv = true;
            }
            if app.contains("radarr") || cat == "movie" || cat == "movies" {
                movies = true;
            }
            if app.contains("crossseed") || app.contains("cross-seed") || cat == "cross_seed" {
                crossseed = true;
            }
            if app.contains("autobrr") || app.contains("racer") || cat == "racer" {
                racer = true;
            }
        }
    }
    if let Some(owner) = intended_owner {
        let low = owner.to_ascii_lowercase();
        if low.contains(":tv") || low.contains(",tv") {
            tv = true;
        }
        if low.contains("movies") {
            movies = true;
        }
        if low.contains("cross_seed") {
            crossseed = true;
        }
        if low.contains("racer") {
            racer = true;
        }
    }
    if strict && !tv && !movies && !crossseed && !racer {
        return (true, true, true, true);
    }
    (tv, movies, crossseed, racer)
}

fn is_transition_recovery_or_setup_action(action: &str) -> bool {
    action.starts_with("transition_")
        || matches!(
            action,
            "patch_config"
                | "toggle_module"
                | "secrets_set"
                | "secrets_delete"
                | "secrets_visibility_set"
                | "secrets_extract_passkey"
                | "upsert_native_indexer"
                | "delete_native_indexer"
                | "patch_runtime_indexer"
                | "email_configure"
                | "email_provision_muddlemail"
                | "onboarding_configure_irc_bridge"
                | "onboarding_provision_irc_bridge"
                | "globe_set_home"
                | "globe_reset_home"
                | "globe_download_atlas_kind"
                | "plex_auth_pin_check"
                | "plex_auth_pin_apply"
                | "create_invite"
                | "redeem_invite"
                | "redeem_invite_with_user"
                | "seerr_create_user"
                | "seerr_update_user"
                | "seerr_delete_user"
                | "seerr_create_invite"
                | "seerr_delete_invite"
                | "seerr_redeem_invite"
                | "seerr_authenticate_plex"
                | "seerr_request_password_reset"
                | "seerr_confirm_password_reset"
                | "seerr_user_settings_update"
                | "assistant_incident"
        )
}

#[derive(Debug, Clone, Default)]
struct CutoverControlMeta {
    fence_evidence: Option<FenceEvidenceInput>,
    observer_url: Option<String>,
    actor: String,
    intended_owner: Option<String>,
    generation: Option<u64>,
}

fn parse_cutover_control_meta(req_val: &Value) -> Result<CutoverControlMeta> {
    let fence_evidence = match req_val.get("fence_evidence") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            serde_json::from_value::<FenceEvidenceInput>(v.clone())
                .map_err(|e| MonarrError::Parse(format!("invalid fence_evidence: {e}")))?,
        ),
    };
    let observer_url = req_val
        .get("observer_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let actor = req_val
        .get("actor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("transition-operator")
        .to_string();
    let intended_owner = req_val
        .get("intended_owner")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let generation = req_val.get("generation").and_then(Value::as_u64);
    Ok(CutoverControlMeta {
        fence_evidence,
        observer_url,
        actor,
        intended_owner,
        generation,
    })
}

fn canonical_intended_owner(domains: &[CutoverDomain], requested: Option<&str>) -> String {
    if let Some(custom) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return custom.to_string();
    }
    let list: Vec<&str> = domains.iter().map(CutoverDomain::as_str).collect();
    if list.is_empty() {
        "monarr:none".to_string()
    } else {
        format!("monarr:{}", list.join(","))
    }
}

fn authority_config_json(cfg: &MonarrConfig) -> Value {
    json!({
        "modules": &cfg.modules,
        "media": &cfg.media,
        "arr_sync": &cfg.arr_sync,
        "clients": &cfg.clients,
        "usenet": &cfg.usenet,
        "racer": &cfg.racer,
        "crossseed": &cfg.crossseed,
        "guardian": &cfg.guardian,
        "web": {
            "enable_sonarr_compat": cfg.web.enable_sonarr_compat,
            "enable_radarr_compat": cfg.web.enable_radarr_compat,
            "enable_torznab_proxy": cfg.web.enable_torznab_proxy,
        },
        "subtitles": &cfg.arr.subtitles,
    })
}

fn capture_expected_prior_values(
    cfg: &MonarrConfig,
    overlay: Option<Value>,
) -> ExpectedPriorValues {
    let auth_json = authority_config_json(cfg);
    let config_digest = monarr_db::video_migration::sha256_hex(auth_json.to_string().as_bytes());
    let active_modules = ModuleId::ALL
        .iter()
        .copied()
        .filter(|&m| cfg.modules.is_enabled(m))
        .collect();
    let tracker_routes: BTreeMap<String, monarr_core::TransferBackendKind> = cfg
        .clients
        .tracker_routes
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    ExpectedPriorValues {
        runtime_overlay: overlay,
        config_digest,
        active_modules,
        default_backend: Some(cfg.clients.default_backend),
        tracker_routes,
        tv_automation_enabled: cfg.media.tv_automation_enabled,
        tv_automation_dry_run: cfg.media.tv_automation_dry_run,
        movie_automation_enabled: cfg.media.movie_automation_enabled,
        movie_automation_dry_run: cfg.media.movie_automation_dry_run,
        enable_sonarr_compat: cfg.web.enable_sonarr_compat,
        enable_radarr_compat: cfg.web.enable_radarr_compat,
        racer_listen_only: cfg.racer.listen_only,
        guardian_dry_run: cfg.guardian.dry_run,
        crossseed_enabled_on_complete: cfg.crossseed.enabled_on_complete,
    }
}

fn unrelated_settings_snapshot(cfg: &MonarrConfig) -> Value {
    json!({
        "bind_addr": &cfg.web.bind_addr,
        "default_backend": cfg.clients.default_backend,
        "tracker_routes": &cfg.clients.tracker_routes,
        "usenet_module": cfg.modules.is_enabled(ModuleId::Usenet),
        "usenet_download_dir": &cfg.usenet.download_dir,
        "plex_url": &cfg.plex.url,
        "plex_enabled": cfg.plex.enabled,
    })
}

impl MonarrRuntime {
    fn compute_runtime_fence_fingerprints(
        cfg: &MonarrConfig,
        discovery: &DiscoveryReport,
        topology: &TopologyReport,
        graph: &ProtectedResourceGraph,
        intended_owner: &str,
        generation: u64,
        plan_digest: &str,
    ) -> FenceFingerprints {
        let auth_json = authority_config_json(cfg);
        let mut roots: Vec<(String, &Path)> = vec![
            ("tv".into(), cfg.media.tv_root.as_path()),
            ("movies".into(), cfg.media.movie_root.as_path()),
            ("music".into(), cfg.media.music_root.as_path()),
            ("books".into(), cfg.media.book_root.as_path()),
            ("usenet_dl".into(), cfg.usenet.download_dir.as_path()),
        ];
        for (idx, dr) in cfg.media.discovery_roots.iter().enumerate() {
            roots.push((format!("discovery_{idx}"), dr.as_path()));
        }
        compute_fence_fingerprints(
            &auth_json,
            discovery,
            topology,
            &roots,
            intended_owner,
            generation,
            graph,
            plan_digest,
        )
    }

    async fn load_writer_fence_journal(&self) -> Result<Option<WriterFenceJournal>> {
        match self.db.get_kv(WRITER_FENCE_JOURNAL_KV_KEY).await? {
            None => Ok(None),
            Some(v) => serde_json::from_value(v)
                .map(Some)
                .map_err(|e| MonarrError::Parse(format!("corrupt writer fence journal: {e}"))),
        }
    }

    fn write_writer_fence_journal_tx(
        tx: &monarr_db::rusqlite::Transaction<'_>,
        journal: &WriterFenceJournal,
        now_s: &str,
    ) -> Result<()> {
        let val =
            serde_json::to_value(journal).map_err(|e| MonarrError::Internal(e.to_string()))?;
        Self::restore_optional_kv_tx(tx, WRITER_FENCE_JOURNAL_KV_KEY, Some(&val), now_s)
    }

    async fn save_writer_fence_journal(&self, journal: &WriterFenceJournal) -> Result<()> {
        let journal = journal.clone();
        self.db
            .with_conn(move |conn| {
                use monarr_db::rusqlite::TransactionBehavior;
                let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let now_s = Utc::now().to_rfc3339();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                Self::write_writer_fence_journal_tx(&tx, &journal, &now_s)?;
                tx.commit().map_err(db_err)?;
                Ok(())
            })
            .await
    }

    async fn fetch_observer_evidence_if_url(
        &self,
        observer_url: &str,
        validation_ctx: &FenceValidationContext<'_>,
    ) -> Result<FenceEvidenceInput> {
        let validated = validate_http_url_with_policy(
            observer_url,
            IpScopePolicy::AllowPrivateButBlockMetadata,
        )
        .map_err(|e| MonarrError::Policy(format!("unsafe fence observer URL: {e}")))?;
        let client = HttpClientPool::shared().no_redirect_lan_safe();
        let resp = client
            .get(validated)
            .timeout(std::time::Duration::from_millis(1500))
            .send()
            .await
            .map_err(|e| {
                MonarrError::Policy(format!(
                    "independent fence observer endpoint unreachable; former writer unverifiable ({e})"
                ))
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Policy(format!(
                "independent fence observer returned HTTP {}; former writer unverifiable",
                resp.status()
            )));
        }
        let body: Value = read_bounded_json(resp, 512 * 1024)
            .await
            .map_err(|e| MonarrError::Policy(format!("invalid fence observer payload: {e}")))?;
        let ev: FenceEvidenceInput = serde_json::from_value(body).map_err(|e| {
            MonarrError::Policy(format!(
                "unparseable independent fence observer evidence: {e}"
            ))
        })?;
        if let Err(reason) = validate_fence_observer_evidence(&ev, validation_ctx).into_result() {
            return Err(MonarrError::Policy(format!(
                "independent fence observer evidence rejected: {reason}"
            )));
        }
        Ok(ev)
    }

    async fn probe_former_endpoints_stopped(&self, apps: &[&DiscoveredApp]) -> Result<()> {
        let client = HttpClientPool::shared().no_redirect_lan_safe();
        for app in apps {
            let Some(raw_url) = app.url.as_deref() else {
                continue;
            };
            let scrubbed = scrub_url_secrets(raw_url);
            let base = join_url_base(&scrubbed, app.url_base.as_deref());
            let probe_url = format!("{}{}", base, app.kind.ping_path());
            if validate_http_url_with_policy(
                &probe_url,
                IpScopePolicy::AllowPrivateButBlockMetadata,
            )
            .is_err()
            {
                continue;
            }
            if let Ok(resp) = client
                .get(&probe_url)
                .timeout(std::time::Duration::from_millis(750))
                .send()
                .await
            {
                if resp.status().as_u16() < 500 {
                    return Err(MonarrError::Policy(format!(
                        "Former writer '{}' is still active and responding at {}; stop external scheduler before cutover",
                        app.id, scrubbed
                    )));
                }
            }
        }
        Ok(())
    }

    async fn collect_app_api_keys_from(
        db: &Database,
        vault: &SecretVault,
        apps: &[DiscoveredApp],
    ) -> BTreeMap<String, SecretString> {
        let mut vs = VaultSlotReader::new(db, vault);
        let mut out = BTreeMap::new();
        for app in apps {
            let mut candidate_slots: Vec<String> = app
                .vault_slots
                .iter()
                .filter(|s| is_own_servarr_api_key_slot(app.kind, s))
                .cloned()
                .collect();
            let fallback_slots: Vec<String> = match app.kind {
                UpstreamAppKind::Sonarr => vec![
                    "web.sonarr_compat_api_key".into(),
                    format!("arr_sync.{}.api_key", sanitize_slot_id(&app.id)),
                ],
                UpstreamAppKind::Radarr => vec![
                    "web.radarr_compat_api_key".into(),
                    format!("arr_sync.{}.api_key", sanitize_slot_id(&app.id)),
                ],
                UpstreamAppKind::Lidarr => vec![
                    "web.lidarr_compat_api_key".into(),
                    format!("arr_sync.{}.api_key", sanitize_slot_id(&app.id)),
                ],
                UpstreamAppKind::Prowlarr => vec![
                    format!("arr_sync.{}.api_key", sanitize_slot_id(&app.id)),
                    "prowlarr.api_key".into(),
                ],
                _ => vec![format!("arr_sync.{}.api_key", sanitize_slot_id(&app.id))],
            };
            for fb in fallback_slots {
                if !candidate_slots.contains(&fb) {
                    candidate_slots.push(fb);
                }
            }
            for slot in candidate_slots {
                if let Some(secret) = vs.open(&slot).await {
                    out.insert(app.id.clone(), secret);
                    break;
                }
            }
        }
        out
    }

    async fn collect_app_api_keys(&self, apps: &[DiscoveredApp]) -> BTreeMap<String, SecretString> {
        Self::collect_app_api_keys_from(&self.db, &self.vault, apps).await
    }

    fn detached_quiescence_context(&self) -> DetachedQuiescenceContext {
        DetachedQuiescenceContext {
            db: self.db.clone(),
            vault: self.vault.clone(),
            config: std::sync::Arc::clone(&self.config),
            live_web_cfg: std::sync::Arc::clone(&self.live_web_cfg),
            registry: self.registry.clone(),
            cache: local_quiescence_cache_for(&self.base_config.general.data_dir),
            #[cfg(feature = "media-library")]
            media: std::sync::Arc::clone(&self.media),
            #[cfg(feature = "crossseed")]
            crossseed: self.crossseed.clone(),
            #[cfg(feature = "racer")]
            racer: self.racer.clone(),
            #[cfg(feature = "racer")]
            racer_store: std::sync::Arc::clone(&self.racer_store),
            #[cfg(feature = "racer")]
            racer_supervisor: std::sync::Arc::clone(&self.racer_supervisor),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_local_quiescence_monitor_interval(&self, interval: std::time::Duration) {
        let cache = local_quiescence_cache_for(&self.base_config.general.data_dir);
        let mut guard = cache
            .refresh_interval
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = interval.max(std::time::Duration::from_millis(10));
    }

    async fn persist_refreshed_local_quiescence_journal(
        db: &Database,
        expected_session_id: &str,
        expected_generation: u64,
        refreshed_fence: ObservedFenceRecord,
        now: chrono::DateTime<Utc>,
    ) -> Result<Option<WriterFenceJournal>> {
        let sess_id = expected_session_id.to_string();
        db.with_conn(move |conn| {
            use monarr_db::rusqlite::TransactionBehavior;
            let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let Some(raw) = Self::read_optional_kv_tx(
                &tx,
                WRITER_FENCE_JOURNAL_KV_KEY,
                "invalid writer fence journal",
            )?
            else {
                return Ok(None);
            };
            let mut stored: WriterFenceJournal = serde_json::from_value(raw)
                .map_err(|e| MonarrError::Parse(format!("corrupt journal: {e}")))?;
            if stored.session_id != sess_id
                || stored.generation != expected_generation
                || stored.ownership_state != WriterOwnershipState::SuccessorActive
                || !stored.is_local_quiescence_fence()
            {
                return Ok(Some(stored));
            }
            stored.observed_fence = Some(refreshed_fence);
            stored.updated_at = now;
            let now_s = now.to_rfc3339();
            Self::write_writer_fence_journal_tx(&tx, &stored, &now_s)?;
            tx.commit().map_err(db_err)?;
            Ok(Some(stored))
        })
        .await
    }

    async fn apply_detached_split_brain_hold(
        ctx: &DetachedQuiescenceContext,
        journal: &WriterFenceJournal,
        disc: Option<&DiscoveryReport>,
        current_fp: FenceFingerprints,
        reason: &str,
    ) {
        let (hold_tv, hold_movies, hold_crossseed, hold_racer) = scoped_hold_domains(
            disc,
            Some(&journal.protected_resources),
            Some(&journal.intended_owner),
            false,
        );
        let (patch_val, disable_ids, held_cfg) = {
            let mut cfg = ctx.config.write().await;
            let mut modules_obj = serde_json::Map::new();
            let mut media_obj = serde_json::Map::new();
            let mut patch_obj = serde_json::Map::new();
            let mut disable_ids = Vec::new();
            if hold_tv {
                media_obj.insert("tv_automation_enabled".into(), json!(false));
                media_obj.insert("tv_automation_dry_run".into(), json!(true));
                if ctx.registry.is_compiled_sync(ModuleId::MediaTv) {
                    modules_obj.insert("media_tv".into(), json!(false));
                    disable_ids.push(ModuleId::MediaTv);
                }
            }
            if hold_movies {
                media_obj.insert("movie_automation_enabled".into(), json!(false));
                media_obj.insert("movie_automation_dry_run".into(), json!(true));
                if ctx.registry.is_compiled_sync(ModuleId::MediaMovies) {
                    modules_obj.insert("media_movies".into(), json!(false));
                    disable_ids.push(ModuleId::MediaMovies);
                }
            }
            if hold_crossseed {
                patch_obj.insert("crossseed".into(), json!({ "enabled_on_complete": false }));
                if ctx.registry.is_compiled_sync(ModuleId::CrossSeed) {
                    modules_obj.insert("crossseed".into(), json!(false));
                    disable_ids.push(ModuleId::CrossSeed);
                }
            }
            if hold_racer {
                patch_obj.insert("racer".into(), json!({ "listen_only": true }));
                if ctx.registry.is_compiled_sync(ModuleId::Racer) {
                    modules_obj.insert("racer".into(), json!(false));
                    disable_ids.push(ModuleId::Racer);
                }
            }
            if !modules_obj.is_empty() {
                patch_obj.insert("modules".into(), Value::Object(modules_obj));
            }
            if !media_obj.is_empty() {
                patch_obj.insert("media".into(), Value::Object(media_obj));
            }
            let patch_val = Value::Object(patch_obj);
            let _ = cfg.apply_json_patch(&patch_val);
            *ctx.live_web_cfg.write().await = cfg.web.clone();
            (patch_val, disable_ids, cfg.clone())
        };
        for id in disable_ids {
            let _ = ctx.registry.set_enabled(id, false).await;
        }
        let _ = &held_cfg;
        #[cfg(feature = "media-library")]
        {
            ctx.media.update_media_config(held_cfg.media.clone());
            ctx.media
                .set_mutation_policy(held_cfg.general.mutation_policy());
            #[cfg(feature = "plex")]
            ctx.media
                .set_plex_handled_externally(held_cfg.modules.is_enabled(ModuleId::Plex));
        }
        #[cfg(feature = "crossseed")]
        if hold_crossseed {
            ctx.crossseed
                .update_config(held_cfg.crossseed.clone())
                .await;
        }
        #[cfg(feature = "racer")]
        if hold_racer {
            ctx.racer.set_listen_only(held_cfg.racer.listen_only);
            let _ = ctx
                .racer_store
                .set_listen_only(held_cfg.racer.listen_only)
                .await;
            if !held_cfg.modules.is_enabled(ModuleId::Racer) {
                ctx.racer_supervisor.stop_all().await;
            }
        }
        let sanitized = sanitize_config_patch_for_overlay(&patch_val);
        if sanitized.as_object().is_some_and(|m| !m.is_empty()) {
            if let Ok(existing) = ctx.db.get_kv("runtime:config_overlay").await {
                let mut overlay = existing
                    .filter(|v| v.is_object())
                    .unwrap_or_else(|| json!({}));
                merge_json_overlay(&mut overlay, &sanitized);
                let _ = ctx.db.set_kv("runtime:config_overlay", &overlay).await;
            }
        }

        let expected_sess = journal.session_id.clone();
        let expected_gen = journal.generation;
        let reason_owned = reason.to_string();
        let fp_clone = current_fp;
        let _ = ctx
            .db
            .with_conn(move |conn| {
                use monarr_db::rusqlite::TransactionBehavior;
                let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let Some(raw) = Self::read_optional_kv_tx(
                    &tx,
                    WRITER_FENCE_JOURNAL_KV_KEY,
                    "invalid writer fence journal",
                )?
                else {
                    return Ok(());
                };
                let mut stored: WriterFenceJournal = serde_json::from_value(raw)
                    .map_err(|e| MonarrError::Parse(format!("corrupt journal: {e}")))?;
                if stored.session_id != expected_sess
                    || stored.generation != expected_gen
                    || stored.ownership_state != WriterOwnershipState::SuccessorActive
                {
                    return Ok(());
                }
                let next_gen = stored.generation.saturating_add(1);
                stored.generation = next_gen;
                stored.ownership_state = WriterOwnershipState::UnresolvedHoldBothStopped;
                stored.intended_owner = "none:unresolved_hold_both_stopped".into();
                stored.invalidation_fingerprints = fp_clone;
                stored.last_readback = None;
                stored.invalidation_reason = Some(reason_owned.clone());
                stored.updated_at = Utc::now();
                stored.step_outcomes.push(StepOutcome {
                    step_name: "local_quiescence_split_brain_hold".into(),
                    phase: WriterOwnershipState::UnresolvedHoldBothStopped
                        .as_str()
                        .into(),
                    generation: next_gen,
                    status: StepStatus::Blocked,
                    detail: reason_owned,
                    recorded_at: Utc::now(),
                });
                let now_s = Utc::now().to_rfc3339();
                Self::write_writer_fence_journal_tx(&tx, &stored, &now_s)?;
                tx.commit().map_err(db_err)?;
                Ok(())
            })
            .await;
    }

    async fn run_detached_local_quiescence_tick(ctx: &DetachedQuiescenceContext) {
        let Ok(Some(journal)) = ctx
            .db
            .get_kv(WRITER_FENCE_JOURNAL_KV_KEY)
            .await
            .map(|opt| opt.and_then(|v| serde_json::from_value::<WriterFenceJournal>(v).ok()))
        else {
            return;
        };
        if journal.ownership_state != WriterOwnershipState::SuccessorActive
            || !journal.is_local_quiescence_fence()
        {
            return;
        }
        let Ok(Some(sess)) = ctx.db.get_latest_transition_session().await else {
            return;
        };
        let Ok(disc) = serde_json::from_value::<DiscoveryReport>(sess.discovery_json.clone())
        else {
            return;
        };
        let topo = analyze_topology(&disc);
        let graph = collect_protected_resources(&disc, &topo);
        let current_fp = {
            let cfg = ctx.config.read().await;
            Self::compute_runtime_fence_fingerprints(
                &cfg,
                &disc,
                &topo,
                &graph,
                &journal.intended_owner,
                journal.generation,
                &journal.plan_digest,
            )
        };
        if let Err(reason) = check_session_fence(&journal, &current_fp, Some(&sess)) {
            tracing::error!(
                reason = %reason,
                "holding protected Monarr writers stopped due to session/fingerprint drift during background check"
            );
            ctx.cache
                .record_split_brain(&journal.session_id, journal.generation, reason.clone());
            Self::apply_detached_split_brain_hold(ctx, &journal, Some(&disc), current_fp, &reason)
                .await;
            return;
        }
        let scoped_ids: HashSet<&str> = journal
            .protected_resources
            .iter()
            .map(|r| r.app_id.as_str())
            .collect();
        let scoped_apps: Vec<DiscoveredApp> = disc
            .apps
            .iter()
            .filter(|a| scoped_ids.contains(a.id.as_str()))
            .cloned()
            .collect();
        if scoped_apps.is_empty() {
            return;
        }
        let api_keys = Self::collect_app_api_keys_from(&ctx.db, &ctx.vault, &scoped_apps).await;
        let now = Utc::now();
        let report = probe_local_arr_quiescence(
            &scoped_apps,
            &api_keys,
            &journal.plan_digest,
            journal.generation,
            now,
        )
        .await;

        if report.all_quiesced_or_stopped() {
            let required_ids = required_writer_ids_for_journal(&journal);
            let validation = validate_fence_observer_evidence(
                &report.evidence,
                &FenceValidationContext {
                    expected_plan_digest: &journal.plan_digest,
                    expected_generation: journal.generation,
                    required_writer_ids: &required_ids,
                    committed_fence: journal.observed_fence.as_ref(),
                    committed_high_water_mark: journal.external_high_water_mark.as_ref(),
                    now,
                },
            );
            if let Ok((refreshed_fence, _)) = validation.into_result() {
                let _ = Self::persist_refreshed_local_quiescence_journal(
                    &ctx.db,
                    &journal.session_id,
                    journal.generation,
                    refreshed_fence,
                    now,
                )
                .await;
                ctx.cache
                    .record_verified(&journal.session_id, journal.generation);
                return;
            }
        }

        if report.only_transient_read_timeouts {
            let streak = ctx
                .cache
                .consecutive_read_timeouts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            if streak < 3 {
                tracing::warn!(
                    streak,
                    session_id = %journal.session_id,
                    "transient HTTP read timeout during background local *arr quiescence check; retaining lease until next poll"
                );
                return;
            }
        }

        let details: Vec<String> = report
            .evidence
            .writer_statuses
            .iter()
            .filter(|st| !st.cannot_write)
            .map(|st| {
                st.detail.clone().unwrap_or_else(|| {
                    format!("former writer '{}' is {:?}", st.writer_id, st.state)
                })
            })
            .collect();
        let reason = format!(
            "split-brain detected by background local quiescence monitor: {}",
            if details.is_empty() {
                "retired *arr writer state unverifiable".to_string()
            } else {
                details.join("; ")
            }
        );
        tracing::error!(reason = %reason, "holding protected Monarr writers stopped due to retired *arr split-brain");
        ctx.cache
            .record_split_brain(&journal.session_id, journal.generation, reason.clone());
        Self::apply_detached_split_brain_hold(ctx, &journal, Some(&disc), current_fp, &reason)
            .await;
    }

    fn trigger_off_path_local_quiescence_refresh(&self) {
        let ctx = self.detached_quiescence_context();
        if ctx
            .cache
            .refresh_inflight
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_err()
        {
            return;
        }
        let guard = QuiescenceRefreshInflightGuard(std::sync::Arc::clone(&ctx.cache));
        let cancel = self.core_cancel.clone();
        tokio::spawn(async move {
            let _inflight = guard;
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = Self::run_detached_local_quiescence_tick(&ctx) => {}
            }
        });
    }

    async fn ensure_local_quiescence_monitor_started(&self) {
        let ctx = self.detached_quiescence_context();
        {
            let mut tok_guard = ctx
                .cache
                .monitor_token
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(ref existing) = *tok_guard {
                if !existing.is_cancelled() {
                    return;
                }
            }
            *tok_guard = Some(self.core_cancel.clone());
        }
        let cancel = self.core_cancel.clone();
        let handle = tokio::spawn(async move {
            loop {
                let sleep_dur = ctx.cache.current_interval();
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(sleep_dur) => {}
                }
                if ctx
                    .cache
                    .refresh_inflight
                    .compare_exchange(
                        false,
                        true,
                        std::sync::atomic::Ordering::SeqCst,
                        std::sync::atomic::Ordering::SeqCst,
                    )
                    .is_err()
                {
                    continue;
                }
                let _inflight = QuiescenceRefreshInflightGuard(std::sync::Arc::clone(&ctx.cache));
                Self::run_detached_local_quiescence_tick(&ctx).await;
            }
        });
        self.register_core_task("transition_local_quiescence_monitor", handle)
            .await;
    }

    /// Perform an explicit live local `*arr` quiescence check (used at startup, in
    /// `transition_status`, and by health monitors) — refreshing `verified_at` when still
    /// stopped/quiesced or enforcing `UnresolvedHoldBothStopped` immediately on split-brain.
    pub(crate) async fn refresh_local_quiescence_fence_health(
        &self,
        fail_closed_on_timeout: bool,
    ) -> Result<Option<WriterFenceJournal>> {
        Box::pin(self.refresh_local_quiescence_fence_health_inner(fail_closed_on_timeout)).await
    }

    async fn refresh_local_quiescence_fence_health_inner(
        &self,
        fail_closed_on_timeout: bool,
    ) -> Result<Option<WriterFenceJournal>> {
        let Some(journal) = self.load_writer_fence_journal().await? else {
            return Ok(None);
        };
        if journal.ownership_state != WriterOwnershipState::SuccessorActive
            || !journal.is_local_quiescence_fence()
        {
            return Ok(Some(journal));
        }
        let sess = self.db.get_latest_transition_session().await?;
        let Some(ref s) = sess else {
            return Ok(Some(journal));
        };
        let disc: DiscoveryReport = serde_json::from_value(s.discovery_json.clone())
            .map_err(|e| MonarrError::Parse(format!("corrupt discovery_json: {e}")))?;
        let topo = analyze_topology(&disc);
        let graph = collect_protected_resources(&disc, &topo);
        let current_fp = {
            let cfg = self.config.read().await;
            Self::compute_runtime_fence_fingerprints(
                &cfg,
                &disc,
                &topo,
                &graph,
                &journal.intended_owner,
                journal.generation,
                &journal.plan_digest,
            )
        };
        if let Err(reason) = check_session_fence(&journal, &current_fp, Some(s)) {
            self.enforce_hold_both_stopped(
                &reason,
                "local_quiescence_health_check",
                &journal.session_id,
                journal.generation.saturating_add(1),
                "none:unresolved_hold_both_stopped",
                &journal.actor,
                &journal.plan_digest,
                current_fp,
                journal.observed_fence.clone(),
                journal.external_high_water_mark.clone(),
                journal.protected_resources.clone(),
                journal.expected_prior_values.clone(),
            )
            .await?;
            return Err(MonarrError::Policy(reason));
        }

        let scoped_ids: HashSet<&str> = journal
            .protected_resources
            .iter()
            .map(|r| r.app_id.as_str())
            .collect();
        let scoped_apps: Vec<DiscoveredApp> = disc
            .apps
            .iter()
            .filter(|a| scoped_ids.contains(a.id.as_str()))
            .cloned()
            .collect();
        let api_keys = self.collect_app_api_keys(&scoped_apps).await;
        let now = Utc::now();
        let report = probe_local_arr_quiescence(
            &scoped_apps,
            &api_keys,
            &journal.plan_digest,
            journal.generation,
            now,
        )
        .await;
        let cache = local_quiescence_cache_for(&self.base_config.general.data_dir);

        if report.all_quiesced_or_stopped() {
            let required_ids = required_writer_ids_for_journal(&journal);
            let validation = validate_fence_observer_evidence(
                &report.evidence,
                &FenceValidationContext {
                    expected_plan_digest: &journal.plan_digest,
                    expected_generation: journal.generation,
                    required_writer_ids: &required_ids,
                    committed_fence: journal.observed_fence.as_ref(),
                    committed_high_water_mark: journal.external_high_water_mark.as_ref(),
                    now,
                },
            );
            match validation.into_result() {
                Ok((refreshed_fence, _)) => {
                    let updated = Self::persist_refreshed_local_quiescence_journal(
                        &self.db,
                        &journal.session_id,
                        journal.generation,
                        refreshed_fence,
                        now,
                    )
                    .await?;
                    cache.record_verified(&journal.session_id, journal.generation);
                    return Ok(updated);
                }
                Err(reason) => {
                    self.enforce_hold_both_stopped(
                        &reason,
                        "local_quiescence_health_check",
                        &journal.session_id,
                        journal.generation.saturating_add(1),
                        "none:unresolved_hold_both_stopped",
                        &journal.actor,
                        &journal.plan_digest,
                        current_fp,
                        journal.observed_fence.clone(),
                        journal.external_high_water_mark.clone(),
                        journal.protected_resources.clone(),
                        journal.expected_prior_values.clone(),
                    )
                    .await?;
                    return Err(MonarrError::Policy(reason));
                }
            }
        }

        if !fail_closed_on_timeout && report.only_transient_read_timeouts {
            let streak = cache
                .consecutive_read_timeouts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            if streak < 3 {
                tracing::warn!(
                    streak,
                    session_id = %journal.session_id,
                    "transient HTTP read timeout during local *arr quiescence health check; retaining lease"
                );
                return Ok(Some(journal));
            }
        }

        let details: Vec<String> = report
            .evidence
            .writer_statuses
            .iter()
            .filter(|st| !st.cannot_write)
            .map(|st| {
                st.detail.clone().unwrap_or_else(|| {
                    format!("former writer '{}' is {:?}", st.writer_id, st.state)
                })
            })
            .collect();
        let reason = format!(
            "split-brain detected: {}",
            if details.is_empty() {
                "retired *arr writer state unverifiable".to_string()
            } else {
                details.join("; ")
            }
        );
        cache.record_split_brain(&journal.session_id, journal.generation, reason.clone());
        self.enforce_hold_both_stopped(
            &reason,
            "local_quiescence_split_brain_hold",
            &journal.session_id,
            journal.generation.saturating_add(1),
            "none:unresolved_hold_both_stopped",
            &journal.actor,
            &journal.plan_digest,
            current_fp,
            journal.observed_fence.clone(),
            journal.external_high_water_mark.clone(),
            journal.protected_resources.clone(),
            journal.expected_prior_values.clone(),
        )
        .await?;
        Err(MonarrError::Policy(reason))
    }

    async fn verify_cutover_readback(
        &self,
        operation: &str,
        expected_cfg: &MonarrConfig,
        expected_modules: &[(ModuleId, bool)],
        expected_overlay: Option<&Value>,
        prior_unrelated: Option<&Value>,
    ) -> Result<ReadbackVerification> {
        let mut mismatches = Vec::new();

        let listed_modules = self.registry.list().await;
        let mut active_modules = Vec::new();
        let mut modules_matched = true;
        for &(id, expected_enabled) in expected_modules {
            let actual_enabled = self.registry.is_enabled_sync(id);
            if actual_enabled != expected_enabled {
                modules_matched = false;
                mismatches.push(format!(
                    "module '{}' expected enabled={expected_enabled}, readback={actual_enabled}",
                    id.as_str()
                ));
            }
            if expected_enabled && self.registry.is_compiled_sync(id) {
                let state = listed_modules.iter().find(|m| m.id == id).map(|m| m.state);
                if self.registry.require_enabled(id).is_err()
                    || !matches!(
                        state,
                        Some(
                            monarr_core::ModuleState::Running | monarr_core::ModuleState::Starting
                        )
                    )
                {
                    modules_matched = false;
                    mismatches.push(format!(
                        "module '{}' expected Running/Starting, readback={state:?}",
                        id.as_str()
                    ));
                }
            } else if !expected_enabled && self.registry.is_compiled_sync(id) {
                let state = listed_modules.iter().find(|m| m.id == id).map(|m| m.state);
                if state != Some(monarr_core::ModuleState::Disabled) {
                    modules_matched = false;
                    mismatches.push(format!(
                        "module '{}' expected Disabled, readback={state:?}",
                        id.as_str()
                    ));
                }
            }
        }
        for desc in &listed_modules {
            if desc.enabled {
                active_modules.push(desc.id);
            }
        }

        let live_cfg = self.config.read().await.clone();
        let live_web = self.live_web_cfg.read().await.clone();
        let mut routes_matched = true;
        let expected_routes: BTreeMap<String, monarr_core::TransferBackendKind> = expected_cfg
            .clients
            .tracker_routes
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let live_routes_cfg: BTreeMap<String, monarr_core::TransferBackendKind> = live_cfg
            .clients
            .tracker_routes
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();

        if live_cfg.clients.default_backend != expected_cfg.clients.default_backend {
            routes_matched = false;
            mismatches.push("config default_backend mismatch after apply".into());
        }
        if live_routes_cfg != expected_routes {
            routes_matched = false;
            mismatches.push("config tracker_routes mismatch after apply".into());
        }
        if live_web.enable_sonarr_compat != expected_cfg.web.enable_sonarr_compat
            || live_web.enable_radarr_compat != expected_cfg.web.enable_radarr_compat
        {
            routes_matched = false;
            mismatches.push("live web compat shims mismatch after apply".into());
        }
        let (observed_default_backend, observed_routes) = {
            #[cfg(any(
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            ))]
            {
                let (router_default, router_routes) = self.transfers.routing_snapshot();
                let router_routes_map: BTreeMap<String, monarr_core::TransferBackendKind> =
                    router_routes.into_iter().collect();
                if router_default != expected_cfg.clients.default_backend
                    || router_routes_map != expected_routes
                {
                    routes_matched = false;
                    mismatches.push("live transfer router snapshot mismatch".into());
                }
                (Some(router_default), router_routes_map)
            }
            #[cfg(not(any(
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            )))]
            {
                (Some(live_cfg.clients.default_backend), live_routes_cfg)
            }
        };

        let persisted_overlay = self.db.get_kv("runtime:config_overlay").await?;
        let overlay_matched = match (expected_overlay, &persisted_overlay) {
            (Some(exp), Some(actual)) => exp == actual,
            (None, None) => true,
            (Some(_), None) => false,
            (None, Some(actual)) => actual.as_object().is_some_and(|m| m.is_empty()),
        };
        if !overlay_matched {
            mismatches.push("persisted runtime:config_overlay mismatch after write".into());
        }

        let unrelated_preserved = if let Some(prev) = prior_unrelated {
            let after_unrelated = unrelated_settings_snapshot(&live_cfg);
            let ok = &after_unrelated == prev;
            if !ok {
                mismatches.push("unrelated runtime settings mutated unexpectedly".into());
            }
            ok
        } else {
            true
        };

        let readback = ReadbackVerification {
            operation: operation.to_string(),
            verified_at: Utc::now(),
            modules_matched,
            routes_matched,
            overlay_matched,
            unrelated_preserved,
            active_modules,
            default_backend: observed_default_backend,
            tracker_routes: observed_routes,
            enable_sonarr_compat: live_web.enable_sonarr_compat,
            enable_radarr_compat: live_web.enable_radarr_compat,
            mismatches,
        };
        if !readback.passed() {
            return Err(MonarrError::Policy(format!(
                "Readback verification failed after {operation}: {}",
                readback.mismatches.join("; ")
            )));
        }
        Ok(readback)
    }

    #[allow(clippy::too_many_arguments)]
    async fn enforce_hold_both_stopped(
        &self,
        reason: &str,
        step_name: &str,
        sess_id: &str,
        generation: u64,
        intended_owner: &str,
        actor: &str,
        plan_digest: &str,
        fingerprints: FenceFingerprints,
        observed_fence: Option<ObservedFenceRecord>,
        external_high_water_mark: Option<ExternalHighWaterMark>,
        protected_resources: Vec<ProtectedResourceClaim>,
        prior_values: ExpectedPriorValues,
    ) -> Result<()> {
        let sess_disc = self
            .db
            .get_latest_transition_session()
            .await
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_value::<DiscoveryReport>(s.discovery_json).ok());
        let (hold_tv, hold_movies, hold_crossseed, hold_racer) = scoped_hold_domains(
            sess_disc.as_ref(),
            Some(&protected_resources),
            Some(intended_owner),
            false,
        );
        let _ = self
            .ensure_scoped_automation_inert(hold_tv, hold_movies, hold_crossseed, hold_racer, true)
            .await;

        let existing = self.load_writer_fence_journal().await.ok().flatten();
        let mut outcomes = existing.map(|j| j.step_outcomes).unwrap_or_default();
        outcomes.push(StepOutcome {
            step_name: step_name.to_string(),
            phase: WriterOwnershipState::UnresolvedHoldBothStopped
                .as_str()
                .to_string(),
            generation,
            status: StepStatus::Blocked,
            detail: reason.to_string(),
            recorded_at: Utc::now(),
        });
        let held_journal = WriterFenceJournal {
            session_id: sess_id.to_string(),
            generation,
            ownership_state: WriterOwnershipState::UnresolvedHoldBothStopped,
            intended_owner: intended_owner.to_string(),
            actor: actor.to_string(),
            plan_digest: plan_digest.to_string(),
            expected_prior_values: prior_values,
            observed_fence,
            external_high_water_mark,
            invalidation_fingerprints: fingerprints,
            protected_resources,
            step_outcomes: outcomes,
            last_readback: None,
            invalidation_reason: Some(reason.to_string()),
            updated_at: Utc::now(),
        };
        self.save_writer_fence_journal(&held_journal).await?;
        Ok(())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_independent_fence_observer(
        &self,
        observer: std::sync::Arc<dyn IndependentFenceObserver>,
    ) {
        let key = self.base_config.general.data_dir.clone();
        if let Ok(mut map) = fence_observer_hooks().write() {
            map.insert(key, observer);
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn clear_independent_fence_observer(&self) {
        let key = self.base_config.general.data_dir.clone();
        if let Ok(mut map) = fence_observer_hooks().write() {
            map.remove(&key);
        }
    }

    fn registered_fence_observer(&self) -> Option<std::sync::Arc<dyn IndependentFenceObserver>> {
        let key = &self.base_config.general.data_dir;
        fence_observer_hooks()
            .read()
            .ok()
            .and_then(|map| map.get(key).cloned())
    }

    async fn resolve_live_observer_evidence(
        &self,
        scoped_apps: &[DiscoveredApp],
        sess_id: &str,
        validation_ctx: &FenceValidationContext<'_>,
    ) -> Result<Option<FenceEvidenceInput>> {
        if let Some(hook) = self.registered_fence_observer() {
            let expected_id = hook.observer_id().trim().to_string();
            let ev = hook.observe_former_writers(scoped_apps, sess_id).await?;
            if expected_id.is_empty() || ev.observer_id.trim() != expected_id {
                return Err(MonarrError::Policy(format!(
                    "independent fence observer id mismatch: expected '{expected_id}', got '{}'",
                    ev.observer_id
                )));
            }
            if let Err(reason) = validate_fence_observer_evidence(&ev, validation_ctx).into_result()
            {
                return Err(MonarrError::Policy(format!(
                    "independent fence observer evidence rejected: {reason}"
                )));
            }
            return Ok(Some(ev));
        }
        if let Some(url_val) = self.db.get_kv(FENCE_OBSERVER_URL_KV_KEY).await? {
            if let Some(url) = url_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let ev = self
                    .fetch_observer_evidence_if_url(url, validation_ctx)
                    .await?;
                return Ok(Some(ev));
            }
        }
        Ok(None)
    }

    async fn ensure_scoped_automation_inert(
        &self,
        hold_tv: bool,
        hold_movies: bool,
        hold_crossseed: bool,
        hold_racer: bool,
        force_dry_run: bool,
    ) -> Result<()> {
        let (patch_val, disable_targets, held_cfg) = {
            let mut cfg = self.config.write().await;
            let mut modules_obj = serde_json::Map::new();
            let mut media_obj = serde_json::Map::new();
            let mut patch_obj = serde_json::Map::new();
            let mut disable_targets = Vec::new();

            if hold_tv {
                let tv_was_active = cfg.media.tv_automation_enabled;
                if tv_was_active {
                    media_obj.insert("tv_automation_enabled".into(), json!(false));
                }
                if force_dry_run && !cfg.media.tv_automation_dry_run {
                    media_obj.insert("tv_automation_dry_run".into(), json!(true));
                }
                if (force_dry_run || tv_was_active)
                    && self.registry.is_compiled_sync(ModuleId::MediaTv)
                    && (cfg.modules.is_enabled(ModuleId::MediaTv)
                        || self.registry.is_enabled_sync(ModuleId::MediaTv))
                {
                    modules_obj.insert("media_tv".into(), json!(false));
                    disable_targets.push((ModuleId::MediaTv, false));
                }
            }
            if hold_movies {
                let mv_was_active = cfg.media.movie_automation_enabled;
                if mv_was_active {
                    media_obj.insert("movie_automation_enabled".into(), json!(false));
                }
                if force_dry_run && !cfg.media.movie_automation_dry_run {
                    media_obj.insert("movie_automation_dry_run".into(), json!(true));
                }
                if (force_dry_run || mv_was_active)
                    && self.registry.is_compiled_sync(ModuleId::MediaMovies)
                    && (cfg.modules.is_enabled(ModuleId::MediaMovies)
                        || self.registry.is_enabled_sync(ModuleId::MediaMovies))
                {
                    modules_obj.insert("media_movies".into(), json!(false));
                    disable_targets.push((ModuleId::MediaMovies, false));
                }
            }
            if hold_crossseed {
                let cs_was_active = cfg.crossseed.enabled_on_complete;
                if cs_was_active {
                    patch_obj.insert("crossseed".into(), json!({ "enabled_on_complete": false }));
                }
                if (force_dry_run || cs_was_active)
                    && self.registry.is_compiled_sync(ModuleId::CrossSeed)
                    && (cfg.modules.is_enabled(ModuleId::CrossSeed)
                        || self.registry.is_enabled_sync(ModuleId::CrossSeed))
                {
                    modules_obj.insert("crossseed".into(), json!(false));
                    disable_targets.push((ModuleId::CrossSeed, false));
                }
            }
            if hold_racer {
                let racer_was_active = !cfg.racer.listen_only;
                if racer_was_active {
                    patch_obj.insert("racer".into(), json!({ "listen_only": true }));
                }
                if (force_dry_run || racer_was_active)
                    && self.registry.is_compiled_sync(ModuleId::Racer)
                    && (cfg.modules.is_enabled(ModuleId::Racer)
                        || self.registry.is_enabled_sync(ModuleId::Racer))
                {
                    modules_obj.insert("racer".into(), json!(false));
                    disable_targets.push((ModuleId::Racer, false));
                }
            }

            if !modules_obj.is_empty() {
                patch_obj.insert("modules".into(), Value::Object(modules_obj));
            }
            if !media_obj.is_empty() {
                patch_obj.insert("media".into(), Value::Object(media_obj));
            }
            if patch_obj.is_empty() && disable_targets.is_empty() {
                return Ok(());
            }
            let patch_val = Value::Object(patch_obj);
            cfg.apply_json_patch(&patch_val)?;
            (patch_val, disable_targets, cfg.clone())
        };
        if !patch_val.as_object().is_none_or(|m| m.is_empty()) {
            let _ = self.persist_overlay_patch(&patch_val).await;
        }
        if !disable_targets.is_empty() {
            let _ = self.reconcile_transition_modules(&disable_targets).await;
        }
        let _ = self.sync_live_subsystems_from_config(&held_cfg).await;
        Ok(())
    }

    async fn ensure_automation_inert_for_state(
        &self,
        sess: Option<&TransitionSessionRow>,
        journal: Option<&WriterFenceJournal>,
        strict: bool,
        force_dry_run: bool,
    ) -> Result<()> {
        let sess_disc = sess
            .and_then(|s| serde_json::from_value::<DiscoveryReport>(s.discovery_json.clone()).ok());
        let (hold_tv, hold_movies, hold_crossseed, hold_racer) = scoped_hold_domains(
            sess_disc.as_ref(),
            journal.map(|j| j.protected_resources.as_slice()),
            journal.map(|j| j.intended_owner.as_str()),
            strict,
        );
        self.ensure_scoped_automation_inert(
            hold_tv,
            hold_movies,
            hold_crossseed,
            hold_racer,
            force_dry_run,
        )
        .await
    }

    /// Revalidate writer fence on runtime startup before enabling scheduled writer loops.
    ///
    /// When a `WriterFenceJournal` or post-shadow transition session exists, verifies
    /// fingerprints (`config`, `mount`, `owner`, `schedule`, `plan`) plus independent
    /// observer / former-endpoint stopped evidence, failing closed into
    /// `UnresolvedHoldBothStopped` and disabling protected successor writer modules on
    /// stale, missing, interrupted, or restarted state.
    pub(crate) async fn revalidate_writer_fence_on_startup(&self) -> Result<()> {
        Box::pin(self.revalidate_writer_fence_on_startup_inner()).await
    }

    async fn revalidate_writer_fence_on_startup_inner(&self) -> Result<()> {
        let journal = self.load_writer_fence_journal().await?;
        let sess = self.db.get_latest_transition_session().await?;
        let strict = self
            .db
            .get_kv(STRICT_WRITER_FENCE_KV_KEY)
            .await?
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        match (journal, sess) {
            (None, None) => {
                if strict {
                    let _ = self
                        .ensure_scoped_automation_inert(true, true, true, true, true)
                        .await;
                    return Err(MonarrError::Policy(
                        "strict writer fence mode requires a verified WriterFenceJournal before startup writes".into(),
                    ));
                }
                Ok(())
            }
            (None, Some(s)) if matches!(s.phase.as_str(), "idle" | "discovered") => {
                if strict {
                    let _ = self
                        .ensure_automation_inert_for_state(Some(&s), None, true, true)
                        .await;
                    return Err(MonarrError::Policy(
                        "strict writer fence mode requires cutover fence before startup writes"
                            .into(),
                    ));
                }
                Ok(())
            }
            (None, Some(s))
                if matches!(
                    s.phase.as_str(),
                    "shadow_synced" | "parity_verified" | "cutover_ready" | "rolled_back"
                ) =>
            {
                let _ = self
                    .ensure_automation_inert_for_state(Some(&s), None, strict, false)
                    .await;
                Ok(())
            }
            (None, Some(s)) => {
                // `cut_over` (or unknown post-shadow phase) without durable journal cannot be trusted.
                let disc: DiscoveryReport = serde_json::from_value(s.discovery_json.clone())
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
                let topo = analyze_topology(&disc);
                let graph = collect_protected_resources(&disc, &topo);
                let reason = format!(
                    "transition session '{}' in phase '{}' lacks a durable WriterFenceJournal; holding both writers stopped",
                    s.id, s.phase
                );
                let (fp, prior) = {
                    let cfg = self.config.read().await;
                    let overlay = self.db.get_kv("runtime:config_overlay").await?;
                    let fp = Self::compute_runtime_fence_fingerprints(
                        &cfg,
                        &disc,
                        &topo,
                        &graph,
                        "none:unresolved_hold_both_stopped",
                        1,
                        "",
                    );
                    (fp, capture_expected_prior_values(&cfg, overlay))
                };
                self.enforce_hold_both_stopped(
                    &reason,
                    "startup_missing_fence_journal",
                    &s.id,
                    1,
                    "none:unresolved_hold_both_stopped",
                    "startup-revalidator",
                    "",
                    fp,
                    None,
                    None,
                    graph.claims,
                    prior,
                )
                .await?;
                Err(MonarrError::Policy(reason))
            }
            (Some(j), s_opt) => match j.ownership_state {
                WriterOwnershipState::RolledBackHeld | WriterOwnershipState::FormerActive => {
                    let _ = self
                        .ensure_automation_inert_for_state(s_opt.as_ref(), Some(&j), strict, false)
                        .await;
                    Ok(())
                }
                WriterOwnershipState::UnresolvedHoldBothStopped
                | WriterOwnershipState::FencedVerified => {
                    let reason = if j.ownership_state == WriterOwnershipState::FencedVerified {
                        "interrupted mid-cutover before authority commit; holding both writers stopped".to_string()
                    } else {
                        j.invalidation_reason.clone().unwrap_or_else(|| {
                            "writer ownership unresolved; both writers stopped".into()
                        })
                    };
                    if j.ownership_state == WriterOwnershipState::FencedVerified {
                        self.enforce_hold_both_stopped(
                            &reason,
                            "startup_unresolved_fence",
                            &j.session_id,
                            j.generation.saturating_add(1),
                            "none:unresolved_hold_both_stopped",
                            &j.actor,
                            &j.plan_digest,
                            j.invalidation_fingerprints.clone(),
                            j.observed_fence.clone(),
                            j.external_high_water_mark.clone(),
                            j.protected_resources.clone(),
                            j.expected_prior_values.clone(),
                        )
                        .await?;
                    } else {
                        let _ = self
                            .ensure_automation_inert_for_state(
                                s_opt.as_ref(),
                                Some(&j),
                                strict,
                                true,
                            )
                            .await;
                    }
                    Err(MonarrError::Policy(reason))
                }
                WriterOwnershipState::SuccessorActive => {
                    if j.is_local_quiescence_fence() {
                        self.revalidate_writer_fence_before_write(None).await?;
                        self.refresh_local_quiescence_fence_health(true).await?;
                        self.ensure_local_quiescence_monitor_started().await;
                        Ok(())
                    } else {
                        self.revalidate_writer_fence_before_write(None)
                            .await
                            .map(|_| ())
                    }
                }
            },
        }
    }

    async fn scoped_apps_for_journal(&self, journal: &WriterFenceJournal) -> Vec<DiscoveredApp> {
        let Ok(Some(sess)) = self.db.get_latest_transition_session().await else {
            return Vec::new();
        };
        let Ok(disc) = serde_json::from_value::<DiscoveryReport>(sess.discovery_json) else {
            return Vec::new();
        };
        let scoped_ids: HashSet<&str> = journal
            .protected_resources
            .iter()
            .map(|r| r.app_id.as_str())
            .collect();
        disc.apps
            .into_iter()
            .filter(|a| scoped_ids.contains(a.id.as_str()))
            .collect()
    }

    /// Production writer-fence gate called by `ensure_mutations_allowed`,
    /// `ensure_mutations_allowed_for_kind`, scheduled/racer acquisition loops, and
    /// pre-remote transfer removal immediately before protected side effects.
    pub(crate) async fn enforce_production_writer_fence(
        &self,
        action: &str,
        kind: Option<MediaKind>,
    ) -> Result<()> {
        if is_transition_recovery_or_setup_action(action) {
            return Ok(());
        }
        let journal = self.load_writer_fence_journal().await?;
        let sess = self.db.get_latest_transition_session().await?;
        let strict = self
            .db
            .get_kv(STRICT_WRITER_FENCE_KV_KEY)
            .await?
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if journal.is_none()
            && sess
                .as_ref()
                .is_none_or(|s| matches!(s.phase.as_str(), "idle" | "discovered"))
            && !strict
        {
            return Ok(());
        }

        let Some(j) = journal else {
            let _ = self
                .ensure_automation_inert_for_state(sess.as_ref(), None, strict, false)
                .await;
            return Err(MonarrError::Policy(format!(
                "Protected write '{action}' blocked: transition session active without committed writer fence"
            )));
        };

        if j.ownership_state != WriterOwnershipState::SuccessorActive {
            let force_dry = j.ownership_state != WriterOwnershipState::RolledBackHeld
                && j.ownership_state != WriterOwnershipState::FormerActive;
            let _ = self
                .ensure_automation_inert_for_state(sess.as_ref(), Some(&j), strict, force_dry)
                .await;
            return Err(MonarrError::Policy(format!(
                "Protected write '{action}' blocked: writer fence state is '{}' ({})",
                j.ownership_state.as_str(),
                j.invalidation_reason
                    .as_deref()
                    .unwrap_or("both writers held stopped until fenced cutover")
            )));
        }

        if let Some(mk) = kind {
            let domain_needed = match mk {
                MediaKind::Tv => Some("tv"),
                MediaKind::Movie => Some("movies"),
                MediaKind::Music => Some("music"),
                MediaKind::Book => Some("books"),
                _ => None,
            };
            if let (Some(need), Some(ref s)) = (domain_needed, &sess) {
                let norm = normalize_cutover_domain_list(&s.cutover_domains);
                let in_discovery =
                    serde_json::from_value::<DiscoveryReport>(s.discovery_json.clone())
                        .ok()
                        .is_some_and(|d| {
                            d.apps.iter().any(|a| {
                                a.kind
                                    .cutover_domain()
                                    .is_some_and(|dom| dom.as_str() == need)
                            })
                        });
                if in_discovery && !norm.iter().any(|d| d == need) {
                    return Err(MonarrError::Policy(format!(
                        "Protected write '{action}' for domain '{need}' blocked: domain has not completed fenced cutover"
                    )));
                }
            }
        }

        self.revalidate_writer_fence_before_write(None).await?;
        Ok(())
    }

    /// Revalidate persisted writer authority after restart or immediately before a write.
    /// If evidence is missing, stale across config/mount/owner/schedule changes, interrupted
    /// mid-switch, or the former scheduler restarted/became active, holds BOTH writers stopped.
    pub(crate) async fn revalidate_writer_fence_before_write(
        &self,
        live_observer: Option<&FenceEvidenceInput>,
    ) -> Result<WriterFenceJournal> {
        Box::pin(self.revalidate_writer_fence_before_write_inner(live_observer)).await
    }

    async fn revalidate_writer_fence_before_write_inner(
        &self,
        live_observer: Option<&FenceEvidenceInput>,
    ) -> Result<WriterFenceJournal> {
        let Some(journal) = self.load_writer_fence_journal().await? else {
            return Err(MonarrError::Policy(
                "No durable writer fence journal on record; both writers must remain stopped until independent fence verification completes".into(),
            ));
        };
        let sess = self.db.get_latest_transition_session().await?;
        let sess_id = sess.as_ref().map(|s| s.id.as_str());
        let (discovery, topology, plan_digest) = if let Some(ref s) = sess {
            let disc: DiscoveryReport = serde_json::from_value(s.discovery_json.clone())
                .map_err(|e| MonarrError::Parse(format!("corrupt discovery_json: {e}")))?;
            let topo = analyze_topology(&disc);
            let opts = self.transition_cutover_options().await;
            let req = CutoverRequest::default();
            let cut_plan = build_cutover_patch_with_options(&disc, &req, &opts);
            let plan_opts = self.transition_plan_options().await;
            let tp = build_transition_plan_with_options(&disc, &topo, &plan_opts);
            let graph = collect_protected_resources(&disc, &topo);
            let pd = if !journal.plan_digest.is_empty() {
                journal.plan_digest.clone()
            } else {
                compute_plan_digest(&cut_plan, Some(&tp), &graph)
            };
            (Some(disc), Some(topo), pd)
        } else {
            (None, None, journal.plan_digest.clone())
        };

        let current_fp = {
            let cfg = self.config.read().await;
            if let (Some(ref disc), Some(ref topo)) = (&discovery, &topology) {
                let graph = collect_protected_resources(disc, topo);
                Self::compute_runtime_fence_fingerprints(
                    &cfg,
                    disc,
                    topo,
                    &graph,
                    &journal.intended_owner,
                    journal.generation,
                    &plan_digest,
                )
            } else {
                journal.invalidation_fingerprints.clone()
            }
        };

        if matches!(
            journal.ownership_state,
            WriterOwnershipState::RolledBackHeld | WriterOwnershipState::FormerActive
        ) {
            let _ = self
                .ensure_automation_inert_for_state(sess.as_ref(), Some(&journal), false, false)
                .await;
            return Err(MonarrError::Policy(format!(
                "writer fence state is '{}' ({}); both successor writers remain held stopped",
                journal.ownership_state.as_str(),
                journal
                    .invalidation_reason
                    .as_deref()
                    .unwrap_or("cutover rolled back or former writer active")
            )));
        }

        if let Err(reason) = check_session_fence(&journal, &current_fp, sess.as_ref()) {
            let _ = self
                .enforce_hold_both_stopped(
                    &reason,
                    "revalidate_before_write",
                    &journal.session_id,
                    journal.generation + 1,
                    "none:unresolved_hold_both_stopped",
                    &journal.actor,
                    &journal.plan_digest,
                    current_fp,
                    journal.observed_fence.clone(),
                    journal.external_high_water_mark.clone(),
                    journal.protected_resources.clone(),
                    journal.expected_prior_values.clone(),
                )
                .await;
            return Err(MonarrError::Policy(reason));
        }

        let scoped_apps: Vec<DiscoveredApp> = if let Some(ref disc) = discovery {
            let scoped_ids: HashSet<&str> = journal
                .protected_resources
                .iter()
                .map(|r| r.app_id.as_str())
                .collect();
            disc.apps
                .iter()
                .filter(|a| scoped_ids.contains(a.id.as_str()))
                .cloned()
                .collect()
        } else {
            self.scoped_apps_for_journal(&journal).await
        };

        if journal.is_local_quiescence_fence() && live_observer.is_none() {
            // Hot protected-write path in local *arr quiescence mode:
            // ZERO synchronous HTTP calls! Validate strictly against local/cached journal,
            // fingerprints, and background-refreshed split-brain state, spawning an asynchronous
            // non-blocking refresh off-path only when the background interval is due.
            let cache = local_quiescence_cache_for(&self.base_config.general.data_dir);
            if let Some(sb_reason) = cache.split_brain_for(&journal.session_id, journal.generation)
            {
                let _ = self
                    .enforce_hold_both_stopped(
                        &sb_reason,
                        "revalidate_before_write_split_brain",
                        &journal.session_id,
                        journal.generation + 1,
                        "none:unresolved_hold_both_stopped",
                        &journal.actor,
                        &journal.plan_digest,
                        current_fp,
                        journal.observed_fence.clone(),
                        journal.external_high_water_mark.clone(),
                        journal.protected_resources.clone(),
                        journal.expected_prior_values.clone(),
                    )
                    .await;
                return Err(MonarrError::Policy(sb_reason));
            }

            if let Err(reason) =
                revalidate_journal_for_write(&journal, &current_fp, sess_id, None, Utc::now())
            {
                let _ = self
                    .enforce_hold_both_stopped(
                        &reason,
                        "revalidate_before_write",
                        &journal.session_id,
                        journal.generation + 1,
                        "none:unresolved_hold_both_stopped",
                        &journal.actor,
                        &journal.plan_digest,
                        current_fp,
                        journal.observed_fence.clone(),
                        journal.external_high_water_mark.clone(),
                        journal.protected_resources.clone(),
                        journal.expected_prior_values.clone(),
                    )
                    .await;
                return Err(MonarrError::Policy(reason));
            }

            if cache.is_refresh_due(&journal) && !scoped_apps.is_empty() {
                self.trigger_off_path_local_quiescence_refresh();
            }
            return Ok(journal);
        }

        let resolved_live_observer = if live_observer.is_none() {
            let required_ids = required_writer_ids_for_journal(&journal);
            let ctx = FenceValidationContext {
                expected_plan_digest: &journal.plan_digest,
                expected_generation: journal.generation,
                required_writer_ids: &required_ids,
                committed_fence: journal.observed_fence.as_ref(),
                committed_high_water_mark: journal.external_high_water_mark.as_ref(),
                now: Utc::now(),
            };
            match self
                .resolve_live_observer_evidence(&scoped_apps, &journal.session_id, &ctx)
                .await
            {
                Ok(obs) => obs,
                Err(err) => {
                    let reason = err.to_string();
                    let _ = self
                        .enforce_hold_both_stopped(
                            &reason,
                            "revalidate_live_observer",
                            &journal.session_id,
                            journal.generation + 1,
                            "none:unresolved_hold_both_stopped",
                            &journal.actor,
                            &journal.plan_digest,
                            current_fp,
                            journal.observed_fence.clone(),
                            journal.external_high_water_mark.clone(),
                            journal.protected_resources.clone(),
                            journal.expected_prior_values.clone(),
                        )
                        .await;
                    return Err(err);
                }
            }
        } else {
            None
        };
        let effective_observer = live_observer.or(resolved_live_observer.as_ref());

        if let Err(reason) = revalidate_journal_for_write(
            &journal,
            &current_fp,
            sess_id,
            effective_observer,
            Utc::now(),
        ) {
            let _ = self
                .enforce_hold_both_stopped(
                    &reason,
                    "revalidate_before_write",
                    &journal.session_id,
                    journal.generation + 1,
                    "none:unresolved_hold_both_stopped",
                    &journal.actor,
                    &journal.plan_digest,
                    current_fp,
                    journal.observed_fence.clone(),
                    journal.external_high_water_mark.clone(),
                    journal.protected_resources.clone(),
                    journal.expected_prior_values.clone(),
                )
                .await;
            return Err(MonarrError::Policy(reason));
        }

        Ok(journal)
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_cutover_hold_after_revert(
        &self,
        sess_id: &str,
        generation: u64,
        intended_owner: &str,
        actor: &str,
        plan_digest: &str,
        prior_values: ExpectedPriorValues,
        observed_fence: Option<ObservedFenceRecord>,
        hwm: Option<ExternalHighWaterMark>,
        fingerprints: FenceFingerprints,
        protected_resources: Vec<ProtectedResourceClaim>,
        step_name: &str,
        reason: &str,
    ) {
        let mut outcomes = self
            .load_writer_fence_journal()
            .await
            .ok()
            .flatten()
            .map(|j| j.step_outcomes)
            .unwrap_or_default();
        outcomes.push(StepOutcome {
            step_name: step_name.to_string(),
            phase: WriterOwnershipState::UnresolvedHoldBothStopped
                .as_str()
                .to_string(),
            generation,
            status: StepStatus::Compensated,
            detail: reason.to_string(),
            recorded_at: Utc::now(),
        });
        let held = WriterFenceJournal {
            session_id: sess_id.to_string(),
            generation,
            ownership_state: WriterOwnershipState::UnresolvedHoldBothStopped,
            intended_owner: intended_owner.to_string(),
            actor: actor.to_string(),
            plan_digest: plan_digest.to_string(),
            expected_prior_values: prior_values,
            observed_fence,
            external_high_water_mark: hwm,
            invalidation_fingerprints: fingerprints,
            protected_resources,
            step_outcomes: outcomes,
            last_readback: None,
            invalidation_reason: Some(reason.to_string()),
            updated_at: Utc::now(),
        };
        if let Err(e) = self.save_writer_fence_journal(&held).await {
            tracing::warn!(error = %e, "failed persisting unresolved hold journal after revert");
        }
    }

    pub(crate) async fn transition_status_impl(&self) -> Result<Value> {
        Box::pin(self.transition_status_inner()).await
    }

    async fn transition_status_inner(&self) -> Result<Value> {
        let mut sess = self.db.get_latest_transition_session().await?;
        let mut capabilities = Vec::new();
        let mut protected_graph = ProtectedResourceGraph::default();
        let mut journal = self.load_writer_fence_journal().await?;
        if let Some(s) = &mut sess {
            // Old sessions may contain fabricated stop commands or recommendations
            // from a different build. Only expose a freshly projected plan.
            let report: DiscoveryReport = serde_json::from_value(s.discovery_json.clone())
                .map_err(|e| MonarrError::Parse(format!("corrupt discovery_json: {e}")))?;
            let topo: TopologyReport = serde_json::from_value(s.topology_json.clone())
                .map_err(|e| MonarrError::Parse(format!("corrupt topology_json: {e}")))?;
            capabilities = self.transition_capabilities(&report).await;
            protected_graph = collect_protected_resources(&report, &topo);
            let opts = self.transition_plan_options().await;
            let plan = build_transition_plan_with_options(&report, &topo, &opts);
            let stale = match s.plan_json["shadow_snapshot_id"].as_str() {
                Some(id) => s.plan_json != shadow_plan(s, id, &plan)?,
                None => true,
            };
            s.plan_json =
                serde_json::to_value(plan).map_err(|e| MonarrError::Internal(e.to_string()))?;
            if (stale && s.phase == TransitionPhase::CutoverReady.as_str())
                || s.parity_json["dimensions"]
                    .as_array()
                    .is_some_and(|dims| !dims.iter().any(|d| d["key"] == "instance_evidence"))
            {
                s.parity_json = json!({});
                if s.phase == TransitionPhase::CutoverReady.as_str() {
                    s.phase = TransitionPhase::Discovered.as_str().into();
                }
            }

            if let Some(ref mut j) = journal {
                let cut_opts = self.transition_cutover_options().await;
                let cut_plan = build_cutover_patch_with_options(
                    &report,
                    &CutoverRequest::default(),
                    &cut_opts,
                );
                let live_plan = build_transition_plan_with_options(&report, &topo, &opts);
                let plan_digest = if !j.plan_digest.is_empty() {
                    j.plan_digest.clone()
                } else {
                    compute_plan_digest(&cut_plan, Some(&live_plan), &protected_graph)
                };
                let current_fp = {
                    let cfg = self.config.read().await;
                    Self::compute_runtime_fence_fingerprints(
                        &cfg,
                        &report,
                        &topo,
                        &protected_graph,
                        &j.intended_owner,
                        j.generation,
                        &plan_digest,
                    )
                };
                if j.ownership_state == WriterOwnershipState::FencedVerified {
                    j.ownership_state = WriterOwnershipState::UnresolvedHoldBothStopped;
                    j.invalidation_reason = Some(
                        "interrupted mid-cutover before authority commit; both writers remain stopped"
                            .to_string(),
                    );
                } else if j.ownership_state == WriterOwnershipState::SuccessorActive {
                    if let Err(reason) = check_session_fence(j, &current_fp, Some(s)) {
                        j.ownership_state = WriterOwnershipState::UnresolvedHoldBothStopped;
                        j.invalidation_reason = Some(reason);
                    } else if j.is_local_quiescence_fence() {
                        match self.refresh_local_quiescence_fence_health(false).await {
                            Ok(Some(refreshed)) => {
                                *j = refreshed;
                            }
                            Ok(None) => {}
                            Err(err) => {
                                if let Ok(Some(held)) = self.load_writer_fence_journal().await {
                                    *j = held;
                                } else {
                                    j.ownership_state =
                                        WriterOwnershipState::UnresolvedHoldBothStopped;
                                    j.invalidation_reason = Some(err.to_string());
                                }
                            }
                        }
                    } else {
                        let scoped_ids: HashSet<&str> = j
                            .protected_resources
                            .iter()
                            .map(|r| r.app_id.as_str())
                            .collect();
                        let scoped_apps: Vec<DiscoveredApp> = report
                            .apps
                            .iter()
                            .filter(|a| scoped_ids.contains(a.id.as_str()))
                            .cloned()
                            .collect();
                        let required_ids = required_writer_ids_for_journal(j);
                        let ctx = FenceValidationContext {
                            expected_plan_digest: &j.plan_digest,
                            expected_generation: j.generation,
                            required_writer_ids: &required_ids,
                            committed_fence: j.observed_fence.as_ref(),
                            committed_high_water_mark: j.external_high_water_mark.as_ref(),
                            now: Utc::now(),
                        };
                        match self
                            .resolve_live_observer_evidence(&scoped_apps, &s.id, &ctx)
                            .await
                        {
                            Ok(live_obs) => {
                                if let Err(reason) = revalidate_journal_for_write(
                                    j,
                                    &current_fp,
                                    Some(&s.id),
                                    live_obs.as_ref(),
                                    Utc::now(),
                                ) {
                                    j.ownership_state =
                                        WriterOwnershipState::UnresolvedHoldBothStopped;
                                    j.invalidation_reason = Some(reason);
                                }
                            }
                            Err(err) => {
                                j.ownership_state = WriterOwnershipState::UnresolvedHoldBothStopped;
                                j.invalidation_reason = Some(err.to_string());
                            }
                        }
                    }
                }
            }
        }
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
                || cfg.clients.transmission_configs().next().is_some()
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

        let unfenced_warnings =
            compute_unfenced_dual_writer_warnings(&*self.config.read().await, journal.as_ref());

        Ok(json!({
            "session_id": session_id,
            "app_kinds": UpstreamAppKind::ALL.iter().map(UpstreamAppKind::as_str).collect::<Vec<_>>(),
            "cutover_domains_available": CutoverDomain::ALL.iter().map(CutoverDomain::as_str).collect::<Vec<_>>(),
            "capabilities": capabilities,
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
            "protected_resources": protected_graph.claims,
            "resource_conflicts": protected_graph.conflicts,
            "writer_fence": journal,
            "warnings": unfenced_warnings,
            "updated_at": updated_at,
        }))
    }

    pub(crate) async fn transition_discover_impl(&self, req_val: Value) -> Result<Value> {
        Box::pin(self.transition_discover_inner(req_val)).await
    }

    async fn transition_discover_inner(&self, req_val: Value) -> Result<Value> {
        // Discovery persists a new session and can replace vault entries.
        let _guard = self.try_acquire_transition_write_gate("transition_discover")?;
        self.ensure_mutations_allowed("transition_discover").await?;
        let review = MigrationReview::parse(&req_val)?;
        let req: DiscoverRequest = if req_val.is_null() || req_val == json!({}) {
            DiscoverRequest::default()
        } else {
            serde_json::from_value(req_val).map_err(|e| {
                MonarrError::Parse(format!("invalid transition discover request: {e}"))
            })?
        };

        let existing = self.db.get_latest_transition_session().await?;
        review.check_session(existing.as_ref())?;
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
                Ok(valid_key) if monarr_core::reserved_usenet_archive_key(&valid_key) => continue,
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
        // A new discovery cannot inherit another inventory's shadow checkpoint.
        let (session_id, created_at) = (Uuid::new_v4().to_string(), now);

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
            "capabilities": self.transition_capabilities(&bundle.report).await,
            "discovery": bundle.report,
            "topology": topology,
            "plan": plan,
        }))
    }

    pub(crate) async fn transition_submit_secrets_impl(&self, req_val: Value) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("transition_submit_secrets")?;
        self.ensure_mutations_allowed("transition_submit_secrets")
            .await?;
        let review = MigrationReview::parse(&req_val)?;
        if review.session.is_some() {
            review.check_session(self.db.get_latest_transition_session().await?.as_ref())?;
        }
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
            if key == PRIMARY_TRANSMISSION_PASSWORD_SLOT {
                if val == "[REDACTED]" {
                    return Err(MonarrError::Parse(
                        "Transmission password cannot be '[REDACTED]'".into(),
                    ));
                }
                let primary_tr = self
                    .config
                    .read()
                    .await
                    .clients
                    .transmission
                    .clone()
                    .ok_or_else(|| {
                        MonarrError::Config("primary Transmission client is not configured".into())
                    })?;
                let (ct, nonce) = self.vault.seal(&key, val)?;
                let binding = primary_transmission_binding("sealed", &primary_tr);
                let key_owned = key.clone();
                let label_owned = label.to_owned();
                let hint_owned = hint.clone();
                let nonce_vec = nonce.to_vec();
                self.db
                    .with_conn(move |conn| {
                        use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
                        let db_err =
                            |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                        let tx = conn
                            .transaction_with_behavior(TransactionBehavior::Immediate)
                            .map_err(db_err)?;
                        let old: Option<String> = tx
                            .query_row(
                                "SELECT value_json FROM kv_settings WHERE key='runtime:config_overlay'",
                                [],
                                |row| row.get(0),
                            )
                            .optional()
                            .map_err(db_err)?;
                        let mut overlay: Value = old
                            .map(|v| serde_json::from_str(&v))
                            .transpose()
                            .map_err(|_| {
                                MonarrError::Database(
                                    "invalid stored configuration overlay".into(),
                                )
                            })?
                            .unwrap_or_else(|| json!({}));
                        let obj = overlay.as_object_mut().ok_or_else(|| {
                            MonarrError::Config("configuration overlay must be an object".into())
                        })?;
                        obj.insert(PRIMARY_TRANSMISSION_BINDING_KEY.into(), binding);
                        let now = Utc::now().to_rfc3339();
                        tx.execute(
                            "INSERT INTO secrets_vault(key,ciphertext,nonce,label,hint,updated_at)
                             VALUES(?1,?2,?3,?4,?5,?6)
                             ON CONFLICT(key) DO UPDATE SET ciphertext=excluded.ciphertext,
                             nonce=excluded.nonce,label=excluded.label,hint=excluded.hint,
                             updated_at=excluded.updated_at",
                            params![key_owned, ct, nonce_vec, label_owned, hint_owned, now],
                        )
                        .map_err(db_err)?;
                        tx.execute(
                            "INSERT INTO kv_settings(key,value_json,updated_at)
                             VALUES('runtime:config_overlay',?1,?2)
                             ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,
                             updated_at=excluded.updated_at",
                            params![overlay.to_string(), now],
                        )
                        .map_err(db_err)?;
                        tx.commit().map_err(db_err)?;
                        Ok(())
                    })
                    .await?;
            } else if key.starts_with("clients.transmission.") && key.ends_with(".password") {
                if val == "[REDACTED]" {
                    return Err(MonarrError::Parse(
                        "Transmission password cannot be '[REDACTED]'".into(),
                    ));
                }
                let instance_id =
                    monarr_core::config::NamedTransmissionConfig::parse_vault_password_key(&key)
                        .ok_or_else(|| {
                            MonarrError::Policy(format!(
                                "invalid named Transmission password vault slot '{key}'"
                            ))
                        })?;
                let named_row = self
                    .config
                    .read()
                    .await
                    .clients
                    .transmission_instances
                    .iter()
                    .find(|r| r.id.trim().eq_ignore_ascii_case(&instance_id))
                    .cloned()
                    .ok_or_else(|| {
                        MonarrError::Config(format!(
                            "named Transmission instance '{instance_id}' is not configured"
                        ))
                    })?;
                let (ct, nonce) = self.vault.seal(&key, val)?;
                let binding = named_row.vault_password_binding("sealed");
                let kv_key = monarr_core::config::NamedTransmissionConfig::VAULT_BINDINGS_KV_KEY;
                let key_owned = key.clone();
                let label_owned = label.to_owned();
                let hint_owned = hint.clone();
                let nonce_vec = nonce.to_vec();
                self.db
                    .with_conn(move |conn| {
                        use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
                        let db_err =
                            |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                        let tx = conn
                            .transaction_with_behavior(TransactionBehavior::Immediate)
                            .map_err(db_err)?;
                        let old: Option<String> = tx
                            .query_row(
                                "SELECT value_json FROM kv_settings WHERE key=?1",
                                [kv_key],
                                |row| row.get(0),
                            )
                            .optional()
                            .map_err(db_err)?;
                        let mut bindings: Value = old
                            .map(|v| serde_json::from_str(&v))
                            .transpose()
                            .map_err(|_| {
                                MonarrError::Database(
                                    "invalid stored named Transmission bindings".into(),
                                )
                            })?
                            .unwrap_or_else(|| json!({}));
                        let obj = bindings.as_object_mut().ok_or_else(|| {
                            MonarrError::Config(
                                "named Transmission bindings must be an object".into(),
                            )
                        })?;
                        obj.insert(instance_id, binding);
                        let now = Utc::now().to_rfc3339();
                        tx.execute(
                            "INSERT INTO secrets_vault(key,ciphertext,nonce,label,hint,updated_at)
                             VALUES(?1,?2,?3,?4,?5,?6)
                             ON CONFLICT(key) DO UPDATE SET ciphertext=excluded.ciphertext,
                             nonce=excluded.nonce,label=excluded.label,hint=excluded.hint,
                             updated_at=excluded.updated_at",
                            params![key_owned, ct, nonce_vec, label_owned, hint_owned, now],
                        )
                        .map_err(db_err)?;
                        tx.execute(
                            "INSERT INTO kv_settings(key,value_json,updated_at)
                             VALUES(?1,?2,?3)
                             ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,
                             updated_at=excluded.updated_at",
                            params![kv_key, bindings.to_string(), now],
                        )
                        .map_err(db_err)?;
                        tx.commit().map_err(db_err)?;
                        Ok(())
                    })
                    .await?;
            } else {
                let (ct, nonce) = self.vault.seal(&key, val)?;
                self.db
                    .upsert_vault_secret(&key, &ct, &nonce, label, &hint)
                    .await?;
            }
            submitted_keys.insert(key.clone());
            sealed.push(json!({ "key": key, "hint": hint }));
        }

        // Force re-hydration of submitted secrets & sync all live subsystems without holding config lock
        let cfg_snap = if !submitted_keys.is_empty() {
            let mut cfg = self.config.read().await.clone();
            rehydrate_vault_secrets_with_keys_and_base(
                &self.db,
                &self.vault,
                &mut cfg,
                Some(&submitted_keys),
                Some(&self.base_config.usenet.servers),
            )
            .await;
            let mut write_cfg = self.config.write().await;
            *write_cfg = cfg.clone();
            cfg
        } else {
            self.config.read().await.clone()
        };
        self.sync_live_subsystems_from_config(&cfg_snap).await?;
        self.load_native_indexers_from_db().await?;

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
                            let scorecard = self.transition_scorecard(&disc, &topo, &live);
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
        Box::pin(self.transition_shadow_sync_inner(req_val)).await
    }

    async fn transition_shadow_sync_inner(&self, req_val: Value) -> Result<Value> {
        // MCP and the CLI treat an omitted flag as preview. Only an explicit
        // boolean false may change local settings, snapshots or the session.
        let dry_run = match req_val.get("dry_run") {
            None => true,
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err(MonarrError::Parse("dry_run must be a boolean".into())),
        };
        let _mutation_guard = if !dry_run {
            Some(self.try_acquire_transition_read_gate("transition_shadow_sync")?)
        } else {
            None
        };
        self.ensure_mutations_allowed("transition_shadow_sync")
            .await?;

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
        let topology = analyze_topology(&discovery);
        sess.topology_json =
            serde_json::to_value(&topology).map_err(|e| MonarrError::Internal(e.to_string()))?;
        let opts = self.transition_plan_options().await;
        let plan = build_transition_plan_with_options(&discovery, &topology, &opts);
        let review = MigrationReview::parse(&req_val)?;
        review.check_session(Some(&sess))?;
        if review.session.is_some() && sess.phase == TransitionPhase::CutOver.as_str() {
            return Err(MonarrError::Policy(
                "Restore a snapshot before repeating the import for a live migration.".into(),
            ));
        }
        let mut effective_shadow_patch = plan.shadow_config_patch.clone();
        {
            let cfg = self.config.read().await;
            let patch = effective_shadow_patch
                .as_object_mut()
                .ok_or_else(|| MonarrError::Config("invalid shadow patch".into()))?;
            // JSON merge replaces arrays wholesale. Never overwrite a managed
            // installation with newly discovered accounts or related routing.
            if cfg.clients.qbittorrent.is_some()
                || !cfg.clients.qbittorrent_instances.is_empty()
                || cfg.clients.transmission_configs().next().is_some()
                || !cfg.clients.tracker_routes.is_empty()
                || !cfg.usenet.queues.is_empty()
                || !cfg.usenet.servers.is_empty()
            {
                patch.remove("clients");
                patch.remove("guardian");
            }
            if !cfg.arr_sync.is_empty() {
                patch.remove("arr_sync");
            }
            // The global import switch and root arrays affect every library.
            // A shadow discovery cannot replace an operator's existing routes.
            if let Some(media) = patch.get_mut("media").and_then(Value::as_object_mut) {
                let tv_managed = cfg.media.tv_automation_enabled
                    || cfg.media.tv_root != cfg.general.data_dir.join("media/tv");
                let movies_managed = cfg.media.movie_automation_enabled
                    || cfg.media.movie_root != cfg.general.data_dir.join("media/movies");
                if !cfg.arr_sync.is_empty()
                    || !cfg.media.discovery_roots.is_empty()
                    || tv_managed
                    || movies_managed
                {
                    media.remove("auto_import_on_complete");
                    media.remove("discovery_roots");
                }
                if tv_managed {
                    media.remove("tv_root");
                    media.remove("tv_automation_dry_run");
                }
                if movies_managed {
                    media.remove("movie_root");
                    media.remove("movie_automation_dry_run");
                }
                if media.is_empty() {
                    patch.remove("media");
                }
            }
            if !cfg.racer.irc_networks.is_empty() {
                patch.remove("racer");
            }
            if cfg.plex.url.is_some() {
                patch.remove("plex");
            }
            // NNTP providers are export-only until credentials and mounts are reviewed.
            patch.remove("usenet");
        }

        let review_digest = if dry_run || review.session.is_some() {
            // Include the effective settings after protecting locally managed
            // folders and clients. A concurrent edit may change what is applied.
            let bytes = serde_json::to_vec(&(
                &sess.id,
                &sess.updated_at,
                &sess.discovery_json,
                &sess.topology_json,
                &plan,
                &effective_shadow_patch,
                &validated_export_path,
            ))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
            hex::encode(ring::digest::digest(&ring::digest::SHA256, &bytes))
        } else {
            String::new()
        };
        if dry_run {
            return Ok(json!({
                "dry_run": true,
                "session_id": sess.id,
                "plan_digest": review_digest,
                "recommended_modules": plan.recommended_modules,
                "native_indexers_planned": plan.native_indexers.len(),
                "shadow_config_patch": effective_shadow_patch,
                "summary_notes": plan.summary_notes,
            }));
        }

        review.check_plan(&review_digest)?;
        // 1. Take pre-shadow snapshot + online SQLite backup
        let snap_id = self
            .capture_transition_snapshot(&sess.id, "pre-shadow")
            .await?;

        // 2. Apply shadow_config_patch (read_only / dry_run / listen_only) & hydrate secrets from vault

        let cfg_snap = {
            let mut cfg = self.config.read().await.clone();
            cfg.apply_json_patch(&effective_shadow_patch)?;
            rehydrate_vault_secrets_with_keys_and_base(
                &self.db,
                &self.vault,
                &mut cfg,
                None,
                Some(&self.base_config.usenet.servers),
            )
            .await;
            let mut write_cfg = self.config.write().await;
            *write_cfg = cfg.clone();
            cfg
        };
        self.sync_live_subsystems_from_config(&cfg_snap).await?;
        self.persist_overlay_patch(&effective_shadow_patch).await?;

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
        let loaded_native = self.load_native_indexers_from_db().await?;

        // 4. Persist Maintainerr retention rules safely as dry_run = true
        let mut retention_imported = 0usize;
        for rr in discovery
            .ecosystem
            .retention_rules
            .iter()
            .filter(|_| plan.recommended_modules.contains(&ModuleId::Retention))
        {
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
            self.db.upsert_retention_rule(&row).await?;
            retention_imported += 1;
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

        #[cfg(feature = "media-library")]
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
        #[cfg(not(feature = "media-library"))]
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
        let scorecard = self.transition_scorecard(&discovery, &topology, &live);

        sess.plan_json = shadow_plan(&sess, &snap_id, &plan)?;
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
        // Serialize the read/modify/write so a refresh cannot overwrite a cutover.
        let _guard = self.try_acquire_transition_write_gate("transition_parity")?;
        self.ensure_mutations_allowed("transition_parity").await?;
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
        let scorecard = self.transition_scorecard(&discovery, &topology, &live);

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
        Box::pin(self.transition_cutover_inner(req_val)).await
    }

    async fn transition_cutover_inner(&self, req_val: Value) -> Result<Value> {
        let review = MigrationReview::parse(&req_val)?;
        let control_meta = parse_cutover_control_meta(&req_val)?;
        let req = parse_cutover_request(req_val)?;
        if !req.dry_run && req.domains.is_empty() {
            return Err(MonarrError::Policy(
                "Live cutover requires an explicit, nonempty list of domains".into(),
            ));
        }
        let _mutation_guard = if !req.dry_run {
            Some(self.try_acquire_transition_write_gate("transition_cutover")?)
        } else {
            None
        };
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

        review.check_session(Some(&sess))?;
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
        if cut_plan.config_patch.get("web").is_some() {
            cut_plan.proxy_snippets = catalog_proxy_snippets(
                &format!("127.0.0.1:{bind_port}"),
                cut_plan.config_patch["web"]["enable_sonarr_compat"] == true,
                cut_plan.config_patch["web"]["enable_radarr_compat"] == true,
            );
        }

        let topology = analyze_topology(&discovery);
        let opts = self.transition_plan_options().await;
        let current = build_transition_plan_with_options(&discovery, &topology, &opts);
        let graph = collect_protected_resources(&discovery, &topology);
        let plan_digest = compute_plan_digest(&cut_plan, Some(&current), &graph);
        if !req.dry_run {
            review.check_plan(&plan_digest)?;
        }

        let existing_journal = self.load_writer_fence_journal().await?;
        let next_generation = existing_journal
            .as_ref()
            .map_or(1, |j| j.generation.saturating_add(1));
        if let Some(req_gen) = control_meta.generation {
            if req_gen != next_generation {
                return Err(MonarrError::Policy(format!(
                    "Expected cutover generation {next_generation}, got {req_gen}"
                )));
            }
        }
        let intended_owner =
            canonical_intended_owner(&cut_plan.domains, control_meta.intended_owner.as_deref());

        let cutover_required_ids =
            required_writer_ids_for_cutover(&discovery, &graph, &cut_plan.domains);
        let scoped_cutover_apps: Vec<DiscoveredApp> = discovery
            .apps
            .iter()
            .filter(|app| {
                cutover_required_ids.contains(app.id.trim())
                    || app
                        .kind
                        .cutover_domain()
                        .is_some_and(|d| cut_plan.domains.contains(&d))
                    || (app.kind == UpstreamAppKind::Sonarr
                        && cut_plan.config_patch["web"]["enable_sonarr_compat"] == true)
                    || (app.kind == UpstreamAppKind::Radarr
                        && cut_plan.config_patch["web"]["enable_radarr_compat"] == true)
            })
            .cloned()
            .collect();
        let mut dry_run_observer_err: Option<String> = None;
        let observer_from_url = if control_meta.fence_evidence.is_none() {
            if let Some(ref url) = control_meta.observer_url {
                let cutover_ctx = FenceValidationContext {
                    expected_plan_digest: &plan_digest,
                    expected_generation: next_generation,
                    required_writer_ids: &cutover_required_ids,
                    committed_fence: None,
                    committed_high_water_mark: None,
                    now: Utc::now(),
                };
                if req.dry_run {
                    match self.fetch_observer_evidence_if_url(url, &cutover_ctx).await {
                        Ok(ev) => Some(ev),
                        Err(err) => {
                            dry_run_observer_err = Some(err.to_string());
                            None
                        }
                    }
                } else {
                    Some(
                        self.fetch_observer_evidence_if_url(url, &cutover_ctx)
                            .await?,
                    )
                }
            } else {
                None
            }
        } else {
            None
        };
        let explicit_external_evidence = control_meta
            .fence_evidence
            .as_ref()
            .or(observer_from_url.as_ref());

        if req.dry_run {
            let local_preview_probe = if explicit_external_evidence.is_none()
                && dry_run_observer_err.is_none()
                && !scoped_cutover_apps.is_empty()
            {
                let api_keys = self.collect_app_api_keys(&scoped_cutover_apps).await;
                Some(
                    probe_local_arr_quiescence(
                        &scoped_cutover_apps,
                        &api_keys,
                        &plan_digest,
                        next_generation,
                        Utc::now(),
                    )
                    .await
                    .evidence,
                )
            } else {
                None
            };
            let preview_evidence = explicit_external_evidence.or(local_preview_probe.as_ref());
            let live_preview = self.collect_live_snapshot().await.unwrap_or_default();
            let preview_scorecard = self.transition_scorecard(&discovery, &topology, &live_preview);
            let modules = self.registry.list().await;
            let pre_fp = {
                let cfg = self.config.read().await;
                Self::compute_runtime_fence_fingerprints(
                    &cfg,
                    &discovery,
                    &topology,
                    &graph,
                    &intended_owner,
                    next_generation,
                    &plan_digest,
                )
            };
            let mut verdict = evaluate_cutover_exclusivity(&ExclusivityCheckInput {
                discovery: &discovery,
                topology: &topology,
                cut_plan: &cut_plan,
                modules: &modules,
                scorecard: &preview_scorecard,
                live_snapshot: &live_preview,
                fence_evidence: preview_evidence,
                previous_fingerprints: None,
                current_fingerprints: &pre_fp,
                expected_generation: Some(next_generation),
                now: Utc::now(),
            });
            let scope_err =
                check_cutover_progression(&sess, existing_journal.as_ref(), &verdict).err();
            for reason in dry_run_observer_err.into_iter().chain(scope_err) {
                verdict.allowed = false;
                verdict.must_hold_both_stopped = true;
                verdict.ownership_state = WriterOwnershipState::UnresolvedHoldBothStopped;
                verdict.blockers.push(reason);
            }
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
            let mut val =
                serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "writer_fence".into(),
                    json!({
                        "plan_digest": plan_digest,
                        "intended_owner": intended_owner,
                        "actor": control_meta.actor,
                        "next_generation": next_generation,
                        "verdict": verdict,
                    }),
                );
            }
            return Ok(val);
        }

        if cut_plan.domains.is_empty()
            || !cut_plan.skipped_modules.is_empty()
            || req.domains.iter().any(|d| !cut_plan.domains.contains(d))
        {
            return Err(MonarrError::Policy(format!(
                "No complete, supported cutover for this selection. {}",
                cut_plan.warnings.join(". ")
            )));
        }
        if !matches!(
            sess.phase.as_str(),
            "shadow_synced" | "parity_verified" | "cutover_ready" | "cut_over"
        ) {
            return Err(MonarrError::Policy("Run shadow sync before cutover".into()));
        }
        let shadow = self
            .db
            .list_transition_snapshots(&sess.id)
            .await?
            .into_iter()
            .find(|s| s.label == "pre-shadow")
            .ok_or_else(|| MonarrError::Policy("No pre-shadow snapshot on record".into()))?;
        self.validate_transition_snapshot(&shadow).await?;
        if sess.plan_json != shadow_plan(&sess, &shadow.id, &current)?
            || sess.topology_json != json!(topology)
        {
            return Err(MonarrError::Policy(
                "The build, plan or topology changed. Run shadow sync again".into(),
            ));
        }
        let mut selected = discovery.clone();
        selected.apps.retain(|app| {
            app.kind
                .cutover_domain()
                .is_some_and(|d| cut_plan.domains.contains(&d))
                || (app.kind == UpstreamAppKind::Sonarr
                    && cut_plan.config_patch["web"]["enable_sonarr_compat"] == true)
                || (app.kind == UpstreamAppKind::Radarr
                    && cut_plan.config_patch["web"]["enable_radarr_compat"] == true)
        });
        for row in self.transition_capabilities(&selected).await {
            if matches!(row.domain, Some("tv" | "movies")) {
                // Live outgoing Sonarr/Radarr `arr_sync` is retired in favor of offline
                // discovery, vault sealing, library roots, and target catalog coverage.
                let has_fatal_blocker = row.blockers.iter().any(|b| {
                    b != "no matching configured source"
                        && b != "required module disabled"
                        && b != "reachability unconfirmed at discovery"
                        && b != "downstream consumers and retirement remain unverified"
                        && b != "module toggle or readiness score alone cannot prove exclusive writer ownership"
                });
                if has_fatal_blocker {
                    return Err(MonarrError::Policy(format!(
                        "Catalog source blockers for {}: {}",
                        row.app_id,
                        row.blockers.join("; ")
                    )));
                }
            }
        }
        let live = self.collect_live_snapshot().await?;
        let scorecard = self.transition_scorecard(&selected, &analyze_topology(&selected), &live);
        if scorecard.readiness == CutoverReadiness::Blocked {
            return Err(MonarrError::Policy(format!(
                "Cutover blocked. {}",
                scorecard.blockers.join(". ")
            )));
        }
        for app in &selected.apps {
            if app
                .vault_slots
                .iter()
                .any(|slot| !live.sealed_vault_keys.contains(slot))
            {
                return Err(MonarrError::Policy(format!(
                    "Missing or unreadable credentials for {}",
                    app.id
                )));
            }
            let cfg = self.config.read().await;
            let (roots, configured) = match app.kind {
                UpstreamAppKind::Sonarr => (&topology.resolved_tv_roots, &cfg.media.tv_root),
                UpstreamAppKind::Radarr => (&topology.resolved_movie_roots, &cfg.media.movie_root),
                _ => continue,
            };
            if !roots.contains(configured) || roots.iter().any(|p| !p.is_dir()) {
                return Err(MonarrError::Policy(format!(
                    "Library root unavailable or changed for {}",
                    app.id
                )));
            }
            let same_kind_count = selected.apps.iter().filter(|a| a.kind == app.kind).count();
            if matches!(app.kind, UpstreamAppKind::Sonarr | UpstreamAppKind::Radarr) {
                if same_kind_count != 1 {
                    return Err(MonarrError::Policy(format!(
                        "Multiple discovered sources require an instance-scoped plan for {}",
                        app.id
                    )));
                }
            } else if cfg
                .arr_sync
                .iter()
                .filter(|s| s.enabled && Some(s.kind) == app.kind.to_arr_app_kind())
                .count()
                != 1
            {
                return Err(MonarrError::Policy(format!(
                    "Multiple configured sources require an instance-scoped plan for {}",
                    app.id
                )));
            }
        }

        let local_cutover_probe = if explicit_external_evidence.is_some() {
            // When external observer evidence is supplied, still ensure no former endpoint
            // claimed stopped is actively responding unfenced.
            let selected_refs: Vec<&DiscoveredApp> = selected.apps.iter().collect();
            self.probe_former_endpoints_stopped(&selected_refs).await?;
            None
        } else {
            // Default 1-click local *arr cutover: establish exclusivity directly via built-in
            // local quiescence probing (stopped container/service OR API-verified quiescence).
            let api_keys = self.collect_app_api_keys(&scoped_cutover_apps).await;
            Some(
                probe_local_arr_quiescence(
                    &scoped_cutover_apps,
                    &api_keys,
                    &plan_digest,
                    next_generation,
                    Utc::now(),
                )
                .await
                .evidence,
            )
        };
        let effective_fence_evidence = explicit_external_evidence.or(local_cutover_probe.as_ref());

        let (pre_fingerprints, prior_values, prev_unrelated_snap) = {
            let cfg = self.config.read().await;
            let pre_overlay = self.db.get_kv("runtime:config_overlay").await?;
            let fp = Self::compute_runtime_fence_fingerprints(
                &cfg,
                &discovery,
                &topology,
                &graph,
                &intended_owner,
                next_generation,
                &plan_digest,
            );
            let prior = capture_expected_prior_values(&cfg, pre_overlay);
            let unrelated = unrelated_settings_snapshot(&cfg);
            (fp, prior, unrelated)
        };

        let modules_now = self.registry.list().await;
        let exclusivity_verdict = evaluate_cutover_exclusivity(&ExclusivityCheckInput {
            discovery: &discovery,
            topology: &topology,
            cut_plan: &cut_plan,
            modules: &modules_now,
            scorecard: &scorecard,
            live_snapshot: &live,
            fence_evidence: effective_fence_evidence,
            previous_fingerprints: None,
            current_fingerprints: &pre_fingerprints,
            expected_generation: Some(next_generation),
            now: Utc::now(),
        });
        check_cutover_progression(&sess, existing_journal.as_ref(), &exclusivity_verdict)
            .map_err(MonarrError::Policy)?;
        if !exclusivity_verdict.allowed {
            return Err(MonarrError::Policy(format!(
                "Cutover fence blocked ({}). {}",
                exclusivity_verdict.ownership_state.as_str(),
                exclusivity_verdict.blockers.join(". ")
            )));
        }

        let effective_patch = &cut_plan.config_patch;
        let module_targets: Vec<(ModuleId, bool)> =
            cut_plan.enable_modules.iter().map(|&m| (m, true)).collect();
        self.preflight_transition_modules(&module_targets)?;
        let snap_id = self
            .capture_transition_snapshot(&sess.id, "pre-cutover")
            .await?;

        #[cfg(test)]
        if tests::CUTOVER_FAULT_STAGE
            .try_with(|cell| {
                if cell.get() == Some(tests::CutoverFaultStage::BeforeFenceJournal) {
                    cell.set(None);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false)
        {
            return Err(MonarrError::Policy(
                "injected fault before fence journal persistence".into(),
            ));
        }

        // Authority Checkpoint 1: Persist `FencedVerified` journal with plan digest,
        // expected prior values, intended owner, generation, actor, observed fence,
        // and external high-water mark BEFORE granting successor authority.
        let step_outcomes_initial = vec![
            StepOutcome {
                step_name: "preflight_and_resource_graph".into(),
                phase: "fenced_verified".into(),
                generation: next_generation,
                status: StepStatus::Succeeded,
                detail: format!(
                    "verified {} protected resources cleanly",
                    exclusivity_verdict.protected_resources.len()
                ),
                recorded_at: Utc::now(),
            },
            StepOutcome {
                step_name: "independent_fence_verified".into(),
                phase: "fenced_verified".into(),
                generation: next_generation,
                status: StepStatus::Succeeded,
                detail: format!(
                    "observer {} verified former writer stopped",
                    exclusivity_verdict
                        .observed_fence
                        .as_ref()
                        .map(|o| o.observer_id.as_str())
                        .unwrap_or("unknown")
                ),
                recorded_at: Utc::now(),
            },
            StepOutcome {
                step_name: "grant_successor_authority".into(),
                phase: "fenced_verified".into(),
                generation: next_generation,
                status: StepStatus::InProgress,
                detail: "applying cutover patch and modules".into(),
                recorded_at: Utc::now(),
            },
        ];
        let fenced_journal = WriterFenceJournal {
            session_id: sess.id.clone(),
            generation: next_generation,
            ownership_state: WriterOwnershipState::FencedVerified,
            intended_owner: intended_owner.clone(),
            actor: control_meta.actor.clone(),
            plan_digest: plan_digest.clone(),
            expected_prior_values: prior_values.clone(),
            observed_fence: exclusivity_verdict.observed_fence.clone(),
            external_high_water_mark: exclusivity_verdict.external_high_water_mark.clone(),
            invalidation_fingerprints: pre_fingerprints.clone(),
            protected_resources: exclusivity_verdict.protected_resources.clone(),
            step_outcomes: step_outcomes_initial,
            last_readback: None,
            invalidation_reason: None,
            updated_at: Utc::now(),
        };
        self.save_writer_fence_journal(&fenced_journal).await?;

        #[cfg(test)]
        if tests::CUTOVER_FAULT_STAGE
            .try_with(|cell| {
                if cell.get() == Some(tests::CutoverFaultStage::AfterFenceJournalBeforeApply) {
                    cell.set(None);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false)
        {
            self.record_cutover_hold_after_revert(
                &sess.id,
                next_generation,
                &intended_owner,
                &control_meta.actor,
                &plan_digest,
                prior_values,
                exclusivity_verdict.observed_fence.clone(),
                exclusivity_verdict.external_high_water_mark.clone(),
                pre_fingerprints,
                exclusivity_verdict.protected_resources.clone(),
                "after_fence_before_apply",
                "interrupted after fence journal before successor apply; both writers remain stopped",
            )
            .await;
            return Err(MonarrError::Policy(
                "injected fault after fence journal before apply".into(),
            ));
        }

        let (
            prev_cfg,
            prev_overlay,
            prev_tracker_routes_kv,
            prev_default_backend_kv,
            prev_plex_runtime_kv,
            prev_module_targets,
            final_cfg,
        ) = {
            let _patch_guard = self.config_patch_lock.lock().await;
            let prev_cfg = self.config.read().await.clone();
            let latest = self.db.get_latest_transition_session().await?;
            if prev_cfg.general.lock_runtime_mutations
                || latest.as_ref().is_none_or(|row| {
                    row.id != sess.id
                        || row.updated_at != sess.updated_at
                        || row.plan_json != sess.plan_json
                        || row.discovery_json != sess.discovery_json
                        || row.topology_json != sess.topology_json
                })
            {
                self.record_cutover_hold_after_revert(
                    &sess.id,
                    next_generation,
                    &intended_owner,
                    &control_meta.actor,
                    &plan_digest,
                    prior_values,
                    exclusivity_verdict.observed_fence.clone(),
                    exclusivity_verdict.external_high_water_mark.clone(),
                    pre_fingerprints,
                    exclusivity_verdict.protected_resources.clone(),
                    "config_write_preflight",
                    "Transition changed during preflight; both writers remain stopped",
                )
                .await;
                return Err(MonarrError::Policy(
                    "Transition changed during preflight".into(),
                ));
            }
            let prev_overlay = self.db.get_kv("runtime:config_overlay").await?;
            let prev_tracker_routes_kv = self.db.get_kv("clients:tracker_routes").await?;
            let prev_default_backend_kv = self.db.get_kv("clients:default_backend").await?;
            let prev_plex_runtime_kv = self.db.get_kv("plex:runtime_config").await?;
            let prev_module_targets: Vec<(ModuleId, bool)> = cut_plan
                .enable_modules
                .iter()
                .map(|&m| (m, self.registry.is_enabled_sync(m)))
                .collect();
            let mut next = prev_cfg.clone();
            next.apply_json_patch(effective_patch)?;
            self.persist_overlay_patch(effective_patch).await?;
            {
                let mut cfg = self.config.write().await;
                *cfg = next.clone();
            }
            (
                prev_cfg,
                prev_overlay,
                prev_tracker_routes_kv,
                prev_default_backend_kv,
                prev_plex_runtime_kv,
                prev_module_targets,
                next,
            )
        };
        let expected_final_overlay = {
            let mut overlay_base = prev_overlay.clone().unwrap_or_else(|| json!({}));
            crate::runtime::merge_json_overlay(&mut overlay_base, effective_patch);
            crate::runtime::sanitize_config_patch_for_overlay(&overlay_base)
        };
        let final_cfg_json =
            serde_json::to_value(&final_cfg).map_err(|e| MonarrError::Internal(e.to_string()))?;
        let apply_res: Result<(Vec<ModuleId>, WriterFenceJournal, ReadbackVerification)> = async {
            self.reconcile_transition_modules(&module_targets).await?;
            let mut enabled_modules = Vec::new();
            for &m in &cut_plan.enable_modules {
                self.registry.require_enabled(m)?;
                enabled_modules.push(m);
            }
            self.sync_live_subsystems_from_config(&final_cfg).await?;

            // Read back active modules, effective routes, persisted overlay patches, and unrelated settings.
            let readback = self
                .verify_cutover_readback(
                    "cutover",
                    &final_cfg,
                    &module_targets,
                    Some(&expected_final_overlay),
                    Some(&prev_unrelated_snap),
                )
                .await?;

            #[cfg(test)]
            if tests::CUTOVER_FAULT_STAGE
                .try_with(|cell| {
                    if cell.get() == Some(tests::CutoverFaultStage::AfterReadbackBeforeCommit) {
                        cell.set(None);
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false)
            {
                return Err(MonarrError::Policy(
                    "injected fault after readback before commit".into(),
                ));
            }

            let post_fingerprints = Self::compute_runtime_fence_fingerprints(
                &final_cfg,
                &discovery,
                &topology,
                &graph,
                &intended_owner,
                next_generation,
                &plan_digest,
            );
            let mut committed_journal = fenced_journal.clone();
            committed_journal.ownership_state = WriterOwnershipState::SuccessorActive;
            committed_journal.invalidation_fingerprints = post_fingerprints;
            committed_journal.last_readback = Some(readback.clone());
            committed_journal.updated_at = Utc::now();
            committed_journal.step_outcomes.push(StepOutcome {
                step_name: "readback_verification".into(),
                phase: "successor_active".into(),
                generation: next_generation,
                status: StepStatus::Succeeded,
                detail:
                    "verified active modules, effective routes, overlay, and preserved settings"
                        .into(),
                recorded_at: Utc::now(),
            });
            committed_journal.step_outcomes.push(StepOutcome {
                step_name: "commit_successor_authority".into(),
                phase: "successor_active".into(),
                generation: next_generation,
                status: StepStatus::Succeeded,
                detail: format!("committed generation {next_generation} for {intended_owner}"),
                recorded_at: Utc::now(),
            });

            sess.phase = TransitionPhase::CutOver.as_str().to_string();
            sess.cutover_domains = cut_plan
                .domains
                .iter()
                .map(|d| d.as_str().to_string())
                .collect();
            sess.updated_at = Utc::now();

            let sess_for_tx = sess.clone();
            let journal_for_tx = committed_journal.clone();
            let obs_url_for_tx = control_meta.observer_url.clone();
            self.db
                .with_conn(move |conn| {
                    use monarr_db::rusqlite::TransactionBehavior;
                    let db_err =
                        |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                    let now_s = Utc::now().to_rfc3339();
                    let tx = conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(db_err)?;
                    let stored: Option<Value> = Self::read_optional_kv_tx(
                        &tx,
                        WRITER_FENCE_JOURNAL_KV_KEY,
                        "invalid writer fence journal",
                    )?;
                    let current_j: WriterFenceJournal = stored
                        .ok_or_else(|| {
                            MonarrError::Policy(
                                "writer fence journal disappeared before commit".into(),
                            )
                        })
                        .and_then(|v| {
                            serde_json::from_value(v)
                                .map_err(|e| MonarrError::Parse(format!("corrupt journal: {e}")))
                        })?;
                    if current_j.generation != next_generation
                        || current_j.ownership_state != WriterOwnershipState::FencedVerified
                    {
                        return Err(MonarrError::Policy(
                            "writer fence lease modified concurrently before authority commit"
                                .into(),
                        ));
                    }
                    if let Some(ref obs_url) = obs_url_for_tx {
                        let v = json!(obs_url);
                        Self::restore_optional_kv_tx(
                            &tx,
                            FENCE_OBSERVER_URL_KV_KEY,
                            Some(&v),
                            &now_s,
                        )?;
                    } else if journal_for_tx.is_local_quiescence_fence() {
                        Self::restore_optional_kv_tx(&tx, FENCE_OBSERVER_URL_KV_KEY, None, &now_s)?;
                    }
                    Self::write_writer_fence_journal_tx(&tx, &journal_for_tx, &now_s)?;
                    Database::upsert_transition_session_tx(&tx, &sess_for_tx)?;
                    tx.commit().map_err(db_err)?;
                    Ok(())
                })
                .await?;

            Ok((enabled_modules, committed_journal, readback))
        }
        .await;
        let (enabled_modules, committed_journal, readback) = match apply_res {
            Ok(tuple) => tuple,
            Err(err) => {
                self.revert_failed_transition_apply_with_candidate(
                    &prev_cfg,
                    Some(&final_cfg_json),
                    prev_overlay.as_ref(),
                    prev_tracker_routes_kv.as_ref(),
                    prev_default_backend_kv.as_ref(),
                    prev_plex_runtime_kv.as_ref(),
                    &prev_module_targets,
                    "cutover",
                )
                .await;
                let msg = err.to_string();
                self.record_cutover_hold_after_revert(
                    &sess.id,
                    next_generation,
                    &intended_owner,
                    &control_meta.actor,
                    &plan_digest,
                    prior_values,
                    exclusivity_verdict.observed_fence.clone(),
                    exclusivity_verdict.external_high_water_mark.clone(),
                    pre_fingerprints,
                    exclusivity_verdict.protected_resources.clone(),
                    "revert_failed_cutover",
                    &msg,
                )
                .await;
                return Err(err);
            }
        };

        if committed_journal.is_local_quiescence_fence() {
            let cache = local_quiescence_cache_for(&self.base_config.general.data_dir);
            cache.record_verified(&committed_journal.session_id, committed_journal.generation);
            self.ensure_local_quiescence_monitor_started().await;
        }

        // External BitTorrent transfer migration is performed explicitly via `monarr bt-migrate`
        // or the `/api/v1/transfers/migrate` control plane.
        let transfer_migration = if req.migrate_non_whitelist_transfers {
            Some(json!({
                "skipped": "qBittorrent is the primary BitTorrent engine; no native BT migration is required"
            }))
        } else {
            None
        };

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
        let mut out =
            serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "writer_fence".into(),
                json!({
                    "generation": committed_journal.generation,
                    "ownership_state": committed_journal.ownership_state,
                    "intended_owner": committed_journal.intended_owner,
                    "actor": committed_journal.actor,
                    "plan_digest": committed_journal.plan_digest,
                    "observed_fence": committed_journal.observed_fence,
                    "external_high_water_mark": committed_journal.external_high_water_mark,
                    "protected_resources": committed_journal.protected_resources,
                    "step_outcomes": committed_journal.step_outcomes,
                    "readback": readback,
                }),
            );
        }
        Ok(out)
    }

    pub(crate) async fn transition_rollback_impl(&self, req_val: Value) -> Result<Value> {
        Box::pin(self.transition_rollback_inner(req_val)).await
    }

    async fn transition_rollback_inner(&self, req_val: Value) -> Result<Value> {
        let dry_run = req_val
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let requested_snap_id = req_val
            .get("snapshot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let _mutation_guard = if !dry_run {
            Some(self.try_acquire_transition_write_gate("transition_rollback")?)
        } else {
            None
        };

        if !dry_run {
            self.ensure_mutations_allowed("transition_rollback").await?;
        }

        let sess = self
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

        if snap.session_id != sess.id {
            return Err(MonarrError::Policy(
                "Snapshot belongs to a different transition session".into(),
            ));
        }
        let st = self.validate_transition_snapshot(&snap).await?;
        // The snapshot contains configuration, not the previous vault
        // contents. Never pair an older marker (or no marker) with a newer
        // sealed password. A matching marker can use the current rotation.
        let expected_overlay_opt = self.db.get_kv("runtime:config_overlay").await?;
        let current_overlay = expected_overlay_opt.clone().unwrap_or_else(|| json!({}));
        if current_overlay.get(PRIMARY_TRANSMISSION_BINDING_KEY)
            != snap
                .config_overlay_json
                .get(PRIMARY_TRANSMISSION_BINDING_KEY)
        {
            return Err(MonarrError::Policy(
                "Transmission password binding changed since the snapshot. Reconcile the route before rollback".into(),
            ));
        }
        let (_, restart_commands) = build_runbooks(&discovery.apps);
        // Validate the complete restoration plan before changing any live row.
        let mut next_cfg = self.base_config.clone();
        let prepared =
            crate::runtime::prepare_overlay_for_apply(&snap.config_overlay_json, &next_cfg);
        next_cfg.apply_json_patch(&prepared)?;
        if let Some(routes) = &st.tracker_routes_kv {
            next_cfg.clients.tracker_routes = serde_json::from_value(routes.clone())
                .map_err(|e| MonarrError::Parse(format!("Corrupt tracker routes: {e}")))?;
        }
        if let Some(backend) = &st.default_backend_kv {
            next_cfg.clients.default_backend = serde_json::from_value(backend.clone())
                .map_err(|e| MonarrError::Parse(format!("Corrupt default backend: {e}")))?;
        }
        next_cfg.modules = serde_json::from_value(snap.modules_json.clone())
            .map_err(|e| MonarrError::Parse(format!("Corrupt module snapshot: {e}")))?;
        // An unreadable stored secret fails dry run and apply alike, before
        // any overlay, row, module or session edit.
        hydrate_rollback_vault_secrets(&self.db, &self.vault, &mut next_cfg).await?;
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
        let module_targets: Vec<(ModuleId, bool)> = self
            .compiled_module_ids()
            .await
            .into_iter()
            .map(|m| (m, next_cfg.modules.is_enabled(m)))
            .collect();
        self.preflight_transition_modules(&module_targets)?;

        if dry_run {
            let res = RollbackResult {
                dry_run: true,
                snapshot_id: snap.id,
                snapshot_label: snap.label,
                restored_modules,
                restart_commands,
                note: "Would restore the saved local settings and affected database rows. External services remain unchanged.".into(),
            };
            return serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()));
        }

        // Reject a concurrent credential rebind or configuration edit between
        // preflight and restoration. The vault is not part of this snapshot.
        let prev_cfg = self.config.read().await.clone();
        let prev_cfg_json =
            serde_json::to_value(&prev_cfg).map_err(|e| MonarrError::Internal(e.to_string()))?;
        let expected_tracker_routes_kv = self.db.get_kv("clients:tracker_routes").await?;
        let expected_default_backend_kv = self.db.get_kv("clients:default_backend").await?;
        let expected_plex_runtime_kv = self.db.get_kv("plex:runtime_config").await?;
        let prev_module_targets: Vec<(ModuleId, bool)> = self
            .compiled_module_ids()
            .await
            .into_iter()
            .map(|m| (m, self.registry.is_enabled_sync(m)))
            .collect();
        let restored_overlay = snap.config_overlay_json.to_string();
        let restored_overlay_empty = snap
            .config_overlay_json
            .as_object()
            .is_some_and(|m| m.is_empty());
        let next_cfg_json =
            serde_json::to_value(&next_cfg).map_err(|e| MonarrError::Internal(e.to_string()))?;

        {
            let mut cfg = self.config.write().await;
            let current_json =
                serde_json::to_value(&*cfg).map_err(|e| MonarrError::Internal(e.to_string()))?;
            if current_json != prev_cfg_json {
                return Err(MonarrError::Policy(
                    "Configuration changed during rollback preflight".into(),
                ));
            }
            *cfg = next_cfg.clone();
        }
        let rb_res: Result<Vec<String>> = async {
            self.reconcile_transition_modules(&module_targets).await?;
            self.sync_live_subsystems_memory_only(&next_cfg).await?;

            #[cfg(test)]
            if let Ok(Some(gate)) = tests::BEFORE_ROLLBACK_TX_HOOK.try_with(|h| h.clone()) {
                gate.0.notify_one();
                gate.1.notified().await;
            }

            let mut next_sess = sess.clone();
            next_sess.phase = TransitionPhase::RolledBack.as_str().to_string();
            next_sess.cutover_domains.clear();
            next_sess.updated_at = Utc::now();

            let snap_id_for_tx = snap.id.clone();
            let sess_id_for_tx = sess.id.clone();
            let expected_overlay_for_tx = expected_overlay_opt.clone();
            let expected_tracker_routes_for_tx = expected_tracker_routes_kv.clone();
            let expected_default_backend_for_tx = expected_default_backend_kv.clone();
            let expected_plex_runtime_for_tx = expected_plex_runtime_kv.clone();
            let restored_overlay_for_tx = restored_overlay.clone();
            let st_for_tx = st.clone();
            let keep_idx_ids: HashSet<String> =
                st.native_indexers.iter().map(|r| r.id.clone()).collect();
            let keep_ret_ids: HashSet<String> =
                st.retention_rules.iter().map(|r| r.id.clone()).collect();
            #[cfg(feature = "racer")]
            let keep_net_ids: HashSet<String> = st.racer_network_ids.iter().cloned().collect();
            #[cfg(feature = "notifications")]
            let keep_notif_ids: HashSet<String> =
                st.notification_channel_ids.iter().cloned().collect();

            let removed_idx_ids = self
                .db
                .with_conn(move |conn| {
                    use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
                    let db_error =
                        |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                    let now_s = Utc::now().to_rfc3339();
                    let tx = conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(db_error)?;

                    let snap_session: Option<String> = tx
                        .query_row(
                            "SELECT session_id FROM transition_snapshots WHERE id = ?1",
                            params![&snap_id_for_tx],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(db_error)?;
                    if snap_session.as_deref() != Some(sess_id_for_tx.as_str()) {
                        return Err(MonarrError::Policy(
                            "Transition snapshot changed during rollback preflight".into(),
                        ));
                    }

                    if Self::read_optional_kv_tx(
                        &tx,
                        "runtime:config_overlay",
                        "invalid stored configuration overlay",
                    )? != expected_overlay_for_tx
                    {
                        return Err(MonarrError::Policy(
                            "Configuration changed during rollback preflight".into(),
                        ));
                    }
                    if Self::read_optional_kv_tx(
                        &tx,
                        "clients:tracker_routes",
                        "invalid stored tracker routes",
                    )? != expected_tracker_routes_for_tx
                    {
                        return Err(MonarrError::Policy(
                            "Tracker routes changed during rollback preflight".into(),
                        ));
                    }
                    if Self::read_optional_kv_tx(
                        &tx,
                        "clients:default_backend",
                        "invalid stored default backend",
                    )? != expected_default_backend_for_tx
                    {
                        return Err(MonarrError::Policy(
                            "Default backend changed during rollback preflight".into(),
                        ));
                    }
                    if Self::read_optional_kv_tx(
                        &tx,
                        "plex:runtime_config",
                        "invalid stored plex runtime config",
                    )? != expected_plex_runtime_for_tx
                    {
                        return Err(MonarrError::Policy(
                            "Plex runtime config changed during rollback preflight".into(),
                        ));
                    }
                    tx.execute(
                        "INSERT INTO kv_settings(key,value_json,updated_at) VALUES('runtime:config_overlay',?1,?2)
                         ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json, updated_at=excluded.updated_at",
                        params![restored_overlay_for_tx, now_s],
                    )
                    .map_err(db_error)?;
                    if restored_overlay_empty {
                        tx.execute(
                            "DELETE FROM kv_settings WHERE key = 'runtime:config_overlay'",
                            [],
                        )
                        .map_err(db_error)?;
                    }
                    Self::restore_optional_kv_tx(
                        &tx,
                        "clients:tracker_routes",
                        st_for_tx.tracker_routes_kv.as_ref(),
                        &now_s,
                    )?;
                    Self::restore_optional_kv_tx(
                        &tx,
                        "clients:default_backend",
                        st_for_tx.default_backend_kv.as_ref(),
                        &now_s,
                    )?;
                    Self::restore_optional_kv_tx(
                        &tx,
                        "plex:runtime_config",
                        st_for_tx.plex_runtime_kv.as_ref(),
                        &now_s,
                    )?;

                    // Restore native_indexers rows & collect pruned IDs for post-commit runtime removal
                    let mut existing_idx_ids = Vec::new();
                    {
                        let mut stmt = tx
                            .prepare("SELECT id FROM native_indexers")
                            .map_err(db_error)?;
                        let rows = stmt
                            .query_map([], |r| r.get::<_, String>(0))
                            .map_err(db_error)?;
                        for r in rows {
                            existing_idx_ids.push(r.map_err(db_error)?);
                        }
                    }
                    let mut removed_idx_ids = Vec::new();
                    for existing_id in existing_idx_ids {
                        if !keep_idx_ids.contains(&existing_id) {
                            tx.execute(
                                "DELETE FROM native_indexers WHERE id = ?1",
                                params![&existing_id],
                            )
                            .map_err(db_error)?;
                            removed_idx_ids.push(existing_id);
                        }
                    }
                    for row in &st_for_tx.native_indexers {
                        Database::upsert_native_indexer_tx(&tx, row)?;
                    }

                    // Restore retention_rules rows
                    let mut existing_ret_ids = Vec::new();
                    {
                        let mut stmt = tx
                            .prepare("SELECT id FROM retention_rules")
                            .map_err(db_error)?;
                        let rows = stmt
                            .query_map([], |r| r.get::<_, String>(0))
                            .map_err(db_error)?;
                        for r in rows {
                            existing_ret_ids.push(r.map_err(db_error)?);
                        }
                    }
                    for existing_id in existing_ret_ids {
                        if !keep_ret_ids.contains(&existing_id) {
                            tx.execute(
                                "DELETE FROM retention_rules WHERE id = ?1",
                                params![&existing_id],
                            )
                            .map_err(db_error)?;
                        }
                    }
                    for row in &st_for_tx.retention_rules {
                        Database::upsert_retention_rule_tx(&tx, row)?;
                    }

                    #[cfg(any(feature = "racer", feature = "notifications"))]
                    let mut prune_candidates: std::collections::BTreeSet<String> =
                        std::collections::BTreeSet::new();

                    #[cfg(feature = "racer")]
                    {
                        let mut nets_to_delete: Vec<(String, Option<String>)> = Vec::new();
                        {
                            let mut stmt = tx
                                .prepare("SELECT id, vault_secret_key FROM racer_networks")
                                .map_err(db_error)?;
                            let rows = stmt
                                .query_map([], |r| {
                                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                                })
                                .map_err(db_error)?;
                            for r in rows {
                                let (id, vk) = r.map_err(db_error)?;
                                if !keep_net_ids.contains(&id) {
                                    nets_to_delete.push((id, vk));
                                }
                            }
                        }
                        for (id, vk_opt) in &nets_to_delete {
                            tx.execute(
                                "DELETE FROM racer_networks WHERE id = ?1",
                                params![id],
                            )
                            .map_err(db_error)?;
                            prune_candidates.insert(format!("irc.{id}.invite_command"));
                            if let Some(vk) =
                                vk_opt.as_deref().map(str::trim).filter(|s| !s.is_empty())
                            {
                                if monarr_racer::is_owned_generated_network_secret_key(id, vk) {
                                    prune_candidates.insert(vk.to_string());
                                }
                            }
                        }
                        let listen_only_json = json!(st_for_tx.racer_listen_only).to_string();
                        tx.execute(
                            "INSERT INTO kv_settings(key,value_json,updated_at) VALUES(?1,?2,?3)
                             ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json, updated_at=excluded.updated_at",
                            params![monarr_racer::KV_RACER_LISTEN_ONLY, listen_only_json, now_s],
                        )
                        .map_err(db_error)?;
                    }

                    #[cfg(feature = "notifications")]
                    {
                        let mut notif_to_delete: Vec<(String, Option<String>)> = Vec::new();
                        {
                            let mut stmt = tx
                                .prepare(
                                    "SELECT id, vault_secret_key FROM notification_channels WHERE id LIKE 'cfg-live-%'",
                                )
                                .map_err(db_error)?;
                            let rows = stmt
                                .query_map([], |r| {
                                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                                })
                                .map_err(db_error)?;
                            for r in rows {
                                let (id, vk) = r.map_err(db_error)?;
                                if !keep_notif_ids.contains(&id) {
                                    notif_to_delete.push((id, vk));
                                }
                            }
                        }
                        for (id, vk_opt) in &notif_to_delete {
                            tx.execute(
                                "DELETE FROM notification_channels WHERE id = ?1",
                                params![id],
                            )
                            .map_err(db_error)?;
                            let expected_owned = format!("notif.{id}.secret");
                            if vk_opt.as_deref().map(str::trim) == Some(expected_owned.as_str()) {
                                prune_candidates.insert(expected_owned);
                            }
                        }
                    }

                    #[cfg(any(feature = "racer", feature = "notifications"))]
                    Self::prune_unreferenced_vault_secrets_tx(&tx, &prune_candidates)?;

                    let existing_journal: Option<Value> = Self::read_optional_kv_tx(
                        &tx,
                        WRITER_FENCE_JOURNAL_KV_KEY,
                        "invalid writer fence journal",
                    )?;
                    if let Some(jval) = existing_journal {
                        let mut journal: WriterFenceJournal = serde_json::from_value(jval)
                            .map_err(|e| MonarrError::Parse(format!("corrupt journal: {e}")))?;
                        journal.generation = journal.generation.saturating_add(1);
                        journal.ownership_state = WriterOwnershipState::RolledBackHeld;
                        journal.intended_owner = "none:rolled_back_held".into();
                        journal.invalidation_reason = None;
                        journal.updated_at = Utc::now();
                        journal.step_outcomes.push(StepOutcome {
                            step_name: "rollback_commit".into(),
                            phase: "rolled_back".into(),
                            generation: journal.generation,
                            status: StepStatus::Succeeded,
                            detail: format!("rolled back to snapshot {snap_id_for_tx}"),
                            recorded_at: Utc::now(),
                        });
                        Self::write_writer_fence_journal_tx(&tx, &journal, &now_s)?;
                    }

                    Database::upsert_transition_session_tx(&tx, &next_sess)?;
                    tx.commit().map_err(db_error)?;
                    Ok(removed_idx_ids)
                })
                .await?;

            Ok(removed_idx_ids)
        }
        .await;

        let removed_idx_ids = match rb_res {
            Ok(ids) => ids,
            Err(err) => {
                // The SQLite transaction never committed (or rolled back), so
                // only revert in-memory config/modules/subsystems.
                self.revert_transition_memory_state(
                    &prev_cfg,
                    Some(&next_cfg_json),
                    &prev_module_targets,
                    "rollback",
                )
                .await;
                return Err(err);
            }
        };
        local_quiescence_cache_for(&self.base_config.general.data_dir).clear_for_reset();

        #[cfg(feature = "indexers")]
        {
            for id in &removed_idx_ids {
                self.indexers.remove_runtime_indexer(id).await;
            }
            let _ = self
                .apply_native_indexer_rows(st.native_indexers.clone())
                .await;
        }
        #[cfg(not(feature = "indexers"))]
        let _ = removed_idx_ids;

        #[cfg(feature = "racer")]
        if next_cfg.modules.is_enabled(ModuleId::Racer) {
            if let Err(e) = self.reconcile_racer_networks().await {
                tracing::warn!(
                    error = %e,
                    "failed reconciling racer networks after committed rollback"
                );
            }
        } else {
            self.racer_supervisor.stop_all().await;
        }

        // Readback verification of active modules, effective routes, and persisted overlay after rollback.
        let expected_rb_overlay = (!restored_overlay_empty).then_some(&snap.config_overlay_json);
        let readback = self
            .verify_cutover_readback(
                "rollback",
                &next_cfg,
                &module_targets,
                expected_rb_overlay,
                None,
            )
            .await?;

        let res = RollbackResult {
            dry_run: false,
            snapshot_id: snap.id,
            snapshot_label: snap.label,
            restored_modules,
            restart_commands,
            note: "Restored local configuration and tracked settings. Reconcile external services and in-flight jobs independently.".into(),
        };
        let mut out =
            serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("readback".into(), json!(readback));
        }
        Ok(out)
    }

    #[cfg(any(feature = "racer", feature = "notifications"))]
    fn prune_unreferenced_vault_secrets_tx(
        tx: &monarr_db::rusqlite::Transaction<'_>,
        candidate_keys: &std::collections::BTreeSet<String>,
    ) -> Result<()> {
        let db_error = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        for key in candidate_keys {
            tx.execute(
                "DELETE FROM secrets_vault
                 WHERE key = ?1
                   AND NOT EXISTS (SELECT 1 FROM notification_channels WHERE vault_secret_key = ?1)
                   AND NOT EXISTS (SELECT 1 FROM racer_networks WHERE vault_secret_key = ?1)
                   AND NOT EXISTS (
                       SELECT 1 FROM native_indexers
                       WHERE api_key_slot = ?1
                          OR api_user_slot = ?1
                          OR passkey_slot = ?1
                          OR cookie_slot = ?1
                   )",
                monarr_db::rusqlite::params![key],
            )
            .map_err(db_error)?;
        }
        Ok(())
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
        let discovery = serde_json::from_value(sess.discovery_json)
            .map_err(|e| MonarrError::Parse(format!("corrupt discovery_json: {e}")))?;
        let topology = serde_json::from_value(sess.topology_json)
            .map_err(|e| MonarrError::Parse(format!("corrupt topology_json: {e}")))?;
        let opts = self.transition_plan_options().await;
        let artifacts = build_transition_plan_with_options(&discovery, &topology, &opts).artifacts;
        serde_json::to_value(artifacts).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn validate_transition_snapshot(
        &self,
        snap: &TransitionSnapshotRow,
    ) -> Result<SnapshotDbState> {
        let path = snap
            .db_backup_path
            .as_deref()
            .map(PathBuf::from)
            .ok_or_else(|| MonarrError::Storage("Missing transition database backup".into()))?;
        let dir = self.config.read().await.general.data_dir.join("backups");
        if path.parent() != Some(dir.as_path())
            || !snap.config_overlay_json.is_object()
            || !snap.modules_json.is_object()
        {
            return Err(MonarrError::Policy(
                "Invalid transition backup or configuration".into(),
            ));
        }
        let state = self
            .db
            .get_kv(&format!("transition:snapshot_state:{}", snap.id))
            .await?
            .ok_or_else(|| MonarrError::Database("Missing transition snapshot state".into()))?;
        monarr_transition::verify_transition_backup(path, &snap.id, state.clone()).await?;
        serde_json::from_value(state)
            .map_err(|e| MonarrError::Parse(format!("Corrupt transition state: {e}")))
    }

    async fn capture_transition_snapshot(&self, session_id: &str, label: &str) -> Result<String> {
        let snap_id = Uuid::new_v4().to_string();
        let overlay = self
            .db
            .get_kv("runtime:config_overlay")
            .await?
            .unwrap_or_else(|| json!({}));
        let modules_json = {
            let cfg = self.config.read().await;
            serde_json::to_value(&cfg.modules).map_err(|e| MonarrError::Internal(e.to_string()))?
        };

        let db_state = SnapshotDbState {
            native_indexers: self.db.list_native_indexers().await?,
            retention_rules: self.db.list_retention_rules().await?,
            tracker_routes_kv: self.db.get_kv("clients:tracker_routes").await?,
            default_backend_kv: self.db.get_kv("clients:default_backend").await?,
            plex_runtime_kv: self.db.get_kv("plex:runtime_config").await?,
            #[cfg(feature = "racer")]
            racer_network_ids: self
                .racer_store
                .list_networks()
                .await?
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
                .await?
                .into_iter()
                .map(|c| c.id)
                .collect(),
            #[cfg(not(feature = "notifications"))]
            notification_channel_ids: Vec::new(),
        };
        if !overlay.is_object() {
            return Err(MonarrError::Parse(
                "Invalid config overlay before transition".into(),
            ));
        }
        let backup_dir = self.config.read().await.general.data_dir.join("backups");
        std::fs::create_dir_all(&backup_dir)?;
        if !std::fs::symlink_metadata(&backup_dir)?.is_dir() {
            return Err(MonarrError::Storage(
                "Transition backup directory must be a real directory".into(),
            ));
        }
        let state =
            serde_json::to_value(&db_state).map_err(|e| MonarrError::Internal(e.to_string()))?;
        self.db
            .set_kv(&format!("transition:snapshot_state:{snap_id}"), &state)
            .await?;
        let dest = backup_dir.join(format!("transition-{label}-{snap_id}.db"));
        self.db.backup_into(&dest).await?;
        monarr_transition::verify_transition_backup(dest.clone(), &snap_id, state).await?;
        let db_backup_path = Some(dest.display().to_string());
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

    async fn persist_overlay_patch(&self, patch: &Value) -> Result<()> {
        let sanitized_patch = sanitize_config_patch_for_overlay(patch);
        if sanitized_patch.as_object().is_some_and(|m| !m.is_empty()) {
            let mut overlay = self
                .db
                .get_kv("runtime:config_overlay")
                .await?
                .filter(|v| v.is_object())
                .unwrap_or_else(|| json!({}));
            merge_json_overlay(&mut overlay, &sanitized_patch);
            self.db.set_kv("runtime:config_overlay", &overlay).await?;
        }
        Ok(())
    }

    async fn push_live_arr_sources(&self, cfg: &MonarrConfig) {
        let _ = cfg;
        #[cfg(feature = "indexers")]
        self.indexers.set_arr_sources(cfg.arr_sync.clone()).await;
        #[cfg(feature = "media-library")]
        self.media.set_arr_sources(cfg.arr_sync.clone());
    }

    async fn sync_live_subsystems_memory_only(&self, cfg: &MonarrConfig) -> Result<()> {
        self.sync_live_subsystems_from_config_inner(cfg, false)
            .await
    }

    async fn sync_live_subsystems_from_config(&self, cfg: &MonarrConfig) -> Result<()> {
        self.sync_live_subsystems_from_config_inner(cfg, true).await
    }

    async fn sync_live_subsystems_from_config_inner(
        &self,
        cfg: &MonarrConfig,
        persist: bool,
    ) -> Result<()> {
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
            self.wire_btn_secret().await?;
            self.wire_ptp_secret().await?;
        }

        // 3. Media automation & TMDB key
        #[cfg(feature = "media-library")]
        {
            self.media.update_media_config(cfg.media.clone());
            self.media
                .set_mutation_policy(cfg.general.mutation_policy());
            self.media.set_tmdb_api_key(cfg.media.tmdb_api_key.clone());
            #[cfg(feature = "plex")]
            self.media
                .set_plex_handled_externally(cfg.modules.is_enabled(ModuleId::Plex));
        }
        #[cfg(feature = "media-feeds")]
        self.sync_live_feed_roots(cfg).await;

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
            if persist {
                self.racer_store
                    .set_listen_only(cfg.racer.listen_only)
                    .await?;
                if cfg.modules.is_enabled(ModuleId::Racer) {
                    self.racer_store
                        .migrate_toml_networks_if_empty(&cfg.racer.irc_networks)
                        .await?;
                    self.reconcile_racer_networks().await?;
                } else {
                    self.racer_supervisor.stop_all().await;
                }
            }
        }

        // 7. TransferRouter default backend, tracker routes (pruned + updated), and external clients
        let compiled_default = cfg.clients.default_backend;
        #[cfg(any(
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
        }

        #[cfg(feature = "bt-external")]
        {
            self.reconcile_external_transfer_backends(cfg).await?;
        }

        #[cfg(test)]
        if tests::FAIL_BEFORE_KV_PERSISTENCE_ONCE
            .try_with(|flag| flag.replace(false))
            .unwrap_or(false)
        {
            return Err(MonarrError::Database(
                "injected fault prior to KV persistence".into(),
            ));
        }

        // Persist client routing state to KV for restart consistency
        if persist {
            self.db
                .set_kv("clients:default_backend", &json!(compiled_default))
                .await?;
            self.db
                .set_kv("clients:tracker_routes", &json!(cfg.clients.tracker_routes))
                .await?;
        }

        // 8. Plex & companion ecosystem engines
        #[cfg(feature = "plex")]
        {
            self.plex.update_config(cfg);
            if persist {
                let plex_rt = json!({
                    "enabled": cfg.plex.enabled,
                    "url": cfg.plex.url,
                    "machine_id": cfg.plex.machine_id,
                    "sections": cfg.plex.sections,
                    "path_mappings": cfg.plex.path_mappings,
                    "artwork_mode": cfg.plex.artwork_mode,
                    "defer_maintenance_during_streams": cfg.plex.defer_maintenance_during_streams,
                });
                self.db.set_kv("plex:runtime_config", &plex_rt).await?;
            }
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
        {
            self.bazarr.update_config(
                cfg.media.subtitle_languages.clone(),
                cfg.media
                    .opensubtitles_api_key
                    .as_ref()
                    .map(|s| s.expose_secret().to_string()),
            );
            self.bazarr
                .update_subtitles_config(cfg.arr.subtitles.clone());
        }

        // 9. Notifications channels (sync config-declared channels to DB channels when missing/updated)
        // TODO(integrator): add `NotificationsEngine::update_config` in monarr-arr so static settings like `dry_run` also live-reload cleanly.
        #[cfg(feature = "notifications")]
        if persist {
            let existing = self.notifiarr.list_db_channels().await?;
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
                    redacted_payload_mode: None,
                };
                self.notifiarr.upsert_db_channel(input).await?;
            }
        }
        Ok(())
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

    fn validate_offline_sqlite_snapshot_path(raw: &str) -> Result<PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return Err(MonarrError::Parse(
                "snapshot_path must be a non-empty path without control characters".into(),
            ));
        }
        let path = PathBuf::from(trimmed);
        if !path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        {
            return Err(MonarrError::Parse(
                "snapshot_path must be a clean absolute path".into(),
            ));
        }
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| MonarrError::NotFound(format!("offline snapshot not accessible: {e}")))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(MonarrError::Policy(
                "snapshot_path must be a non-symlink regular file".into(),
            ));
        }
        let canon = path.canonicalize().map_err(|e| {
            MonarrError::Policy(format!("failed to canonicalize snapshot_path: {e}"))
        })?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut os = canon.as_os_str().to_os_string();
            os.push(suffix);
            let sidecar = PathBuf::from(os);
            if std::fs::symlink_metadata(&sidecar).is_ok() {
                return Err(MonarrError::Policy(format!(
                    "refusing live SQLite database with active '{suffix}' sidecar; pass a clean detached snapshot"
                )));
            }
        }
        Ok(canon)
    }

    fn open_disposable_shadow_db(
        data_dir: &Path,
        prefix: &str,
        source_instance: &str,
    ) -> Result<monarr_db::rusqlite::Connection> {
        let dir = data_dir.join("transition");
        std::fs::create_dir_all(&dir)?;
        let dir_meta = std::fs::symlink_metadata(&dir)?;
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return Err(MonarrError::Policy(
                "transition staging directory must not be a symlink".into(),
            ));
        }
        let safe_inst = sanitize_slot_id(source_instance);
        let shadow_path = dir.join(format!("{prefix}_{safe_inst}.sqlite"));
        if let Ok(meta) = std::fs::symlink_metadata(&shadow_path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(MonarrError::Policy(
                    "shadow staging database path must not be a symlink".into(),
                ));
            }
        }
        monarr_db::rusqlite::Connection::open(&shadow_path)
            .map_err(|e| MonarrError::Database(format!("open shadow catalog db: {e}")))
    }

    /// Offline read-only Books/Audiobooks snapshot preview & optional idempotent shadow staging
    /// for Readarr, Chaptarr, and Listenarr (`files_moved == 0`).
    pub async fn cp_transition_import_books(&self, req: Value) -> Result<Value> {
        let Some(obj) = req.as_object() else {
            return Err(MonarrError::Parse(
                "transition_import_books payload must be a JSON object".into(),
            ));
        };
        let app_raw = obj
            .get("app")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Parse("missing 'app' (readarr | chaptarr | listenarr)".into())
            })?
            .to_ascii_lowercase();
        let app_kind = match app_raw.as_str() {
            "readarr" => monarr_transition::harvesters::BookHarvesterAppKind::Readarr,
            "chaptarr" => monarr_transition::harvesters::BookHarvesterAppKind::Chaptarr,
            "listenarr" => monarr_transition::harvesters::BookHarvesterAppKind::Listenarr,
            _ => {
                return Err(MonarrError::Parse(format!(
                    "unsupported books app '{app_raw}' (expected readarr, chaptarr, or listenarr)"
                )));
            }
        };
        let snap_raw = obj
            .get("snapshot_path")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'snapshot_path'".into()))?;
        let snapshot_path = Self::validate_offline_sqlite_snapshot_path(snap_raw)?;
        let source_instance = obj
            .get("source_instance")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("{app_raw}-offline"));
        let stage_shadow = obj
            .get("stage_shadow")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if stage_shadow {
            self.ensure_mutations_allowed("transition_import_books")
                .await?;
        }

        let reviewed = obj.get("reviewed_preview_digest").cloned();
        let data_dir = self.config.read().await.general.data_dir.clone();
        let inst_clone = source_instance.clone();
        let (preview, preview_digest, shadow_outcome) =
            tokio::task::spawn_blocking(move || -> Result<_> {
                let preview = monarr_transition::harvesters::book_app_snapshot_preview(
                    app_kind,
                    &snapshot_path,
                    &inst_clone,
                )?;
                let digest = offline_preview_digest(
                    app_kind.as_str(),
                    &snapshot_path,
                    &inst_clone,
                    &preview,
                    reviewed.as_ref(),
                )?;
                let outcome = if stage_shadow {
                    let mut shadow_conn =
                        Self::open_disposable_shadow_db(&data_dir, "shadow_books", &inst_clone)?;
                    Some(
                        monarr_transition::harvesters::stage_edition_preview_to_shadow_catalog(
                            &mut shadow_conn,
                            &preview,
                        )?,
                    )
                } else {
                    None
                };
                Ok((preview, digest, outcome))
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("books snapshot task failed: {e}")))??;

        let summary = json!({
            "app": app_kind.as_str(),
            "source_instance": source_instance,
            "staged": stage_shadow,
            "files_moved": 0,
            "recorded_at_utc": Utc::now().to_rfc3339(),
            "shadow_outcome": shadow_outcome,
        });
        if stage_shadow {
            self.db
                .set_kv("transition.offline_books.last.v1", &summary)
                .await?;
        }
        Ok(json!({
            "app": app_kind.as_str(),
            "source_instance": summary["source_instance"],
            "staged": stage_shadow,
            "files_moved": 0,
            "preview": preview,
            "preview_digest": preview_digest,
            "shadow_outcome": summary["shadow_outcome"],
        }))
    }

    /// Offline read-only Comics/Manga snapshot preview & optional idempotent shadow staging
    /// for Kapowarr, Mylar3, Suwayomi, and Kaizoku (`files_moved == 0`).
    pub async fn cp_transition_import_comics(&self, req: Value) -> Result<Value> {
        let Some(obj) = req.as_object() else {
            return Err(MonarrError::Parse(
                "transition_import_comics payload must be a JSON object".into(),
            ));
        };
        let app_raw = obj
            .get("app")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Parse("missing 'app' (kapowarr | mylar3 | suwayomi | kaizoku)".into())
            })?
            .to_ascii_lowercase();
        if !matches!(
            app_raw.as_str(),
            "kapowarr" | "mylar3" | "suwayomi" | "kaizoku"
        ) {
            return Err(MonarrError::Parse(format!(
                "unsupported comics/manga app '{app_raw}' (expected kapowarr, mylar3, suwayomi, or kaizoku)"
            )));
        }
        let snap_raw = obj
            .get("snapshot_path")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing 'snapshot_path'".into()))?;
        let snapshot_path = Self::validate_offline_sqlite_snapshot_path(snap_raw)?;
        let source_instance = obj
            .get("source_instance")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("{app_raw}-offline"));
        let stage_shadow = obj
            .get("stage_shadow")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if stage_shadow {
            self.ensure_mutations_allowed("transition_import_comics")
                .await?;
        }

        let reviewed = obj.get("reviewed_preview_digest").cloned();
        let data_dir = self.config.read().await.general.data_dir.clone();
        let app_clone = app_raw.clone();
        let inst_clone = source_instance.clone();
        let (extracted, preview, preview_digest, shadow_outcome) =
            tokio::task::spawn_blocking(move || -> Result<_> {
                let extracted = match app_clone.as_str() {
                    "kapowarr" => monarr_transition::harvesters::extract_kapowarr_sqlite(
                        &snapshot_path,
                        &inst_clone,
                    )?,
                    "mylar3" => monarr_transition::harvesters::extract_mylar3_sqlite(
                        &snapshot_path,
                        &inst_clone,
                    )?,
                    "suwayomi" => monarr_transition::harvesters::extract_suwayomi_sqlite(
                        &snapshot_path,
                        &inst_clone,
                    )?,
                    "kaizoku" => monarr_transition::harvesters::extract_kaizoku_sqlite(
                        &snapshot_path,
                        &inst_clone,
                    )?,
                    _ => unreachable!("validated comics app"),
                };
                let snap_input = extracted.to_snapshot_input();
                let preview = match app_clone.as_str() {
                    "kapowarr" | "mylar3" => {
                        monarr_transition::harvesters::import_kapowarr_snapshot(&snap_input)?
                    }
                    "suwayomi" | "kaizoku" => {
                        monarr_transition::harvesters::import_manga_snapshot(&snap_input)?
                    }
                    _ => unreachable!("validated comics app"),
                };
                let digest = offline_preview_digest(
                    &app_clone,
                    &snapshot_path,
                    &inst_clone,
                    &preview,
                    reviewed.as_ref(),
                )?;
                let outcome = if stage_shadow {
                    let mut shadow_conn =
                        Self::open_disposable_shadow_db(&data_dir, "shadow_comics", &inst_clone)?;
                    Some(
                        monarr_transition::harvesters::stage_illustrated_preview_to_shadow_catalog(
                            &mut shadow_conn,
                            &preview,
                        )?,
                    )
                } else {
                    None
                };
                Ok((extracted, preview, digest, outcome))
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("comics snapshot task failed: {e}")))??;

        let summary = json!({
            "app": app_raw,
            "source_instance": source_instance,
            "staged": stage_shadow,
            "files_moved": 0,
            "recorded_at_utc": Utc::now().to_rfc3339(),
            "shadow_outcome": shadow_outcome,
        });
        if stage_shadow {
            self.db
                .set_kv("transition.offline_comics.last.v1", &summary)
                .await?;
        }
        Ok(json!({
            "app": app_raw,
            "source_instance": summary["source_instance"],
            "staged": stage_shadow,
            "files_moved": 0,
            "extracted": extracted,
            "preview": preview,
            "preview_digest": preview_digest,
            "shadow_outcome": summary["shadow_outcome"],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_token_restart_warning_distinguishes_startup_sources() {
        assert!(!web_token_has_startup_override(&None));
        for (raw, expected) in [
            ("", false),
            ("[REDACTED]", false),
            ("${secret:web.auth_token}", false),
            ("${secret:custom.inbound}", true),
            ("startup-value", true),
        ] {
            let token = Some(SecretString::new(raw));
            assert_eq!(web_token_has_startup_override(&token), expected);
        }
    }

    #[test]
    fn offline_preview_is_bound_to_the_selected_backup_and_its_records() {
        let path = Path::new("books.db");
        let preview = json!({"entries":[{"title":"First"}]});
        let digest =
            json!(offline_preview_digest("readarr", path, "main", &preview, None).unwrap());
        let check = |app: &str, path: &Path, label: &str, data: &Value| {
            offline_preview_digest(app, path, label, data, Some(&digest))
        };
        assert!(check("readarr", path, "main", &preview).is_ok());
        assert!(check(
            "readarr",
            path,
            "main",
            &json!({"entries":[{"title":"Second"}]})
        )
        .is_err());
        assert!(check("listenarr", path, "main", &preview).is_err());
        assert!(check("readarr", Path::new("new.db"), "main", &preview).is_err());
        assert!(check("readarr", path, "spare", &preview).is_err());
    }

    use monarr_core::{ModuleState, TransferBackendKind};
    use monarr_kernel::ControlPlane;
    use monarr_transition::{ObservedWriterStatus, WriterRuntimeState};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn cutover_rejects_silently_widened_scope() {
        for dry_run in [true, false] {
            let request = json!({
                "domains": ["movies"], "dry_run": dry_run, "enable_compat_shims": false,
                "generation": 2, "actor": "operator", "intended_owner": "successor",
                "observer_url": "http://127.0.0.1:1234/status"
            });
            let parsed = parse_cutover_request(request.clone()).unwrap();
            assert_eq!(parsed.domains, vec![CutoverDomain::Movies]);
            assert_eq!(parsed.dry_run, dry_run);
            let mut ambiguous = request.clone();
            ambiguous["fence_evidence"] = json!({});
            assert!(parse_cutover_request(ambiguous).is_err());
            for field in ["root", "category", "item_ids", "generation", "domain"] {
                let mut scoped = request.clone();
                scoped[field] = json!("single");
                assert!(parse_cutover_request(scoped).is_err(), "{field}");
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum CutoverFaultStage {
        BeforeFenceJournal,
        AfterFenceJournalBeforeApply,
        AfterReadbackBeforeCommit,
    }

    tokio::task_local! {
        pub(super) static FAIL_BEFORE_KV_PERSISTENCE_ONCE: std::cell::Cell<bool>;
        pub(super) static BEFORE_ROLLBACK_TX_HOOK: Option<std::sync::Arc<(tokio::sync::Notify, tokio::sync::Notify)>>;
        pub(super) static CUTOVER_FAULT_STAGE: std::cell::Cell<Option<CutoverFaultStage>>;
    }

    #[derive(Clone)]
    struct StaticVerifiedHookObserver {
        observer_id: String,
        observer_kind: String,
        apps: Vec<DiscoveredApp>,
        plan_digest: String,
        generation: u64,
    }

    impl StaticVerifiedHookObserver {
        fn build_evidence(&self, now: chrono::DateTime<Utc>) -> FenceEvidenceInput {
            let mut writer_marks = BTreeMap::new();
            let statuses: Vec<ObservedWriterStatus> = self
                .apps
                .iter()
                .map(|app| {
                    let hwm_map = BTreeMap::from([(
                        "series_count".into(),
                        app.metadata
                            .get("db_series_count")
                            .or_else(|| app.metadata.get("db_movies_count"))
                            .cloned()
                            .unwrap_or_else(|| json!(0)),
                    )]);
                    writer_marks.insert(app.id.clone(), json!(&hwm_map));
                    ObservedWriterStatus {
                        writer_id: app.id.clone(),
                        app_id: app.id.clone(),
                        state: WriterRuntimeState::Stopped,
                        cannot_write: true,
                        process_stopped: true,
                        schedule_disabled: true,
                        queue_quiesced: true,
                        pid: None,
                        endpoint: app.url.clone(),
                        high_water_mark: hwm_map,
                        observed_at: now,
                        detail: Some("verified stopped by external test observer".into()),
                    }
                })
                .collect();
            let hwm = ExternalHighWaterMark {
                observed_at: now,
                writer_marks,
                mark_digest: String::new(),
            }
            .with_digest();
            let mut ev = FenceEvidenceInput {
                observer_id: self.observer_id.clone(),
                observer_kind: self.observer_kind.clone(),
                observed_at: now,
                max_age_seconds: Some(300),
                expected_plan_digest: Some(self.plan_digest.clone()),
                expected_generation: Some(self.generation),
                writer_statuses: statuses,
                external_high_water_mark: hwm,
                evidence_digest: String::new(),
            };
            ev.evidence_digest = ev.compute_canonical_digest();
            ev
        }
    }

    #[async_trait::async_trait]
    impl IndependentFenceObserver for StaticVerifiedHookObserver {
        fn observer_id(&self) -> &str {
            &self.observer_id
        }

        async fn observe_former_writers(
            &self,
            _apps: &[DiscoveredApp],
            _session_id: &str,
        ) -> Result<FenceEvidenceInput> {
            Ok(self.build_evidence(Utc::now()))
        }
    }

    async fn verified_cutover_req(rt: &MonarrRuntime, domains: &[&str], actor: &str) -> Value {
        let sess = rt
            .db
            .get_latest_transition_session()
            .await
            .unwrap()
            .unwrap();
        let disc: DiscoveryReport = serde_json::from_value(sess.discovery_json).unwrap();
        let dry = rt
            .transition_cutover(json!({
                "domains": domains,
                "dry_run": true,
                "actor": actor,
            }))
            .await
            .unwrap();
        let plan_digest = dry["writer_fence"]["plan_digest"]
            .as_str()
            .expect("dry-run plan_digest")
            .to_string();
        let generation = dry["writer_fence"]["next_generation"]
            .as_u64()
            .expect("dry-run next_generation");
        let requested_domains: HashSet<String> = domains
            .iter()
            .map(|d| d.trim().to_ascii_lowercase())
            .collect();
        let scoped_apps: Vec<DiscoveredApp> = disc
            .apps
            .into_iter()
            .filter(|app| {
                requested_domains.is_empty()
                    || app
                        .kind
                        .cutover_domain()
                        .is_some_and(|d| requested_domains.contains(d.as_str()))
            })
            .collect();
        let hook = StaticVerifiedHookObserver {
            observer_id: "independent-test-observer".into(),
            observer_kind: "test_supervisor".into(),
            apps: scoped_apps,
            plan_digest,
            generation,
        };
        rt.set_independent_fence_observer(std::sync::Arc::new(hook.clone()));
        let ev = hook.build_evidence(Utc::now());
        json!({
            "domains": domains,
            "dry_run": false,
            "actor": actor,
            "fence_evidence": ev,
        })
    }

    struct TempCleanup(PathBuf);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_monarr_config(dir: &Path) -> MonarrConfig {
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.to_path_buf();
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
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();

        // 1. Status starts Idle + first_boot_recommended
        let st0 = rt.transition_status().await.unwrap();
        assert_eq!(st0["phase"], "idle");
        assert_eq!(st0["first_boot_recommended"], true);

        // A failed refresh cannot create a session, touch the vault or change phase.
        let request = json!({
            "search_roots": [base_tmp.join("apps")],
            "probe_localhost": false,
            "use_default_paths": false
        });
        rt.config.write().await.general.lock_runtime_mutations = true;
        assert!(matches!(
            rt.transition_discover(request.clone()).await,
            Err(MonarrError::Policy(_))
        ));
        let locked = rt.transition_status().await.unwrap();
        assert_eq!(locked["phase"], "idle");
        assert_eq!(locked["vault_secrets_count"], st0["vault_secrets_count"]);
        rt.config.write().await.general.lock_runtime_mutations = false;

        // A scan opened before another administrator started a migration
        // must not replace that migration or its saved credentials.
        assert!(matches!(
            rt.transition_discover(json!({"reviewed_session_id":"different"}))
                .await,
            Err(MonarrError::Policy(_))
        ));
        // 2. Discover seals secrets in vault & never leaks API key in response
        let disc = rt.transition_discover(request).await.unwrap();
        assert_eq!(disc["phase"], "discovered");
        assert!(!disc.to_string().contains("sonarr-fixture-key"));
        rt.config.write().await.general.lock_runtime_mutations = true;
        assert!(matches!(
            rt.transition_parity().await,
            Err(MonarrError::Policy(_))
        ));
        rt.config.write().await.general.lock_runtime_mutations = false;
        {
            let _gate = rt.try_acquire_transition_write_gate("cutover").unwrap();
            assert!(matches!(
                rt.transition_parity().await,
                Err(MonarrError::Policy(_))
            ));
        }
        assert_eq!(rt.transition_status().await.unwrap()["phase"], "discovered");

        assert!(st0["app_kinds"]
            .as_array()
            .unwrap()
            .contains(&json!("dispatcharr")));
        assert!(st0["cutover_domains_available"]
            .as_array()
            .unwrap()
            .contains(&json!("live_tv")));
        assert_eq!(disc["capabilities"][0]["inventory_count"], Value::Null);
        // The HTTP fixture alone has no SQLite inventory. Supply its one-row
        // observed estimate and root in the same format as the DB harvester.
        let mut sess = rt
            .db
            .get_latest_transition_session()
            .await
            .unwrap()
            .unwrap();
        let mut report: DiscoveryReport = serde_json::from_value(sess.discovery_json).unwrap();
        report.apps[0]
            .metadata
            .insert("db_series_count".into(), json!(1));
        report.apps[0].root_folders = vec![media_tv.clone()];
        report.ecosystem.estimated_catalog_items = 1;
        sess.topology_json = serde_json::to_value(analyze_topology(&report)).unwrap();
        sess.discovery_json = serde_json::to_value(report).unwrap();
        sess.plan_json["artifacts"]["stop_commands"] = json!([{"stop_command":"stale command"}]);
        rt.db.upsert_transition_session(&sess).await.unwrap();
        // Outgoing Sonarr `arr_sync` is retired; seed the imported target catalog row matching the source estimate.
        let seeded_at = Utc::now();
        rt.db
            .upsert_catalog_item(&monarr_core::CatalogItem {
                id: "tv-severance".into(),
                kind: MediaKind::Tv,
                title: "Severance".into(),
                year: Some(2022),
                external_id: Some("tvdb:371980".into()),
                monitored: true,
                quality_profile: "default".into(),
                root_path: media_tv.join("Severance"),
                status: "continuing".into(),
                metadata_json: json!({}),
                created_at: seeded_at,
                updated_at: seeded_at,
            })
            .await
            .unwrap();
        assert_eq!(
            rt.transition_status().await.unwrap()["plan"]["artifacts"]["stop_commands"],
            json!([])
        );

        // 3. Shadow sync hydrates secrets, writes optional secret-free TOML, and runs parity
        let gen_toml = data_dir
            .join("transition")
            .join("exports")
            .join("monarr.generated.toml");
        let preview=rt.transition_shadow_sync(json!({"dry_run":true,"reviewed_session_id":disc["session_id"],"write_config_path":gen_toml})).await.unwrap();
        for (session, digest) in [
            (json!("different"), preview["plan_digest"].clone()),
            (disc["session_id"].clone(), json!("stale")),
        ] {
            assert!(matches!(
                rt.transition_shadow_sync(json!({"dry_run":false,"reviewed_session_id":session,
                "reviewed_plan_digest":digest,"write_config_path":gen_toml}))
                    .await,
                Err(MonarrError::Policy(_))
            ));
        }
        assert!(!gen_toml.exists());
        assert_eq!(
            rt.transition_status().await.unwrap()["snapshots"],
            json!([])
        );
        let sh = rt
            .transition_shadow_sync(json!({
                "dry_run": false,
                "reviewed_session_id":disc["session_id"],
                "reviewed_plan_digest":preview["plan_digest"],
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

        // A positive inventory count can change without changing any of the
        // generated patch fields. An old shadow cannot authorize the new set.
        let saved = rt
            .db
            .get_latest_transition_session()
            .await
            .unwrap()
            .unwrap();
        let before = json!(&*rt.config.read().await);
        let before_overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        let mut stale = saved.clone();
        stale.discovery_json["apps"][0]["metadata"]["db_series_count"] = json!(2);
        rt.db.upsert_transition_session(&stale).await.unwrap();
        let err = rt
            .transition_cutover(json!({"domains":["tv"],"dry_run":false}))
            .await
            .unwrap_err();
        if cfg!(all(feature = "media-tv", feature = "web")) {
            assert!(err.to_string().contains("shadow sync again"), "{err}");
        }
        let status = rt.transition_status().await.unwrap();
        assert_ne!(status["phase"], "cutover_ready");
        assert_eq!(status["snapshots"].as_array().unwrap().len(), 1);
        assert_eq!(status["plan"]["artifacts"]["stop_commands"], json!([]));
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            before_overlay
        );
        assert_eq!(json!(&*rt.config.read().await), before);
        rt.db.upsert_transition_session(&saved).await.unwrap();

        // 5. Cutover dry-run leaves dry_run=true, apply flips TV active + creates snapshot
        let dry_cut = rt
            .transition_cutover(json!({ "domains": ["tv"], "dry_run": true }))
            .await
            .unwrap();
        assert_eq!(dry_cut["dry_run"], true);
        assert!(rt.config.read().await.media.tv_automation_dry_run);
        assert_eq!(json!(&*rt.config.read().await), before);
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            before_overlay
        );

        // Unfenced switch while mock Sonarr HTTP server is still active MUST block.
        assert!(rt
            .transition_cutover(json!({ "domains": ["tv"], "dry_run": false }))
            .await
            .is_err());
        let forged_req = verified_cutover_req(&rt, &["tv"], "lifecycle-test").await;
        assert!(
            rt.transition_cutover(forged_req).await.is_err(),
            "must block while former HTTP server still responds to /ping"
        );
        assert_eq!(json!(&*rt.config.read().await), before);
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            before_overlay
        );

        // Stop the former mock Sonarr server and supply verified observer fence evidence.
        server.abort();
        let _ = server.await;
        tokio::task::yield_now().await;

        let fenced_req = verified_cutover_req(&rt, &["tv"], "lifecycle-test").await;
        let live_cut = rt.transition_cutover(fenced_req).await;
        assert_eq!(dry_cut["stop_commands"], json!([]));
        if cfg!(all(feature = "media-tv", feature = "web")) {
            let result = live_cut.unwrap();
            assert_eq!(result["dry_run"], false);
            assert_eq!(result["stop_commands"], json!([]));
            assert_eq!(
                result["writer_fence"]["ownership_state"],
                "successor_active"
            );
            assert_eq!(result["writer_fence"]["actor"], "lifecycle-test");
            assert_eq!(result["writer_fence"]["generation"], 1);
            assert_eq!(result["writer_fence"]["readback"]["modules_matched"], true);
            assert_eq!(result["writer_fence"]["readback"]["routes_matched"], true);
            assert_eq!(result["writer_fence"]["readback"]["overlay_matched"], true);
            assert!(!rt.config.read().await.media.tv_automation_dry_run);
            assert!(rt.config.read().await.web.enable_sonarr_compat);
            let mut expected = before.clone();
            expected["modules"]["media_tv"] = json!(true);
            expected["media"]["tv_automation_enabled"] = json!(true);
            expected["media"]["tv_automation_dry_run"] = json!(false);
            expected["web"]["enable_sonarr_compat"] = json!(true);
            assert_eq!(json!(&*rt.config.read().await), expected);
        } else {
            assert!(live_cut.is_err());
            assert!(rt.config.read().await.media.tv_automation_dry_run);
            assert!(!rt.config.read().await.web.enable_sonarr_compat);
        }

        // 6. Rollback restores safe shadow defaults and verifies readback
        let rb = rt
            .transition_rollback(json!({ "dry_run": false }))
            .await
            .unwrap();
        assert_eq!(rb["dry_run"], false);
        assert_eq!(rb["readback"]["modules_matched"], true);
        assert_eq!(rb["readback"]["routes_matched"], true);
        assert_eq!(rb["readback"]["overlay_matched"], true);
        assert!(rt.config.read().await.media.tv_automation_dry_run);
        assert!(!rt.config.read().await.web.enable_sonarr_compat);
        if cfg!(all(feature = "media-tv", feature = "web")) {
            assert_eq!(json!(&*rt.config.read().await), before);
            assert_eq!(
                rt.db.get_kv("runtime:config_overlay").await.unwrap(),
                before_overlay
            );
        }
    }

    #[tokio::test]
    async fn transition_write_config_path_rejects_traversal_absolute_symlinks_and_non_toml() {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-path-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let cfg = test_monarr_config(&data_dir);
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();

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
            ..Default::default()
        });
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();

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
                    { "key": "web.sonarr_compat_api_key", "value": "SENTINEL-SONARR-7766" },
                    { "key": "web.usenet_compat.api_key", "value": "SENTINEL-QUEUE-5511" }
                ]
            }))
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["sealed_count"], 3);
        // Zero-leakage check
        let serialized = res.to_string();
        assert!(!serialized.contains("SENTINEL-QBIT-9988"));
        assert!(!serialized.contains("SENTINEL-SONARR-7766"));
        assert!(!serialized.contains("SENTINEL-QUEUE-5511"));
        let queue = rt.live_web_cfg.read().await.usenet_compat.clone();
        assert!(!queue.enabled && !queue.writable && queue.categories.is_empty());
        assert_eq!(
            queue.api_key.unwrap().expose_secret(),
            "SENTINEL-QUEUE-5511"
        );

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
    async fn transition_cutover_preflight_progressive_domains_and_true_db_rollback_authenticated_empty_inventory(
    ) {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-rb-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let sonarr_dir = base_tmp.join("apps/sonarr");
        std::fs::create_dir_all(&sonarr_dir).unwrap();
        let tv_root = data_dir.join("managed-tv");
        std::fs::create_dir_all(&tv_root).unwrap();
        {
            // Exercise the read-only Servarr snapshot and COUNT(*) harvester.
            let db = monarr_db::rusqlite::Connection::open(sonarr_dir.join("sonarr.db")).unwrap();
            db.execute_batch(
                "CREATE TABLE Series(Id INTEGER PRIMARY KEY);
                              CREATE TABLE RootFolders(Path TEXT NOT NULL);",
            )
            .unwrap();
            db.execute(
                "INSERT INTO RootFolders VALUES (?1)",
                [tv_root.to_string_lossy()],
            )
            .unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::write(
            sonarr_dir.join("config.xml"),
            format!("<Config><Port>{port}</Port><ApiKey>fixture-rb-key</ApiKey><InstanceName>Sonarr</InstanceName></Config>"),
        )
        .unwrap();
        let (observed, mut series_read) = tokio::sync::mpsc::channel(1);
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            while let Ok((mut socket, _)) = listener.accept().await {
                let observed = observed.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(&mut socket).lines();
                    let Ok(Some(request)) = lines.next_line().await else {
                        return;
                    };
                    let mut authorized = false;
                    while let Ok(Some(header)) = lines.next_line().await {
                        if header.is_empty() {
                            break;
                        }
                        authorized |= header.split_once(':').is_some_and(|(name, value)| {
                            name.eq_ignore_ascii_case("X-Api-Key")
                                && value.trim() == "fixture-rb-key"
                        });
                    }
                    let (status, body) = if !authorized {
                        ("401 Unauthorized", "{}")
                    } else if request.starts_with("GET /api/v3/series ") {
                        let _ = observed.try_send(());
                        ("200 OK", "[]")
                    } else if request.starts_with("GET /api/v3/config/naming ") {
                        ("200 OK", "{}")
                    } else if request.starts_with("GET /api/v3/blocklist") {
                        ("200 OK", r#"{"records":[]}"#)
                    } else {
                        ("200 OK", "[]")
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });

        let mut cfg = test_monarr_config(&data_dir);
        let original_crossseed = cfg.crossseed.enabled_on_complete;
        let original_guardian = cfg.guardian.dry_run;
        let original_racer = cfg.racer.listen_only;
        cfg.media.tv_root = tv_root.clone();
        cfg.media.discovery_roots = vec![data_dir.join("existing-library")];
        cfg.media.tv_automation_dry_run = false;
        cfg.clients.qbittorrent_instances = [("existing-a", false), ("existing-b", true)]
            .into_iter()
            .map(|(id, read_only)| {
                serde_json::from_value(json!({
                    "id":id, "url":"http://127.0.0.1:1", "read_only":read_only
                }))
                .unwrap()
            })
            .collect();
        cfg.clients
            .tracker_routes
            .insert("custom-before.org".into(), TransferBackendKind::Qbittorrent);
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();

        let observed = rt
            .transition_discover(json!({
                "search_roots": [base_tmp.join("apps")],
                "probe_localhost": false,
                "use_default_paths": false,
                "docker_host": format!("unix://{}", base_tmp.join("absent.sock").display())
            }))
            .await
            .unwrap();
        assert!(!observed.to_string().contains("fixture-rb-key"));
        assert_eq!(
            observed["discovery"]["apps"][0]["root_folders"],
            json!([tv_root])
        );
        assert_eq!(observed["discovery"]["unresolved_secrets"], json!([]));
        assert_eq!(observed["capabilities"][0]["inventory_count"], 0);
        assert!(observed["capabilities"][0]["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().is_some_and(|s| s.contains("empty inventory"))));

        // Preflight blocks cutover before shadow sync
        assert!(rt
            .transition_cutover(json!({ "domains": ["tv"], "dry_run": false }))
            .await
            .is_err());

        let original_media = json!(&rt.config.read().await.media);
        let preview = rt.transition_shadow_sync(json!({})).await.unwrap();
        assert_eq!(preview["dry_run"], true);
        for malformed in [json!(null), json!("false"), json!(0)] {
            assert!(matches!(
                rt.transition_shadow_sync(json!({ "dry_run": malformed }))
                    .await,
                Err(MonarrError::Parse(_))
            ));
        }
        for unscoped in [
            json!({"dry_run": false}),
            json!({"dry_run": false, "domains": []}),
        ] {
            let error = rt.transition_cutover(unscoped).await.unwrap_err();
            assert!(error
                .to_string()
                .contains("explicit, nonempty list of domains"));
        }
        let before_sync = rt.transition_status().await.unwrap();
        assert_eq!(before_sync["phase"], "discovered");
        assert_eq!(before_sync["snapshots"], json!([]));
        assert_eq!(json!(&rt.config.read().await.media), original_media);
        let shadow = rt
            .transition_shadow_sync(json!({ "dry_run": true }))
            .await
            .unwrap();
        assert_eq!(preview, shadow);
        assert!(shadow["shadow_config_patch"].get("clients").is_none());
        assert!(shadow["shadow_config_patch"].get("media").is_none());
        let synced = rt
            .transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();
        if cfg!(feature = "media-tv") {
            let sources = synced["library_sync"]["arr_sources"]
                .as_array()
                .expect("arr_sources array");
            assert!(
                sources.is_empty(),
                "retired outgoing Sonarr arr_sync must remain absent during shadow sync: {:?}",
                synced["library_sync"]
            );
            assert!(
                series_read.try_recv().is_err(),
                "retired outgoing Sonarr arr_sync must not poll live Sonarr HTTP API"
            );
        }
        server.abort();
        assert_eq!(json!(&rt.config.read().await.media), original_media);
        // The unmodified shadow of an authenticated source is insufficient.
        let blocked = rt
            .transition_cutover(json!({"domains":["tv"],"dry_run":true}))
            .await
            .unwrap();
        assert_eq!(blocked["stop_commands"], json!([]));
        assert_eq!(blocked["enabled_modules"], json!([]));
        assert!(rt
            .transition_cutover(json!({"domains":["tv"],"dry_run":false}))
            .await
            .is_err());
        assert_eq!(json!(&rt.config.read().await.media), original_media);

        let flags = rt
            .config
            .read()
            .await
            .clients
            .qbittorrent_instances
            .iter()
            .map(|q| q.read_only)
            .collect::<Vec<_>>();
        assert_eq!(flags, [false, true]);
        // Simulate stale legacy advice without editing the harvested inventory.
        // Reopening must suppress its advice and reject all live changes.
        let mut saved = rt
            .db
            .get_latest_transition_session()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.discovery_json["apps"][0]["metadata"]["db_series_count"],
            0
        );
        saved.plan_json["artifacts"]["stop_commands"] = json!([{"stop_command":"stale"}]);
        saved.phase = "cutover_ready".into();
        rt.db.upsert_transition_session(&saved).await.unwrap();
        rt.shutdown(std::time::Duration::from_secs(5)).await;
        drop(rt);
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
        let status = rt.transition_status().await.unwrap();
        assert_eq!(status["capabilities"][0]["inventory_count"], 0);
        assert_ne!(status["phase"], "cutover_ready");
        assert_eq!(status["plan"]["artifacts"]["stop_commands"], json!([]));
        assert_eq!(status["plan"]["artifacts"]["caddy_snippet"], "");
        let before = json!(&*rt.config.read().await);
        let overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        assert_eq!(before["media"], original_media);
        // The source has credentials and no inventory. Neither a missing
        // estimate nor explicitly requesting a missing domain can enable writes.
        for domains in [
            json!(["tv"]),
            json!(["cross_seed", "compat_shims"]),
            json!(["transfers"]),
        ] {
            let dry = rt
                .transition_cutover(json!({"domains":domains,"dry_run":true}))
                .await
                .unwrap();
            assert_eq!(dry["stop_commands"], json!([]));
            assert_eq!(dry["enabled_modules"], json!([]));
            assert!(rt
                .transition_cutover(json!({"domains":domains,"dry_run":false}))
                .await
                .is_err());
            assert_eq!(json!(&*rt.config.read().await), before);
            assert_eq!(
                rt.db.get_kv("runtime:config_overlay").await.unwrap(),
                overlay
            );
        }
        // Simulate extra settings written after the pre-shadow checkpoint.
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
        assert!(doms.is_empty());
        assert!(!rt.live_web_cfg.read().await.enable_sonarr_compat);
        assert_eq!(
            rt.config.read().await.crossseed.enabled_on_complete,
            original_crossseed
        );
        assert_eq!(status_mid["snapshots"].as_array().unwrap().len(), 1);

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
        assert_eq!(
            rt.config.read().await.crossseed.enabled_on_complete,
            original_crossseed
        );
        assert_eq!(rt.config.read().await.guardian.dry_run, original_guardian);
        assert_eq!(rt.config.read().await.racer.listen_only, original_racer);
        let flags = rt
            .config
            .read()
            .await
            .clients
            .qbittorrent_instances
            .iter()
            .map(|q| q.read_only)
            .collect::<Vec<_>>();
        assert_eq!(flags, [false, true]);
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

    #[tokio::test]
    async fn transition_missing_backup_or_restore_error_cannot_report_success() {
        let dir = std::env::temp_dir().join(format!("monarr-backup-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let _cleanup = TempCleanup(dir.clone());
        let rt = MonarrRuntime::build(test_monarr_config(&dir))
            .await
            .unwrap();
        rt.transition_discover(json!({"search_roots":[dir.join("empty")], "probe_localhost":false, "use_default_paths":false})).await.unwrap();
        let backups = dir.join("backups");
        if backups.is_dir() {
            std::fs::remove_dir(&backups).unwrap();
        }
        std::fs::write(&backups, "blocked").unwrap();
        let before = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        assert!(rt
            .transition_shadow_sync(json!({"dry_run":false}))
            .await
            .is_err());
        assert_eq!(
            rt.transition_status().await.unwrap()["snapshots"],
            json!([])
        );
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            before
        );
        std::fs::remove_file(&backups).unwrap();
        let sh = rt
            .transition_shadow_sync(json!({"dry_run":false}))
            .await
            .unwrap();
        let id = sh["snapshot_id"].as_str().unwrap();
        let snap = rt.db.get_transition_snapshot(id).await.unwrap().unwrap();
        let path = snap.db_backup_path.unwrap();
        rt.db.with_conn(|conn| conn.execute_batch(
            "CREATE TRIGGER fail_restore BEFORE INSERT ON kv_settings WHEN new.key='runtime:config_overlay' BEGIN SELECT RAISE(ABORT, 'restore denied'); END;"
        ).map_err(|e| MonarrError::Database(e.to_string()))).await.unwrap();
        let err = rt
            .transition_rollback(json!({"dry_run":false}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("restore denied"), "{err}");
        assert_eq!(
            rt.transition_status().await.unwrap()["phase"],
            "shadow_synced"
        );
        std::fs::remove_file(path).unwrap();
        assert!(rt
            .transition_rollback(json!({"dry_run":true}))
            .await
            .is_err());
    }

    /// A stored secret the active vault key cannot open blocks rollback in
    /// dry run and apply, before any config, overlay, module or session
    /// edit. Without a stored row the same slot stays optional.
    #[tokio::test]
    async fn transition_rollback_rejects_unreadable_required_vault_secret() {
        let dir = std::env::temp_dir().join(format!("monarr-tx-vault-bad-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let _cleanup = TempCleanup(dir.clone());
        let rt = MonarrRuntime::build(test_monarr_config(&dir))
            .await
            .unwrap();
        rt.transition_discover(json!({"search_roots":[dir.join("empty")], "probe_localhost":false, "use_default_paths":false})).await.unwrap();
        rt.transition_shadow_sync(json!({"dry_run":false}))
            .await
            .unwrap();

        // Sealed under another master key, so the live vault cannot open it.
        let foreign = SecretVault::from_raw_key([0x5a; 32]);
        let (ct, nonce) = foreign
            .seal("plex.token", "WRONG-KEY-SENTINEL-9911")
            .unwrap();
        rt.db
            .upsert_vault_secret("plex.token", &ct, &nonce, "Plex", "WRON...9911")
            .await
            .unwrap();

        let module_states = || {
            ModuleId::ALL
                .iter()
                .map(|&id| rt.registry.is_enabled_sync(id))
                .collect::<Vec<bool>>()
        };
        let cfg_before = json!(&*rt.config.read().await);
        let overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        let status = rt.transition_status().await.unwrap();
        let modules = module_states();
        for dry_run in [true, false] {
            let err = rt
                .transition_rollback(json!({ "dry_run": dry_run }))
                .await
                .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("plex.token"), "{msg}");
            assert!(!msg.contains("WRONG-KEY-SENTINEL"), "{msg}");
            assert_eq!(json!(&*rt.config.read().await), cfg_before);
            assert_eq!(
                rt.db.get_kv("runtime:config_overlay").await.unwrap(),
                overlay
            );
            let now = rt.transition_status().await.unwrap();
            assert_eq!(now["phase"], status["phase"]);
            assert_eq!(now["snapshots"], status["snapshots"]);
            assert_eq!(module_states(), modules);
        }

        assert!(rt.db.delete_vault_secret("plex.token").await.unwrap());
        rt.transition_rollback(json!({ "dry_run": true }))
            .await
            .unwrap();
    }

    /// Rollback moves Usenet transfer routes together with the module and
    /// rejects an impossible Web disable before touching live state.
    #[cfg(feature = "usenet")]
    #[tokio::test]
    async fn transition_rollback_reconciles_usenet_routes_and_preflights_web_disable() {
        let dir = std::env::temp_dir().join(format!("monarr-tx-modules-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let _cleanup = TempCleanup(dir.clone());
        let mut cfg = test_monarr_config(&dir);
        cfg.modules.set_enabled(ModuleId::Usenet, true);
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
        let usenet = TransferBackendKind::Usenet;
        assert!(rt.registry.is_enabled_sync(ModuleId::Usenet));
        assert!(rt.transfers.registered_kinds().await.contains(&usenet));

        rt.transition_discover(json!({"search_roots":[dir.join("empty")], "probe_localhost":false, "use_default_paths":false})).await.unwrap();
        let on_id = rt
            .transition_shadow_sync(json!({"dry_run":false}))
            .await
            .unwrap()["snapshot_id"]
            .as_str()
            .unwrap()
            .to_string();
        let session_id = rt
            .db
            .get_latest_transition_session()
            .await
            .unwrap()
            .unwrap()
            .id;
        rt.apply_module_toggle(ModuleId::Usenet, false)
            .await
            .unwrap();
        let off_id = rt
            .capture_transition_snapshot(&session_id, "pre-cutover")
            .await
            .unwrap();

        // Disable path. The backend itself must leave the router, so a later
        // registry flip cannot resurrect a route that rollback handed back.
        rt.apply_module_toggle(ModuleId::Usenet, true)
            .await
            .unwrap();
        assert!(rt.transfers.registered_kinds().await.contains(&usenet));
        rt.transition_rollback(json!({"dry_run":false,"snapshot_id":off_id}))
            .await
            .unwrap();
        assert!(!rt.registry.is_enabled_sync(ModuleId::Usenet));
        assert!(!rt.config.read().await.modules.is_enabled(ModuleId::Usenet));
        assert_eq!(rt.transfers.unregister_backend_kind(usenet).await, 0);

        // Enable path. Restoring the module must also restore its route.
        rt.transition_rollback(json!({"dry_run":false,"snapshot_id":on_id}))
            .await
            .unwrap();
        assert!(rt.registry.is_enabled_sync(ModuleId::Usenet));
        assert!(rt.config.read().await.modules.is_enabled(ModuleId::Usenet));
        assert!(rt.transfers.registered_kinds().await.contains(&usenet));

        // Web cannot be disabled at runtime. A snapshot that asks for it must
        // fail in preflight, in dry run and apply, before any module, config,
        // overlay or session edit.
        if rt.registry.is_enabled_sync(ModuleId::Web) {
            rt.config
                .write()
                .await
                .modules
                .set_enabled(ModuleId::Web, false);
            let web_off = rt.capture_transition_snapshot(&session_id, "web-off").await;
            rt.config
                .write()
                .await
                .modules
                .set_enabled(ModuleId::Web, true);
            let web_off = web_off.unwrap();
            rt.apply_module_toggle(ModuleId::Usenet, false)
                .await
                .unwrap();
            let before = json!(&*rt.config.read().await);
            let overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
            let phase = rt.transition_status().await.unwrap()["phase"].clone();
            for dry_run in [true, false] {
                let err = rt
                    .transition_rollback(json!({"dry_run":dry_run,"snapshot_id":web_off}))
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains("Web module"), "{err}");
                assert_eq!(json!(&*rt.config.read().await), before);
                assert_eq!(
                    rt.db.get_kv("runtime:config_overlay").await.unwrap(),
                    overlay
                );
                assert_eq!(rt.transition_status().await.unwrap()["phase"], phase);
                assert!(rt.registry.is_enabled_sync(ModuleId::Web));
                assert!(!rt.registry.is_enabled_sync(ModuleId::Usenet));
            }
        }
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
            if matches!(
                spec.key,
                "web.auth_token"
                    | "mcp.auth_token"
                    | "swarm.node_ed25519_pkcs8"
                    | "swarm.billing_token"
                    | "swarm.capmail_token"
                    | "swarm.voucher_blinding_seed"
                    | "swarm.renewal_source"
                    | "swarm.standing_lease"
                    | "swarm.epoch_psk"
            ) {
                assert!(
                    !is_allowed_transition_secret_key(spec.key),
                    "auth/custody token '{}' must be blocked",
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
            "clients.transmission.west.password",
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
            "usenet.archive.password",
            "usenet.archive.example.org.password",
            "plex.token",
            "plex.secondary_token",
            "jellyfin.api_key",
            "qbit.password",
            "media.opensubtitles_api_key",
            "media.tmdb_api_key",
            "web.sonarr_compat_api_key",
            "web.radarr_compat_api_key",
            "web.usenet_compat.api_key",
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
            "web.usenet_compat.api_key.extra",
            "web.usenet_compat.password",
            "usenet.archive.0123456789abcdef0123456789abcdef01234567",
            "usenet.Archive.0123456789abcdef0123456789abcdef01234567",
            "usenet.archive.invalid",
            "usenet.archive.",
            "WEB.usenet_compat.api_key",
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
        let cfg =
            MonarrConfig::load_from_path(&cfg_path).expect("Dockerfile bootstrap TOML parses");
        assert_eq!(cfg.web.bind_addr, "0.0.0.0:9797");
        assert!(cfg.web.allow_unauthenticated_non_loopback);

        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();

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
        assert_eq!(artifacts["caddy_snippet"], "");
        let mut sess = rt
            .db
            .get_latest_transition_session()
            .await
            .unwrap()
            .unwrap();
        let mut report: DiscoveryReport = serde_json::from_value(sess.discovery_json).unwrap();
        report.apps[0]
            .metadata
            .insert("db_series_count".into(), json!(1));
        report.apps[0].root_folders = vec![data_dir.clone()];
        sess.topology_json = json!(analyze_topology(&report));
        sess.discovery_json = json!(report);
        rt.db.upsert_transition_session(&sess).await.unwrap();
        let artifacts = rt.transition_artifacts().await.unwrap();
        if cfg!(all(feature = "media-tv", feature = "web")) {
            assert!(artifacts["caddy_snippet"]
                .as_str()
                .unwrap()
                .contains("127.0.0.1:9797"));
        } else {
            assert_eq!(artifacts["caddy_snippet"], "");
        }
        assert!(artifacts["monarr_toml"]
            .as_str()
            .unwrap()
            .contains("bind_addr = \"0.0.0.0:9797\""));
    }

    #[cfg(unix)]
    #[test]
    fn o_nofollow_matches_platform_rustix_constant() {
        assert_eq!(
            libc_o_nofollow(),
            rustix::fs::OFlags::NOFOLLOW.bits() as i32
        );
        assert_ne!(libc_o_nofollow(), 0);
    }

    #[test]
    fn is_empty_secret_treats_vault_templates_and_redacted_markers_as_empty() {
        assert!(is_empty_secret(&SecretString::new("")));
        assert!(is_empty_secret(&SecretString::new("   ")));
        assert!(is_empty_secret(&SecretString::new("[REDACTED]")));
        assert!(is_empty_secret(&SecretString::new("VAULT:qbit.api_key")));
        assert!(is_empty_secret(&SecretString::new(
            "${secret:clients.qbittorrent.primary.api_key}"
        )));
        assert!(!is_empty_secret(&SecretString::new(
            "qbt_ABCDEFGHJKLMNPQRSTUVWXYZ2345"
        )));
    }

    fn assert_secret_eq(actual: &str, expected: &str, label: &str) {
        let a = actual.as_bytes();
        let b = expected.as_bytes();
        let diff = a
            .iter()
            .zip(b.iter())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y));
        assert!(
            a.len() == b.len() && diff == 0,
            "secret mismatch for {label}"
        );
    }

    async fn capture_module_states(rt: &MonarrRuntime) -> Vec<(ModuleId, bool, ModuleState)> {
        rt.registry
            .list()
            .await
            .into_iter()
            .map(|m| (m.id, m.enabled, m.state))
            .collect()
    }

    struct P18aOfflineFixture {
        base_tmp: PathBuf,
        _cleanup: TempCleanup,
        data_dir: PathBuf,
        tv_root: PathBuf,
        sonarr_dir: PathBuf,
        config_xml_bytes: Vec<u8>,
        sonarr_db_bytes: Vec<u8>,
        cfg: MonarrConfig,
        pending_job_id: String,
        pending_hash: &'static str,
    }

    async fn setup_p18a_offline_fixture(
        prefix: &str,
        media_tv_enabled: bool,
    ) -> (P18aOfflineFixture, std::sync::Arc<MonarrRuntime>) {
        let base_tmp = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let tv_root = data_dir.join("managed-tv");
        std::fs::create_dir_all(&tv_root).unwrap();

        // Offline synthetic Sonarr fixture with 1 series row and root folder.
        let sonarr_dir = base_tmp.join("apps/sonarr");
        std::fs::create_dir_all(&sonarr_dir).unwrap();
        {
            let db = monarr_db::rusqlite::Connection::open(sonarr_dir.join("sonarr.db")).unwrap();
            db.execute_batch(
                "CREATE TABLE Series(Id INTEGER PRIMARY KEY);
                 INSERT INTO Series VALUES (1);
                 CREATE TABLE RootFolders(Path TEXT NOT NULL);",
            )
            .unwrap();
            db.execute(
                "INSERT INTO RootFolders VALUES (?1)",
                [tv_root.to_string_lossy()],
            )
            .unwrap();
        }
        std::fs::write(
            sonarr_dir.join("config.xml"),
            "<Config><Port>18989</Port><ApiKey>offline-sonarr-key</ApiKey><InstanceName>Sonarr</InstanceName></Config>",
        )
        .unwrap();
        let config_xml_bytes = std::fs::read(sonarr_dir.join("config.xml")).unwrap();
        let sonarr_db_bytes = std::fs::read(sonarr_dir.join("sonarr.db")).unwrap();

        // Disposable profile with disabled module (Usenet) and two same-kind route identities.
        let mut cfg = test_monarr_config(&data_dir);
        cfg.modules.set_enabled(ModuleId::Usenet, false);
        cfg.modules.set_enabled(ModuleId::MediaTv, media_tv_enabled);
        cfg.media.tv_root = tv_root.clone();
        cfg.clients.default_backend = TransferBackendKind::Qbittorrent;
        cfg.clients.qbittorrent_instances = [
            ("route-qbit-a", "http://127.0.0.1:18081", false),
            ("route-qbit-b", "http://127.0.0.1:18082", true),
        ]
        .into_iter()
        .map(|(id, url, read_only)| {
            serde_json::from_value(json!({
                "id": id,
                "url": url,
                "username": format!("user-{id}"),
                "password": "[REDACTED]",
                "read_only": read_only
            }))
            .unwrap()
        })
        .collect();
        cfg.clients.tracker_routes.insert(
            "alpha-tracker.example".into(),
            TransferBackendKind::Qbittorrent,
        );
        cfg.clients.tracker_routes.insert(
            "beta-tracker.example".into(),
            TransferBackendKind::Qbittorrent,
        );

        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
        assert!(!rt.registry.is_enabled_sync(ModuleId::Usenet));
        assert!(!rt.config.read().await.modules.is_enabled(ModuleId::Usenet));

        rt.transition_submit_secrets(json!({
            "secrets": [
                { "key": "clients.qbittorrent.route-qbit-a.password", "value": "SENTINEL-QBIT-A-PW" },
                { "key": "clients.qbittorrent.route-qbit-b.password", "value": "SENTINEL-QBIT-B-PW" }
            ]
        }))
        .await
        .unwrap();

        // Pending job on one of the configured route identities.
        let pending_hash = "0123456789abcdef0123456789abcdef01234567";
        let pending_job = rt
            .db
            .reserve_manual_torrent(
                TransferBackendKind::Qbittorrent,
                "route-qbit-a",
                Some("tv".into()),
                pending_hash,
            )
            .await
            .unwrap();

        // Populate the target TV catalog item matching the offline synthetic Sonarr source (1 series).
        let now = Utc::now();
        rt.db
            .upsert_catalog_item(&monarr_core::CatalogItem {
                id: "tv-1".into(),
                kind: MediaKind::Tv,
                title: "Offline Series".into(),
                year: Some(2024),
                external_id: Some("tvdb:1".into()),
                monitored: true,
                quality_profile: "default".into(),
                root_path: tv_root.join("Offline Series"),
                status: "continuing".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        let disc = rt
            .transition_discover(json!({
                "search_roots": [base_tmp.join("apps")],
                "probe_localhost": false,
                "use_default_paths": false,
                "docker_host": format!("unix://{}", base_tmp.join("absent.sock").display())
            }))
            .await
            .unwrap();
        assert_eq!(disc["phase"], "discovered");
        assert!(!disc.to_string().contains("offline-sonarr-key"));

        let sh = rt
            .transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();
        assert_eq!(sh["phase"], "shadow_synced");
        rt.transition_parity().await.unwrap();

        (
            P18aOfflineFixture {
                base_tmp,
                _cleanup,
                data_dir,
                tv_root,
                sonarr_dir,
                config_xml_bytes,
                sonarr_db_bytes,
                cfg,
                pending_job_id: pending_job.job_id,
                pending_hash,
            },
            rt,
        )
    }

    struct CapturedTransitionState {
        cfg: Value,
        overlay: Option<Value>,
        tracker_routes_kv: Option<Value>,
        default_backend_kv: Option<Value>,
        plex_runtime_kv: Option<Value>,
        modules: Vec<bool>,
        module_states: Vec<(ModuleId, bool, ModuleState)>,
        vault_keys: Vec<String>,
        tv_automation_dry_run: bool,
        sonarr_compat: bool,
    }

    impl CapturedTransitionState {
        async fn capture(rt: &MonarrRuntime) -> Self {
            let (cfg, tv_automation_dry_run, sonarr_compat) = {
                let guard = rt.config.read().await;
                (
                    json!(&*guard),
                    guard.media.tv_automation_dry_run,
                    guard.web.enable_sonarr_compat,
                )
            };
            let overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
            let tracker_routes_kv = rt.db.get_kv("clients:tracker_routes").await.unwrap();
            let default_backend_kv = rt.db.get_kv("clients:default_backend").await.unwrap();
            let plex_runtime_kv = rt.db.get_kv("plex:runtime_config").await.unwrap();
            let modules = ModuleId::ALL
                .iter()
                .map(|&id| rt.registry.is_enabled_sync(id))
                .collect();
            let module_states = capture_module_states(rt).await;
            let mut vault_keys: Vec<String> = rt
                .db
                .list_vault_secrets_meta()
                .await
                .unwrap()
                .into_iter()
                .map(|m| m.key)
                .collect();
            vault_keys.sort();
            Self {
                cfg,
                overlay,
                tracker_routes_kv,
                default_backend_kv,
                plex_runtime_kv,
                modules,
                module_states,
                vault_keys,
                tv_automation_dry_run,
                sonarr_compat,
            }
        }
    }

    async fn assert_offline_invariants(
        rt: &MonarrRuntime,
        fixture: &P18aOfflineFixture,
        expected: &CapturedTransitionState,
        expected_phase: Option<&str>,
        expect_not_cut_over: bool,
        check_running_states: bool,
    ) {
        let status = rt.transition_status().await.unwrap();
        assert_eq!(
            rt.db.get_kv("clients:tracker_routes").await.unwrap(),
            expected.tracker_routes_kv
        );
        assert_eq!(
            rt.db.get_kv("clients:default_backend").await.unwrap(),
            expected.default_backend_kv
        );
        assert_eq!(
            rt.db.get_kv("plex:runtime_config").await.unwrap(),
            expected.plex_runtime_kv
        );
        if let Some(phase) = expected_phase {
            assert_eq!(status["phase"], phase);
        } else if expect_not_cut_over {
            assert_ne!(status["phase"], "cut_over");
        } else {
            assert_eq!(status["phase"], "rolled_back");
        }
        assert_eq!(json!(&*rt.config.read().await), expected.cfg);
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            expected.overlay
        );
        assert_eq!(
            ModuleId::ALL
                .iter()
                .map(|&id| rt.registry.is_enabled_sync(id))
                .collect::<Vec<bool>>()
                .as_slice(),
            expected.modules.as_slice()
        );
        assert!(!rt.registry.is_enabled_sync(ModuleId::Usenet));
        let actual_states = capture_module_states(rt).await;
        if check_running_states {
            assert_eq!(actual_states, expected.module_states);
        } else {
            assert_eq!(
                actual_states
                    .iter()
                    .map(|(id, enabled, _)| (*id, *enabled))
                    .collect::<Vec<_>>(),
                expected
                    .module_states
                    .iter()
                    .map(|(id, enabled, _)| (*id, *enabled))
                    .collect::<Vec<_>>()
            );
            for (id, enabled, state) in &actual_states {
                if !enabled {
                    assert_eq!(*state, ModuleState::Disabled, "module {id:?}");
                }
            }
        }
        assert!(actual_states.iter().any(|(id, enabled, state)| {
            *id == ModuleId::Usenet && !*enabled && *state == ModuleState::Disabled
        }));

        let cfg_guard = rt.config.read().await;
        assert!(!cfg_guard.modules.is_enabled(ModuleId::Usenet));
        if !expect_not_cut_over {
            assert_eq!(
                rt.db.get_kv("clients:tracker_routes").await.unwrap(),
                Some(json!(cfg_guard.clients.tracker_routes))
            );
            assert_eq!(
                rt.db.get_kv("clients:default_backend").await.unwrap(),
                Some(json!(cfg_guard.clients.default_backend))
            );
            #[cfg(feature = "plex")]
            assert_eq!(
                rt.db.get_kv("plex:runtime_config").await.unwrap(),
                Some(json!({
                    "enabled": cfg_guard.plex.enabled,
                    "url": cfg_guard.plex.url,
                    "machine_id": cfg_guard.plex.machine_id,
                    "sections": cfg_guard.plex.sections,
                    "path_mappings": cfg_guard.plex.path_mappings,
                    "artwork_mode": cfg_guard.plex.artwork_mode,
                    "defer_maintenance_during_streams": cfg_guard.plex.defer_maintenance_during_streams,
                }))
            );
            #[cfg(not(feature = "plex"))]
            assert_eq!(rt.db.get_kv("plex:runtime_config").await.unwrap(), None);
        }
        assert_eq!(cfg_guard.media.tv_root, fixture.tv_root);
        assert_eq!(
            cfg_guard.media.tv_automation_dry_run,
            expected.tv_automation_dry_run
        );
        assert_eq!(cfg_guard.web.enable_sonarr_compat, expected.sonarr_compat);
        assert_eq!(
            cfg_guard.clients.default_backend,
            TransferBackendKind::Qbittorrent
        );
        assert_eq!(
            cfg_guard
                .clients
                .tracker_routes
                .get("alpha-tracker.example"),
            Some(&TransferBackendKind::Qbittorrent)
        );
        assert_eq!(
            cfg_guard.clients.tracker_routes.get("beta-tracker.example"),
            Some(&TransferBackendKind::Qbittorrent)
        );
        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        {
            let (snap_default, snap_routes) = rt.transfers.routing_snapshot();
            assert_eq!(snap_default, TransferBackendKind::Qbittorrent);
            assert_eq!(snap_routes, cfg_guard.clients.tracker_routes);
        }
        #[cfg(feature = "bt-external")]
        if rt.registry.is_enabled_sync(ModuleId::BtExternal) {
            use monarr_core::TransferBackend;
            let backends = rt.transfers.qbit_backends().await;
            let mut actual_qbit: Vec<(String, bool)> = Vec::with_capacity(backends.len());
            for qb in &backends {
                actual_qbit.push((qb.instance_id().to_string(), qb.snapshot().await.read_only));
            }
            assert_eq!(
                actual_qbit,
                vec![
                    ("route-qbit-a".to_string(), false),
                    ("route-qbit-b".to_string(), true),
                ]
            );
        }
        assert_eq!(cfg_guard.clients.qbittorrent_instances.len(), 2);
        assert_eq!(
            cfg_guard.clients.qbittorrent_instances[0].effective_instance_id(),
            "route-qbit-a"
        );
        assert_eq!(
            cfg_guard.clients.qbittorrent_instances[0].url,
            "http://127.0.0.1:18081"
        );
        assert!(!cfg_guard.clients.qbittorrent_instances[0].read_only);
        assert_secret_eq(
            cfg_guard.clients.qbittorrent_instances[0]
                .password
                .expose_secret(),
            "SENTINEL-QBIT-A-PW",
            "config.qbittorrent_instances[0].password",
        );
        assert_eq!(
            cfg_guard.clients.qbittorrent_instances[1].effective_instance_id(),
            "route-qbit-b"
        );
        assert_eq!(
            cfg_guard.clients.qbittorrent_instances[1].url,
            "http://127.0.0.1:18082"
        );
        assert!(cfg_guard.clients.qbittorrent_instances[1].read_only);
        assert_secret_eq(
            cfg_guard.clients.qbittorrent_instances[1]
                .password
                .expose_secret(),
            "SENTINEL-QBIT-B-PW",
            "config.qbittorrent_instances[1].password",
        );
        drop(cfg_guard);

        let attempts = rt.db.pending_torrent_attempts().await.unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].job_id, fixture.pending_job_id);
        assert_eq!(attempts[0].instance_id, "route-qbit-a");
        assert_eq!(attempts[0].info_hash, fixture.pending_hash);

        let mut vault_keys: Vec<String> = rt
            .db
            .list_vault_secrets_meta()
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.key)
            .collect();
        vault_keys.sort();
        assert_eq!(vault_keys.as_slice(), expected.vault_keys.as_slice());
        for (slot, expected_secret) in [
            (
                "clients.qbittorrent.route-qbit-a.password",
                "SENTINEL-QBIT-A-PW",
            ),
            (
                "clients.qbittorrent.route-qbit-b.password",
                "SENTINEL-QBIT-B-PW",
            ),
            ("web.sonarr_compat_api_key", "offline-sonarr-key"),
        ] {
            let blob = rt.db.get_vault_secret_blob(slot).await.unwrap().unwrap();
            let opened = rt.vault.open(slot, &blob.ciphertext, &blob.nonce).unwrap();
            assert_secret_eq(opened.expose_secret(), expected_secret, slot);
        }

        assert_eq!(
            std::fs::read(fixture.sonarr_dir.join("config.xml")).unwrap(),
            fixture.config_xml_bytes
        );
        assert_eq!(
            std::fs::read(fixture.sonarr_dir.join("sonarr.db")).unwrap(),
            fixture.sonarr_db_bytes
        );
    }

    #[tokio::test]
    async fn transition_offline_failed_cutover_and_rollback_preserve_disabled_module_routes_pending_job_and_vault(
    ) {
        let (fixture, rt) = setup_p18a_offline_fixture("monarr-tx-p18a", true).await;

        let module_states = || {
            ModuleId::ALL
                .iter()
                .map(|&id| rt.registry.is_enabled_sync(id))
                .collect::<Vec<bool>>()
        };

        // Fail-closed credentials: unreadable vault secret blocks cutover without writes,
        // while an independent pre-shadow snapshot that does not reference it remains valid.
        let foreign = SecretVault::from_raw_key([0x5a; 32]);
        let (bad_ct, bad_nonce) = foreign
            .seal("web.sonarr_compat_api_key", "FOREIGN-SONARR-KEY")
            .unwrap();
        rt.db
            .upsert_vault_secret(
                "web.sonarr_compat_api_key",
                &bad_ct,
                &bad_nonce,
                "Sonarr",
                "FORE...KEY",
            )
            .await
            .unwrap();
        let before_bad_cfg = json!(&*rt.config.read().await);
        let before_bad_overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        let bad_cut_req = verified_cutover_req(&rt, &["tv"], "p18a-bad-cred").await;
        let bad_cut_err = rt.transition_cutover(bad_cut_req).await.unwrap_err();
        if cfg!(all(feature = "media-tv", feature = "web")) {
            let msg = bad_cut_err.to_string();
            assert!(msg.contains("Missing or unreadable credentials"), "{msg}");
        }
        let rb_independent = rt
            .transition_rollback(json!({ "dry_run": true }))
            .await
            .unwrap();
        assert_eq!(rb_independent["dry_run"], true);
        assert_eq!(json!(&*rt.config.read().await), before_bad_cfg);
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            before_bad_overlay
        );

        // Restore valid Sonarr credential via transition_submit_secrets.
        rt.transition_submit_secrets(json!({
            "secrets": [
                { "key": "web.sonarr_compat_api_key", "value": "offline-sonarr-key" }
            ]
        }))
        .await
        .unwrap();

        // Exercise wrong key on a slot required by the exact pre-shadow rollback artifact:
        // both dry-run and apply must refuse without mutating state, then recover once restored.
        let (bad_qbit_ct, bad_qbit_nonce) = foreign
            .seal(
                "clients.qbittorrent.route-qbit-a.password",
                "FOREIGN-QBIT-A-PW",
            )
            .unwrap();
        rt.db
            .upsert_vault_secret(
                "clients.qbittorrent.route-qbit-a.password",
                &bad_qbit_ct,
                &bad_qbit_nonce,
                "qBittorrent route-qbit-a",
                "FORE...PW",
            )
            .await
            .unwrap();
        let before_rb_cfg = json!(&*rt.config.read().await);
        let before_rb_overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        let before_rb_status = rt.transition_status().await.unwrap();
        let before_rb_modules = module_states();
        for dry_run in [true, false] {
            let err = rt
                .transition_rollback(json!({ "dry_run": dry_run }))
                .await
                .unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("clients.qbittorrent.route-qbit-a.password"),
                "{msg}"
            );
            assert!(!msg.contains("FOREIGN-QBIT-A-PW"), "{msg}");
            assert_eq!(json!(&*rt.config.read().await), before_rb_cfg);
            assert_eq!(
                rt.db.get_kv("runtime:config_overlay").await.unwrap(),
                before_rb_overlay
            );
            let now_status = rt.transition_status().await.unwrap();
            assert_eq!(now_status["phase"], before_rb_status["phase"]);
            assert_eq!(now_status["snapshots"], before_rb_status["snapshots"]);
            assert_eq!(module_states(), before_rb_modules);
        }
        rt.transition_submit_secrets(json!({
            "secrets": [
                { "key": "clients.qbittorrent.route-qbit-a.password", "value": "SENTINEL-QBIT-A-PW" }
            ]
        }))
        .await
        .unwrap();
        let rb_recovered = rt
            .transition_rollback(json!({ "dry_run": true }))
            .await
            .unwrap();
        assert_eq!(rb_recovered["dry_run"], true);

        let expected = CapturedTransitionState::capture(&rt).await;

        // Inject deterministic failure at the transaction gap between config/module apply and session commit.
        rt.db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_cutover_session_update
                     BEFORE INSERT ON transition_sessions
                     WHEN new.phase = 'cut_over'
                     BEGIN
                         SELECT RAISE(ABORT, 'injected cutover session failure');
                     END;",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

        let failed_cut_req = verified_cutover_req(&rt, &["tv"], "p18a-failed-cut").await;
        let failed_cut = rt.transition_cutover(failed_cut_req).await;
        assert!(failed_cut.is_err());
        if cfg!(all(feature = "media-tv", feature = "web")) {
            let msg = failed_cut.unwrap_err().to_string();
            assert!(msg.contains("injected cutover session failure"), "{msg}");
        }

        rt.db
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER IF EXISTS fail_cutover_session_update;")
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

        assert_offline_invariants(&rt, &fixture, &expected, None, true, true).await;

        if cfg!(all(feature = "media-tv", feature = "web")) {
            let retry_req = verified_cutover_req(&rt, &["tv"], "p18a-retry-cut").await;
            let cut = rt.transition_cutover(retry_req).await.unwrap();
            assert_eq!(cut["dry_run"], false);
        }

        let rb = rt
            .transition_rollback(json!({ "dry_run": false }))
            .await
            .unwrap();
        assert_eq!(rb["dry_run"], false);
        assert_offline_invariants(&rt, &fixture, &expected, None, false, true).await;

        rt.shutdown(std::time::Duration::from_secs(5)).await;
        drop(rt);
        let rt = MonarrRuntime::build(fixture.cfg.clone()).await.unwrap();
        assert_offline_invariants(&rt, &fixture, &expected, None, false, false).await;

        rt.shutdown(std::time::Duration::from_secs(5)).await;
        drop(rt);

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert_offline_snapshot_create_restore_and_reopen(
            &fixture.base_tmp,
            &fixture.data_dir,
            &fixture.tv_root,
            &fixture.sonarr_dir,
            &fixture.config_xml_bytes,
            &fixture.sonarr_db_bytes,
            &expected.overlay,
            &expected.tracker_routes_kv,
            &expected.default_backend_kv,
            &expected.plex_runtime_kv,
            &expected.modules,
            &expected.vault_keys,
            &fixture.pending_job_id,
            fixture.pending_hash,
        )
        .await;
    }

    #[tokio::test]
    async fn transition_failed_cutover_and_rollback_prior_to_kv_persistence_restore_state_and_survive_restart(
    ) {
        let (fixture, rt) = setup_p18a_offline_fixture("monarr-tx-p18a-kv-fault", false).await;
        if !cfg!(all(feature = "media-tv", feature = "web")) {
            rt.shutdown(std::time::Duration::from_secs(5)).await;
            return;
        }

        let pre_cutover = CapturedTransitionState::capture(&rt).await;
        assert!(pre_cutover
            .module_states
            .iter()
            .any(|(id, enabled, state)| {
                *id == ModuleId::MediaTv && !*enabled && *state == ModuleState::Disabled
            }));
        assert!(pre_cutover
            .module_states
            .iter()
            .any(|(id, enabled, state)| {
                *id == ModuleId::Usenet && !*enabled && *state == ModuleState::Disabled
            }));

        // Fault during cutover AFTER overlay write, actual module toggle (MediaTv false -> true),
        // and in-memory routing update, prior to KV persistence.
        let cut_req_fault = verified_cutover_req(&rt, &["tv"], "p18a-kv-fault").await;
        let cut_err = FAIL_BEFORE_KV_PERSISTENCE_ONCE
            .scope(
                std::cell::Cell::new(true),
                rt.transition_cutover(cut_req_fault),
            )
            .await
            .unwrap_err();
        assert!(
            cut_err
                .to_string()
                .contains("injected fault prior to KV persistence"),
            "{cut_err}"
        );
        assert_offline_invariants(&rt, &fixture, &pre_cutover, None, true, true).await;

        rt.shutdown(std::time::Duration::from_secs(5)).await;
        drop(rt);
        let rt = MonarrRuntime::build(fixture.cfg.clone()).await.unwrap();
        assert_offline_invariants(&rt, &fixture, &pre_cutover, None, true, false).await;

        // Complete cutover cleanly so MediaTv is enabled + running and overlay/config are cut over.
        let cut_req_ok = verified_cutover_req(&rt, &["tv"], "p18a-kv-ok").await;
        let cut = rt.transition_cutover(cut_req_ok).await.unwrap();
        assert_eq!(cut["dry_run"], false);
        let cutover_state = CapturedTransitionState::capture(&rt).await;
        assert_ne!(cutover_state.overlay, pre_cutover.overlay);
        assert!(!cutover_state.tv_automation_dry_run);
        assert!(cutover_state
            .module_states
            .iter()
            .any(|(id, enabled, state)| {
                *id == ModuleId::MediaTv && *enabled && *state == ModuleState::Running
            }));
        assert!(cutover_state
            .module_states
            .iter()
            .any(|(id, enabled, state)| {
                *id == ModuleId::Usenet && !*enabled && *state == ModuleState::Disabled
            }));

        // Fault during rollback AFTER overlay write, actual module toggle (MediaTv true -> false),
        // and in-memory routing update, prior to KV persistence.
        let rb_err = FAIL_BEFORE_KV_PERSISTENCE_ONCE
            .scope(
                std::cell::Cell::new(true),
                rt.transition_rollback(json!({ "dry_run": false })),
            )
            .await
            .unwrap_err();
        assert!(
            rb_err
                .to_string()
                .contains("injected fault prior to KV persistence"),
            "{rb_err}"
        );
        assert_offline_invariants(&rt, &fixture, &cutover_state, Some("cut_over"), true, true)
            .await;

        rt.shutdown(std::time::Duration::from_secs(5)).await;
        drop(rt);
        let rt = MonarrRuntime::build(fixture.cfg.clone()).await.unwrap();
        assert_offline_invariants(&rt, &fixture, &cutover_state, Some("cut_over"), true, false)
            .await;

        // Clean rollback restores pre-cutover state and survives restart.
        let rb = rt
            .transition_rollback(json!({ "dry_run": false }))
            .await
            .unwrap();
        assert_eq!(rb["dry_run"], false);
        assert_offline_invariants(
            &rt,
            &fixture,
            &pre_cutover,
            Some("rolled_back"),
            false,
            true,
        )
        .await;

        rt.shutdown(std::time::Duration::from_secs(5)).await;
        drop(rt);
        let rt = MonarrRuntime::build(fixture.cfg.clone()).await.unwrap();
        assert_offline_invariants(
            &rt,
            &fixture,
            &pre_cutover,
            Some("rolled_back"),
            false,
            false,
        )
        .await;
        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    async fn seed_post_snapshot_side_table_rows(rt: &MonarrRuntime) {
        let now = Utc::now();
        rt.db
            .upsert_native_indexer(&NativeIndexerRow {
                id: "post-snapshot-extra".into(),
                name: "Post Snapshot Extra".into(),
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
                created_at: now,
                updated_at: now,
                seed_ratio: None,
                seed_time_mins: None,
                flaresolverr_enabled: false,
            })
            .await
            .unwrap();
        rt.load_native_indexers_from_db().await.unwrap();
        rt.db
            .upsert_retention_rule(&RetentionRuleRow {
                id: "post-snapshot-rule".into(),
                name: "Post Snapshot Rule".into(),
                media_kind: MediaKind::Movie,
                min_unwatched_days: 30,
                grace_days: 7,
                respect_hnr_lock: true,
                respect_hardlinks: true,
                dry_run: false,
                enabled: true,
                updated_at: now,
            })
            .await
            .unwrap();
        rt.db
            .set_kv(
                "custom:unrelated_kv",
                &json!({ "keep": "unrelated-sentinel" }),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn transition_rejected_rollback_prior_to_kv_persistence_preserves_side_tables_and_active_indexers(
    ) {
        let (_fixture, rt) = setup_p18a_offline_fixture("monarr-tx-p18-rb-kv", false).await;
        if cfg!(all(feature = "media-tv", feature = "web")) {
            let cut_req = verified_cutover_req(&rt, &["tv"], "p18-rb-kv").await;
            let cut = rt.transition_cutover(cut_req).await.unwrap();
            assert_eq!(cut["dry_run"], false);
        }

        seed_post_snapshot_side_table_rows(&rt).await;

        let before_cfg = json!(&*rt.config.read().await);
        let before_overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        let before_indexers =
            serde_json::to_value(rt.db.list_native_indexers().await.unwrap()).unwrap();
        let before_rules =
            serde_json::to_value(rt.db.list_retention_rules().await.unwrap()).unwrap();
        let before_unrelated = rt.db.get_kv("custom:unrelated_kv").await.unwrap();
        #[cfg(feature = "indexers")]
        let before_active_indexers: Vec<String> = rt
            .indexers
            .list_status()
            .await
            .into_iter()
            .map(|s| s.id)
            .collect();
        #[cfg(feature = "indexers")]
        assert!(before_active_indexers
            .iter()
            .any(|id| id == "post-snapshot-extra"));

        let rb_err = FAIL_BEFORE_KV_PERSISTENCE_ONCE
            .scope(
                std::cell::Cell::new(true),
                rt.transition_rollback(json!({ "dry_run": false })),
            )
            .await
            .unwrap_err();
        assert!(
            rb_err
                .to_string()
                .contains("injected fault prior to KV persistence"),
            "{rb_err}"
        );

        assert_eq!(json!(&*rt.config.read().await), before_cfg);
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            before_overlay
        );
        assert_eq!(
            serde_json::to_value(rt.db.list_native_indexers().await.unwrap()).unwrap(),
            before_indexers
        );
        assert_eq!(
            serde_json::to_value(rt.db.list_retention_rules().await.unwrap()).unwrap(),
            before_rules
        );
        #[cfg(feature = "indexers")]
        {
            let after_active_indexers: Vec<String> = rt
                .indexers
                .list_status()
                .await
                .into_iter()
                .map(|s| s.id)
                .collect();
            assert_eq!(after_active_indexers, before_active_indexers);
        }
        assert_eq!(
            rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
            before_unrelated
        );

        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn transition_rejected_rollback_between_native_indexers_and_retention_rules_preserves_state(
    ) {
        let (_fixture, rt) = setup_p18a_offline_fixture("monarr-tx-p18-rb-trig", false).await;
        if cfg!(all(feature = "media-tv", feature = "web")) {
            let cut_req = verified_cutover_req(&rt, &["tv"], "p18-rb-trig").await;
            let cut = rt.transition_cutover(cut_req).await.unwrap();
            assert_eq!(cut["dry_run"], false);
        }

        seed_post_snapshot_side_table_rows(&rt).await;

        let before_cfg = json!(&*rt.config.read().await);
        let before_overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        let before_indexers =
            serde_json::to_value(rt.db.list_native_indexers().await.unwrap()).unwrap();
        let before_rules =
            serde_json::to_value(rt.db.list_retention_rules().await.unwrap()).unwrap();
        let before_unrelated = rt.db.get_kv("custom:unrelated_kv").await.unwrap();
        #[cfg(feature = "indexers")]
        let before_active_indexers: Vec<String> = rt
            .indexers
            .list_status()
            .await
            .into_iter()
            .map(|s| s.id)
            .collect();
        #[cfg(feature = "indexers")]
        assert!(before_active_indexers
            .iter()
            .any(|id| id == "post-snapshot-extra"));

        rt.db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_retention_rule_delete
                     BEFORE DELETE ON retention_rules
                     BEGIN
                         SELECT RAISE(ABORT, 'injected retention_rules delete failure');
                     END;",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

        let rb_err = rt
            .transition_rollback(json!({ "dry_run": false }))
            .await
            .unwrap_err();
        assert!(
            rb_err
                .to_string()
                .contains("injected retention_rules delete failure"),
            "{rb_err}"
        );

        assert_eq!(json!(&*rt.config.read().await), before_cfg);
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            before_overlay
        );
        assert_eq!(
            serde_json::to_value(rt.db.list_native_indexers().await.unwrap()).unwrap(),
            before_indexers
        );
        assert_eq!(
            serde_json::to_value(rt.db.list_retention_rules().await.unwrap()).unwrap(),
            before_rules
        );
        #[cfg(feature = "indexers")]
        {
            let after_active_indexers: Vec<String> = rt
                .indexers
                .list_status()
                .await
                .into_iter()
                .map(|s| s.id)
                .collect();
            assert_eq!(after_active_indexers, before_active_indexers);
        }
        assert_eq!(
            rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
            before_unrelated
        );

        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn transition_rejected_rollback_at_final_session_upsert_preserves_side_tables_and_recovers(
    ) {
        let (_fixture, rt) = setup_p18a_offline_fixture("monarr-tx-p18-rb-sess", false).await;
        if cfg!(all(feature = "media-tv", feature = "web")) {
            let cut_req = verified_cutover_req(&rt, &["tv"], "p18-rb-sess").await;
            let cut = rt.transition_cutover(cut_req).await.unwrap();
            assert_eq!(cut["dry_run"], false);
        }

        seed_post_snapshot_side_table_rows(&rt).await;

        let before_cfg = json!(&*rt.config.read().await);
        let before_overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        let before_indexers =
            serde_json::to_value(rt.db.list_native_indexers().await.unwrap()).unwrap();
        let before_rules =
            serde_json::to_value(rt.db.list_retention_rules().await.unwrap()).unwrap();
        let before_unrelated = rt.db.get_kv("custom:unrelated_kv").await.unwrap();
        #[cfg(feature = "indexers")]
        let before_active_indexers: Vec<String> = rt
            .indexers
            .list_status()
            .await
            .into_iter()
            .map(|s| s.id)
            .collect();

        rt.db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_rollback_session_update
                     BEFORE INSERT ON transition_sessions
                     WHEN new.phase = 'rolled_back'
                     BEGIN
                         SELECT RAISE(ABORT, 'injected rollback session failure');
                     END;",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

        let rb_err = rt
            .transition_rollback(json!({ "dry_run": false }))
            .await
            .unwrap_err();
        assert!(
            rb_err
                .to_string()
                .contains("injected rollback session failure"),
            "{rb_err}"
        );

        assert_eq!(json!(&*rt.config.read().await), before_cfg);
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            before_overlay
        );
        assert_eq!(
            serde_json::to_value(rt.db.list_native_indexers().await.unwrap()).unwrap(),
            before_indexers
        );
        assert_eq!(
            serde_json::to_value(rt.db.list_retention_rules().await.unwrap()).unwrap(),
            before_rules
        );
        #[cfg(feature = "indexers")]
        {
            let after_active_indexers: Vec<String> = rt
                .indexers
                .list_status()
                .await
                .into_iter()
                .map(|s| s.id)
                .collect();
            assert_eq!(after_active_indexers, before_active_indexers);
        }
        assert_eq!(
            rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
            before_unrelated
        );

        rt.db
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER IF EXISTS fail_rollback_session_update;")
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

        rt.transition_rollback(json!({ "dry_run": false }))
            .await
            .unwrap();
        assert!(rt
            .db
            .list_native_indexers()
            .await
            .unwrap()
            .into_iter()
            .all(|r| r.id != "post-snapshot-extra"));
        assert!(rt
            .db
            .list_retention_rules()
            .await
            .unwrap()
            .into_iter()
            .all(|r| r.id != "post-snapshot-rule"));
        #[cfg(feature = "indexers")]
        assert!(rt
            .indexers
            .list_status()
            .await
            .into_iter()
            .all(|s| s.id != "post-snapshot-extra"));
        assert_eq!(
            rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
            before_unrelated
        );

        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn transition_rejected_rollback_at_final_session_upsert_preserves_retention_children_racer_channels_and_prunes_only_owned_on_retry(
    ) {
        let (_fixture, rt) = setup_p18a_offline_fixture("monarr-tx-p18-rb-child", false).await;
        let now = Utc::now();
        let now_s = now.to_rfc3339();

        // Seed inert in-snapshot (kept) retention rule + child, racer network, and cfg-live-* channel.
        rt.db
            .upsert_retention_rule(&RetentionRuleRow {
                id: "current-kept-rule".into(),
                name: "Current Kept Rule".into(),
                media_kind: MediaKind::Tv,
                min_unwatched_days: 90,
                grace_days: 7,
                respect_hnr_lock: true,
                respect_hardlinks: true,
                dry_run: true,
                enabled: false,
                updated_at: now,
            })
            .await
            .unwrap();

        for (key, val, label) in [
            (
                "notif.shared-with-kept-chan.webhook_secret",
                "SENTINEL-SHARED-CHAN",
                "Shared Channel Secret",
            ),
            (
                "notif.shared-with-kept-net.webhook_secret",
                "SENTINEL-SHARED-NET",
                "Shared Network Secret",
            ),
            (
                "notif.cfg-live-dropped-owned.secret",
                "SENTINEL-OWNED-CHAN",
                "Owned Dropped Channel Secret",
            ),
            (
                "notif.cfg-live-dropped-shared-owned.secret",
                "SENTINEL-SHARED-OWNED-CHAN",
                "Shared Owned Dropped Channel Secret",
            ),
            (
                "notif.custom-unowned.webhook_secret",
                "SENTINEL-UNOWNED-CHAN",
                "Unowned Dropped Channel Secret",
            ),
            (
                "irc.net-dropped.nickserv_password",
                "SENTINEL-OWNED-NET",
                "Owned Dropped Network Secret",
            ),
            (
                "irc.net-dropped.invite_command",
                "PRIVMSG ChanServ :INVITE #announce",
                "Owned Dropped Network Invite",
            ),
            (
                "irc.net-dropped-shared.nickserv_password",
                "SENTINEL-SHARED-OWNED-NET",
                "Shared Owned Dropped Network Secret",
            ),
            (
                "custom.unowned.dropped.net",
                "SENTINEL-UNOWNED-NET",
                "Unowned Dropped Network Secret",
            ),
        ] {
            let (ct, nonce) = rt.vault.seal(key, val).unwrap();
            rt.db
                .upsert_vault_secret(key, &ct, &nonce, label, "SENT...TEST")
                .await
                .unwrap();
        }

        {
            let now_s = now_s.clone();
            rt.db
                .with_conn(move |conn| {
                    use monarr_db::rusqlite::params;
                    let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                    conn.execute(
                        "INSERT INTO retention_queue (id, rule_id, catalog_item_id, eligible, scheduled_at, title, status, queued_at, eligible_at, verdict_json, updated_at)
                         VALUES ('rq-kept-child', 'current-kept-rule', 'tv-1', 0, ?1, 'Kept Child', 'queued', ?1, ?1, '{}', ?1)",
                        params![now_s],
                    )
                    .map_err(db_err)?;
                    for (id, name, vk) in [
                        (
                            "net-kept",
                            "Kept Net",
                            "notif.shared-with-kept-net.webhook_secret",
                        ),
                        (
                            "net-kept-shared",
                            "Kept Net Shared",
                            "irc.net-dropped-shared.nickserv_password",
                        ),
                    ] {
                        conn.execute(
                            "INSERT INTO racer_networks (id, name, enabled, server, nick, vault_secret_key, updated_at)
                             VALUES (?1, ?2, 0, '127.0.0.1', 'monarr-kept', ?3, ?4)",
                            params![id, name, vk, now_s],
                        )
                        .map_err(db_err)?;
                    }
                    for (id, name, vk) in [
                        (
                            "cfg-live-kept",
                            "Kept Channel",
                            "notif.shared-with-kept-chan.webhook_secret",
                        ),
                        (
                            "cfg-live-kept-shared",
                            "Kept Channel Shared",
                            "notif.cfg-live-dropped-shared-owned.secret",
                        ),
                    ] {
                        conn.execute(
                            "INSERT INTO notification_channels (id, name, kind, target, enabled, events_json, vault_secret_key, created_at, updated_at)
                             VALUES (?1, ?2, 'webhook', 'http://127.0.0.1:1', 0, '[]', ?3, ?4, ?4)",
                            params![id, name, vk, now_s],
                        )
                        .map_err(db_err)?;
                    }
                    Ok(())
                })
                .await
                .unwrap();
        }

        // Capture snapshot containing the current kept rows.
        let snap_id = if cfg!(all(feature = "media-tv", feature = "web")) {
            let cut_req = verified_cutover_req(&rt, &["tv"], "p18-kept").await;
            let cut = rt.transition_cutover(cut_req).await.unwrap();
            assert_eq!(cut["dry_run"], false);
            cut["snapshot_id"].as_str().unwrap().to_string()
        } else {
            let sess_id = rt
                .db
                .get_latest_transition_session()
                .await
                .unwrap()
                .unwrap()
                .id;
            rt.capture_transition_snapshot(&sess_id, "pre-cutover")
                .await
                .unwrap()
        };

        // Seed post-snapshot inert rows (providers disabled).
        seed_post_snapshot_side_table_rows(&rt).await;
        {
            let now_s = now_s.clone();
            rt.db
                .with_conn(move |conn| {
                    use monarr_db::rusqlite::params;
                    let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                    conn.execute(
                        "UPDATE retention_rules SET enabled = 0, dry_run = 1 WHERE id = 'post-snapshot-rule'",
                        [],
                    )
                    .map_err(db_err)?;
                    conn.execute(
                        "INSERT INTO retention_queue (id, rule_id, catalog_item_id, eligible, scheduled_at, title, status, queued_at, eligible_at, verdict_json, updated_at)
                         VALUES ('rq-dropped-child', 'post-snapshot-rule', 'tv-1', 0, ?1, 'Dropped Child', 'queued', ?1, ?1, '{}', ?1)",
                        params![now_s],
                    )
                    .map_err(db_err)?;
                    for (id, name, vk) in [
                        (
                            "net-dropped",
                            "Dropped Net",
                            "irc.net-dropped.nickserv_password",
                        ),
                        (
                            "net-dropped-unowned",
                            "Dropped Net Unowned",
                            "custom.unowned.dropped.net",
                        ),
                        (
                            "net-dropped-shared",
                            "Dropped Net Shared",
                            "irc.net-dropped-shared.nickserv_password",
                        ),
                    ] {
                        conn.execute(
                            "INSERT INTO racer_networks (id, name, enabled, server, nick, vault_secret_key, updated_at)
                             VALUES (?1, ?2, 0, '127.0.0.1', 'monarr-drop', ?3, ?4)",
                            params![id, name, vk, now_s],
                        )
                        .map_err(db_err)?;
                    }
                    for (id, name, vk) in [
                        (
                            "cfg-live-dropped-owned",
                            "Dropped Owned Channel",
                            "notif.cfg-live-dropped-owned.secret",
                        ),
                        (
                            "cfg-live-dropped-unowned",
                            "Dropped Unowned Channel",
                            "notif.custom-unowned.webhook_secret",
                        ),
                        (
                            "cfg-live-dropped-shared-chan",
                            "Dropped Shared Chan",
                            "notif.shared-with-kept-chan.webhook_secret",
                        ),
                        (
                            "cfg-live-dropped-shared-net",
                            "Dropped Shared Net",
                            "notif.shared-with-kept-net.webhook_secret",
                        ),
                        (
                            "cfg-live-dropped-shared-owned",
                            "Dropped Shared Owned Chan",
                            "notif.cfg-live-dropped-shared-owned.secret",
                        ),
                    ] {
                        conn.execute(
                            "INSERT INTO notification_channels (id, name, kind, target, enabled, events_json, vault_secret_key, created_at, updated_at)
                             VALUES (?1, ?2, 'webhook', 'http://127.0.0.1:1', 0, '[]', ?3, ?4, ?4)",
                            params![id, name, vk, now_s],
                        )
                        .map_err(db_err)?;
                    }
                    Ok(())
                })
                .await
                .unwrap();
        }

        let snapshot_rows = |db: &Database| {
            let db = db.clone();
            async move {
                db.with_conn(|conn| {
                    let db_err =
                        |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                    let collect_pairs = |sql: &str| -> Result<Vec<(String, String)>> {
                        let mut stmt = conn.prepare(sql).map_err(db_err)?;
                        let rows = stmt
                            .query_map([], |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                                ))
                            })
                            .map_err(db_err)?;
                        let mut out = Vec::new();
                        for r in rows {
                            out.push(r.map_err(db_err)?);
                        }
                        Ok(out)
                    };
                    let queue =
                        collect_pairs("SELECT id, rule_id FROM retention_queue ORDER BY id")?;
                    let nets = collect_pairs(
                        "SELECT id, vault_secret_key FROM racer_networks ORDER BY id",
                    )?;
                    let chans = collect_pairs(
                        "SELECT id, vault_secret_key FROM notification_channels ORDER BY id",
                    )?;
                    Ok((queue, nets, chans))
                })
                .await
                .unwrap()
            }
        };

        let before_cfg = json!(&*rt.config.read().await);
        let before_overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        let before_indexers =
            serde_json::to_value(rt.db.list_native_indexers().await.unwrap()).unwrap();
        let before_rules =
            serde_json::to_value(rt.db.list_retention_rules().await.unwrap()).unwrap();
        let (before_queue, before_nets, before_chans) = snapshot_rows(&rt.db).await;
        let mut before_vault_keys: Vec<String> = rt
            .db
            .list_vault_secrets_meta()
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.key)
            .collect();
        before_vault_keys.sort();
        let before_unrelated = rt.db.get_kv("custom:unrelated_kv").await.unwrap();
        #[cfg(feature = "indexers")]
        let before_active_indexers: Vec<String> = rt
            .indexers
            .list_status()
            .await
            .into_iter()
            .map(|s| s.id)
            .collect();

        rt.db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_rollback_session_update
                     BEFORE INSERT ON transition_sessions
                     WHEN new.phase = 'rolled_back'
                     BEGIN
                         SELECT RAISE(ABORT, 'injected rollback session failure');
                     END;",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

        let rb_err = rt
            .transition_rollback(json!({ "dry_run": false, "snapshot_id": snap_id }))
            .await
            .unwrap_err();
        assert!(
            rb_err
                .to_string()
                .contains("injected rollback session failure"),
            "{rb_err}"
        );

        // Confirm no lost children, credentials, active rows, or configuration on failure.
        assert_eq!(json!(&*rt.config.read().await), before_cfg);
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            before_overlay
        );
        assert_eq!(
            serde_json::to_value(rt.db.list_native_indexers().await.unwrap()).unwrap(),
            before_indexers
        );
        assert_eq!(
            serde_json::to_value(rt.db.list_retention_rules().await.unwrap()).unwrap(),
            before_rules
        );
        let (after_fail_queue, after_fail_nets, after_fail_chans) = snapshot_rows(&rt.db).await;
        assert_eq!(after_fail_queue, before_queue);
        assert_eq!(after_fail_nets, before_nets);
        assert_eq!(after_fail_chans, before_chans);
        let mut after_fail_vault_keys: Vec<String> = rt
            .db
            .list_vault_secrets_meta()
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.key)
            .collect();
        after_fail_vault_keys.sort();
        assert_eq!(after_fail_vault_keys, before_vault_keys);
        #[cfg(feature = "indexers")]
        {
            let after_active_indexers: Vec<String> = rt
                .indexers
                .list_status()
                .await
                .into_iter()
                .map(|s| s.id)
                .collect();
            assert_eq!(after_active_indexers, before_active_indexers);
        }
        assert_eq!(
            rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
            before_unrelated
        );

        rt.db
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER IF EXISTS fail_rollback_session_update;")
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

        // Retry succeeds: only dropped rule children cascade, and only actually owned
        // transient credentials with no referring channel/network are pruned.
        rt.transition_rollback(json!({ "dry_run": false, "snapshot_id": snap_id }))
            .await
            .unwrap();

        let rule_ids: Vec<String> = rt
            .db
            .list_retention_rules()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert!(rule_ids.iter().any(|id| id == "current-kept-rule"));
        assert!(!rule_ids.iter().any(|id| id == "post-snapshot-rule"));

        let (after_ok_queue, after_ok_nets, after_ok_chans) = snapshot_rows(&rt.db).await;
        assert_eq!(
            after_ok_queue,
            vec![("rq-kept-child".to_string(), "current-kept-rule".to_string())]
        );

        #[cfg(feature = "racer")]
        {
            assert_eq!(
                after_ok_nets,
                vec![
                    (
                        "net-kept".to_string(),
                        "notif.shared-with-kept-net.webhook_secret".to_string()
                    ),
                    (
                        "net-kept-shared".to_string(),
                        "irc.net-dropped-shared.nickserv_password".to_string()
                    ),
                ]
            );
            assert!(
                rt.db
                    .get_vault_secret_blob("irc.net-dropped.nickserv_password")
                    .await
                    .unwrap()
                    .is_none(),
                "owned secret of dropped racer_network must be pruned when no channel/network refers to it"
            );
            assert!(
                rt.db
                    .get_vault_secret_blob("irc.net-dropped.invite_command")
                    .await
                    .unwrap()
                    .is_none(),
                "owned invite_command of dropped racer_network must be pruned when unreferenced"
            );
            assert!(
                rt.db
                    .get_vault_secret_blob("custom.unowned.dropped.net")
                    .await
                    .unwrap()
                    .is_some(),
                "unowned arbitrary vault_secret_key on dropped racer_network must be preserved"
            );
            assert!(
                rt.db
                    .get_vault_secret_blob("irc.net-dropped-shared.nickserv_password")
                    .await
                    .unwrap()
                    .is_some(),
                "owned secret of dropped racer_network still referenced by kept row must be preserved"
            );
        }
        #[cfg(not(feature = "racer"))]
        let _ = after_ok_nets;

        #[cfg(feature = "notifications")]
        {
            assert_eq!(
                after_ok_chans,
                vec![
                    (
                        "cfg-live-kept".to_string(),
                        "notif.shared-with-kept-chan.webhook_secret".to_string()
                    ),
                    (
                        "cfg-live-kept-shared".to_string(),
                        "notif.cfg-live-dropped-shared-owned.secret".to_string()
                    ),
                ]
            );
            assert!(rt
                .db
                .get_vault_secret_blob("notif.cfg-live-dropped-owned.secret")
                .await
                .unwrap()
                .is_none());
            assert!(rt
                .db
                .get_vault_secret_blob("notif.custom-unowned.webhook_secret")
                .await
                .unwrap()
                .is_some());
            assert!(rt
                .db
                .get_vault_secret_blob("notif.cfg-live-dropped-shared-owned.secret")
                .await
                .unwrap()
                .is_some());
            assert!(rt
                .db
                .get_vault_secret_blob("notif.shared-with-kept-chan.webhook_secret")
                .await
                .unwrap()
                .is_some());
            assert!(rt
                .db
                .get_vault_secret_blob("notif.shared-with-kept-net.webhook_secret")
                .await
                .unwrap()
                .is_some());
        }
        #[cfg(not(feature = "notifications"))]
        let _ = after_ok_chans;

        // Unrelated and pre-existing fixture credentials remain intact.
        assert!(rt
            .db
            .get_vault_secret_blob("clients.qbittorrent.route-qbit-a.password")
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
            before_unrelated
        );

        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn transition_rejected_rollback_at_optional_kv_write_preserves_state_and_recovers() {
        let (_fixture, rt) = setup_p18a_offline_fixture("monarr-tx-p18-rb-optkv", false).await;
        let (expected_tracker_routes_kv, expected_default_backend_kv, expected_plex_runtime_kv) =
            if cfg!(all(feature = "media-tv", feature = "web")) {
                let pre_cutover_routes = rt.db.get_kv("clients:tracker_routes").await.unwrap();
                let pre_cutover_backend = rt.db.get_kv("clients:default_backend").await.unwrap();
                let pre_cutover_plex = rt.db.get_kv("plex:runtime_config").await.unwrap();
                let cfg_guard = rt.config.read().await;
                assert_eq!(
                    pre_cutover_routes,
                    Some(json!(cfg_guard.clients.tracker_routes))
                );
                assert_eq!(
                    pre_cutover_backend,
                    Some(json!(cfg_guard.clients.default_backend))
                );
                #[cfg(feature = "plex")]
                assert_eq!(
                    pre_cutover_plex,
                    Some(json!({
                        "enabled": cfg_guard.plex.enabled,
                        "url": cfg_guard.plex.url,
                        "machine_id": cfg_guard.plex.machine_id,
                        "sections": cfg_guard.plex.sections,
                        "path_mappings": cfg_guard.plex.path_mappings,
                        "artwork_mode": cfg_guard.plex.artwork_mode,
                        "defer_maintenance_during_streams": cfg_guard.plex.defer_maintenance_during_streams,
                    }))
                );
                #[cfg(not(feature = "plex"))]
                assert_eq!(pre_cutover_plex, None);
                drop(cfg_guard);

                let cut_req = verified_cutover_req(&rt, &["tv"], "p18-optkv").await;
                let cut = rt.transition_cutover(cut_req).await.unwrap();
                assert_eq!(cut["dry_run"], false);
                (pre_cutover_routes, pre_cutover_backend, pre_cutover_plex)
            } else {
                (None, None, None)
            };

        seed_post_snapshot_side_table_rows(&rt).await;

        let before_cfg = json!(&*rt.config.read().await);
        let before_overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        let before_tracker_routes_kv = rt.db.get_kv("clients:tracker_routes").await.unwrap();
        let before_default_backend_kv = rt.db.get_kv("clients:default_backend").await.unwrap();
        let before_plex_runtime_kv = rt.db.get_kv("plex:runtime_config").await.unwrap();
        let before_indexers =
            serde_json::to_value(rt.db.list_native_indexers().await.unwrap()).unwrap();
        let before_rules =
            serde_json::to_value(rt.db.list_retention_rules().await.unwrap()).unwrap();
        let before_unrelated = rt.db.get_kv("custom:unrelated_kv").await.unwrap();
        #[cfg(feature = "indexers")]
        let before_active_indexers: Vec<String> = rt
            .indexers
            .list_status()
            .await
            .into_iter()
            .map(|s| s.id)
            .collect();
        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        let before_routing_snapshot = rt.transfers.routing_snapshot();

        rt.db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_opt_kv_insert
                     BEFORE INSERT ON kv_settings
                     WHEN new.key = 'clients:default_backend'
                     BEGIN
                         SELECT RAISE(ABORT, 'injected optional kv write failure');
                     END;
                     CREATE TRIGGER fail_opt_kv_delete
                     BEFORE DELETE ON kv_settings
                     WHEN old.key = 'clients:default_backend'
                     BEGIN
                         SELECT RAISE(ABORT, 'injected optional kv write failure');
                     END;",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

        let rb_err = rt
            .transition_rollback(json!({ "dry_run": false }))
            .await
            .unwrap_err();
        assert!(
            rb_err
                .to_string()
                .contains("injected optional kv write failure"),
            "{rb_err}"
        );

        assert_eq!(json!(&*rt.config.read().await), before_cfg);
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            before_overlay
        );
        assert_eq!(
            rt.db.get_kv("clients:tracker_routes").await.unwrap(),
            before_tracker_routes_kv
        );
        assert_eq!(
            rt.db.get_kv("clients:default_backend").await.unwrap(),
            before_default_backend_kv
        );
        assert_eq!(
            rt.db.get_kv("plex:runtime_config").await.unwrap(),
            before_plex_runtime_kv
        );
        assert_eq!(
            serde_json::to_value(rt.db.list_native_indexers().await.unwrap()).unwrap(),
            before_indexers
        );
        assert_eq!(
            serde_json::to_value(rt.db.list_retention_rules().await.unwrap()).unwrap(),
            before_rules
        );
        #[cfg(feature = "indexers")]
        {
            let after_active_indexers: Vec<String> = rt
                .indexers
                .list_status()
                .await
                .into_iter()
                .map(|s| s.id)
                .collect();
            assert_eq!(after_active_indexers, before_active_indexers);
        }
        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        assert_eq!(rt.transfers.routing_snapshot(), before_routing_snapshot);
        assert_eq!(
            rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
            before_unrelated
        );

        rt.db
            .with_conn(|conn| {
                conn.execute_batch(
                    "DROP TRIGGER IF EXISTS fail_opt_kv_insert;
                     DROP TRIGGER IF EXISTS fail_opt_kv_delete;",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

        rt.transition_rollback(json!({ "dry_run": false }))
            .await
            .unwrap();
        assert!(rt
            .db
            .list_native_indexers()
            .await
            .unwrap()
            .into_iter()
            .all(|r| r.id != "post-snapshot-extra"));
        assert!(rt
            .db
            .list_retention_rules()
            .await
            .unwrap()
            .into_iter()
            .all(|r| r.id != "post-snapshot-rule"));
        #[cfg(feature = "indexers")]
        assert!(rt
            .indexers
            .list_status()
            .await
            .into_iter()
            .all(|s| s.id != "post-snapshot-extra"));
        assert_eq!(
            rt.db.get_kv("clients:tracker_routes").await.unwrap(),
            expected_tracker_routes_kv
        );
        assert_eq!(
            rt.db.get_kv("clients:default_backend").await.unwrap(),
            expected_default_backend_kv
        );
        assert_eq!(
            rt.db.get_kv("plex:runtime_config").await.unwrap(),
            expected_plex_runtime_kv
        );
        assert_eq!(
            rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
            before_unrelated
        );

        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[allow(clippy::too_many_arguments)]
    async fn assert_offline_snapshot_create_restore_and_reopen(
        base_tmp: &Path,
        data_dir: &Path,
        tv_root: &Path,
        sonarr_dir: &Path,
        config_xml_bytes: &[u8],
        sonarr_db_bytes: &[u8],
        before_overlay: &Option<Value>,
        before_tracker_routes_kv: &Option<Value>,
        before_default_backend_kv: &Option<Value>,
        before_plex_runtime_kv: &Option<Value>,
        before_modules: &[bool],
        before_vault_keys: &[String],
        pending_job_id: &str,
        pending_hash: &str,
    ) {
        #[cfg(feature = "bt-external")]
        use monarr_core::TransferBackend;
        use std::os::unix::fs::PermissionsExt;

        let src_db_path = data_dir.join("monarr.db");
        let key_path = SecretVault::key_path_for(data_dir);
        let source_config_path = base_tmp.join("monarr.toml");
        let raw_toml = format!(
            "[general]\n\
             data_dir = {data_dir}\n\
             db_path = {db_path}\n\n\
             [modules]\n\
             usenet = false\n\n\
             [media]\n\
             tv_root = {tv_root}\n\n\
             [clients]\n\
             default_backend = \"qbittorrent\"\n\n\
             [clients.tracker_routes]\n\
             \"alpha-tracker.example\" = \"qbittorrent\"\n\
             \"beta-tracker.example\" = \"qbittorrent\"\n\n\
             [[clients.qbittorrent_instances]]\n\
             id = \"route-qbit-a\"\n\
             url = \"http://127.0.0.1:18081\"\n\
             username = \"user-route-qbit-a\"\n\
             password = \"[REDACTED]\"\n\
             read_only = false\n\n\
             [[clients.qbittorrent_instances]]\n\
             id = \"route-qbit-b\"\n\
             url = \"http://127.0.0.1:18082\"\n\
             username = \"user-route-qbit-b\"\n\
             password = \"[REDACTED]\"\n\
             read_only = true\n",
            data_dir = serde_json::to_string(data_dir).unwrap(),
            db_path = serde_json::to_string(&src_db_path).unwrap(),
            tv_root = serde_json::to_string(tv_root).unwrap(),
        );
        std::fs::write(&source_config_path, &raw_toml).unwrap();
        std::fs::set_permissions(&source_config_path, std::fs::Permissions::from_mode(0o600))
            .unwrap();

        let src_db_bytes = std::fs::read(&src_db_path).unwrap();
        let src_cfg_bytes = std::fs::read(&source_config_path).unwrap();
        let src_key_bytes = std::fs::read(&key_path).unwrap();

        let snap_dir = base_tmp.join("offline-snapshot");
        crate::snapshot::create(&source_config_path, &snap_dir, &key_path).unwrap();
        assert!(snap_dir.join("monarr.db").exists());
        let sealed_json = std::fs::read_to_string(snap_dir.join("config.sealed.json")).unwrap();
        for secret in [
            "SENTINEL-QBIT-A-PW",
            "SENTINEL-QBIT-B-PW",
            "offline-sonarr-key",
        ] {
            assert!(!sealed_json.contains(secret));
        }

        let restored_dir = base_tmp.join("offline-restored");
        crate::snapshot::restore(&snap_dir, &restored_dir, &key_path).unwrap();
        let recovered_toml_path = restored_dir.join("monarr.toml.recovered");
        let recovered_db_path = restored_dir.join("monarr.db");
        assert!(recovered_db_path.exists());
        assert_eq!(
            std::fs::read_to_string(&recovered_toml_path).unwrap(),
            raw_toml
        );

        // Source files must remain untouched after offline snapshot create/restore.
        assert_eq!(std::fs::read(&src_db_path).unwrap(), src_db_bytes);
        assert_eq!(std::fs::read(&source_config_path).unwrap(), src_cfg_bytes);
        assert_eq!(std::fs::read(&key_path).unwrap(), src_key_bytes);

        // Explicitly rebase staged recovered config into an isolated sandbox before opening.
        let mut recovered_cfg = MonarrConfig::load_from_path(&recovered_toml_path).unwrap();
        assert_eq!(recovered_cfg.general.data_dir, data_dir);
        assert_eq!(recovered_cfg.media.tv_root, tv_root);

        let sandbox_tv_root = restored_dir.join("sandbox-tv");
        std::fs::create_dir_all(&sandbox_tv_root).unwrap();
        recovered_cfg.general.data_dir = restored_dir.to_path_buf();
        recovered_cfg.general.db_path = Some(recovered_db_path);
        recovered_cfg.media.tv_root = sandbox_tv_root.clone();
        recovered_cfg.rebase_default_data_paths();

        let restored_key_path = restored_dir.join("vault.key");
        std::fs::copy(&key_path, &restored_key_path).unwrap();
        std::fs::set_permissions(&restored_key_path, std::fs::Permissions::from_mode(0o600))
            .unwrap();

        let recovered_rt = MonarrRuntime::build(recovered_cfg).await.unwrap();
        let status = recovered_rt.transition_status().await.unwrap();
        assert_eq!(status["phase"], "rolled_back");
        assert_eq!(
            recovered_rt
                .db
                .get_kv("runtime:config_overlay")
                .await
                .unwrap(),
            *before_overlay
        );
        assert_eq!(
            recovered_rt
                .db
                .get_kv("clients:tracker_routes")
                .await
                .unwrap(),
            *before_tracker_routes_kv
        );
        assert_eq!(
            recovered_rt
                .db
                .get_kv("clients:default_backend")
                .await
                .unwrap(),
            *before_default_backend_kv
        );
        assert_eq!(
            recovered_rt.db.get_kv("plex:runtime_config").await.unwrap(),
            *before_plex_runtime_kv
        );
        assert_eq!(
            ModuleId::ALL
                .iter()
                .map(|&id| recovered_rt.registry.is_enabled_sync(id))
                .collect::<Vec<bool>>()
                .as_slice(),
            before_modules
        );
        assert!(!recovered_rt.registry.is_enabled_sync(ModuleId::Usenet));

        {
            let cfg_guard = recovered_rt.config.read().await;
            assert!(!cfg_guard.modules.is_enabled(ModuleId::Usenet));
            assert_eq!(cfg_guard.general.data_dir, restored_dir);
            assert_eq!(cfg_guard.media.tv_root, sandbox_tv_root);
            assert_ne!(cfg_guard.media.tv_root, tv_root);
            assert!(cfg_guard.media.tv_automation_dry_run);
            assert!(!cfg_guard.web.enable_sonarr_compat);
            assert_eq!(
                cfg_guard.clients.default_backend,
                TransferBackendKind::Qbittorrent
            );
            assert_eq!(
                cfg_guard
                    .clients
                    .tracker_routes
                    .get("alpha-tracker.example"),
                Some(&TransferBackendKind::Qbittorrent)
            );
            assert_eq!(
                cfg_guard.clients.tracker_routes.get("beta-tracker.example"),
                Some(&TransferBackendKind::Qbittorrent)
            );
            #[cfg(any(
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            ))]
            {
                let (snap_default, snap_routes) = recovered_rt.transfers.routing_snapshot();
                assert_eq!(snap_default, TransferBackendKind::Qbittorrent);
                assert_eq!(snap_routes, cfg_guard.clients.tracker_routes);
            }
            assert_eq!(cfg_guard.clients.qbittorrent_instances.len(), 2);
            assert_eq!(
                cfg_guard.clients.qbittorrent_instances[0].effective_instance_id(),
                "route-qbit-a"
            );
            assert_eq!(
                cfg_guard.clients.qbittorrent_instances[0].url,
                "http://127.0.0.1:18081"
            );
            assert!(!cfg_guard.clients.qbittorrent_instances[0].read_only);
            assert_eq!(
                cfg_guard.clients.qbittorrent_instances[0]
                    .password
                    .expose_secret(),
                "SENTINEL-QBIT-A-PW"
            );
            assert_eq!(
                cfg_guard.clients.qbittorrent_instances[1].effective_instance_id(),
                "route-qbit-b"
            );
            assert_eq!(
                cfg_guard.clients.qbittorrent_instances[1].url,
                "http://127.0.0.1:18082"
            );
            assert!(cfg_guard.clients.qbittorrent_instances[1].read_only);
            assert_eq!(
                cfg_guard.clients.qbittorrent_instances[1]
                    .password
                    .expose_secret(),
                "SENTINEL-QBIT-B-PW"
            );
        }

        #[cfg(feature = "bt-external")]
        if recovered_rt.registry.is_enabled_sync(ModuleId::BtExternal) {
            let backends = recovered_rt.transfers.qbit_backends().await;
            let mut actual_qbit: Vec<(String, bool)> = Vec::with_capacity(backends.len());
            for qb in &backends {
                actual_qbit.push((qb.instance_id().to_string(), qb.snapshot().await.read_only));
            }
            assert_eq!(
                actual_qbit,
                vec![
                    ("route-qbit-a".to_string(), false),
                    ("route-qbit-b".to_string(), true),
                ]
            );
        }

        let attempts = recovered_rt.db.pending_torrent_attempts().await.unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].job_id, pending_job_id);
        assert_eq!(attempts[0].instance_id, "route-qbit-a");
        assert_eq!(attempts[0].info_hash, pending_hash);

        let mut vault_keys: Vec<String> = recovered_rt
            .db
            .list_vault_secrets_meta()
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.key)
            .collect();
        vault_keys.sort();
        assert_eq!(vault_keys.as_slice(), before_vault_keys);
        for (slot, expected_secret) in [
            (
                "clients.qbittorrent.route-qbit-a.password",
                "SENTINEL-QBIT-A-PW",
            ),
            (
                "clients.qbittorrent.route-qbit-b.password",
                "SENTINEL-QBIT-B-PW",
            ),
            ("web.sonarr_compat_api_key", "offline-sonarr-key"),
        ] {
            let blob = recovered_rt
                .db
                .get_vault_secret_blob(slot)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                recovered_rt
                    .vault
                    .open(slot, &blob.ciphertext, &blob.nonce)
                    .unwrap()
                    .expose_secret(),
                expected_secret
            );
        }

        recovered_rt
            .shutdown(std::time::Duration::from_secs(5))
            .await;
        drop(recovered_rt);

        assert_eq!(std::fs::read(&src_db_path).unwrap(), src_db_bytes);
        assert_eq!(std::fs::read(&source_config_path).unwrap(), src_cfg_bytes);
        assert_eq!(std::fs::read(&key_path).unwrap(), src_key_bytes);
        assert_eq!(
            std::fs::read(sonarr_dir.join("config.xml")).unwrap(),
            config_xml_bytes
        );
        assert_eq!(
            std::fs::read(sonarr_dir.join("sonarr.db")).unwrap(),
            sonarr_db_bytes
        );
    }

    #[tokio::test]
    async fn transition_cutover_blocks_when_target_catalog_has_fewer_series_than_source_and_unblocks_once_synced(
    ) {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-cat-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let tv_root = data_dir.join("managed-tv");
        std::fs::create_dir_all(&tv_root).unwrap();

        let sonarr_dir = base_tmp.join("apps/sonarr");
        std::fs::create_dir_all(&sonarr_dir).unwrap();
        {
            let db = monarr_db::rusqlite::Connection::open(sonarr_dir.join("sonarr.db")).unwrap();
            db.execute_batch(
                "CREATE TABLE Series(Id INTEGER PRIMARY KEY);
                 INSERT INTO Series VALUES (1);
                 CREATE TABLE RootFolders(Path TEXT NOT NULL);",
            )
            .unwrap();
            db.execute(
                "INSERT INTO RootFolders VALUES (?1)",
                [tv_root.to_string_lossy()],
            )
            .unwrap();
        }
        std::fs::write(
            sonarr_dir.join("config.xml"),
            "<Config><Port>18989</Port><ApiKey>offline-sonarr-key</ApiKey><InstanceName>Sonarr</InstanceName></Config>",
        )
        .unwrap();

        let mut cfg = test_monarr_config(&data_dir);
        cfg.media.tv_root = tv_root.clone();
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();

        rt.transition_discover(json!({
            "search_roots": [base_tmp.join("apps")],
            "probe_localhost": false,
            "use_default_paths": false,
            "docker_host": format!("unix://{}", base_tmp.join("absent.sock").display())
        }))
        .await
        .unwrap();
        rt.transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();
        rt.transition_parity().await.unwrap();

        let before_cfg = json!(&*rt.config.read().await);
        let before_overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        let blocked_req = verified_cutover_req(&rt, &["tv"], "cat-short").await;
        let blocked_err = rt.transition_cutover(blocked_req).await.unwrap_err();
        if cfg!(all(feature = "media-tv", feature = "web")) {
            let msg = blocked_err.to_string();
            assert!(msg.contains("Cutover blocked"), "{msg}");
            assert!(msg.contains("fewer series or movies"), "{msg}");
        }
        assert_eq!(json!(&*rt.config.read().await), before_cfg);
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            before_overlay
        );

        let now = Utc::now();
        rt.db
            .upsert_catalog_item(&monarr_core::CatalogItem {
                id: "tv-1".into(),
                kind: MediaKind::Tv,
                title: "Offline Series".into(),
                year: Some(2024),
                external_id: Some("tvdb:1".into()),
                monitored: true,
                quality_profile: "default".into(),
                root_path: tv_root.join("Offline Series"),
                status: "continuing".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        let unblock_req = verified_cutover_req(&rt, &["tv"], "cat-unblocked").await;
        let cut = rt.transition_cutover(unblock_req).await;
        if cfg!(all(feature = "media-tv", feature = "web")) {
            assert_eq!(cut.unwrap()["dry_run"], false);
        } else {
            assert!(cut.is_err());
        }
    }

    #[tokio::test]
    async fn revert_failed_transition_apply_preserves_plex_runtime_kv_when_sync_fails_halfway() {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-kv-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let cfg = test_monarr_config(&data_dir);
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();

        let orig_plex = json!({
            "enabled": true,
            "url": "http://127.0.0.1:32400",
            "sentinel": "keep-me"
        });
        let orig_routes = json!({ "orig.example": "qbittorrent" });
        let orig_backend = json!("qbittorrent");
        let unrelated = json!({ "keep": 1 });

        rt.db
            .set_kv("plex:runtime_config", &orig_plex)
            .await
            .unwrap();
        rt.db
            .set_kv("clients:tracker_routes", &orig_routes)
            .await
            .unwrap();
        rt.db
            .set_kv("clients:default_backend", &orig_backend)
            .await
            .unwrap();
        rt.db
            .set_kv("custom:unrelated_kv", &unrelated)
            .await
            .unwrap();

        let prev_overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        let prev_tracker_routes_kv = rt.db.get_kv("clients:tracker_routes").await.unwrap();
        let prev_default_backend_kv = rt.db.get_kv("clients:default_backend").await.unwrap();
        let prev_plex_runtime_kv = rt.db.get_kv("plex:runtime_config").await.unwrap();

        // Simulate mutated KV state from a failed apply.
        rt.db
            .set_kv(
                "plex:runtime_config",
                &json!({ "enabled": false, "url": "http://mutated:32400" }),
            )
            .await
            .unwrap();
        rt.db
            .set_kv(
                "clients:tracker_routes",
                &json!({ "mutated.example": "transmission" }),
            )
            .await
            .unwrap();

        // Fail sync_live_subsystems_from_config halfway at clients:default_backend
        // before it reaches plex:runtime_config.
        rt.db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_default_backend_kv
                     BEFORE INSERT ON kv_settings
                     WHEN new.key = 'clients:default_backend'
                     BEGIN
                         SELECT RAISE(ABORT, 'injected halfway sync failure');
                     END;",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

        rt.revert_failed_transition_apply_with_candidate(
            &cfg,
            None,
            prev_overlay.as_ref(),
            prev_tracker_routes_kv.as_ref(),
            prev_default_backend_kv.as_ref(),
            prev_plex_runtime_kv.as_ref(),
            &[],
            "cutover",
        )
        .await;

        assert_eq!(
            rt.db.get_kv("plex:runtime_config").await.unwrap(),
            Some(orig_plex)
        );
        assert_eq!(
            rt.db.get_kv("clients:tracker_routes").await.unwrap(),
            Some(orig_routes)
        );
        assert_eq!(
            rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
            Some(unrelated.clone())
        );

        // Also verify original absence (None) is preserved when sync fails halfway.
        rt.db
            .with_conn(|conn| {
                conn.execute_batch("DELETE FROM kv_settings WHERE key = 'plex:runtime_config';")
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        let absent_plex = rt.db.get_kv("plex:runtime_config").await.unwrap();
        assert_eq!(absent_plex, None);

        rt.db
            .set_kv(
                "plex:runtime_config",
                &json!({ "enabled": true, "url": "http://mutated:32400" }),
            )
            .await
            .unwrap();

        rt.revert_failed_transition_apply_with_candidate(
            &cfg,
            None,
            prev_overlay.as_ref(),
            prev_tracker_routes_kv.as_ref(),
            prev_default_backend_kv.as_ref(),
            absent_plex.as_ref(),
            &[],
            "rollback",
        )
        .await;

        assert_eq!(rt.db.get_kv("plex:runtime_config").await.unwrap(), None);
        assert_eq!(
            rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
            Some(unrelated)
        );
    }

    #[tokio::test]
    async fn transition_rollback_preserves_absent_and_persisted_route_and_plex_kv() {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-kv-rb-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let cfg = test_monarr_config(&data_dir);
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        assert_eq!(rt.db.get_kv("clients:tracker_routes").await.unwrap(), None);
        assert_eq!(rt.db.get_kv("clients:default_backend").await.unwrap(), None);
        assert_eq!(rt.db.get_kv("plex:runtime_config").await.unwrap(), None);

        rt.transition_discover(json!({
            "search_roots": [base_tmp.join("empty")],
            "probe_localhost": false,
            "use_default_paths": false
        }))
        .await
        .unwrap();
        let sh = rt
            .transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();
        let pre_shadow_id = sh["snapshot_id"].as_str().unwrap().to_string();

        // Shadow sync persists normalized route/plex KV keys.
        assert!(rt
            .db
            .get_kv("clients:tracker_routes")
            .await
            .unwrap()
            .is_some());
        assert!(rt
            .db
            .get_kv("clients:default_backend")
            .await
            .unwrap()
            .is_some());
        #[cfg(feature = "plex")]
        assert!(rt.db.get_kv("plex:runtime_config").await.unwrap().is_some());

        // Rolling back to pre-shadow restores original absence (None) for all three keys.
        rt.transition_rollback(json!({
            "dry_run": false,
            "snapshot_id": pre_shadow_id
        }))
        .await
        .unwrap();
        assert_eq!(rt.db.get_kv("clients:tracker_routes").await.unwrap(), None);
        assert_eq!(rt.db.get_kv("clients:default_backend").await.unwrap(), None);
        assert_eq!(rt.db.get_kv("plex:runtime_config").await.unwrap(), None);

        // When keys exist before snapshot capture, rollback restores them verbatim.
        let orig_routes = json!({ "orig.example": "qbittorrent" });
        let orig_backend = json!("qbittorrent");
        let orig_plex =
            json!({ "enabled": true, "url": "http://127.0.0.1:32400", "sentinel": "keep" });
        rt.db
            .set_kv("clients:tracker_routes", &orig_routes)
            .await
            .unwrap();
        rt.db
            .set_kv("clients:default_backend", &orig_backend)
            .await
            .unwrap();
        rt.db
            .set_kv("plex:runtime_config", &orig_plex)
            .await
            .unwrap();

        let session_id = rt
            .db
            .get_latest_transition_session()
            .await
            .unwrap()
            .unwrap()
            .id;
        let snap_id = rt
            .capture_transition_snapshot(&session_id, "pre-cutover")
            .await
            .unwrap();

        rt.db
            .set_kv(
                "clients:tracker_routes",
                &json!({ "mutated.example": "transmission" }),
            )
            .await
            .unwrap();
        rt.db
            .set_kv("clients:default_backend", &json!("transmission"))
            .await
            .unwrap();
        rt.db
            .set_kv("plex:runtime_config", &json!({ "enabled": false }))
            .await
            .unwrap();

        rt.transition_rollback(json!({
            "dry_run": false,
            "snapshot_id": snap_id
        }))
        .await
        .unwrap();

        assert_eq!(
            rt.db.get_kv("clients:tracker_routes").await.unwrap(),
            Some(orig_routes)
        );
        assert_eq!(
            rt.db.get_kv("clients:default_backend").await.unwrap(),
            Some(orig_backend)
        );
        assert_eq!(
            rt.db.get_kv("plex:runtime_config").await.unwrap(),
            Some(orig_plex)
        );
    }

    #[cfg(feature = "media-subtitles")]
    #[tokio::test]
    async fn transition_rollback_and_failed_apply_restore_live_subtitle_scheduling_policy() {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-sub-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let mut cfg = test_monarr_config(&data_dir);
        cfg.modules.set_enabled(ModuleId::MediaSubtitles, true);
        cfg.arr.subtitles.live_enabled = true;
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
        assert!(rt.registry.is_enabled_sync(ModuleId::MediaSubtitles));
        // MonarrRuntime::build registers modules without starting them; activate SubtitleModule::run.
        rt.registry
            .set_enabled(ModuleId::MediaSubtitles, true)
            .await
            .unwrap();

        let now = Utc::now();
        // Disable network subtitle providers in DB so PostProcessWorker never touches live network.
        let now_s = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        rt.db
            .with_conn(move |conn| {
                for pid in ["opensubtitles", "subdl", "podnapisi", "gestdown"] {
                    conn.execute(
                        "INSERT OR REPLACE INTO subtitle_provider_state (provider, enabled, updated_at)
                         VALUES (?1, 0, ?2)",
                        monarr_db::rusqlite::params![pid, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                Ok(())
            })
            .await
            .unwrap();
        rt.db
            .upsert_catalog_item(&monarr_core::CatalogItem {
                id: "mov-sub".into(),
                kind: MediaKind::Movie,
                title: "Subtitle Policy Movie".into(),
                year: Some(2025),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: base_tmp.clone(),
                status: "available".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        let probe_and_check_dry_run = |mf_id: &'static str, expected_dry_run: bool| {
            let rt = &rt;
            let movie_path = base_tmp.join(format!("{mf_id}.mkv"));
            async move {
                std::fs::write(&movie_path, b"not-mkv").unwrap();
                rt.db
                    .insert_media_file(&monarr_db::MediaFileEntry {
                        id: mf_id.into(),
                        quality_label: "1080p".into(),
                        score: 100,
                        ..monarr_db::MediaFileEntry::discovered(
                            "mov-sub",
                            movie_path.clone(),
                            &std::fs::metadata(&movie_path).unwrap(),
                        )
                    })
                    .await
                    .unwrap();
                let job_id = format!("bazarr:fetch:{mf_id}");
                let job = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        rt.events.publish(monarr_core::MonarrEvent::MediaProbed {
                            catalog_item_id: "mov-sub".into(),
                            media_file_id: mf_id.into(),
                            kind: MediaKind::Movie,
                            at: Utc::now(),
                        });
                        tokio::task::yield_now().await;
                        if let Some(job) = monarr_postprocess::get_postprocess_job(&rt.db, &job_id)
                            .await
                            .unwrap()
                        {
                            return job;
                        }
                    }
                })
                .await
                .expect("subtitle fetch job enqueued");
                assert_eq!(job.dry_run, expected_dry_run, "job {job_id}");
            }
        };

        probe_and_check_dry_run("mf-initial", false).await;
        let scan = rt.bazarr.scan_library(true).await.unwrap();
        assert!(scan.scanned_files >= 1);
        assert!(scan.missing_count >= 1);

        rt.transition_discover(json!({
            "search_roots": [base_tmp.join("empty")],
            "probe_localhost": false,
            "use_default_paths": false
        }))
        .await
        .unwrap();
        rt.transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();

        // Mutate live subtitle scheduling policy to dry-run (live_enabled = false).
        rt.patch_config(json!({ "arr": { "subtitles": { "live_enabled": false } } }))
            .await
            .unwrap();
        assert!(!rt.config.read().await.arr.subtitles.live_enabled);
        probe_and_check_dry_run("mf-mutated-before-revert", true).await;

        // Failed transition apply revert must restore live subtitle scheduling policy.
        let prev_overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
        let prev_tracker_routes = rt.db.get_kv("clients:tracker_routes").await.unwrap();
        let prev_default_backend = rt.db.get_kv("clients:default_backend").await.unwrap();
        let prev_plex_runtime = rt.db.get_kv("plex:runtime_config").await.unwrap();
        rt.revert_failed_transition_apply_with_candidate(
            &cfg,
            None,
            prev_overlay.as_ref(),
            prev_tracker_routes.as_ref(),
            prev_default_backend.as_ref(),
            prev_plex_runtime.as_ref(),
            &[],
            "cutover",
        )
        .await;
        assert!(rt.config.read().await.arr.subtitles.live_enabled);
        probe_and_check_dry_run("mf-after-revert", false).await;

        // Mutate again, then verify transition_rollback restores both config and live SubtitleModule.
        rt.patch_config(json!({ "arr": { "subtitles": { "live_enabled": false } } }))
            .await
            .unwrap();
        assert!(!rt.config.read().await.arr.subtitles.live_enabled);
        probe_and_check_dry_run("mf-mutated-before-rb", true).await;

        rt.transition_rollback(json!({ "dry_run": false }))
            .await
            .unwrap();
        assert!(rt.config.read().await.arr.subtitles.live_enabled);
        probe_and_check_dry_run("mf-after-rb", false).await;

        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn transition_rollback_tx_guard_rejection_preserves_intervening_kv_without_sql_writes() {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-rb-guard-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let cfg = test_monarr_config(&data_dir);
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        rt.transition_discover(json!({
            "search_roots": [base_tmp.join("empty")],
            "probe_localhost": false,
            "use_default_paths": false
        }))
        .await
        .unwrap();
        let sh = rt
            .transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();
        let snap_id = sh["snapshot_id"].as_str().unwrap().to_string();

        let prev_cfg_json = json!(&*rt.config.read().await);
        let newer_routes = json!({ "newer.example": "transmission" });
        let newer_backend = json!("transmission");
        let newer_plex = json!({ "enabled": true, "url": "http://127.0.0.1:32499" });
        let newer_overlay = json!({ "intervening": "keep-me" });

        let gate = std::sync::Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
        let rb_fut = BEFORE_ROLLBACK_TX_HOOK.scope(Some(gate.clone()), async {
            rt.transition_rollback(json!({
                "dry_run": false,
                "snapshot_id": snap_id
            }))
            .await
        });
        let driver_fut = async {
            gate.0.notified().await;
            rt.db
                .set_kv("clients:tracker_routes", &newer_routes)
                .await
                .unwrap();
            rt.db
                .set_kv("clients:default_backend", &newer_backend)
                .await
                .unwrap();
            rt.db
                .set_kv("plex:runtime_config", &newer_plex)
                .await
                .unwrap();
            rt.db
                .set_kv("runtime:config_overlay", &newer_overlay)
                .await
                .unwrap();

            rt.db
                .with_conn(|conn| {
                    conn.execute_batch(
                        "CREATE TABLE kv_write_log(op TEXT NOT NULL, key TEXT NOT NULL);
                         CREATE TRIGGER log_kv_insert AFTER INSERT ON kv_settings
                         BEGIN
                             INSERT INTO kv_write_log(op, key) VALUES ('INSERT', new.key);
                         END;
                         CREATE TRIGGER log_kv_update AFTER UPDATE ON kv_settings
                         BEGIN
                             INSERT INTO kv_write_log(op, key) VALUES ('UPDATE', new.key);
                         END;
                         CREATE TRIGGER log_kv_delete AFTER DELETE ON kv_settings
                         BEGIN
                             INSERT INTO kv_write_log(op, key) VALUES ('DELETE', old.key);
                         END;",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await
                .unwrap();

            gate.1.notify_one();
        };

        let (rb_res, _) = tokio::join!(rb_fut, driver_fut);
        assert!(rb_res.is_err(), "expected tx guard rejection");

        let logged_writes: Vec<(String, String)> = rt
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT op, key FROM kv_write_log")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
            .unwrap();
        assert!(
            logged_writes.is_empty(),
            "rejected rollback must not perform any kv_settings SQL writes, got: {logged_writes:?}"
        );

        assert_eq!(
            rt.db.get_kv("clients:tracker_routes").await.unwrap(),
            Some(newer_routes)
        );
        assert_eq!(
            rt.db.get_kv("clients:default_backend").await.unwrap(),
            Some(newer_backend)
        );
        assert_eq!(
            rt.db.get_kv("plex:runtime_config").await.unwrap(),
            Some(newer_plex)
        );
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            Some(newer_overlay)
        );
        assert_eq!(json!(&*rt.config.read().await), prev_cfg_json);

        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn transition_rollback_tx_guard_distinguishes_none_from_json_null_and_skips_clobbering_concurrent_config(
    ) {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-rb-null-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let cfg = test_monarr_config(&data_dir);
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        rt.transition_discover(json!({
            "search_roots": [base_tmp.join("empty")],
            "probe_localhost": false,
            "use_default_paths": false
        }))
        .await
        .unwrap();
        let sh = rt
            .transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();
        let snap_id = sh["snapshot_id"].as_str().unwrap().to_string();

        // Ensure clients:tracker_routes is absent (None) at rollback preflight.
        rt.db
            .with_conn(|conn| {
                conn.execute(
                    "DELETE FROM kv_settings WHERE key = 'clients:tracker_routes'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(rt.db.get_kv("clients:tracker_routes").await.unwrap(), None);

        let gate = std::sync::Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
        let rb_fut = BEFORE_ROLLBACK_TX_HOOK.scope(Some(gate.clone()), async {
            rt.transition_rollback(json!({
                "dry_run": false,
                "snapshot_id": snap_id
            }))
            .await
        });
        let driver_fut = async {
            gate.0.notified().await;
            // Intervening write of JSON null must be treated as distinct from None.
            rt.db
                .set_kv("clients:tracker_routes", &Value::Null)
                .await
                .unwrap();
            // Concurrent in-memory config change away from rollback candidate must not be clobbered.
            rt.config.write().await.web.bind_addr = "127.0.0.1:9999".to_string();
            gate.1.notify_one();
        };

        let (rb_res, _) = tokio::join!(rb_fut, driver_fut);
        assert!(rb_res.is_err(), "None -> JSON null must fail tx guard");
        assert_eq!(
            rt.db.get_kv("clients:tracker_routes").await.unwrap(),
            Some(Value::Null)
        );
        assert_eq!(rt.config.read().await.web.bind_addr, "127.0.0.1:9999");

        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn transition_rollback_gate_rejects_concurrent_patch_toggle_and_secret_mutations_and_recovers_after_tx_conflict(
    ) {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-rb-gate-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let probe_dir = base_tmp.join(format!("probe-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&probe_dir).unwrap();
        let probe_cfg = test_monarr_config(&probe_dir);
        let compiled = MonarrRuntime::build(probe_cfg).await.unwrap();
        let toggle_target = compiled
            .compiled_module_ids()
            .await
            .into_iter()
            .find(|&id| {
                if cfg!(feature = "usenet") {
                    id == ModuleId::Usenet
                } else {
                    id != ModuleId::Web
                }
            });
        compiled.shutdown(std::time::Duration::from_secs(5)).await;
        drop(compiled);

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut cfg = test_monarr_config(&data_dir);
        cfg.general.instance_name = "initial-instance".to_string();
        if let Some(m) = toggle_target {
            cfg.modules.set_enabled(m, false);
        }
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        rt.transition_discover(json!({
            "search_roots": [base_tmp.join("empty")],
            "probe_localhost": false,
            "use_default_paths": false
        }))
        .await
        .unwrap();
        let sh = rt
            .transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();
        let snap_id = sh["snapshot_id"].as_str().unwrap().to_string();

        // Advance live settings & module ownership after the snapshot so rollback must revert them,
        // and then restore them if the SQLite tx guard rejects.
        rt.patch_config(json!({
            "general": { "instance_name": "pre-rollback-live-name" }
        }))
        .await
        .unwrap();
        if let Some(m) = toggle_target {
            rt.toggle_module(m, true).await.unwrap();
            assert!(rt.registry.is_enabled_sync(m));
            assert!(rt.config.read().await.modules.is_enabled(m));
            #[cfg(feature = "usenet")]
            if m == ModuleId::Usenet {
                assert!(rt
                    .transfers
                    .registered_kinds()
                    .await
                    .contains(&TransferBackendKind::Usenet));
            }
        }

        let gate = std::sync::Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
        let rb_fut = BEFORE_ROLLBACK_TX_HOOK.scope(Some(gate.clone()), async {
            rt.transition_rollback(json!({
                "dry_run": false,
                "snapshot_id": snap_id
            }))
            .await
        });
        let driver_fut = async {
            gate.0.notified().await;

            // Concurrent patch_config, toggle_module, secrets_set/delete, and overlapping
            // non-dry rollback must all fail with retryable Policy denial without copying
            // speculative rollback values or writing to DB/vault.
            let patch_err = rt
                .patch_config(json!({
                    "general": { "instance_name": "speculative-patch-name" }
                }))
                .await
                .unwrap_err();
            assert!(
                matches!(patch_err, MonarrError::Policy(_)),
                "expected Policy denial for concurrent patch_config, got {patch_err:?}"
            );

            if let Some(m) = toggle_target {
                let toggle_err = rt.toggle_module(m, true).await.unwrap_err();
                assert!(
                    matches!(toggle_err, MonarrError::Policy(_)),
                    "expected Policy denial for concurrent toggle_module, got {toggle_err:?}"
                );
            }

            let secret_set_err = rt
                .secrets_set(
                    "btn.api_key",
                    json!({ "value": "speculative-secret-1234", "verify": false }),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(secret_set_err, MonarrError::Policy(_)),
                "expected Policy denial for concurrent secrets_set, got {secret_set_err:?}"
            );

            let secret_del_err = rt.secrets_delete("btn.api_key").await.unwrap_err();
            assert!(
                matches!(secret_del_err, MonarrError::Policy(_)),
                "expected Policy denial for concurrent secrets_delete, got {secret_del_err:?}"
            );

            let overlap_rb_err = rt
                .transition_rollback(json!({ "dry_run": false }))
                .await
                .unwrap_err();
            assert!(
                matches!(overlap_rb_err, MonarrError::Policy(_)),
                "expected Policy denial for overlapping rollback, got {overlap_rb_err:?}"
            );

            assert_ne!(
                rt.config.read().await.general.instance_name,
                "speculative-patch-name"
            );
            assert!(rt
                .db
                .get_vault_secret_blob("btn.api_key")
                .await
                .unwrap()
                .is_none());

            // Force SQLite tx guard conflict before releasing the hook.
            rt.db
                .set_kv(
                    "runtime:config_overlay",
                    &json!({ "forced_conflict": true }),
                )
                .await
                .unwrap();

            gate.1.notify_one();
        };

        let (rb_res, _) = tokio::join!(rb_fut, driver_fut);
        assert!(
            rb_res.is_err(),
            "expected forced tx conflict to reject rollback"
        );

        // Verify old settings and module worker ownership are restored after rejected rollback.
        assert_eq!(
            rt.config.read().await.general.instance_name,
            "pre-rollback-live-name"
        );
        if let Some(m) = toggle_target {
            assert!(rt.registry.is_enabled_sync(m));
            assert!(rt.config.read().await.modules.is_enabled(m));
            #[cfg(feature = "usenet")]
            if m == ModuleId::Usenet {
                assert!(rt
                    .transfers
                    .registered_kinds()
                    .await
                    .contains(&TransferBackendKind::Usenet));
            }
        }
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            Some(json!({ "forced_conflict": true }))
        );

        // Normal patch_config succeeds once the rollback gate is released.
        rt.patch_config(json!({
            "general": { "instance_name": "post-rollback-patched" }
        }))
        .await
        .unwrap();
        assert_eq!(
            rt.config.read().await.general.instance_name,
            "post-rollback-patched"
        );

        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn revert_failed_transition_apply_with_candidate_skips_clobbering_concurrent_config_and_kv(
    ) {
        let base_tmp =
            std::env::temp_dir().join(format!("monarr-tx-cand-revert-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut cfg = test_monarr_config(&data_dir);
        cfg.general.instance_name = "before-apply".to_string();
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        let prev_cfg = rt.config.read().await.clone();
        let prev_overlay = json!({ "prev": true });
        let prev_routes = json!({ "prev.example": "qbittorrent" });
        let prev_backend = json!("qbittorrent");
        let prev_plex = json!({ "enabled": false });

        let mut candidate_cfg = prev_cfg.clone();
        candidate_cfg.general.instance_name = "candidate-apply".to_string();
        let candidate_json = serde_json::to_value(&candidate_cfg).unwrap();

        // Simulate concurrent config + KV changes after the failed apply candidate.
        let concurrent_overlay = json!({ "concurrent": "keep" });
        let concurrent_routes = json!({ "concurrent.example": "transmission" });
        let concurrent_backend = json!("transmission");
        let concurrent_plex = json!({ "enabled": true, "url": "http://127.0.0.1:32401" });
        rt.db
            .set_kv("runtime:config_overlay", &concurrent_overlay)
            .await
            .unwrap();
        rt.db
            .set_kv("clients:tracker_routes", &concurrent_routes)
            .await
            .unwrap();
        rt.db
            .set_kv("clients:default_backend", &concurrent_backend)
            .await
            .unwrap();
        rt.db
            .set_kv("plex:runtime_config", &concurrent_plex)
            .await
            .unwrap();
        rt.config.write().await.general.instance_name = "concurrent-live".to_string();

        rt.revert_failed_transition_apply_with_candidate(
            &prev_cfg,
            Some(&candidate_json),
            Some(&prev_overlay),
            Some(&prev_routes),
            Some(&prev_backend),
            Some(&prev_plex),
            &[],
            "cutover",
        )
        .await;

        assert_eq!(
            rt.config.read().await.general.instance_name,
            "concurrent-live"
        );
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            Some(concurrent_overlay)
        );
        assert_eq!(
            rt.db.get_kv("clients:tracker_routes").await.unwrap(),
            Some(concurrent_routes)
        );
        assert_eq!(
            rt.db.get_kv("clients:default_backend").await.unwrap(),
            Some(concurrent_backend)
        );
        assert_eq!(
            rt.db.get_kv("plex:runtime_config").await.unwrap(),
            Some(concurrent_plex)
        );

        // When config still matches the candidate, revert restores both config and KV.
        *rt.config.write().await = candidate_cfg;
        rt.revert_failed_transition_apply_with_candidate(
            &prev_cfg,
            Some(&candidate_json),
            Some(&prev_overlay),
            Some(&prev_routes),
            Some(&prev_backend),
            Some(&prev_plex),
            &[],
            "cutover",
        )
        .await;

        assert_eq!(rt.config.read().await.general.instance_name, "before-apply");
        assert_eq!(
            rt.db.get_kv("runtime:config_overlay").await.unwrap(),
            Some(prev_overlay)
        );
        assert_eq!(
            rt.db.get_kv("clients:tracker_routes").await.unwrap(),
            Some(prev_routes)
        );
        assert_eq!(
            rt.db.get_kv("clients:default_backend").await.unwrap(),
            Some(prev_backend)
        );
        assert_eq!(
            rt.db.get_kv("plex:runtime_config").await.unwrap(),
            Some(prev_plex)
        );

        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn nntp_slot_isolation_prevents_host_collision_mixup_and_preserves_unique_and_explicit_templates(
    ) {
        let base_tmp = std::env::temp_dir().join(format!("monarr-tx-nntp-iso-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        // Pre-seed vault before runtime boot:
        // - colliding sanitized host slot `usenet.news-1.example.com.password`
        // - unambiguous host slot `usenet.news.unique.example.password`
        // - implicit host slot `usenet.news.explicit.example.password` (must never override custom template)
        {
            let cfg_seed = test_monarr_config(&data_dir);
            let db = Database::open(&cfg_seed.resolved_db_path()).unwrap();
            let (vault, _) = crate::runtime::init_persistent_vault(&data_dir, None, None).unwrap();
            for (key, val, label) in [
                (
                    "usenet.news-1.example.com.password",
                    "COLLIDED-PRIMARY-PW",
                    "Primary NNTP",
                ),
                (
                    "usenet.news.unique.example.password",
                    "UNIQUE-SIMPLE-PW",
                    "Unique NNTP",
                ),
                (
                    "usenet.news.explicit.example.password",
                    "WRONG-IMPLICIT-PW",
                    "Implicit NNTP",
                ),
                (
                    "web.auth_token",
                    "INCOMING-WEB-AUTH-TOKEN",
                    "Web Auth Token",
                ),
                (
                    "web.usenet_compat.api_key",
                    "INCOMING-USENET-COMPAT-KEY",
                    "Usenet Compat API Key",
                ),
            ] {
                let (ct, nonce) = vault.seal(key, val).unwrap();
                db.upsert_vault_secret(key, &ct, &nonce, label, "SENT...TEST")
                    .await
                    .unwrap();
            }
        }

        let mut cfg = test_monarr_config(&data_dir);
        cfg.modules.usenet = false;
        cfg.web.auth_token = Some(SecretString::new("${secret:web.auth_token}"));
        cfg.web.usenet_compat.api_key =
            Some(SecretString::new("${secret:web.usenet_compat.api_key}"));
        cfg.usenet.servers = vec![
            monarr_core::config::NntpServerConfig {
                name: "Primary".into(),
                host: "news+1.example.com".into(),
                port: 563,
                use_tls: true,
                username: Some("user-one".into()),
                password: Some(SecretString::new(
                    "${secret:usenet.news-1.example.com.password}",
                )),
                connections: 8,
                priority: 0,
            },
            monarr_core::config::NntpServerConfig {
                name: "SecondaryColliding".into(),
                host: "news/1.example.com".into(),
                port: 563,
                use_tls: true,
                username: Some("user-two".into()),
                password: None,
                connections: 8,
                priority: 1,
            },
            monarr_core::config::NntpServerConfig {
                name: "UniqueSimple".into(),
                host: "news.unique.example".into(),
                port: 563,
                use_tls: true,
                username: Some("user-unique".into()),
                password: None,
                connections: 8,
                priority: 2,
            },
            monarr_core::config::NntpServerConfig {
                name: "ExplicitCustom".into(),
                host: "news.explicit.example".into(),
                port: 563,
                use_tls: true,
                username: Some("user-explicit".into()),
                password: Some(SecretString::new("${secret:usenet.custom-slot.password}")),
                connections: 8,
                priority: 3,
            },
        ];

        let rt = MonarrRuntime::build_for_local_secrets(cfg.clone())
            .await
            .unwrap();
        assert_eq!(
            rt.base_config
                .web
                .auth_token
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("INCOMING-WEB-AUTH-TOKEN")
        );
        assert_eq!(
            rt.base_config
                .web
                .usenet_compat
                .api_key
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("INCOMING-USENET-COMPAT-KEY")
        );
        assert_eq!(
            rt.base_config.usenet.servers[0]
                .password
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("${secret:usenet.news-1.example.com.password}")
        );
        assert_eq!(
            rt.base_config.usenet.servers[3]
                .password
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("${secret:usenet.custom-slot.password}")
        );
        {
            let guard = rt.config.read().await;
            // Colliding explicit provider reference works; colliding None entry stays None.
            assert_eq!(
                guard.usenet.servers[0]
                    .password
                    .as_ref()
                    .map(|s| s.expose_secret()),
                Some("COLLIDED-PRIMARY-PW")
            );
            assert_eq!(guard.usenet.servers[1].password, None);
            // Unambiguous simple config hydrates by host.
            assert_eq!(
                guard.usenet.servers[2]
                    .password
                    .as_ref()
                    .map(|s| s.expose_secret()),
                Some("UNIQUE-SIMPLE-PW")
            );
            // Missing explicit template is cleared to Some(empty) and never falls back to implicit host slot.
            assert_eq!(
                guard.usenet.servers[3]
                    .password
                    .as_ref()
                    .map(|s| s.expose_secret()),
                Some("")
            );
        }

        // Force refresh via transition_submit_secrets:
        // - colliding explicit reference refreshes; colliding None stays None
        // - unique simple config refreshes
        // - explicit custom template resolves its own slot and is not overridden by implicit host slot
        rt.transition_submit_secrets(json!({
            "secrets": [
                { "key": "usenet.news-1.example.com.password", "value": "COLLIDED-PRIMARY-PW-V2" },
                { "key": "usenet.news.unique.example.password", "value": "UNIQUE-SIMPLE-PW-V2" },
                { "key": "usenet.custom-slot.password", "value": "CUSTOM-SLOT-PW" },
                { "key": "usenet.news.explicit.example.password", "value": "WRONG-IMPLICIT-PW-V2" }
            ]
        }))
        .await
        .unwrap();

        {
            let guard = rt.config.read().await;
            assert_eq!(
                guard.usenet.servers[0]
                    .password
                    .as_ref()
                    .map(|s| s.expose_secret()),
                Some("COLLIDED-PRIMARY-PW-V2")
            );
            assert_eq!(guard.usenet.servers[1].password, None);
            assert_eq!(
                guard.usenet.servers[2]
                    .password
                    .as_ref()
                    .map(|s| s.expose_secret()),
                Some("UNIQUE-SIMPLE-PW-V2")
            );
            assert_eq!(
                guard.usenet.servers[3]
                    .password
                    .as_ref()
                    .map(|s| s.expose_secret()),
                Some("CUSTOM-SLOT-PW")
            );
        }

        // Subsequent explicit rotation continues to match base_config template metadata.
        rt.transition_submit_secrets(json!({
            "secrets": [
                { "key": "usenet.custom-slot.password", "value": "CUSTOM-SLOT-PW-V2" }
            ]
        }))
        .await
        .unwrap();
        assert_eq!(
            rt.config.read().await.usenet.servers[3]
                .password
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("CUSTOM-SLOT-PW-V2")
        );

        rt.shutdown(std::time::Duration::from_secs(5)).await;
        drop(rt);

        // Two colliding entries both with password None stay None (no mixup) on sequential reopen.
        let mut two_none_cfg = test_monarr_config(&data_dir);
        two_none_cfg.modules.usenet = false;
        two_none_cfg.usenet.servers = vec![
            monarr_core::config::NntpServerConfig {
                name: "FirstNone".into(),
                host: "news+1.example.com".into(),
                port: 563,
                use_tls: true,
                username: Some("user-a".into()),
                password: None,
                connections: 8,
                priority: 0,
            },
            monarr_core::config::NntpServerConfig {
                name: "SecondNone".into(),
                host: "news/1.example.com".into(),
                port: 563,
                use_tls: true,
                username: Some("user-b".into()),
                password: None,
                connections: 8,
                priority: 1,
            },
        ];
        let rt2 = MonarrRuntime::build_for_local_secrets(two_none_cfg)
            .await
            .unwrap();
        {
            let guard = rt2.config.read().await;
            assert_eq!(guard.usenet.servers[0].password, None);
            assert_eq!(guard.usenet.servers[1].password, None);
        }

        rt2.shutdown(std::time::Duration::from_secs(5)).await;
        drop(rt2);

        // Enabled production runtime must fail closed when NNTP credentials are unresolved.
        let mut prod_cfg = test_monarr_config(&data_dir);
        prod_cfg.modules.usenet = true;
        prod_cfg.usenet.servers = vec![monarr_core::config::NntpServerConfig {
            name: "UnresolvedProd".into(),
            host: "news.explicit.example".into(),
            port: 563,
            use_tls: true,
            username: Some("user-prod".into()),
            password: Some(SecretString::new("${secret:usenet.missing-prod.password}")),
            connections: 8,
            priority: 0,
        }];
        let prod_res = MonarrRuntime::build(prod_cfg).await;
        assert!(
            prod_res.is_err(),
            "enabled production runtime must refuse unresolved NNTP credentials"
        );
    }

    #[tokio::test]
    async fn retired_sonarr_radarr_arr_sync_skips_vault_and_placeholders_preserving_compat_other_arr_and_offline_data(
    ) {
        let base_tmp =
            std::env::temp_dir().join(format!("monarr-tx-arr-retire-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        {
            let cfg_seed = test_monarr_config(&data_dir);
            let db = Database::open(&cfg_seed.resolved_db_path()).unwrap();
            let (vault, _) = crate::runtime::init_persistent_vault(&data_dir, None, None).unwrap();
            for (key, val, label) in [
                (
                    "arr_sync.sonarr.api_key",
                    "RETIRED-SONARR-OUTGOING",
                    "Sonarr",
                ),
                (
                    "arr_sync.radarr.api_key",
                    "RETIRED-RADARR-OUTGOING",
                    "Radarr",
                ),
                (
                    "arr_sync.prowlarr.api_key",
                    "ACTIVE-PROWLARR-KEY",
                    "Prowlarr",
                ),
                (
                    "web.sonarr_compat_api_key",
                    "LIVE-SONARR-COMPAT-KEY",
                    "Sonarr Compat",
                ),
                (
                    "web.radarr_compat_api_key",
                    "LIVE-RADARR-COMPAT-KEY",
                    "Radarr Compat",
                ),
            ] {
                let (ct, nonce) = vault.seal(key, val).unwrap();
                db.upsert_vault_secret(key, &ct, &nonce, label, "SENT...TEST")
                    .await
                    .unwrap();
            }
        }

        let mut cfg = test_monarr_config(&data_dir);
        cfg.arr_sync = vec![
            monarr_core::config::ArrSourceConfig {
                id: "sonarr".into(),
                name: "Sonarr".into(),
                kind: monarr_core::config::ArrAppKind::Sonarr,
                url: "http://127.0.0.1:8989".into(),
                api_key: SecretString::new("${secret:arr_sync.sonarr.api_key}"),
                enabled: false,
                sync_indexers: false,
                sync_library: false,
            },
            monarr_core::config::ArrSourceConfig {
                id: "radarr".into(),
                name: "Radarr".into(),
                kind: monarr_core::config::ArrAppKind::Radarr,
                url: "http://127.0.0.1:7878".into(),
                api_key: SecretString::new("[REDACTED]"),
                enabled: false,
                sync_indexers: false,
                sync_library: false,
            },
            monarr_core::config::ArrSourceConfig {
                id: "prowlarr".into(),
                name: "Prowlarr".into(),
                kind: monarr_core::config::ArrAppKind::Prowlarr,
                url: "http://127.0.0.1:9696".into(),
                api_key: SecretString::new("${secret:arr_sync.prowlarr.api_key}"),
                enabled: true,
                sync_indexers: true,
                sync_library: false,
            },
        ];

        let rt = MonarrRuntime::build(cfg).await.unwrap();
        {
            let guard = rt.config.read().await;
            // Retired Sonarr/Radarr outgoing arr_sync skipped both placeholder resolution and vault hydration.
            assert_eq!(
                guard.arr_sync[0].api_key.expose_secret(),
                "${secret:arr_sync.sonarr.api_key}"
            );
            assert_eq!(guard.arr_sync[1].api_key.expose_secret(), "[REDACTED]");
            // Other arr_sync sources still resolve.
            assert_eq!(
                guard.arr_sync[2].api_key.expose_secret(),
                "ACTIVE-PROWLARR-KEY"
            );
            // Inbound compat keys still hydrate for live incoming auth.
            assert_eq!(
                guard
                    .web
                    .sonarr_compat_api_key
                    .as_ref()
                    .map(|s| s.expose_secret()),
                Some("LIVE-SONARR-COMPAT-KEY")
            );
            assert_eq!(
                guard
                    .web
                    .radarr_compat_api_key
                    .as_ref()
                    .map(|s| s.expose_secret()),
                Some("LIVE-RADARR-COMPAT-KEY")
            );
        }
        assert_eq!(
            rt.live_web_cfg
                .read()
                .await
                .sonarr_compat_api_key
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("LIVE-SONARR-COMPAT-KEY")
        );
        assert_eq!(
            rt.live_web_cfg
                .read()
                .await
                .radarr_compat_api_key
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("LIVE-RADARR-COMPAT-KEY")
        );

        // Offline vault data remains intact.
        for (slot, expected) in [
            ("arr_sync.sonarr.api_key", "RETIRED-SONARR-OUTGOING"),
            ("arr_sync.radarr.api_key", "RETIRED-RADARR-OUTGOING"),
        ] {
            let blob = rt.db.get_vault_secret_blob(slot).await.unwrap().unwrap();
            assert_eq!(
                rt.vault
                    .open(slot, &blob.ciphertext, &blob.nonce)
                    .unwrap()
                    .expose_secret(),
                expected
            );
        }

        // Force refresh updates live incoming compat auth and active arr_sync, still skips retired Sonarr/Radarr.
        rt.transition_submit_secrets(json!({
            "secrets": [
                { "key": "arr_sync.sonarr.api_key", "value": "RETIRED-SONARR-V2" },
                { "key": "arr_sync.prowlarr.api_key", "value": "ACTIVE-PROWLARR-V2" },
                { "key": "web.sonarr_compat_api_key", "value": "LIVE-SONARR-COMPAT-V2" }
            ]
        }))
        .await
        .unwrap();

        {
            let guard = rt.config.read().await;
            assert_eq!(
                guard.arr_sync[0].api_key.expose_secret(),
                "${secret:arr_sync.sonarr.api_key}"
            );
            assert_eq!(
                guard.arr_sync[2].api_key.expose_secret(),
                "ACTIVE-PROWLARR-V2"
            );
        }
        assert_eq!(
            rt.live_web_cfg
                .read()
                .await
                .sonarr_compat_api_key
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("LIVE-SONARR-COMPAT-V2")
        );

        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    mod w04_writer_fence_exit_tests {
        use super::*;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        /// Disposable shared commit sink tracking per-writer commits, generations, and live concurrency.
        struct SharedSink {
            active_writers_in_tick: AtomicUsize,
            max_concurrent_writers: AtomicUsize,
            commits: std::sync::Mutex<Vec<(String, u64, u64)>>,
            former_seq: AtomicUsize,
            successor_seq: AtomicUsize,
        }

        impl SharedSink {
            fn new() -> Self {
                Self {
                    active_writers_in_tick: AtomicUsize::new(0),
                    max_concurrent_writers: AtomicUsize::new(0),
                    commits: std::sync::Mutex::new(Vec::new()),
                    former_seq: AtomicUsize::new(0),
                    successor_seq: AtomicUsize::new(0),
                }
            }

            fn record_commit(&self, writer: &str, generation: u64, seq: u64) {
                let prev = self.active_writers_in_tick.fetch_add(1, Ordering::SeqCst);
                let now_active = prev + 1;
                let mut cur_max = self.max_concurrent_writers.load(Ordering::SeqCst);
                while now_active > cur_max {
                    match self.max_concurrent_writers.compare_exchange_weak(
                        cur_max,
                        now_active,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    ) {
                        Ok(_) => break,
                        Err(actual) => cur_max = actual,
                    }
                }
                assert!(
                    now_active <= 1,
                    "split-brain concurrent commit detected: active={now_active}, writer={writer}"
                );
                self.commits
                    .lock()
                    .unwrap()
                    .push((writer.to_string(), generation, seq));
                self.active_writers_in_tick.fetch_sub(1, Ordering::SeqCst);
            }
        }

        /// Disposable Former Scheduler (external Sonarr/Radarr-compatible daemon + periodic writer).
        struct DisposableFormerScheduler {
            id: String,
            port: u16,
            running: Arc<AtomicBool>,
            restarting: Arc<AtomicBool>,
            own_seq: Arc<AtomicUsize>,
            sink: Arc<SharedSink>,
            server_handle: Option<tokio::task::JoinHandle<()>>,
        }

        impl DisposableFormerScheduler {
            async fn start(id: &str, sink: Arc<SharedSink>, series_count: usize) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let running = Arc::new(AtomicBool::new(true));
                let restarting = Arc::new(AtomicBool::new(false));
                let own_seq = Arc::new(AtomicUsize::new(0));
                let run_flag = running.clone();
                let series_json = if series_count > 0 {
                    r#"[{"id":1,"title":"W04 Series","year":2024,"tvdbId":99901,"monitored":true,"path":"/tv/W04","statistics":{"episodeFileCount":1,"episodeCount":1}}]"#
                } else {
                    "[]"
                };
                let series_json = series_json.to_string();
                let handle = tokio::spawn(async move {
                    loop {
                        let Ok((mut sock, _)) = listener.accept().await else {
                            break;
                        };
                        if !run_flag.load(Ordering::SeqCst) {
                            break;
                        }
                        let series_body = series_json.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 2048];
                            let n = sock.read(&mut buf).await.unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let body = if req.contains("GET /ping") {
                                r#"{"status":"OK"}"#.to_string()
                            } else if req.contains("GET /api/v3/series") {
                                series_body
                            } else if req.contains("GET /api/v3/blocklist") {
                                r#"{"records":[]}"#.to_string()
                            } else {
                                "{}".to_string()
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
                Self {
                    id: id.to_string(),
                    port,
                    running,
                    restarting,
                    own_seq,
                    sink,
                    server_handle: Some(handle),
                }
            }

            fn tick_write_if_allowed(&self) -> bool {
                if !self.running.load(Ordering::SeqCst) || self.restarting.load(Ordering::SeqCst) {
                    return false;
                }
                let next_seq = self.sink.former_seq.fetch_add(1, Ordering::SeqCst) as u64 + 1;
                self.own_seq.fetch_add(1, Ordering::SeqCst);
                self.sink.record_commit(&self.id, 0, next_seq);
                true
            }

            async fn stop(&mut self) {
                self.running.store(false, Ordering::SeqCst);
                self.restarting.store(false, Ordering::SeqCst);
                if let Some(h) = self.server_handle.take() {
                    h.abort();
                    let _ = h.await;
                }
                tokio::task::yield_now().await;
            }
        }

        #[derive(Clone, Debug)]
        enum HttpObserverBehavior {
            Valid,
            EmptyWriters,
            OmitWriter(String),
            AdvanceWriterMark(String),
            SwapObserverId(String),
            SwapObserverKind(String),
            WrongGeneration(Option<u64>),
            WrongPlanDigest(Option<String>),
            FutureEnvelopeSeconds(i64),
            FutureWriterSeconds(i64),
            StaleEnvelopeSeconds(i64),
            ExtraExternalWriter(String),
            TamperHwmContradiction,
            BadEvidenceDigest,
        }

        struct ObserverHttpControl {
            plan_digest: std::sync::RwLock<String>,
            generation: std::sync::atomic::AtomicU64,
            behavior: std::sync::RwLock<HttpObserverBehavior>,
        }

        impl ObserverHttpControl {
            fn new(plan_digest: impl Into<String>, generation: u64) -> Arc<Self> {
                Arc::new(Self {
                    plan_digest: std::sync::RwLock::new(plan_digest.into()),
                    generation: std::sync::atomic::AtomicU64::new(generation),
                    behavior: std::sync::RwLock::new(HttpObserverBehavior::Valid),
                })
            }

            fn set_binding(&self, plan_digest: &str, generation: u64) {
                *self.plan_digest.write().unwrap() = plan_digest.to_string();
                self.generation.store(generation, Ordering::SeqCst);
            }

            fn set_behavior(&self, behavior: HttpObserverBehavior) {
                *self.behavior.write().unwrap() = behavior;
            }
        }

        struct WriterHandleSnapshot {
            id: String,
            port: u16,
            running: Arc<AtomicBool>,
            restarting: Arc<AtomicBool>,
            own_seq: Arc<AtomicUsize>,
        }

        impl WriterHandleSnapshot {
            fn from_scheduler(s: &DisposableFormerScheduler) -> Self {
                Self {
                    id: s.id.clone(),
                    port: s.port,
                    running: s.running.clone(),
                    restarting: s.restarting.clone(),
                    own_seq: s.own_seq.clone(),
                }
            }
        }

        /// Independent observer external to both Former and Successor schedulers.
        struct IndependentObserver {
            observer_id: String,
        }

        impl IndependentObserver {
            fn observe_handles_bound(
                observer_id: &str,
                handles: &[WriterHandleSnapshot],
                plan_digest: &str,
                generation: u64,
                behavior: &HttpObserverBehavior,
            ) -> FenceEvidenceInput {
                let mut obs_id = observer_id.to_string();
                let mut obs_kind = "independent_external_observer".to_string();
                let mut observed_at = Utc::now();
                let mut expected_plan_digest = Some(plan_digest.to_string());
                let mut expected_generation = Some(generation);

                match behavior {
                    HttpObserverBehavior::SwapObserverId(alt) => obs_id = alt.clone(),
                    HttpObserverBehavior::SwapObserverKind(alt) => obs_kind = alt.clone(),
                    HttpObserverBehavior::WrongGeneration(alt) => expected_generation = *alt,
                    HttpObserverBehavior::WrongPlanDigest(alt) => {
                        expected_plan_digest = alt.clone()
                    }
                    HttpObserverBehavior::FutureEnvelopeSeconds(secs) => {
                        observed_at += chrono::Duration::seconds(*secs);
                    }
                    HttpObserverBehavior::StaleEnvelopeSeconds(secs) => {
                        observed_at -= chrono::Duration::seconds(*secs);
                    }
                    _ => {}
                }

                let mut statuses = Vec::new();
                let mut writer_marks = BTreeMap::new();
                for (idx, h) in handles.iter().enumerate() {
                    let is_running = h.running.load(Ordering::SeqCst);
                    let is_restarting = h.restarting.load(Ordering::SeqCst);
                    let (state, stopped) = if is_restarting {
                        (WriterRuntimeState::Restarting, false)
                    } else if is_running {
                        (WriterRuntimeState::Active, false)
                    } else {
                        (WriterRuntimeState::Stopped, true)
                    };
                    let mut hwm_seq = h.own_seq.load(Ordering::SeqCst) as u64;
                    if matches!(behavior, HttpObserverBehavior::AdvanceWriterMark(id) if id == &h.id)
                    {
                        hwm_seq += 1;
                    }
                    let mut st_observed_at = observed_at;
                    if let HttpObserverBehavior::FutureWriterSeconds(secs) = behavior {
                        if idx == 0 {
                            st_observed_at = Utc::now() + chrono::Duration::seconds(*secs);
                        }
                    }
                    let hwm_map = BTreeMap::from([("former_sink_seq".into(), json!(hwm_seq))]);
                    if !matches!(behavior, HttpObserverBehavior::OmitWriter(ref omit) if omit == &h.id)
                        && !matches!(behavior, HttpObserverBehavior::EmptyWriters)
                    {
                        statuses.push(ObservedWriterStatus {
                            writer_id: h.id.clone(),
                            app_id: h.id.clone(),
                            state,
                            cannot_write: stopped,
                            process_stopped: stopped,
                            schedule_disabled: stopped,
                            queue_quiesced: stopped,
                            pid: if is_running { Some(42424) } else { None },
                            endpoint: Some(format!("http://127.0.0.1:{}", h.port)),
                            high_water_mark: hwm_map,
                            observed_at: st_observed_at,
                            detail: Some(format!("observed state={state:?} hwm={hwm_seq}")),
                        });
                        writer_marks.insert(h.id.clone(), json!({ "former_sink_seq": hwm_seq }));
                    }
                }

                if let HttpObserverBehavior::ExtraExternalWriter(rogue_id) = behavior {
                    writer_marks.insert(rogue_id.clone(), json!({ "former_sink_seq": 1 }));
                }
                if matches!(behavior, HttpObserverBehavior::TamperHwmContradiction) {
                    if let Some(first_id) = statuses.first().map(|s| s.writer_id.clone()) {
                        writer_marks.insert(first_id, json!({ "former_sink_seq": 999_999 }));
                    }
                }

                let hwm = ExternalHighWaterMark {
                    observed_at,
                    writer_marks,
                    mark_digest: String::new(),
                }
                .with_digest();
                let mut ev = FenceEvidenceInput {
                    observer_id: obs_id,
                    observer_kind: obs_kind,
                    observed_at,
                    max_age_seconds: Some(300),
                    expected_plan_digest,
                    expected_generation,
                    writer_statuses: statuses,
                    external_high_water_mark: hwm,
                    evidence_digest: String::new(),
                };
                ev.evidence_digest = if matches!(behavior, HttpObserverBehavior::BadEvidenceDigest)
                {
                    "forged-invalid-digest".into()
                } else {
                    ev.compute_canonical_digest()
                };
                ev
            }

            fn observe_bound(
                &self,
                former: &DisposableFormerScheduler,
                plan_digest: &str,
                generation: u64,
            ) -> FenceEvidenceInput {
                Self::observe_handles_bound(
                    &self.observer_id,
                    &[WriterHandleSnapshot::from_scheduler(former)],
                    plan_digest,
                    generation,
                    &HttpObserverBehavior::Valid,
                )
            }

            async fn serve_http_continuous_multi(
                &self,
                formers: &[&DisposableFormerScheduler],
                control: Arc<ObserverHttpControl>,
            ) -> (u16, tokio::task::JoinHandle<()>) {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let observer_id = self.observer_id.clone();
                let snapshots: Vec<WriterHandleSnapshot> = formers
                    .iter()
                    .map(|f| WriterHandleSnapshot::from_scheduler(f))
                    .collect();
                let handle = tokio::spawn(async move {
                    while let Ok((mut sock, _)) = listener.accept().await {
                        let pd = control.plan_digest.read().unwrap().clone();
                        let generation = control.generation.load(Ordering::SeqCst);
                        let behavior = control.behavior.read().unwrap().clone();
                        let ev = Self::observe_handles_bound(
                            &observer_id,
                            &snapshots,
                            &pd,
                            generation,
                            &behavior,
                        );
                        let body = serde_json::to_string(&ev).unwrap();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 1024];
                            let _ = sock.read(&mut buf).await;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        });
                    }
                });
                (port, handle)
            }

            async fn serve_http_continuous(
                &self,
                former: &DisposableFormerScheduler,
                control: Arc<ObserverHttpControl>,
            ) -> (u16, tokio::task::JoinHandle<()>) {
                self.serve_http_continuous_multi(&[former], control).await
            }
        }

        async fn cutover_binding(rt: &MonarrRuntime, domains: &[&str]) -> (String, u64) {
            let dry = rt
                .transition_cutover(json!({
                    "domains": domains,
                    "dry_run": true,
                }))
                .await
                .unwrap();
            let pd = dry["writer_fence"]["plan_digest"]
                .as_str()
                .expect("dry-run plan_digest")
                .to_string();
            let generation = dry["writer_fence"]["next_generation"]
                .as_u64()
                .expect("dry-run next_generation");
            (pd, generation)
        }

        /// Disposable Successor Scheduler wrapper around `MonarrRuntime` enforcing pre-write fence revalidation.
        async fn successor_tick_write_if_authorized(
            rt: &MonarrRuntime,
            sink: &SharedSink,
            observer_ev: Option<&FenceEvidenceInput>,
        ) -> Result<u64> {
            let journal = rt.revalidate_writer_fence_before_write(observer_ev).await?;
            let seq = sink.successor_seq.fetch_add(1, Ordering::SeqCst) as u64 + 1;
            sink.record_commit("monarr-successor", journal.generation, seq);
            Ok(seq)
        }

        async fn setup_w04_stack(
            prefix: &str,
            former_port: u16,
        ) -> (
            PathBuf,
            TempCleanup,
            PathBuf,
            PathBuf,
            MonarrConfig,
            std::sync::Arc<MonarrRuntime>,
        ) {
            setup_w04_stack_with_opts(prefix, former_port, false).await
        }

        async fn setup_w04_stack_with_opts(
            prefix: &str,
            former_port: u16,
            enable_production_modules: bool,
        ) -> (
            PathBuf,
            TempCleanup,
            PathBuf,
            PathBuf,
            MonarrConfig,
            std::sync::Arc<MonarrRuntime>,
        ) {
            let base_tmp = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&base_tmp).unwrap();
            let cleanup = TempCleanup(base_tmp.clone());

            let data_dir = base_tmp.join("data");
            std::fs::create_dir_all(&data_dir).unwrap();
            let tv_root = base_tmp.join("media/tv");
            std::fs::create_dir_all(&tv_root).unwrap();

            let sonarr_dir = base_tmp.join("apps/sonarr");
            std::fs::create_dir_all(&sonarr_dir).unwrap();
            {
                let db =
                    monarr_db::rusqlite::Connection::open(sonarr_dir.join("sonarr.db")).unwrap();
                db.execute_batch(
                    "CREATE TABLE Series(Id INTEGER PRIMARY KEY, Title TEXT);
                     INSERT INTO Series VALUES (1, 'W04 Series');
                     CREATE TABLE RootFolders(Path TEXT NOT NULL);
                     CREATE TABLE ScheduledTasks(Id INTEGER PRIMARY KEY, TypeName TEXT NOT NULL, Interval INTEGER NOT NULL);
                     INSERT INTO ScheduledTasks VALUES (1, 'NzbDrone.Core.Tv.Commands.RefreshSeriesCommand', 360);",
                )
                .unwrap();
                db.execute(
                    "INSERT INTO RootFolders VALUES (?1)",
                    [tv_root.to_string_lossy()],
                )
                .unwrap();
            }
            std::fs::write(
                sonarr_dir.join("config.xml"),
                format!("<Config><Port>{former_port}</Port><ApiKey>w04-sonarr-key</ApiKey><InstanceName>Sonarr</InstanceName></Config>"),
            )
            .unwrap();

            let mut cfg = test_monarr_config(&data_dir);
            cfg.modules.set_enabled(ModuleId::Usenet, false);
            cfg.modules.set_enabled(ModuleId::MediaTv, false);
            if enable_production_modules {
                cfg.modules.set_enabled(ModuleId::BtExternal, true);
                cfg.modules.set_enabled(ModuleId::Guardian, true);
                cfg.modules.set_enabled(ModuleId::Retention, true);
                cfg.arr.retention.dry_run = false;
                cfg.guardian.dry_run = false;
            }
            cfg.media.tv_root = tv_root.clone();
            cfg.clients.tracker_routes.insert(
                "custom-unrelated.example".into(),
                TransferBackendKind::Qbittorrent,
            );
            let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();

            rt.db
                .set_kv("custom:unrelated_kv", &json!({ "keep": "w04-sentinel" }))
                .await
                .unwrap();
            let now = Utc::now();
            rt.db
                .upsert_catalog_item(&monarr_core::CatalogItem {
                    id: "tv-1".into(),
                    kind: MediaKind::Tv,
                    title: "W04 Series".into(),
                    year: Some(2024),
                    external_id: Some("tvdb:99901".into()),
                    monitored: true,
                    quality_profile: "default".into(),
                    root_path: tv_root.join("W04 Series"),
                    status: "continuing".into(),
                    metadata_json: json!({}),
                    created_at: now,
                    updated_at: now,
                })
                .await
                .unwrap();

            rt.transition_discover(json!({
                "search_roots": [base_tmp.join("apps")],
                "probe_localhost": false,
                "use_default_paths": false,
                "docker_host": format!("unix://{}", base_tmp.join("absent.sock").display())
            }))
            .await
            .unwrap();
            rt.transition_shadow_sync(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_parity().await.unwrap();

            (base_tmp, cleanup, tv_root, sonarr_dir, cfg, rt)
        }

        #[tokio::test]
        async fn w04_disposable_schedulers_active_restarting_and_unverifiable_block_switch_and_enforce_single_writer(
        ) {
            if !cfg!(all(feature = "media-tv", feature = "web")) {
                return;
            }
            let sink = Arc::new(SharedSink::new());
            let mut former = DisposableFormerScheduler::start("sonarr", sink.clone(), 1).await;
            let observer = IndependentObserver {
                observer_id: "systemd-cgroup-observer".into(),
            };
            let (_base, _cleanup, _tv_root, _sonarr_dir, _cfg, rt) =
                setup_w04_stack("monarr-w04-sched", former.port).await;

            // Former writes once cleanly while active.
            assert!(former.tick_write_if_allowed());
            assert!(
                successor_tick_write_if_authorized(&rt, &sink, None)
                    .await
                    .is_err(),
                "successor must never write without committed fence"
            );

            let (plan_digest, next_gen) = cutover_binding(&rt, &["tv"]).await;

            // 1. Even with module enabled in config and scorecard=Ready, active former or missing fence blocks switch.
            let active_ev = observer.observe_bound(&former, &plan_digest, next_gen);
            assert!(rt
                .transition_cutover(json!({ "domains": ["tv"], "dry_run": false }))
                .await
                .is_err());
            rt.registry
                .set_enabled(ModuleId::MediaTv, true)
                .await
                .unwrap();
            assert!(rt
                .transition_cutover(json!({
                    "domains": ["tv"],
                    "dry_run": false,
                    "actor": "w04-op",
                    "fence_evidence": active_ev,
                }))
                .await
                .is_err());
            assert!(rt.config.read().await.media.tv_automation_dry_run);
            assert!(
                successor_tick_write_if_authorized(&rt, &sink, Some(&active_ev))
                    .await
                    .is_err()
            );
            rt.registry
                .set_enabled(ModuleId::MediaTv, false)
                .await
                .unwrap();

            // Self-attestation observer ("monarr") must also be rejected even with a valid digest.
            let mut self_ev = active_ev.clone();
            self_ev.observer_id = "monarr".into();
            self_ev.evidence_digest = self_ev.compute_canonical_digest();
            assert!(rt
                .transition_cutover(json!({
                    "domains": ["tv"],
                    "dry_run": false,
                    "fence_evidence": self_ev,
                }))
                .await
                .is_err());

            // 2. Restarting former writer must block switch.
            former.restarting.store(true, Ordering::SeqCst);
            let restarting_ev = observer.observe_bound(&former, &plan_digest, next_gen);
            assert!(rt
                .transition_cutover(json!({
                    "domains": ["tv"],
                    "dry_run": false,
                    "fence_evidence": restarting_ev,
                }))
                .await
                .is_err());

            // 3. Unverifiable / unreachable observer URL must block switch and keep successor inert.
            assert!(rt
                .transition_cutover(json!({
                    "domains": ["tv"],
                    "dry_run": false,
                    "observer_url": "http://127.0.0.1:9/unverifiable",
                }))
                .await
                .is_err());
            assert!(rt.config.read().await.media.tv_automation_dry_run);
            assert!(!rt.registry.is_enabled_sync(ModuleId::MediaTv));

            // 4. Stop former scheduler; fetch verified independent observer fence over HTTP observer URL.
            former.stop().await;
            assert!(!former.tick_write_if_allowed());
            let stopped_ev = observer.observe_bound(&former, &plan_digest, next_gen);
            let obs_ctrl = ObserverHttpControl::new(&plan_digest, next_gen);
            let (obs_port, obs_handle) = observer.serve_http_continuous(&former, obs_ctrl).await;

            let cut = rt
                .transition_cutover(json!({
                    "domains": ["tv"],
                    "dry_run": false,
                    "actor": "w04-release-operator",
                    "observer_url": format!("http://127.0.0.1:{obs_port}/fence"),
                }))
                .await
                .unwrap();
            assert_eq!(cut["writer_fence"]["ownership_state"], "successor_active");
            assert_eq!(cut["writer_fence"]["generation"], 1);
            assert_eq!(cut["writer_fence"]["actor"], "w04-release-operator");
            assert_eq!(cut["writer_fence"]["intended_owner"], "monarr:tv");
            assert!(cut["writer_fence"]["plan_digest"]
                .as_str()
                .is_some_and(|s| s.len() == 64));
            assert_eq!(
                cut["writer_fence"]["external_high_water_mark"]["writer_marks"]["sonarr"]
                    ["former_sink_seq"],
                1
            );
            assert_eq!(cut["writer_fence"]["readback"]["modules_matched"], true);
            assert_eq!(cut["writer_fence"]["readback"]["routes_matched"], true);
            assert_eq!(cut["writer_fence"]["readback"]["overlay_matched"], true);
            assert_eq!(cut["writer_fence"]["readback"]["unrelated_preserved"], true);

            // Persisted journal contains all durable W04 fields.
            let persisted = rt.load_writer_fence_journal().await.unwrap().unwrap();
            assert_eq!(persisted.generation, 1);
            assert_eq!(persisted.actor, "w04-release-operator");
            assert_eq!(persisted.intended_owner, "monarr:tv");
            assert!(persisted.expected_prior_values.tv_automation_dry_run);
            assert!(!persisted.protected_resources.is_empty());
            assert!(!persisted.step_outcomes.is_empty());

            // Successor now authorized for single-writer commits; former cannot write.
            let seq = successor_tick_write_if_authorized(&rt, &sink, Some(&stopped_ev))
                .await
                .unwrap();
            assert_eq!(seq, 1);
            assert_eq!(sink.max_concurrent_writers.load(Ordering::SeqCst), 1);

            // Missing live observer with no hook/URL must fail closed immediately (no 300s fallback)
            // when cleared, even while journal is fresh.
            let _ = rt
                .db
                .with_conn(|conn| {
                    conn.execute(
                        "DELETE FROM kv_settings WHERE key = ?1",
                        [FENCE_OBSERVER_URL_KV_KEY],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await
                .unwrap();
            assert!(
                successor_tick_write_if_authorized(&rt, &sink, None)
                    .await
                    .is_err(),
                "missing live observer must fail closed immediately without 300s fallback"
            );

            // Unrelated KV & disabled Usenet module preserved cleanly.
            assert_eq!(
                rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
                Some(json!({ "keep": "w04-sentinel" }))
            );
            assert!(!rt.registry.is_enabled_sync(ModuleId::Usenet));

            obs_handle.abort();
            let _ = obs_handle.await;
            rt.shutdown(std::time::Duration::from_secs(5)).await;
        }

        #[tokio::test]
        async fn w04_interruption_before_and_after_every_authority_change_holds_both_stopped_and_proves_at_most_one_writer(
        ) {
            if !cfg!(all(feature = "media-tv", feature = "web")) {
                return;
            }
            let sink = Arc::new(SharedSink::new());
            let mut former = DisposableFormerScheduler::start("sonarr", sink.clone(), 1).await;
            let observer = IndependentObserver {
                observer_id: "w04-fault-observer".into(),
            };
            let (_base, _cleanup, _tv_root, _sonarr_dir, cfg, rt) =
                setup_w04_stack("monarr-w04-interrupt", former.port).await;

            assert!(former.tick_write_if_allowed());
            former.stop().await;

            // Interrupt before journal, after journal/before apply, after readback before commit:
            for stage in [
                CutoverFaultStage::BeforeFenceJournal,
                CutoverFaultStage::AfterFenceJournalBeforeApply,
                CutoverFaultStage::AfterReadbackBeforeCommit,
            ] {
                let (pd, gen) = cutover_binding(&rt, &["tv"]).await;
                let ev = observer.observe_bound(&former, &pd, gen);
                let req = json!({
                    "domains": ["tv"],
                    "dry_run": false,
                    "actor": "w04-interrupt-op",
                    "fence_evidence": ev.clone(),
                });
                let err = CUTOVER_FAULT_STAGE
                    .scope(
                        std::cell::Cell::new(Some(stage)),
                        rt.transition_cutover(req),
                    )
                    .await
                    .unwrap_err();
                assert!(!err.to_string().is_empty());
                // At every interrupted point: Former is stopped, Successor stays dry_run/disabled and cannot commit!
                assert!(!former.tick_write_if_allowed());
                assert!(rt.config.read().await.media.tv_automation_dry_run);
                assert!(!rt.registry.is_enabled_sync(ModuleId::MediaTv));
                assert!(successor_tick_write_if_authorized(&rt, &sink, Some(&ev))
                    .await
                    .is_err());
            }

            // Simulate mid-flight crash state (`FencedVerified` left incomplete across restart):
            // revalidation & status MUST classify ownership unresolved and hold BOTH stopped!
            let interrupted_journal = rt.load_writer_fence_journal().await.unwrap().unwrap();
            let mut mid_flight = interrupted_journal.clone();
            mid_flight.ownership_state = WriterOwnershipState::FencedVerified;
            rt.save_writer_fence_journal(&mid_flight).await.unwrap();
            rt.shutdown(std::time::Duration::from_secs(5)).await;
            drop(rt);

            let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
            let st = rt.transition_status().await.unwrap();
            assert_eq!(
                st["writer_fence"]["ownership_state"],
                "unresolved_hold_both_stopped"
            );
            let (pd_held, gen_held) = cutover_binding(&rt, &["tv"]).await;
            let held_ev = observer.observe_bound(&former, &pd_held, gen_held);
            assert!(
                successor_tick_write_if_authorized(&rt, &sink, Some(&held_ev))
                    .await
                    .is_err()
            );
            assert!(rt.config.read().await.media.tv_automation_dry_run);

            // Clean retry commits SuccessorActive cleanly (after re-reading next generation following the hold bump).
            let (pd_retry, gen_retry) = cutover_binding(&rt, &["tv"]).await;
            let retry_ev = observer.observe_bound(&former, &pd_retry, gen_retry);
            let cut = rt
                .transition_cutover(json!({
                    "domains": ["tv"],
                    "dry_run": false,
                    "actor": "w04-interrupt-op",
                    "fence_evidence": retry_ev,
                }))
                .await
                .unwrap();
            assert_eq!(cut["writer_fence"]["ownership_state"], "successor_active");
            let gen = cut["writer_fence"]["generation"].as_u64().unwrap();
            assert!(gen >= 2);
            let committed_ev = observer.observe_bound(&former, &pd_retry, gen);
            assert!(
                successor_tick_write_if_authorized(&rt, &sink, Some(&committed_ev))
                    .await
                    .is_ok()
            );

            let rb = rt
                .transition_rollback(json!({ "dry_run": false }))
                .await
                .unwrap();
            assert_eq!(rb["readback"]["modules_matched"], true);
            assert!(
                successor_tick_write_if_authorized(&rt, &sink, Some(&committed_ev))
                    .await
                    .is_err()
            );
            assert!(!former.tick_write_if_allowed());
            assert_eq!(
                rt.load_writer_fence_journal()
                    .await
                    .unwrap()
                    .unwrap()
                    .ownership_state,
                WriterOwnershipState::RolledBackHeld
            );
            assert!(sink.max_concurrent_writers.load(Ordering::SeqCst) <= 1);

            rt.shutdown(std::time::Duration::from_secs(5)).await;
        }

        #[tokio::test]
        async fn w04_restart_and_prewrite_revalidation_invalidates_on_config_mount_owner_schedule_changes_and_blocks_overlaps_hooks_clients(
        ) {
            if !cfg!(all(feature = "media-tv", feature = "web")) {
                return;
            }
            let sink = Arc::new(SharedSink::new());
            let mut former = DisposableFormerScheduler::start("sonarr", sink.clone(), 1).await;
            let observer = IndependentObserver {
                observer_id: "w04-drift-observer".into(),
            };
            let (base_tmp, _cleanup, tv_root, sonarr_dir, mut cfg, rt) =
                setup_w04_stack("monarr-w04-drift", former.port).await;

            // A. Overlapping root via symlink + custom script hook + external scheduler block patch eligibility.
            let conflict_tmp = base_tmp.join("conflict-check");
            std::fs::create_dir_all(&conflict_tmp).unwrap();
            #[cfg(unix)]
            {
                let alias = conflict_tmp.join("tv_alias");
                std::os::unix::fs::symlink(&tv_root, &alias).unwrap();
                let mut dup_report: DiscoveryReport = serde_json::from_value(
                    rt.db
                        .get_latest_transition_session()
                        .await
                        .unwrap()
                        .unwrap()
                        .discovery_json,
                )
                .unwrap();
                let mut rival = dup_report.apps[0].clone();
                rival.id = "sonarr-rival".into();
                rival.root_folders = vec![alias];
                dup_report.apps.push(rival);
                let cut_dup = monarr_transition::build_cutover_patch(
                    &dup_report,
                    &CutoverRequest {
                        domains: vec![CutoverDomain::Tv],
                        enable_compat_shims: true,
                        migrate_non_whitelist_transfers: false,
                        dry_run: false,
                    },
                );
                assert!(
                    cut_dup.domains.is_empty(),
                    "overlapping symlinked root must block cutover: {cut_dup:?}"
                );
            }
            {
                let mut hook_report: DiscoveryReport = serde_json::from_value(
                    rt.db
                        .get_latest_transition_session()
                        .await
                        .unwrap()
                        .unwrap()
                        .discovery_json,
                )
                .unwrap();
                hook_report.apps[0].metadata.insert(
                    "external_hooks".into(),
                    json!([{ "name": "hook-move", "implementation": "CustomScript", "enabled": true, "mutating": true }]),
                );
                let cut_hook = monarr_transition::build_cutover_patch(
                    &hook_report,
                    &CutoverRequest {
                        domains: vec![CutoverDomain::Tv],
                        ..Default::default()
                    },
                );
                assert!(
                    cut_hook.domains.is_empty(),
                    "active hook must block cutover"
                );

                hook_report.apps[0].metadata.remove("external_hooks");
                hook_report.apps[0].metadata.insert(
                    "external_schedulers".into(),
                    json!([{ "id": "cron-job", "schedule": "* * * * *", "active": true }]),
                );
                let cut_sched = monarr_transition::build_cutover_patch(
                    &hook_report,
                    &CutoverRequest {
                        domains: vec![CutoverDomain::Tv],
                        ..Default::default()
                    },
                );
                assert!(
                    cut_sched.domains.is_empty(),
                    "active external scheduler must block cutover"
                );
            }

            // B. Complete valid cutover cleanly with a live observer bound for clean restart verification.
            former.stop().await;
            let drift_hook = Arc::new(LiveHookObserver {
                observer_id: observer.observer_id.clone(),
                former_id: former.id.clone(),
                former_port: former.port,
                running: former.running.clone(),
                restarting: former.restarting.clone(),
                own_seq: former.own_seq.clone(),
                plan_digest: std::sync::RwLock::new(String::new()),
                generation: std::sync::atomic::AtomicU64::new(0),
            });
            rt.set_independent_fence_observer(drift_hook.clone());
            let (pd1, gen1) = cutover_binding(&rt, &["tv"]).await;
            drift_hook.set_binding(&pd1, gen1);
            let ev1 = observer.observe_bound(&former, &pd1, gen1);
            rt.transition_cutover(json!({
                "domains": ["tv"],
                "dry_run": false,
                "actor": "w04-drift-op",
                "fence_evidence": ev1,
            }))
            .await
            .unwrap();

            // Restart preserves valid authority when nothing drifted.
            rt.shutdown(std::time::Duration::from_secs(5)).await;
            drop(rt);
            let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
            assert!(successor_tick_write_if_authorized(&rt, &sink, Some(&ev1))
                .await
                .is_ok());

            // 1. Config change invalidates stale evidence & holds both stopped.
            {
                let mut c = rt.config.write().await;
                c.clients.default_backend = TransferBackendKind::Transmission;
            }
            let cfg_err = successor_tick_write_if_authorized(&rt, &sink, Some(&ev1))
                .await
                .unwrap_err();
            assert!(
                cfg_err.to_string().contains("configuration changed"),
                "{cfg_err}"
            );
            assert!(rt.config.read().await.media.tv_automation_dry_run);
            assert!(!rt.registry.is_enabled_sync(ModuleId::MediaTv));

            // Restore & re-verify for Mount drift check.
            rt.transition_rollback(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_shadow_sync(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_parity().await.unwrap();
            let (pd2, gen2) = cutover_binding(&rt, &["tv"]).await;
            drift_hook.set_binding(&pd2, gen2);
            let ev2 = observer.observe_bound(&former, &pd2, gen2);
            rt.transition_cutover(json!({
                "domains": ["tv"],
                "dry_run": false,
                "actor": "w04-drift-op",
                "fence_evidence": ev2,
            }))
            .await
            .unwrap();

            // 2. Mount/root path change invalidates stale evidence & holds both stopped.
            let alt_tv_root = base_tmp.join("media/tv-moved");
            std::fs::create_dir_all(&alt_tv_root).unwrap();
            {
                let mut c = rt.config.write().await;
                c.media.tv_root = alt_tv_root;
            }
            let mount_err = successor_tick_write_if_authorized(&rt, &sink, Some(&ev2))
                .await
                .unwrap_err();
            assert!(
                mount_err.to_string().contains("mount or canonical root"),
                "{mount_err}"
            );
            assert!(rt.config.read().await.media.tv_automation_dry_run);

            // Restore tv_root, rollback & re-verify for Owner drift check.
            {
                let mut c = rt.config.write().await;
                c.media.tv_root = tv_root.clone();
            }
            rt.transition_rollback(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_shadow_sync(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_parity().await.unwrap();
            let (pd3, gen3) = cutover_binding(&rt, &["tv"]).await;
            drift_hook.set_binding(&pd3, gen3);
            let ev3 = observer.observe_bound(&former, &pd3, gen3);
            rt.transition_cutover(json!({
                "domains": ["tv"],
                "dry_run": false,
                "actor": "w04-drift-op",
                "fence_evidence": ev3,
            }))
            .await
            .unwrap();

            // 3. Owner change invalidates stale evidence & holds both stopped.
            let mut j = rt.load_writer_fence_journal().await.unwrap().unwrap();
            j.intended_owner = "monarr:other-owner".into();
            rt.save_writer_fence_journal(&j).await.unwrap();
            let owner_err = successor_tick_write_if_authorized(&rt, &sink, Some(&ev3))
                .await
                .unwrap_err();
            assert!(
                owner_err.to_string().contains("intended owner"),
                "{owner_err}"
            );
            assert!(rt.config.read().await.media.tv_automation_dry_run);

            // Restore & re-verify for Schedule drift check.
            rt.transition_rollback(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_shadow_sync(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_parity().await.unwrap();
            let (pd4, gen4) = cutover_binding(&rt, &["tv"]).await;
            drift_hook.set_binding(&pd4, gen4);
            let ev4 = observer.observe_bound(&former, &pd4, gen4);
            rt.transition_cutover(json!({
                "domains": ["tv"],
                "dry_run": false,
                "actor": "w04-drift-op",
                "fence_evidence": ev4,
            }))
            .await
            .unwrap();

            // 4. Schedule change invalidates stale evidence & holds both stopped.
            let mut sess = rt
                .db
                .get_latest_transition_session()
                .await
                .unwrap()
                .unwrap();
            sess.discovery_json["apps"][0]["metadata"]["scheduled_tasks"] =
                json!([{ "type_name": "RefreshSeriesCommand", "interval": 5 }]);
            rt.db.upsert_transition_session(&sess).await.unwrap();
            let sched_err = successor_tick_write_if_authorized(&rt, &sink, Some(&ev4))
                .await
                .unwrap_err();
            assert!(sched_err.to_string().contains("schedule"), "{sched_err}");
            assert!(rt.config.read().await.media.tv_automation_dry_run);
            assert_eq!(
                rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
                Some(json!({ "keep": "w04-sentinel" }))
            );

            // Keep unused variables tidy & drop cleanly.
            rt.clear_independent_fence_observer();
            let _ = (&sonarr_dir, &mut cfg);
            rt.shutdown(std::time::Duration::from_secs(5)).await;
        }

        struct LiveHookObserver {
            observer_id: String,
            former_id: String,
            former_port: u16,
            running: Arc<AtomicBool>,
            restarting: Arc<AtomicBool>,
            own_seq: Arc<AtomicUsize>,
            plan_digest: std::sync::RwLock<String>,
            generation: std::sync::atomic::AtomicU64,
        }

        impl LiveHookObserver {
            fn set_binding(&self, plan_digest: &str, generation: u64) {
                *self.plan_digest.write().unwrap() = plan_digest.to_string();
                self.generation.store(generation, Ordering::SeqCst);
            }
        }

        #[async_trait::async_trait]
        impl IndependentFenceObserver for LiveHookObserver {
            fn observer_id(&self) -> &str {
                &self.observer_id
            }

            async fn observe_former_writers(
                &self,
                _apps: &[DiscoveredApp],
                _session_id: &str,
            ) -> Result<FenceEvidenceInput> {
                let pd = self.plan_digest.read().unwrap().clone();
                let gen = self.generation.load(Ordering::SeqCst);
                let snap = WriterHandleSnapshot {
                    id: self.former_id.clone(),
                    port: self.former_port,
                    running: self.running.clone(),
                    restarting: self.restarting.clone(),
                    own_seq: self.own_seq.clone(),
                };
                Ok(IndependentObserver::observe_handles_bound(
                    &self.observer_id,
                    &[snap],
                    &pd,
                    gen,
                    &HttpObserverBehavior::Valid,
                ))
            }
        }

        fn assert_fence_blocked_error(err: &MonarrError, label: &str) {
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "{label} expected Policy fence block, got: {err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.contains("blocked")
                    || msg.contains("writer fence")
                    || msg.contains("configuration changed")
                    || msg.contains("mount or canonical root")
                    || msg.contains("intended owner")
                    || msg.contains("schedule")
                    || msg.contains("observer")
                    || msg.contains("cannot write")
                    || msg.contains("held stopped"),
                "{label} unexpected policy message: {msg}"
            );
            assert!(
                !msg.contains("requires a reviewed preview receipt")
                    && !msg.contains("requires review_digest")
                    && !msg.contains("requires policy_digest"),
                "{label} bypassed writer fence before review check: {msg}"
            );
        }

        async fn assert_all_production_writers_blocked(
            rt: &std::sync::Arc<MonarrRuntime>,
            tv_root: &Path,
            blocked_title: &str,
            expected_tv_count: usize,
        ) {
            use monarr_kernel::ControlPlane;

            let dummy_hash = "0123456789abcdef0123456789abcdef01234567";
            let add_err = ControlPlane::add_transfer(
                rt.as_ref(),
                monarr_core::AddTransferRequest::from_source(monarr_core::TransferSource::Magnet(
                    format!("magnet:?xt=urn:btih:{dummy_hash}"),
                )),
            )
            .await
            .unwrap_err();
            assert_fence_blocked_error(&add_err, "add_transfer");

            let ctrl_err = ControlPlane::control_transfer(
                rt.as_ref(),
                dummy_hash,
                monarr_core::TransferAction::Remove,
                monarr_core::DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap_err();
            assert_fence_blocked_error(&ctrl_err, "control_transfer(Remove)");

            let batch_err = ControlPlane::transfer_batch_control(
                rt.as_ref(),
                json!({
                    "action": {
                        "action": "remove",
                        "delete_policy": "torrent_only",
                    },
                    "hashes": [dummy_hash],
                    "dry_run": false,
                }),
            )
            .await
            .unwrap_err();
            assert_fence_blocked_error(&batch_err, "transfer_batch_control");

            let lib_err = ControlPlane::add_library_item(
                rt.as_ref(),
                json!({
                    "kind": "tv",
                    "title": blocked_title,
                    "year": 2025,
                    "external_id": "tvdb:999999",
                    "monitored": true,
                    "root_path": tv_root.join(blocked_title),
                }),
            )
            .await
            .unwrap_err();
            if rt.registry.is_enabled_sync(ModuleId::MediaTv) {
                assert_fence_blocked_error(&lib_err, "add_library_item");
            } else {
                assert!(
                    matches!(lib_err, MonarrError::ModuleDisabled(ModuleId::MediaTv)),
                    "add_library_item expected ModuleDisabled when held inert, got: {lib_err:?}"
                );
            }

            let guard_err = ControlPlane::guardian_prune(rt.as_ref(), Some(false), None)
                .await
                .unwrap_err();
            assert_fence_blocked_error(&guard_err, "guardian_prune");

            let ret_err = ControlPlane::retention_queue_execute(rt.as_ref(), Some(false))
                .await
                .unwrap_err();
            assert_fence_blocked_error(&ret_err, "retention_queue_execute");

            let racer_err = rt
                .enforce_production_writer_fence("racer_dispatch", Some(MediaKind::Tv))
                .await
                .unwrap_err();
            assert_fence_blocked_error(&racer_err, "racer_dispatch");

            let tv_items = rt.db.list_catalog_items(Some(MediaKind::Tv)).await.unwrap();
            assert_eq!(tv_items.len(), expected_tv_count);
        }

        #[tokio::test]
        async fn w04_production_writer_entry_points_block_when_unfenced_or_drifted_and_revalidate_on_restart(
        ) {
            if !cfg!(all(
                feature = "media-tv",
                feature = "web",
                feature = "bt-external",
                feature = "guardian",
                feature = "retention"
            )) {
                return;
            }
            use monarr_kernel::ControlPlane;

            let sink = Arc::new(SharedSink::new());
            let mut former = DisposableFormerScheduler::start("sonarr", sink.clone(), 1).await;
            let observer = IndependentObserver {
                observer_id: "w04-prod-observer".into(),
            };
            let (_base, _cleanup, tv_root, _sonarr_dir, cfg, mut rt) =
                setup_w04_stack_with_opts("monarr-w04-prod-gates", former.port, true).await;

            assert!(former.tick_write_if_allowed());
            assert!(rt.registry.is_enabled_sync(ModuleId::BtExternal));
            assert!(rt.registry.is_enabled_sync(ModuleId::Guardian));
            assert!(rt.registry.is_enabled_sync(ModuleId::Retention));

            // 1. Unfenced shadow phase must block every real production writer entry point.
            assert_all_production_writers_blocked(&rt, &tv_root, "Blocked Shadow Series", 1).await;

            // Even manual module toggle without fenced cutover must still block add_library_item.
            rt.registry
                .set_enabled(ModuleId::MediaTv, true)
                .await
                .unwrap();
            let toggle_bypass_err = ControlPlane::add_library_item(
                rt.as_ref(),
                json!({
                    "kind": "tv",
                    "title": "Blocked Toggle Bypass",
                    "year": 2025,
                    "external_id": "tvdb:999998",
                    "monitored": true,
                    "root_path": tv_root.join("Blocked Toggle Bypass"),
                }),
            )
            .await
            .unwrap_err();
            assert_fence_blocked_error(&toggle_bypass_err, "add_library_item(toggle bypass)");
            rt.registry
                .set_enabled(ModuleId::MediaTv, false)
                .await
                .unwrap();

            // 2. Stop former scheduler and complete fenced cutover over continuous HTTP observer.
            former.stop().await;
            let (pd1, gen1) = cutover_binding(&rt, &["tv"]).await;
            let obs_ctrl = ObserverHttpControl::new(&pd1, gen1);
            let (obs_port, obs_handle) = observer
                .serve_http_continuous(&former, obs_ctrl.clone())
                .await;
            let cut = rt
                .transition_cutover(json!({
                    "domains": ["tv"],
                    "dry_run": false,
                    "actor": "w04-prod-op",
                    "observer_url": format!("http://127.0.0.1:{obs_port}/fence"),
                }))
                .await
                .unwrap();
            assert_eq!(cut["writer_fence"]["ownership_state"], "successor_active");

            // While former stays stopped and nothing drifted, real production entry points pass the fence.
            let added = ControlPlane::add_library_item(
                rt.as_ref(),
                json!({
                    "kind": "tv",
                    "title": "W04 Authorized Series",
                    "year": 2025,
                    "external_id": "tvdb:99902",
                    "monitored": true,
                    "root_path": tv_root.join("W04 Authorized Series"),
                }),
            )
            .await
            .unwrap();
            assert_eq!(added.title, "W04 Authorized Series");
            rt.enforce_production_writer_fence("racer_dispatch", Some(MediaKind::Tv))
                .await
                .unwrap();
            rt.enforce_production_writer_fence("archive_watch_inbox", None)
                .await
                .unwrap();
            let ret_preview = ControlPlane::retention_queue_execute_reviewed(
                rt.as_ref(),
                Some(true),
                "local-default",
                None,
                None,
            )
            .await
            .unwrap();
            let ret_rd = ret_preview["review_digest"].as_str().unwrap();
            let ret_pd = ret_preview["policy_digest"].as_str().unwrap();
            let ret_ok = ControlPlane::retention_queue_execute_reviewed(
                rt.as_ref(),
                Some(false),
                "local-default",
                Some(ret_rd),
                Some(ret_pd),
            )
            .await
            .unwrap();
            assert_eq!(ret_ok["dry_run"], false);
            let guard_preview = ControlPlane::guardian_prune_selected_reviewed(
                rt.as_ref(),
                Some(true),
                None,
                None,
                "local-default",
                None,
                None,
            )
            .await
            .unwrap();
            let guard_rd = guard_preview["review_digest"].as_str().unwrap();
            let guard_pd = guard_preview["policy_digest"].as_str().unwrap();
            let guard_ok = ControlPlane::guardian_prune_selected_reviewed(
                rt.as_ref(),
                Some(false),
                None,
                None,
                "local-default",
                Some(guard_rd),
                Some(guard_pd),
            )
            .await
            .unwrap();
            assert_eq!(guard_ok["dry_run"], false);

            // 3. Clean runtime restart preserves SuccessorActive when HTTP observer confirms former stopped.
            rt.shutdown(std::time::Duration::from_secs(5)).await;
            drop(rt);
            rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
            assert_eq!(
                rt.transition_status().await.unwrap()["writer_fence"]["ownership_state"],
                "successor_active"
            );
            let added_restarted = ControlPlane::add_library_item(
                rt.as_ref(),
                json!({
                    "kind": "tv",
                    "title": "W04 Restarted Authorized Series",
                    "year": 2025,
                    "external_id": "tvdb:99903",
                    "monitored": true,
                    "root_path": tv_root.join("W04 Restarted Authorized Series"),
                }),
            )
            .await
            .unwrap();
            assert_eq!(added_restarted.title, "W04 Restarted Authorized Series");

            // 4. Restart while former writer is restarting -> startup hook (`bootstrap.rs`) holds both stopped!
            former.restarting.store(true, Ordering::SeqCst);
            rt.shutdown(std::time::Duration::from_secs(5)).await;
            drop(rt);
            rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
            assert_eq!(
                rt.transition_status().await.unwrap()["writer_fence"]["ownership_state"],
                "unresolved_hold_both_stopped"
            );
            assert!(!rt.registry.is_enabled_sync(ModuleId::MediaTv));
            assert_all_production_writers_blocked(&rt, &tv_root, "Blocked Active Former", 3).await;

            // Recover to clean fenced state with matching LiveHookObserver bound to the committed observer_id + generation.
            former.stop().await;
            let hook_obs = Arc::new(LiveHookObserver {
                observer_id: "w04-live-hook-observer".into(),
                former_id: former.id.clone(),
                former_port: former.port,
                running: former.running.clone(),
                restarting: former.restarting.clone(),
                own_seq: former.own_seq.clone(),
                plan_digest: std::sync::RwLock::new(String::new()),
                generation: std::sync::atomic::AtomicU64::new(0),
            });
            let hook_client = IndependentObserver {
                observer_id: "w04-live-hook-observer".into(),
            };
            rt.set_independent_fence_observer(hook_obs.clone());
            rt.transition_rollback(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_shadow_sync(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_parity().await.unwrap();
            let (pd2, gen2) = cutover_binding(&rt, &["tv"]).await;
            hook_obs.set_binding(&pd2, gen2);
            rt.transition_cutover(json!({
                "domains": ["tv"],
                "dry_run": false,
                "actor": "w04-prod-op",
                "fence_evidence": hook_client.observe_bound(&former, &pd2, gen2),
            }))
            .await
            .unwrap();

            // 5. Config drift trips `add_transfer` and holds all writers stopped.
            {
                let mut c = rt.config.write().await;
                c.clients.default_backend = TransferBackendKind::Transmission;
            }
            assert_all_production_writers_blocked(&rt, &tv_root, "Blocked Config Drift", 3).await;

            // 6. Recover & test Mount drift tripping `add_library_item` FIRST (`ensure_mutations_allowed_for_kind`).
            rt.transition_rollback(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_shadow_sync(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_parity().await.unwrap();
            let (pd3, gen3) = cutover_binding(&rt, &["tv"]).await;
            hook_obs.set_binding(&pd3, gen3);
            rt.transition_cutover(json!({
                "domains": ["tv"],
                "dry_run": false,
                "actor": "w04-prod-op",
                "fence_evidence": hook_client.observe_bound(&former, &pd3, gen3),
            }))
            .await
            .unwrap();
            let moved_tv = tv_root.parent().unwrap().join("tv-moved-prod");
            std::fs::create_dir_all(&moved_tv).unwrap();
            {
                let mut c = rt.config.write().await;
                c.media.tv_root = moved_tv;
            }
            let mount_lib_err = ControlPlane::add_library_item(
                rt.as_ref(),
                json!({
                    "kind": "tv",
                    "title": "Blocked Mount Drift",
                    "year": 2025,
                    "external_id": "tvdb:999997",
                    "monitored": true,
                    "root_path": tv_root.join("Blocked Mount Drift"),
                }),
            )
            .await
            .unwrap_err();
            assert_fence_blocked_error(&mount_lib_err, "add_library_item(mount drift)");
            assert_all_production_writers_blocked(&rt, &tv_root, "Blocked Mount Drift 2", 3).await;

            // 7. Recover & test Schedule drift tripping `control_transfer(Remove)` FIRST.
            {
                let mut c = rt.config.write().await;
                c.media.tv_root = tv_root.clone();
            }
            rt.transition_rollback(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_shadow_sync(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_parity().await.unwrap();
            let (pd4, gen4) = cutover_binding(&rt, &["tv"]).await;
            hook_obs.set_binding(&pd4, gen4);
            rt.transition_cutover(json!({
                "domains": ["tv"],
                "dry_run": false,
                "actor": "w04-prod-op",
                "fence_evidence": hook_client.observe_bound(&former, &pd4, gen4),
            }))
            .await
            .unwrap();
            let mut sess = rt
                .db
                .get_latest_transition_session()
                .await
                .unwrap()
                .unwrap();
            sess.discovery_json["apps"][0]["metadata"]["scheduled_tasks"] =
                json!([{ "type_name": "RefreshSeriesCommand", "interval": 1 }]);
            rt.db.upsert_transition_session(&sess).await.unwrap();
            let sched_ctrl_err = ControlPlane::control_transfer(
                rt.as_ref(),
                "0123456789abcdef0123456789abcdef01234567",
                monarr_core::TransferAction::Remove,
                monarr_core::DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap_err();
            assert_fence_blocked_error(&sched_ctrl_err, "control_transfer(schedule drift)");
            assert_all_production_writers_blocked(&rt, &tv_root, "Blocked Schedule Drift", 3).await;

            // 8. Clean rollback keeps both stopped and preserves unrelated KV & disabled Usenet.
            rt.transition_rollback(json!({ "dry_run": false }))
                .await
                .unwrap();
            assert_all_production_writers_blocked(&rt, &tv_root, "Blocked Post Rollback", 3).await;
            assert_eq!(
                rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
                Some(json!({ "keep": "w04-sentinel" }))
            );
            assert!(!rt.registry.is_enabled_sync(ModuleId::Usenet));

            rt.clear_independent_fence_observer();
            obs_handle.abort();
            let _ = obs_handle.await;
            rt.shutdown(std::time::Duration::from_secs(5)).await;
        }

        struct MultiWriterHarness {
            tv_root: PathBuf,
            movie_root: PathBuf,
            cfg: MonarrConfig,
            rt: Option<std::sync::Arc<MonarrRuntime>>,
            obs_url: String,
            obs_ctrl: Arc<ObserverHttpControl>,
            expected_tv_count: usize,
            expected_movie_count: usize,
        }

        impl MultiWriterHarness {
            fn rt(&self) -> &std::sync::Arc<MonarrRuntime> {
                self.rt.as_ref().expect("runtime present")
            }

            async fn restart(&mut self) {
                if let Some(old_rt) = self.rt.take() {
                    old_rt.shutdown(std::time::Duration::from_secs(5)).await;
                    drop(old_rt);
                }
                let rebuilt = Box::pin(MonarrRuntime::build(self.cfg.clone()))
                    .await
                    .unwrap();
                self.rt = Some(rebuilt);
            }

            async fn assert_all_multi_writers_blocked(&self, label: &str) {
                use monarr_kernel::ControlPlane;
                let rt = self.rt();
                Box::pin(assert_all_production_writers_blocked(
                    rt,
                    &self.tv_root,
                    &format!("Blocked TV ({label})"),
                    self.expected_tv_count,
                ))
                .await;
                let movie_err = ControlPlane::add_library_item(
                    rt.as_ref(),
                    json!({
                        "kind": "movie",
                        "title": format!("Blocked Movie ({label})"),
                        "year": 2025,
                        "external_id": "tmdb:999999",
                        "monitored": true,
                        "root_path": self.movie_root.join("blocked-movie"),
                    }),
                )
                .await
                .unwrap_err();
                if rt.registry.is_enabled_sync(ModuleId::MediaMovies)
                    && rt.registry.is_enabled_sync(ModuleId::MediaTv)
                {
                    assert_fence_blocked_error(&movie_err, "add_library_item(movie)");
                } else {
                    assert!(
                        matches!(
                            movie_err,
                            MonarrError::ModuleDisabled(ModuleId::MediaMovies | ModuleId::MediaTv)
                        ),
                        "{label}: expected ModuleDisabled(MediaMovies|MediaTv), got {movie_err:?}"
                    );
                }
                assert_eq!(
                    rt.db
                        .list_catalog_items(Some(MediaKind::Movie))
                        .await
                        .unwrap()
                        .len(),
                    self.expected_movie_count
                );
            }

            async fn recover_valid_cutover(&mut self, label: &str) {
                self.obs_ctrl.set_behavior(HttpObserverBehavior::Valid);
                let rt = self.rt();
                Box::pin(rt.transition_rollback(json!({ "dry_run": false })))
                    .await
                    .unwrap();
                Box::pin(rt.transition_shadow_sync(json!({ "dry_run": false })))
                    .await
                    .unwrap();
                Box::pin(rt.transition_parity()).await.unwrap();
                let (pd, gen) = Box::pin(cutover_binding(rt, &["tv", "movies"])).await;
                self.obs_ctrl.set_binding(&pd, gen);
                let cut = Box::pin(rt.transition_cutover(json!({
                    "domains": ["tv", "movies"],
                    "dry_run": false,
                    "actor": format!("w04-multi-recover-{label}"),
                    "observer_url": &self.obs_url,
                })))
                .await
                .unwrap();
                assert_eq!(
                    cut["writer_fence"]["ownership_state"], "successor_active",
                    "{label}"
                );
                assert!(rt.registry.is_enabled_sync(ModuleId::MediaTv));
                assert!(rt.registry.is_enabled_sync(ModuleId::MediaMovies));
            }

            async fn exercise_hold_scenario(
                &mut self,
                label: &str,
                fault: HttpObserverBehavior,
                via_restart: bool,
            ) {
                self.obs_ctrl.set_behavior(fault);
                if via_restart {
                    self.restart().await;
                }
                Box::pin(self.assert_all_multi_writers_blocked(label)).await;
                let rt = self.rt();
                let journal = rt
                    .load_writer_fence_journal()
                    .await
                    .unwrap()
                    .expect("durable fence journal must remain present");
                assert_eq!(
                    journal.ownership_state,
                    WriterOwnershipState::UnresolvedHoldBothStopped,
                    "{label}: expected durable UnresolvedHoldBothStopped"
                );
                assert_eq!(
                    rt.transition_status().await.unwrap()["writer_fence"]["ownership_state"],
                    "unresolved_hold_both_stopped",
                    "{label}: transition_status mismatch"
                );
                assert!(
                    !rt.registry.is_enabled_sync(ModuleId::MediaTv),
                    "{label}: MediaTv must stay disabled under hold"
                );
                assert!(
                    !rt.registry.is_enabled_sync(ModuleId::MediaMovies),
                    "{label}: MediaMovies must stay disabled under hold"
                );
                Box::pin(self.recover_valid_cutover(label)).await;
            }
        }

        #[tokio::test]
        async fn w04_continuous_http_observer_multi_writer_authority_and_restart_matrix() {
            if !cfg!(all(
                feature = "media-tv",
                feature = "media-movies",
                feature = "web",
                feature = "bt-external",
                feature = "guardian",
                feature = "retention"
            )) {
                return;
            }
            Box::pin(async {
            use monarr_kernel::ControlPlane;

            let sink = Arc::new(SharedSink::new());
            let mut former_sonarr =
                DisposableFormerScheduler::start("sonarr", sink.clone(), 1).await;
            let mut former_radarr =
                DisposableFormerScheduler::start("radarr", sink.clone(), 1).await;
            assert!(former_sonarr.tick_write_if_allowed());
            assert!(former_radarr.tick_write_if_allowed());
            former_sonarr.stop().await;
            former_radarr.stop().await;

            let base_tmp =
                std::env::temp_dir().join(format!("monarr-w04-multi-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&base_tmp).unwrap();
            let _cleanup = TempCleanup(base_tmp.clone());

            let data_dir = base_tmp.join("data");
            let tv_root = base_tmp.join("media/tv");
            let movie_root = base_tmp.join("media/movies");
            std::fs::create_dir_all(&data_dir).unwrap();
            std::fs::create_dir_all(&tv_root).unwrap();
            std::fs::create_dir_all(&movie_root).unwrap();

            let sonarr_dir = base_tmp.join("apps/sonarr");
            std::fs::create_dir_all(&sonarr_dir).unwrap();
            {
                let db =
                    monarr_db::rusqlite::Connection::open(sonarr_dir.join("sonarr.db")).unwrap();
                db.execute_batch(
                    "CREATE TABLE Series(Id INTEGER PRIMARY KEY, Title TEXT);
                     INSERT INTO Series VALUES (1, 'W04 Multi Series');
                     CREATE TABLE RootFolders(Path TEXT NOT NULL);
                     CREATE TABLE ScheduledTasks(Id INTEGER PRIMARY KEY, TypeName TEXT NOT NULL, Interval INTEGER NOT NULL);
                     INSERT INTO ScheduledTasks VALUES (1, 'NzbDrone.Core.Tv.Commands.RefreshSeriesCommand', 360);",
                )
                .unwrap();
                db.execute(
                    "INSERT INTO RootFolders VALUES (?1)",
                    [tv_root.to_string_lossy()],
                )
                .unwrap();
            }
            std::fs::write(
                sonarr_dir.join("config.xml"),
                format!("<Config><Port>{}</Port><ApiKey>w04-multi-sonarr-key</ApiKey><InstanceName>Sonarr</InstanceName></Config>", former_sonarr.port),
            )
            .unwrap();

            let radarr_dir = base_tmp.join("apps/radarr");
            std::fs::create_dir_all(&radarr_dir).unwrap();
            {
                let db =
                    monarr_db::rusqlite::Connection::open(radarr_dir.join("radarr.db")).unwrap();
                db.execute_batch(
                    "CREATE TABLE Movies(Id INTEGER PRIMARY KEY, Title TEXT);
                     INSERT INTO Movies VALUES (1, 'W04 Multi Movie');
                     CREATE TABLE RootFolders(Path TEXT NOT NULL);
                     CREATE TABLE ScheduledTasks(Id INTEGER PRIMARY KEY, TypeName TEXT NOT NULL, Interval INTEGER NOT NULL);
                     INSERT INTO ScheduledTasks VALUES (1, 'NzbDrone.Core.Movies.Commands.RefreshMovieCommand', 360);",
                )
                .unwrap();
                db.execute(
                    "INSERT INTO RootFolders VALUES (?1)",
                    [movie_root.to_string_lossy()],
                )
                .unwrap();
            }
            std::fs::write(
                radarr_dir.join("config.xml"),
                format!("<Config><Port>{}</Port><ApiKey>w04-multi-radarr-key</ApiKey><InstanceName>Radarr</InstanceName></Config>", former_radarr.port),
            )
            .unwrap();

            let mut cfg = test_monarr_config(&data_dir);
            cfg.modules.set_enabled(ModuleId::Usenet, false);
            cfg.modules.set_enabled(ModuleId::MediaTv, false);
            cfg.modules.set_enabled(ModuleId::MediaMovies, false);
            cfg.modules.set_enabled(ModuleId::BtExternal, true);
            cfg.modules.set_enabled(ModuleId::Guardian, true);
            cfg.modules.set_enabled(ModuleId::Retention, true);
            cfg.media.tv_root = tv_root.clone();
            cfg.media.movie_root = movie_root.clone();

            let rt = Box::pin(MonarrRuntime::build(cfg.clone())).await.unwrap();
            let now = Utc::now();
            rt.db
                .upsert_catalog_item(&monarr_core::CatalogItem {
                    id: "tv-1".into(),
                    kind: MediaKind::Tv,
                    title: "W04 Multi Series".into(),
                    year: Some(2024),
                    external_id: Some("tvdb:88801".into()),
                    monitored: true,
                    quality_profile: "default".into(),
                    root_path: tv_root.join("W04 Multi Series"),
                    status: "continuing".into(),
                    metadata_json: json!({}),
                    created_at: now,
                    updated_at: now,
                })
                .await
                .unwrap();
            rt.db
                .upsert_catalog_item(&monarr_core::CatalogItem {
                    id: "movie-1".into(),
                    kind: MediaKind::Movie,
                    title: "W04 Multi Movie".into(),
                    year: Some(2024),
                    external_id: Some("tmdb:88802".into()),
                    monitored: true,
                    quality_profile: "default".into(),
                    root_path: movie_root.join("W04 Multi Movie"),
                    status: "released".into(),
                    metadata_json: json!({}),
                    created_at: now,
                    updated_at: now,
                })
                .await
                .unwrap();

            Box::pin(rt.transition_discover(json!({
                "search_roots": [base_tmp.join("apps")],
                "probe_localhost": false,
                "use_default_paths": false,
                "docker_host": format!("unix://{}", base_tmp.join("absent.sock").display()),
            })))
            .await
            .unwrap();
            Box::pin(rt.transition_shadow_sync(json!({ "dry_run": false })))
                .await
                .unwrap();
            Box::pin(rt.transition_parity()).await.unwrap();

            let (pd1, gen1) = Box::pin(cutover_binding(&rt, &["tv", "movies"])).await;
            let obs_ctrl = ObserverHttpControl::new(&pd1, gen1);
            let observer = IndependentObserver {
                observer_id: "w04-multi-http-observer".into(),
            };
            let (obs_port, obs_handle) = observer
                .serve_http_continuous_multi(&[&former_sonarr, &former_radarr], obs_ctrl.clone())
                .await;
            let obs_url = format!("http://127.0.0.1:{obs_port}/fence");

            // Initial HTTP cutover must fail closed across every tampered/incomplete proof.
            for (label, bad_behavior) in [
                ("empty_writers", HttpObserverBehavior::EmptyWriters),
                (
                    "omitted_radarr",
                    HttpObserverBehavior::OmitWriter("radarr".into()),
                ),
                ("missing_gen", HttpObserverBehavior::WrongGeneration(None)),
                ("wrong_gen", HttpObserverBehavior::WrongGeneration(Some(99))),
                ("missing_plan", HttpObserverBehavior::WrongPlanDigest(None)),
                (
                    "wrong_plan",
                    HttpObserverBehavior::WrongPlanDigest(Some("wrong-plan".into())),
                ),
                (
                    "future_envelope",
                    HttpObserverBehavior::FutureEnvelopeSeconds(120),
                ),
                (
                    "future_writer",
                    HttpObserverBehavior::FutureWriterSeconds(120),
                ),
                (
                    "stale_envelope",
                    HttpObserverBehavior::StaleEnvelopeSeconds(400),
                ),
                (
                    "hwm_contradiction",
                    HttpObserverBehavior::TamperHwmContradiction,
                ),
                ("bad_digest", HttpObserverBehavior::BadEvidenceDigest),
            ] {
                obs_ctrl.set_behavior(bad_behavior);
                let err = Box::pin(rt.transition_cutover(json!({
                    "domains": ["tv", "movies"],
                    "dry_run": false,
                    "actor": "w04-multi-op",
                    "observer_url": &obs_url,
                })))
                .await
                .unwrap_err();
                assert_fence_blocked_error(&err, label);
            }

            // Give TV authority first. A movie-only replacement has a fresh,
            // valid proof for the wrong scope. It cannot erase the TV fence.
            let (tv_digest, tv_generation) = Box::pin(cutover_binding(&rt, &["tv"])).await;
            obs_ctrl.set_binding(&tv_digest, tv_generation);
            obs_ctrl.set_behavior(HttpObserverBehavior::OmitWriter("radarr".into()));
            let first = Box::pin(rt.transition_cutover(json!({
                "domains": ["tv"], "dry_run": false, "observer_url": &obs_url,
            }))).await.unwrap();
            assert_eq!(first["writer_fence"]["ownership_state"], "successor_active");
            let journal_before = rt.load_writer_fence_journal().await.unwrap().unwrap();
            let (movie_digest, next) = Box::pin(cutover_binding(&rt, &["movies"])).await;
            obs_ctrl.set_binding(&movie_digest, next);
            obs_ctrl.set_behavior(HttpObserverBehavior::OmitWriter("sonarr".into()));
            let preview = Box::pin(rt.transition_cutover(json!({
                "domains": ["movies"], "dry_run": true, "observer_url": &obs_url,
            }))).await.unwrap();
            let verdict = &preview["writer_fence"]["verdict"];
            assert_eq!(verdict["allowed"], false);
            assert!(verdict["blockers"].to_string().contains("omits active domain 'tv'"));
            let error = Box::pin(rt.transition_cutover(json!({
                "domains": ["movies"], "dry_run": false, "observer_url": &obs_url,
            }))).await.unwrap_err();
            assert!(error.to_string().contains("omits active domain 'tv'"));
            assert_eq!(json!(rt.load_writer_fence_journal().await.unwrap()), json!(journal_before));
            assert!(rt.registry.is_enabled_sync(ModuleId::MediaTv));
            assert!(!rt.registry.is_enabled_sync(ModuleId::MediaMovies));

            // Expansion needs fresh observations for both old and new domains.
            let (digest, generation) = Box::pin(cutover_binding(&rt, &["tv", "movies"])).await;
            assert_eq!(generation, tv_generation + 1);
            obs_ctrl.set_binding(&digest, generation);
            let error = Box::pin(rt.transition_cutover(json!({
                "domains": ["tv", "movies"], "dry_run": false, "observer_url": &obs_url,
            }))).await.unwrap_err();
            assert!(error.to_string().contains("no independent fence observation for former writer 'sonarr'"));

            // A fresh, internally consistent response can still reveal an
            // unexpected TV write since the first grant. Preserve that baseline.
            obs_ctrl.set_behavior(HttpObserverBehavior::AdvanceWriterMark("sonarr".into()));
            let mut request = json!({
                "domains": ["tv", "movies"], "dry_run": true, "observer_url": &obs_url,
            });
            let preview = Box::pin(rt.transition_cutover(request.clone())).await.unwrap();
            let verdict = &preview["writer_fence"]["verdict"];
            assert_eq!(verdict["allowed"], false);
            assert!(verdict["blockers"].to_string().contains("high-water mark changed"));
            request["dry_run"] = json!(false);
            let error = Box::pin(rt.transition_cutover(request)).await.unwrap_err();
            assert!(error.to_string().contains("high-water mark changed"));
            assert_eq!(json!(rt.load_writer_fence_journal().await.unwrap()), json!(journal_before));

            // (a) Multi-writer HTTP cutover + real writes + restart preservation.
            obs_ctrl.set_behavior(HttpObserverBehavior::Valid);
            let cut = Box::pin(rt.transition_cutover(json!({
                "domains": ["tv", "movies"],
                "dry_run": false,
                "actor": "w04-multi-op",
                "observer_url": &obs_url,
            })))
            .await
            .unwrap();
            assert_eq!(cut["writer_fence"]["ownership_state"], "successor_active");
            let marks = &cut["writer_fence"]["external_high_water_mark"]["writer_marks"];
            assert_eq!(marks["sonarr"]["former_sink_seq"], 1);
            assert_eq!(marks["radarr"]["former_sink_seq"], 1);
            let expanded = rt.db.get_latest_transition_session().await.unwrap().unwrap();
            assert_eq!(expanded.cutover_domains, ["tv", "movies"]);
            // Older versions could persist this session with a single-domain journal.
            assert!(check_session_fence(&journal_before, &journal_before.invalidation_fingerprints, Some(&expanded))
                .unwrap_err().contains("omits active domain 'movies'"));

            let mut harness = MultiWriterHarness {
                tv_root: tv_root.clone(),
                movie_root: movie_root.clone(),
                cfg: cfg.clone(),
                rt: Some(rt),
                obs_url: obs_url.clone(),
                obs_ctrl: obs_ctrl.clone(),
                expected_tv_count: 1,
                expected_movie_count: 1,
            };

            Box::pin(ControlPlane::add_library_item(
                harness.rt().as_ref(),
                json!({
                    "kind": "tv",
                    "title": "W04 Multi Valid TV",
                    "year": 2025,
                    "external_id": "tvdb:88803",
                    "monitored": true,
                    "root_path": tv_root.join("W04 Multi Valid TV"),
                }),
            ))
            .await
            .unwrap();
            harness.expected_tv_count += 1;
            Box::pin(ControlPlane::add_library_item(
                harness.rt().as_ref(),
                json!({
                    "kind": "movie",
                    "title": "W04 Multi Valid Movie",
                    "year": 2025,
                    "external_id": "tmdb:88804",
                    "monitored": true,
                    "root_path": movie_root.join("W04 Multi Valid Movie"),
                }),
            ))
            .await
            .unwrap();
            harness.expected_movie_count += 1;

            harness.restart().await;
            assert_eq!(
                harness.rt().transition_status().await.unwrap()["writer_fence"]["ownership_state"],
                "successor_active"
            );
            Box::pin(ControlPlane::add_library_item(
                harness.rt().as_ref(),
                json!({
                    "kind": "tv",
                    "title": "W04 Multi Restart Valid TV",
                    "year": 2025,
                    "external_id": "tvdb:88805",
                    "monitored": true,
                    "root_path": tv_root.join("W04 Multi Restart Valid TV"),
                }),
            ))
            .await
            .unwrap();
            harness.expected_tv_count += 1;

            // (b)-(e) Missing writers, swapped observer/generation/plan, future skew, changed external activity.
            for (label, fault, via_restart, bump_radarr) in [
                ("live_empty_writers", HttpObserverBehavior::EmptyWriters, false, false),
                ("restart_empty_writers", HttpObserverBehavior::EmptyWriters, true, false),
                ("live_omit_radarr", HttpObserverBehavior::OmitWriter("radarr".into()), false, false),
                ("restart_omit_radarr", HttpObserverBehavior::OmitWriter("radarr".into()), true, false),
                ("live_swap_observer_id", HttpObserverBehavior::SwapObserverId("swapped-observer".into()), false, false),
                ("restart_swap_observer_id", HttpObserverBehavior::SwapObserverId("swapped-observer".into()), true, false),
                ("live_swap_observer_kind", HttpObserverBehavior::SwapObserverKind("rogue_supervisor".into()), false, false),
                ("live_wrong_gen", HttpObserverBehavior::WrongGeneration(Some(999)), false, false),
                ("restart_wrong_gen", HttpObserverBehavior::WrongGeneration(Some(999)), true, false),
                ("live_wrong_plan_digest", HttpObserverBehavior::WrongPlanDigest(Some("deadbeef".repeat(8))), false, false),
                ("restart_wrong_plan_digest", HttpObserverBehavior::WrongPlanDigest(Some("deadbeef".repeat(8))), true, false),
                ("live_future_envelope_ts", HttpObserverBehavior::FutureEnvelopeSeconds(120), false, false),
                ("restart_future_writer_ts", HttpObserverBehavior::FutureWriterSeconds(120), true, false),
                ("live_changed_radarr_hwm", HttpObserverBehavior::Valid, false, true),
                ("restart_changed_radarr_hwm", HttpObserverBehavior::Valid, true, true),
                ("live_unexpected_external_writer", HttpObserverBehavior::ExtraExternalWriter("rogue-external-cron".into()), false, false),
            ] {
                if bump_radarr {
                    former_radarr.own_seq.fetch_add(1, Ordering::SeqCst);
                }
                Box::pin(harness.exercise_hold_scenario(label, fault, via_restart)).await;
            }

            // (f) Deleting observer URL mid-lease forces immediate fail-closed UnresolvedHoldBothStopped (no 300s grace).
            harness
                .rt()
                .db
                .with_conn(|conn| {
                    conn.execute(
                        "DELETE FROM kv_settings WHERE key = ?1",
                        [FENCE_OBSERVER_URL_KV_KEY],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await
                .unwrap();
            Box::pin(harness.assert_all_multi_writers_blocked("missing_observer_url")).await;
            assert_eq!(
                harness
                    .rt()
                    .load_writer_fence_journal()
                    .await
                    .unwrap()
                    .unwrap()
                    .ownership_state,
                WriterOwnershipState::UnresolvedHoldBothStopped
            );
            assert!(!harness.rt().registry.is_enabled_sync(ModuleId::MediaTv));
            assert!(!harness.rt().registry.is_enabled_sync(ModuleId::MediaMovies));

            obs_handle.abort();
            let _ = obs_handle.await;
            harness.rt().shutdown(std::time::Duration::from_secs(5)).await;
            })
            .await;
        }

        #[tokio::test]
        async fn w20_disposable_db_observer_cutover_fence_expiry_and_four_boundary_interrupt_return(
        ) {
            if !cfg!(all(feature = "media-tv", feature = "web")) {
                return;
            }
            let sink = Arc::new(SharedSink::new());
            let mut former = DisposableFormerScheduler::start("sonarr", sink.clone(), 1).await;
            let observer = IndependentObserver {
                observer_id: "w20-disposable-observer".into(),
            };
            let (_base, _cleanup, tv_root, _sonarr_dir, cfg, rt) =
                setup_w04_stack("monarr-w20-four-boundary", former.port).await;

            // Shadow / observer mode: discovery, shadow sync, parity, and dry-run cutover
            // must leave the external sink untouched and Monarr in dry-run with MediaTv disabled.
            assert!(former.tick_write_if_allowed());
            assert_eq!(sink.successor_seq.load(Ordering::SeqCst), 0);
            assert!(rt.config.read().await.media.tv_automation_dry_run);
            assert!(!rt.registry.is_enabled_sync(ModuleId::MediaTv));
            let (pd_shadow, gen_shadow) = cutover_binding(&rt, &["tv"]).await;
            assert_eq!(gen_shadow, 1);
            assert_eq!(sink.successor_seq.load(Ordering::SeqCst), 0);

            // Boundary 1 (Pre-fence): active former writer blocks cutover with zero journal persisted;
            // interrupting before fence journal after stopping former also leaves zero journal & inert successor.
            let active_ev = observer.observe_bound(&former, &pd_shadow, gen_shadow);
            assert!(rt
                .transition_cutover(json!({
                    "domains": ["tv"],
                    "dry_run": false,
                    "actor": "w20-op",
                    "fence_evidence": active_ev,
                }))
                .await
                .is_err());
            assert!(rt.load_writer_fence_journal().await.unwrap().is_none());

            former.stop().await;
            let stopped_b1 = observer.observe_bound(&former, &pd_shadow, gen_shadow);
            let b1_err = CUTOVER_FAULT_STAGE
                .scope(
                    std::cell::Cell::new(Some(CutoverFaultStage::BeforeFenceJournal)),
                    rt.transition_cutover(json!({
                        "domains": ["tv"],
                        "dry_run": false,
                        "actor": "w20-op",
                        "fence_evidence": stopped_b1.clone(),
                    })),
                )
                .await
                .unwrap_err();
            assert!(
                b1_err.to_string().contains("before fence journal"),
                "{b1_err}"
            );
            assert!(rt.load_writer_fence_journal().await.unwrap().is_none());
            assert!(rt.config.read().await.media.tv_automation_dry_run);
            assert!(!rt.registry.is_enabled_sync(ModuleId::MediaTv));
            assert!(
                successor_tick_write_if_authorized(&rt, &sink, Some(&stopped_b1))
                    .await
                    .is_err()
            );

            // Boundary 2 (Mid-drain / after fence journal before apply):
            // fault holds both stopped and survives clean DB/runtime reopen.
            let (pd_b2, gen_b2) = cutover_binding(&rt, &["tv"]).await;
            let stopped_b2 = observer.observe_bound(&former, &pd_b2, gen_b2);
            let b2_err = CUTOVER_FAULT_STAGE
                .scope(
                    std::cell::Cell::new(Some(CutoverFaultStage::AfterFenceJournalBeforeApply)),
                    rt.transition_cutover(json!({
                        "domains": ["tv"],
                        "dry_run": false,
                        "actor": "w20-op",
                        "fence_evidence": stopped_b2,
                    })),
                )
                .await
                .unwrap_err();
            assert!(
                b2_err.to_string().contains("after fence journal"),
                "{b2_err}"
            );
            assert_eq!(
                rt.load_writer_fence_journal()
                    .await
                    .unwrap()
                    .unwrap()
                    .ownership_state,
                WriterOwnershipState::UnresolvedHoldBothStopped
            );
            rt.shutdown(std::time::Duration::from_secs(5)).await;
            drop(rt);

            let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
            assert_eq!(
                rt.transition_status().await.unwrap()["writer_fence"]["ownership_state"],
                "unresolved_hold_both_stopped"
            );
            assert!(rt.config.read().await.media.tv_automation_dry_run);
            assert!(!rt.registry.is_enabled_sync(ModuleId::MediaTv));
            assert_eq!(
                rt.db.get_kv("custom:unrelated_kv").await.unwrap(),
                Some(json!({ "keep": "w04-sentinel" }))
            );

            // Boundary 3 (Post-cutover verification failure + live fence expiry):
            // 3a. Fault after readback before commit reverts atomically and holds both stopped.
            let (pd_b3, gen_b3) = cutover_binding(&rt, &["tv"]).await;
            let stopped_b3 = observer.observe_bound(&former, &pd_b3, gen_b3);
            let b3_err = CUTOVER_FAULT_STAGE
                .scope(
                    std::cell::Cell::new(Some(CutoverFaultStage::AfterReadbackBeforeCommit)),
                    rt.transition_cutover(json!({
                        "domains": ["tv"],
                        "dry_run": false,
                        "actor": "w20-op",
                        "fence_evidence": stopped_b3,
                    })),
                )
                .await
                .unwrap_err();
            assert!(b3_err.to_string().contains("after readback"), "{b3_err}");
            assert_eq!(
                rt.load_writer_fence_journal()
                    .await
                    .unwrap()
                    .unwrap()
                    .ownership_state,
                WriterOwnershipState::UnresolvedHoldBothStopped
            );
            assert!(rt.config.read().await.media.tv_automation_dry_run);
            assert!(!rt.registry.is_enabled_sync(ModuleId::MediaTv));

            // 3b. Commit via continuous HTTP observer, then expire observer evidence mid-lease:
            // live pre-write revalidation must fail closed and drop successor into hold.
            let (pd_live, gen_live) = cutover_binding(&rt, &["tv"]).await;
            let obs_ctrl = ObserverHttpControl::new(&pd_live, gen_live);
            let (obs_port, obs_handle) = observer
                .serve_http_continuous(&former, obs_ctrl.clone())
                .await;
            let obs_url = format!("http://127.0.0.1:{obs_port}/fence");

            let cut_live = rt
                .transition_cutover(json!({
                    "domains": ["tv"],
                    "dry_run": false,
                    "actor": "w20-op",
                    "observer_url": &obs_url,
                }))
                .await
                .unwrap();
            assert_eq!(
                cut_live["writer_fence"]["ownership_state"],
                "successor_active"
            );
            assert_eq!(
                cut_live["writer_fence"]["readback"]["modules_matched"],
                true
            );

            obs_ctrl.set_behavior(HttpObserverBehavior::StaleEnvelopeSeconds(400));
            let exp_err = successor_tick_write_if_authorized(&rt, &sink, None)
                .await
                .unwrap_err();
            assert!(exp_err.to_string().contains("stale"), "{exp_err}");
            assert_eq!(
                rt.load_writer_fence_journal()
                    .await
                    .unwrap()
                    .unwrap()
                    .ownership_state,
                WriterOwnershipState::UnresolvedHoldBothStopped
            );
            assert!(rt.config.read().await.media.tv_automation_dry_run);
            assert!(!rt.registry.is_enabled_sync(ModuleId::MediaTv));

            // Boundary 4 (Post-acceptance interruption + clean return/rollback with delta preservation
            // and zero split-brain across DB reopen):
            obs_ctrl.set_behavior(HttpObserverBehavior::Valid);
            rt.transition_rollback(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_shadow_sync(json!({ "dry_run": false }))
                .await
                .unwrap();
            rt.transition_parity().await.unwrap();
            let (pd_b4, gen_b4) = cutover_binding(&rt, &["tv"]).await;
            obs_ctrl.set_binding(&pd_b4, gen_b4);
            let cut_b4 = rt
                .transition_cutover(json!({
                    "domains": ["tv"],
                    "dry_run": false,
                    "actor": "w20-op",
                    "observer_url": &obs_url,
                }))
                .await
                .unwrap();
            assert_eq!(
                cut_b4["writer_fence"]["ownership_state"],
                "successor_active"
            );

            // Controlled accepted job + delta media artifact under valid successor authority.
            let accepted_seq = successor_tick_write_if_authorized(&rt, &sink, None)
                .await
                .unwrap();
            assert_eq!(accepted_seq, 1);
            let accepted_hash = "0123456789abcdef0123456789abcdef01234567";
            let attempt = rt
                .db
                .reserve_manual_torrent(
                    TransferBackendKind::Qbittorrent,
                    "qbit-main",
                    Some("tv".into()),
                    accepted_hash,
                )
                .await
                .unwrap();
            let delta_file = tv_root.join("W04 Series").join("S01E01-w20-delta.mkv");
            std::fs::create_dir_all(delta_file.parent().unwrap()).unwrap();
            std::fs::write(&delta_file, b"w20-accepted-delta-payload").unwrap();

            // Simulate former scheduler restart after client acceptance -> successor stops immediately.
            former.restarting.store(true, Ordering::SeqCst);
            let restart_err = successor_tick_write_if_authorized(&rt, &sink, None)
                .await
                .unwrap_err();
            assert!(
                restart_err.to_string().contains("restarting")
                    || restart_err.to_string().contains("invalidated"),
                "{restart_err}"
            );
            assert!(rt.config.read().await.media.tv_automation_dry_run);
            assert!(!rt.registry.is_enabled_sync(ModuleId::MediaTv));

            // Clean return / rollback: restores prior routes & settings while preserving accepted delta.
            let rb = rt
                .transition_rollback(json!({ "dry_run": false }))
                .await
                .unwrap();
            assert_eq!(rb["readback"]["modules_matched"], true);
            assert_eq!(rb["readback"]["routes_matched"], true);
            assert_eq!(rb["readback"]["overlay_matched"], true);
            let rb_journal = rt.load_writer_fence_journal().await.unwrap().unwrap();
            assert_eq!(
                rb_journal.ownership_state,
                WriterOwnershipState::RolledBackHeld
            );
            assert!(rb_journal.generation > gen_b4);
            assert!(successor_tick_write_if_authorized(&rt, &sink, None)
                .await
                .is_err());

            // Drop runtime & reopen disposable DB: verify clean rollback state, unrelated KV,
            // accepted attempt receipt, and delta file all survive reopen with zero split-brain.
            obs_handle.abort();
            let _ = obs_handle.await;
            rt.shutdown(std::time::Duration::from_secs(5)).await;
            drop(rt);

            let rt_reopened = MonarrRuntime::build(cfg.clone()).await.unwrap();
            assert_eq!(
                rt_reopened
                    .load_writer_fence_journal()
                    .await
                    .unwrap()
                    .unwrap()
                    .ownership_state,
                WriterOwnershipState::RolledBackHeld
            );
            assert!(rt_reopened.config.read().await.media.tv_automation_dry_run);
            assert!(!rt_reopened.registry.is_enabled_sync(ModuleId::MediaTv));
            assert!(!rt_reopened.registry.is_enabled_sync(ModuleId::Usenet));
            assert_eq!(
                rt_reopened.db.get_kv("custom:unrelated_kv").await.unwrap(),
                Some(json!({ "keep": "w04-sentinel" }))
            );
            assert_eq!(
                rt_reopened
                    .config
                    .read()
                    .await
                    .clients
                    .tracker_routes
                    .get("custom-unrelated.example"),
                Some(&TransferBackendKind::Qbittorrent)
            );
            let pending = rt_reopened.db.pending_torrent_attempts().await.unwrap();
            assert!(
                pending.iter().any(|a| a.job_id == attempt.job_id),
                "accepted attempt must remain preserved across rollback and DB reopen"
            );
            assert_eq!(
                std::fs::read(&delta_file).unwrap(),
                b"w20-accepted-delta-payload"
            );
            assert!(
                sink.max_concurrent_writers.load(Ordering::SeqCst) <= 1,
                "zero split-brain invariant violated"
            );

            rt_reopened
                .shutdown(std::time::Duration::from_secs(5))
                .await;
        }
    }

    #[test]
    fn wave1_unfenced_dual_writer_warnings_flag_active_arr_without_fence() {
        let mut cfg = MonarrConfig::default();
        cfg.modules.media_tv = true;
        cfg.media.tv_automation_enabled = true;
        cfg.media.tv_automation_dry_run = false;
        cfg.storage.media_roots = vec![PathBuf::from("/data/media")];
        cfg.arr_sync.push(monarr_core::config::ArrSourceConfig {
            id: "sonarr-legacy".into(),
            name: "Legacy Sonarr".into(),
            kind: monarr_core::config::ArrAppKind::Sonarr,
            url: "http://127.0.0.1:8989".into(),
            api_key: SecretString::new("legacy-key"),
            enabled: true,
            sync_indexers: true,
            sync_library: true,
        });

        let warnings = compute_unfenced_dual_writer_warnings(&cfg, None);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("sonarr-legacy"));
        assert!(warnings[0].contains("transition:writer_fence_journal"));

        let fenced = WriterFenceJournal {
            session_id: "sess-1".into(),
            generation: 1,
            ownership_state: WriterOwnershipState::SuccessorActive,
            intended_owner: "monarr:tv".into(),
            actor: "test".into(),
            plan_digest: "digest".into(),
            expected_prior_values: Default::default(),
            observed_fence: None,
            external_high_water_mark: None,
            invalidation_fingerprints: Default::default(),
            protected_resources: Vec::new(),
            step_outcomes: Vec::new(),
            last_readback: None,
            invalidation_reason: None,
            updated_at: Utc::now(),
        };
        assert!(compute_unfenced_dual_writer_warnings(&cfg, Some(&fenced)).is_empty());
    }

    struct ConfigurableMockServarr {
        port: u16,
        http_hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        rss_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        auto_search_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        client_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        artificial_delay_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
        handle: Option<tokio::task::JoinHandle<()>>,
    }

    impl ConfigurableMockServarr {
        async fn start_on(port: u16, api_key: &'static str) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
            let actual_port = listener.local_addr().unwrap().port();
            let http_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let rss_enabled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let auto_search_enabled =
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let client_enabled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let artificial_delay_ms = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));

            let hits_c = std::sync::Arc::clone(&http_hits);
            let rss_c = std::sync::Arc::clone(&rss_enabled);
            let auto_c = std::sync::Arc::clone(&auto_search_enabled);
            let dc_c = std::sync::Arc::clone(&client_enabled);
            let delay_c = std::sync::Arc::clone(&artificial_delay_ms);

            let handle = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    hits_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let rss = rss_c.load(std::sync::atomic::Ordering::SeqCst);
                    let auto_s = auto_c.load(std::sync::atomic::Ordering::SeqCst);
                    let dc = dc_c.load(std::sync::atomic::Ordering::SeqCst);
                    let delay_ms = delay_c.load(std::sync::atomic::Ordering::SeqCst);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        if delay_ms > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        }
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let low = req.to_ascii_lowercase();
                        let expected_hdr = format!("x-api-key: {}", api_key.to_ascii_lowercase());
                        let authed = low.contains(&expected_hdr);
                        let (status_line, body) = if req.contains("GET /ping") {
                            ("HTTP/1.1 200 OK", r#"{"status":"OK"}"#.to_string())
                        } else if !authed {
                            (
                                "HTTP/1.1 401 Unauthorized",
                                r#"{"message":"Unauthorized"}"#.to_string(),
                            )
                        } else if req.contains("GET /api/v3/system/status") {
                            (
                                "HTTP/1.1 200 OK",
                                r#"{"appName":"Sonarr","version":"4.0.8.1874"}"#.to_string(),
                            )
                        } else if req.contains("GET /api/v3/indexer") {
                            (
                                "HTTP/1.1 200 OK",
                                format!(
                                    r#"[{{"id":1,"name":"BTN","enableRss":{rss},"enableAutomaticSearch":{auto_s},"enableInteractiveSearch":true}}]"#
                                ),
                            )
                        } else if req.contains("GET /api/v3/downloadclient") {
                            (
                                "HTTP/1.1 200 OK",
                                format!(r#"[{{"id":1,"name":"qBittorrent","enable":{dc}}}]"#),
                            )
                        } else if req.contains("GET /api/v3/command") {
                            ("HTTP/1.1 200 OK", "[]".to_string())
                        } else {
                            ("HTTP/1.1 404 Not Found", "{}".to_string())
                        };
                        let resp = format!(
                            "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            Self {
                port: actual_port,
                http_hits,
                rss_enabled,
                auto_search_enabled,
                client_enabled,
                artificial_delay_ms,
                handle: Some(handle),
            }
        }

        async fn stop(&mut self) {
            if let Some(h) = self.handle.take() {
                h.abort();
                let _ = h.await;
            }
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn wave1_local_arr_cutover_stopped_and_api_quiesced_succeed_without_external_observer_stay_writable_past_300s_and_do_zero_hot_write_http(
    ) {
        if !cfg!(all(feature = "media-tv", feature = "web")) {
            return;
        }
        use monarr_transition::{LOCAL_QUIESCENCE_OBSERVER_ID, LOCAL_QUIESCENCE_OBSERVER_KIND};
        use std::sync::atomic::Ordering;

        let base_tmp = std::env::temp_dir().join(format!("monarr-wave1-local-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        let tv_root = base_tmp.join("media/tv");
        let sonarr_dir = base_tmp.join("apps/sonarr");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&tv_root).unwrap();
        std::fs::create_dir_all(&sonarr_dir).unwrap();

        let reserved_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        {
            let db = monarr_db::rusqlite::Connection::open(sonarr_dir.join("sonarr.db")).unwrap();
            db.execute_batch(
                "CREATE TABLE Series(Id INTEGER PRIMARY KEY, Title TEXT);
                 INSERT INTO Series VALUES (1, 'Severance');
                 CREATE TABLE RootFolders(Path TEXT NOT NULL);",
            )
            .unwrap();
            db.execute(
                "INSERT INTO RootFolders VALUES (?1)",
                [tv_root.to_string_lossy()],
            )
            .unwrap();
        }
        std::fs::write(
            sonarr_dir.join("config.xml"),
            format!(
                "<Config><Port>{reserved_port}</Port><ApiKey>wave1-local-sonarr-key</ApiKey><InstanceName>Sonarr</InstanceName></Config>"
            ),
        )
        .unwrap();

        let mut cfg = test_monarr_config(&data_dir);
        cfg.modules.set_enabled(ModuleId::Usenet, false);
        cfg.modules.set_enabled(ModuleId::MediaTv, false);
        cfg.media.tv_root = tv_root.clone();

        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
        let now = Utc::now();
        rt.db
            .upsert_catalog_item(&monarr_core::CatalogItem {
                id: "tv-1".into(),
                kind: MediaKind::Tv,
                title: "Severance".into(),
                year: Some(2022),
                external_id: Some("tvdb:371980".into()),
                monitored: true,
                quality_profile: "default".into(),
                root_path: tv_root.join("Severance"),
                status: "continuing".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        rt.transition_discover(json!({
            "search_roots": [base_tmp.join("apps")],
            "probe_localhost": false,
            "use_default_paths": false,
            "docker_host": format!("unix://{}", base_tmp.join("absent.sock").display())
        }))
        .await
        .unwrap();

        // Simulate discovery having seen the Docker container running when first scanned,
        // before the operator stopped/quiesced it for cutover.
        {
            let mut sess = rt
                .db
                .get_latest_transition_session()
                .await
                .unwrap()
                .unwrap();
            sess.discovery_json["apps"][0]["container_running"] = json!(true);
            rt.db.upsert_transition_session(&sess).await.unwrap();
        }
        rt.transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();
        rt.transition_parity().await.unwrap();

        // === Mode A: Stopped-instance 1-click local cutover (NO observer_url, NO fence_evidence) ===
        let cut_stopped = rt
            .transition_cutover(json!({
                "domains": ["tv"],
                "dry_run": false,
            }))
            .await
            .expect("1-click local cutover must succeed when retired Sonarr is stopped");
        assert_eq!(
            cut_stopped["writer_fence"]["ownership_state"],
            "successor_active"
        );
        assert_eq!(
            cut_stopped["writer_fence"]["observed_fence"]["observer_id"],
            LOCAL_QUIESCENCE_OBSERVER_ID
        );
        assert_eq!(
            cut_stopped["writer_fence"]["observed_fence"]["observer_kind"],
            LOCAL_QUIESCENCE_OBSERVER_KIND
        );
        assert_eq!(
            cut_stopped["writer_fence"]["observed_fence"]["writer_statuses"][0]["state"],
            "stopped"
        );
        assert!(rt
            .db
            .get_kv(FENCE_OBSERVER_URL_KV_KEY)
            .await
            .unwrap()
            .is_none());

        // Simulate >300s clock advance (backdate persisted fence timestamps by 2 hours = 7200s >> 300s).
        {
            let mut j = rt.load_writer_fence_journal().await.unwrap().unwrap();
            let two_hours_ago = Utc::now() - chrono::Duration::seconds(7200);
            if let Some(ref mut obs) = j.observed_fence {
                obs.observed_at = two_hours_ago;
                obs.verified_at = two_hours_ago;
                for st in &mut obs.writer_statuses {
                    st.observed_at = two_hours_ago;
                }
            }
            if let Some(ref mut hwm) = j.external_high_water_mark {
                hwm.observed_at = two_hours_ago;
            }
            j.updated_at = two_hours_ago;
            rt.save_writer_fence_journal(&j).await.unwrap();
        }

        // Protected writes AND transition_status must remain active/writable past 300s!
        let added_stopped = ControlPlane::add_library_item(
            rt.as_ref(),
            json!({
                "kind": "tv",
                "title": "Andor",
                "year": 2022,
                "external_id": "tvdb:393189",
                "monitored": true,
                "root_path": tv_root.join("Andor"),
            }),
        )
        .await
        .expect("protected write must stay valid well past 300s without external observer");
        assert_eq!(added_stopped.title, "Andor");
        let st_after_2h = rt.transition_status().await.unwrap();
        assert_eq!(
            st_after_2h["writer_fence"]["ownership_state"],
            "successor_active"
        );

        // Clean restart also preserves SuccessorActive without external observer.
        rt.shutdown(std::time::Duration::from_secs(5)).await;
        drop(rt);
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
        assert_eq!(
            rt.transition_status().await.unwrap()["writer_fence"]["ownership_state"],
            "successor_active"
        );

        // === Mode B: API-Quiesced *arr 1-click local cutover + ZERO HTTP on hot write path ===
        rt.transition_rollback(json!({ "dry_run": false }))
            .await
            .unwrap();
        rt.transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();
        rt.transition_parity().await.unwrap();

        let mut mock_sonarr =
            ConfigurableMockServarr::start_on(reserved_port, "wave1-local-sonarr-key").await;
        let cut_api_q = rt
            .transition_cutover(json!({
                "domains": ["tv"],
                "dry_run": false,
            }))
            .await
            .expect("1-click local cutover must succeed when retired Sonarr API is quiesced");
        assert_eq!(
            cut_api_q["writer_fence"]["ownership_state"],
            "successor_active"
        );
        assert_eq!(
            cut_api_q["writer_fence"]["observed_fence"]["writer_statuses"][0]["state"],
            "quiesced"
        );
        assert!(
            mock_sonarr.http_hits.load(Ordering::SeqCst) >= 3,
            "cutover should probe retired *arr API once during cutover"
        );

        // Reset HTTP hit counter and perform protected writes on the hot write path:
        // MUST perform ZERO synchronous HTTP requests!
        mock_sonarr.http_hits.store(0, Ordering::SeqCst);
        let added_hot = ControlPlane::add_library_item(
            rt.as_ref(),
            json!({
                "kind": "tv",
                "title": "Silo",
                "year": 2023,
                "external_id": "tvdb:403294",
                "monitored": true,
                "root_path": tv_root.join("Silo"),
            }),
        )
        .await
        .unwrap();
        assert_eq!(added_hot.title, "Silo");
        rt.enforce_production_writer_fence("racer_dispatch", Some(MediaKind::Tv))
            .await
            .unwrap();
        rt.enforce_production_writer_fence("archive_watch_inbox", None)
            .await
            .unwrap();
        assert_eq!(
            mock_sonarr.http_hits.load(Ordering::SeqCst),
            0,
            "protected hot write path must perform ZERO synchronous HTTP requests"
        );

        // Even when cached verification is >300s old (1 hour ago) and the retired endpoint
        // stalls for 2,000ms, the hot protected write completes immediately without blocking on HTTP!
        mock_sonarr
            .artificial_delay_ms
            .store(2000, Ordering::SeqCst);
        {
            let mut j = rt.load_writer_fence_journal().await.unwrap().unwrap();
            let one_hour_ago = Utc::now() - chrono::Duration::seconds(3600);
            if let Some(ref mut obs) = j.observed_fence {
                obs.observed_at = one_hour_ago;
                obs.verified_at = one_hour_ago;
                for st in &mut obs.writer_statuses {
                    st.observed_at = one_hour_ago;
                }
            }
            j.updated_at = one_hour_ago;
            rt.save_writer_fence_journal(&j).await.unwrap();
        }
        let write_started = std::time::Instant::now();
        let added_nonblocking = ControlPlane::add_library_item(
            rt.as_ref(),
            json!({
                "kind": "tv",
                "title": "Foundation",
                "year": 2021,
                "external_id": "tvdb:366972",
                "monitored": true,
                "root_path": tv_root.join("Foundation"),
            }),
        )
        .await
        .unwrap();
        assert_eq!(added_nonblocking.title, "Foundation");
        assert!(
            write_started.elapsed() < std::time::Duration::from_millis(500),
            "hot protected write blocked on off-path HTTP refresh ({:?})",
            write_started.elapsed()
        );
        mock_sonarr.artificial_delay_ms.store(0, Ordering::SeqCst);

        // Operator later stops the API-quiesced Sonarr container completely:
        // health refresh transitions Quiesced -> Stopped cleanly while keeping SuccessorActive.
        mock_sonarr.stop().await;
        let st_stopped_after_q = rt.transition_status().await.unwrap();
        assert_eq!(
            st_stopped_after_q["writer_fence"]["ownership_state"],
            "successor_active"
        );
        assert_eq!(
            st_stopped_after_q["writer_fence"]["observed_fence"]["writer_statuses"][0]["state"],
            "stopped"
        );

        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn wave1_local_quiescence_split_brain_detection_holds_when_retired_arr_is_reachable_and_unfenced(
    ) {
        if !cfg!(all(feature = "media-tv", feature = "web")) {
            return;
        }
        use std::sync::atomic::Ordering;

        let base_tmp = std::env::temp_dir().join(format!("monarr-wave1-split-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        let tv_root = base_tmp.join("media/tv");
        let sonarr_dir = base_tmp.join("apps/sonarr");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&tv_root).unwrap();
        std::fs::create_dir_all(&sonarr_dir).unwrap();

        let mut mock_sonarr = ConfigurableMockServarr::start_on(0, "wave1-split-sonarr-key").await;
        {
            let db = monarr_db::rusqlite::Connection::open(sonarr_dir.join("sonarr.db")).unwrap();
            db.execute_batch(
                "CREATE TABLE Series(Id INTEGER PRIMARY KEY, Title TEXT);
                 INSERT INTO Series VALUES (1, 'Shogun');
                 CREATE TABLE RootFolders(Path TEXT NOT NULL);",
            )
            .unwrap();
            db.execute(
                "INSERT INTO RootFolders VALUES (?1)",
                [tv_root.to_string_lossy()],
            )
            .unwrap();
        }
        std::fs::write(
            sonarr_dir.join("config.xml"),
            format!(
                "<Config><Port>{}</Port><ApiKey>wave1-split-sonarr-key</ApiKey><InstanceName>Sonarr</InstanceName></Config>",
                mock_sonarr.port
            ),
        )
        .unwrap();

        let mut cfg = test_monarr_config(&data_dir);
        cfg.modules.set_enabled(ModuleId::Usenet, false);
        cfg.modules.set_enabled(ModuleId::MediaTv, false);
        cfg.media.tv_root = tv_root.clone();

        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
        rt.set_local_quiescence_monitor_interval(std::time::Duration::from_millis(40));

        let now = Utc::now();
        rt.db
            .upsert_catalog_item(&monarr_core::CatalogItem {
                id: "tv-1".into(),
                kind: MediaKind::Tv,
                title: "Shogun".into(),
                year: Some(2024),
                external_id: Some("tvdb:392256".into()),
                monitored: true,
                quality_profile: "default".into(),
                root_path: tv_root.join("Shogun"),
                status: "continuing".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        rt.transition_discover(json!({
            "search_roots": [base_tmp.join("apps")],
            "probe_localhost": false,
            "use_default_paths": false,
            "docker_host": format!("unix://{}", base_tmp.join("absent.sock").display())
        }))
        .await
        .unwrap();
        rt.transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();
        rt.transition_parity().await.unwrap();

        // 1. Pre-cutover split-brain blocks when any of RSS, automatic search, or download client is enabled.
        for (rss, auto_s, dc, label) in [
            (true, false, false, "rss_enabled"),
            (false, true, false, "auto_search_enabled"),
            (false, false, true, "download_client_enabled"),
        ] {
            mock_sonarr.rss_enabled.store(rss, Ordering::SeqCst);
            mock_sonarr
                .auto_search_enabled
                .store(auto_s, Ordering::SeqCst);
            mock_sonarr.client_enabled.store(dc, Ordering::SeqCst);
            let err = rt
                .transition_cutover(json!({ "domains": ["tv"], "dry_run": false }))
                .await
                .expect_err(&format!("{label} must block cutover"));
            assert!(
                err.to_string().contains("active") || err.to_string().contains("unfenced"),
                "{label}: {err}"
            );
        }

        // 2. Quiesce all three on retired Sonarr -> cutover succeeds!
        mock_sonarr.rss_enabled.store(false, Ordering::SeqCst);
        mock_sonarr
            .auto_search_enabled
            .store(false, Ordering::SeqCst);
        mock_sonarr.client_enabled.store(false, Ordering::SeqCst);
        let cut = rt
            .transition_cutover(json!({ "domains": ["tv"], "dry_run": false }))
            .await
            .unwrap();
        assert_eq!(cut["writer_fence"]["ownership_state"], "successor_active");
        assert!(rt.registry.is_enabled_sync(ModuleId::MediaTv));

        // 3. Post-cutover split-brain: retired Sonarr re-enables RSS + download client while Monarr is active!
        // The periodic background monitor automatically detects split-brain, holds both stopped, and blocks writes.
        mock_sonarr.rss_enabled.store(true, Ordering::SeqCst);
        mock_sonarr.client_enabled.store(true, Ordering::SeqCst);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let j = rt.load_writer_fence_journal().await.unwrap().unwrap();
            if j.ownership_state == WriterOwnershipState::UnresolvedHoldBothStopped {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for background local quiescence monitor to detect split-brain"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        let held_journal = rt.load_writer_fence_journal().await.unwrap().unwrap();
        assert_eq!(
            held_journal.ownership_state,
            WriterOwnershipState::UnresolvedHoldBothStopped
        );
        assert!(
            held_journal
                .invalidation_reason
                .as_deref()
                .is_some_and(|r| r.contains("split-brain")),
            "expected split-brain invalidation reason, got {:?}",
            held_journal.invalidation_reason
        );
        assert!(!rt.registry.is_enabled_sync(ModuleId::MediaTv));
        assert!(rt.config.read().await.media.tv_automation_dry_run);

        let status = rt.transition_status().await.unwrap();
        assert_eq!(
            status["writer_fence"]["ownership_state"],
            "unresolved_hold_both_stopped"
        );
        assert!(
            status["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().is_some_and(|s| s.contains("split-brain"))),
            "expected split-brain alert in transition_status warnings: {status}"
        );

        let blocked_write = ControlPlane::add_library_item(
            rt.as_ref(),
            json!({
                "kind": "tv",
                "title": "Blocked Dual Writer Show",
                "year": 2025,
                "external_id": "tvdb:999777",
                "monitored": true,
                "root_path": tv_root.join("Blocked Dual Writer Show"),
            }),
        )
        .await
        .expect_err("split-brain hold must block protected writes");
        assert!(
            matches!(
                blocked_write,
                MonarrError::Policy(_) | MonarrError::ModuleDisabled(ModuleId::MediaTv)
            ),
            "expected Policy or ModuleDisabled(MediaTv), got {blocked_write:?}"
        );
        let fence_err = rt
            .enforce_production_writer_fence("racer_dispatch", Some(MediaKind::Tv))
            .await
            .expect_err("production writer fence must reject under split-brain hold");
        assert!(
            matches!(fence_err, MonarrError::Policy(_)),
            "expected Policy error from fence gate, got {fence_err:?}"
        );

        mock_sonarr.stop().await;
        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn wave1_progressive_tv_to_movies_api_quiesced_expansion_and_live_subsystem_hold_propagation(
    ) {
        if !cfg!(all(
            feature = "media-tv",
            feature = "media-movies",
            feature = "web",
            feature = "media-library"
        )) {
            return;
        }
        use std::sync::atomic::Ordering;

        let base_tmp = std::env::temp_dir().join(format!("monarr-wave1-prog-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base_tmp).unwrap();
        let _cleanup = TempCleanup(base_tmp.clone());

        let data_dir = base_tmp.join("data");
        let tv_root = base_tmp.join("media/tv");
        let movie_root = base_tmp.join("media/movies");
        let sonarr_dir = base_tmp.join("apps/sonarr");
        let radarr_dir = base_tmp.join("apps/radarr");
        for dir in [&data_dir, &tv_root, &movie_root, &sonarr_dir, &radarr_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }

        let mut mock_sonarr = ConfigurableMockServarr::start_on(0, "prog-sonarr-key").await;
        let radarr_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let mut mock_radarr_initial =
            ConfigurableMockServarr::start_on(radarr_port, "initial-radarr-key").await;

        {
            let sdb = monarr_db::rusqlite::Connection::open(sonarr_dir.join("sonarr.db")).unwrap();
            sdb.execute_batch(
                "CREATE TABLE Series(Id INTEGER PRIMARY KEY, Title TEXT);
                 INSERT INTO Series VALUES (1, 'Dark Matter');
                 CREATE TABLE RootFolders(Path TEXT NOT NULL);",
            )
            .unwrap();
            sdb.execute(
                "INSERT INTO RootFolders VALUES (?1)",
                [tv_root.to_string_lossy()],
            )
            .unwrap();
        }
        std::fs::write(
            sonarr_dir.join("config.xml"),
            format!(
                "<Config><Port>{}</Port><ApiKey>prog-sonarr-key</ApiKey><InstanceName>Sonarr</InstanceName></Config>",
                mock_sonarr.port
            ),
        )
        .unwrap();

        {
            let rdb = monarr_db::rusqlite::Connection::open(radarr_dir.join("radarr.db")).unwrap();
            rdb.execute_batch(
                "CREATE TABLE Movies(Id INTEGER PRIMARY KEY, Title TEXT);
                 INSERT INTO Movies VALUES (1, 'Dune Part Two');
                 CREATE TABLE RootFolders(Path TEXT NOT NULL);",
            )
            .unwrap();
            rdb.execute(
                "INSERT INTO RootFolders VALUES (?1)",
                [movie_root.to_string_lossy()],
            )
            .unwrap();
        }
        std::fs::write(
            radarr_dir.join("config.xml"),
            format!(
                "<Config><Port>{radarr_port}</Port><ApiKey>initial-radarr-key</ApiKey><InstanceName>Radarr</InstanceName></Config>"
            ),
        )
        .unwrap();

        let mut cfg = test_monarr_config(&data_dir);
        cfg.modules.set_enabled(ModuleId::Usenet, false);
        cfg.modules.set_enabled(ModuleId::MediaTv, false);
        cfg.modules.set_enabled(ModuleId::MediaMovies, false);
        cfg.media.tv_root = tv_root.clone();
        cfg.media.movie_root = movie_root.clone();

        let rt = MonarrRuntime::build(cfg).await.unwrap();
        rt.set_local_quiescence_monitor_interval(std::time::Duration::from_millis(35));

        let now = Utc::now();
        rt.db
            .upsert_catalog_item(&monarr_core::CatalogItem {
                id: "tv-1".into(),
                kind: MediaKind::Tv,
                title: "Dark Matter".into(),
                year: Some(2024),
                external_id: Some("tvdb:421069".into()),
                monitored: true,
                quality_profile: "default".into(),
                root_path: tv_root.join("Dark Matter"),
                status: "continuing".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        rt.db
            .upsert_catalog_item(&monarr_core::CatalogItem {
                id: "movie-1".into(),
                kind: MediaKind::Movie,
                title: "Dune Part Two".into(),
                year: Some(2024),
                external_id: Some("tmdb:693134".into()),
                monitored: true,
                quality_profile: "default".into(),
                root_path: movie_root.join("Dune Part Two"),
                status: "released".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        rt.transition_discover(json!({
            "search_roots": [base_tmp.join("apps")],
            "probe_localhost": false,
            "use_default_paths": false,
            "docker_host": format!("unix://{}", base_tmp.join("absent.sock").display())
        }))
        .await
        .unwrap();
        rt.transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();
        rt.transition_parity().await.unwrap();

        // 1. Cut over ONLY ["tv"] first; background monitor starts with only TV in scope.
        let cut_tv = rt
            .transition_cutover(json!({ "domains": ["tv"], "dry_run": false }))
            .await
            .unwrap();
        assert_eq!(
            cut_tv["writer_fence"]["ownership_state"],
            "successor_active"
        );
        assert_eq!(cut_tv["writer_fence"]["generation"], 1);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            rt.load_writer_fence_journal()
                .await
                .unwrap()
                .unwrap()
                .ownership_state,
            WriterOwnershipState::SuccessorActive
        );

        // 2. Rotate Radarr's API key via transition_submit_secrets AND progressively expand
        // cutover to ["tv", "movies"] while the background monitor is already running!
        mock_radarr_initial.stop().await;
        let mut mock_radarr_rotated =
            ConfigurableMockServarr::start_on(radarr_port, "rotated-radarr-key").await;
        rt.transition_submit_secrets(json!({
            "secrets": [{
                "key": "web.radarr_compat_api_key",
                "value": "rotated-radarr-key"
            }]
        }))
        .await
        .unwrap();

        let cut_both = rt
            .transition_cutover(json!({
                "domains": ["tv", "movies"],
                "dry_run": false,
            }))
            .await
            .expect("progressive TV -> TV+Movies API-quiesced local cutover must succeed");
        assert_eq!(
            cut_both["writer_fence"]["ownership_state"],
            "successor_active"
        );
        assert_eq!(cut_both["writer_fence"]["generation"], 2);

        // Verify live MediaManager subsystem shows both TV and Movie automation live before hold.
        #[cfg(feature = "media-library")]
        {
            let live_mcfg = rt.media.media_cfg();
            assert!(live_mcfg.tv_automation_enabled && !live_mcfg.tv_automation_dry_run);
            assert!(live_mcfg.movie_automation_enabled && !live_mcfg.movie_automation_dry_run);
        }

        // Let the already-running background monitor tick multiple times over the expanded
        // scope + rotated Radarr secret; it must dynamically read vault keys and stay SuccessorActive!
        mock_radarr_rotated.http_hits.store(0, Ordering::SeqCst);
        let tick_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while mock_radarr_rotated.http_hits.load(Ordering::SeqCst) < 4 {
            assert!(
                tokio::time::Instant::now() < tick_deadline,
                "expected background monitor to probe expanded Radarr scope"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let refreshed_journal = rt.load_writer_fence_journal().await.unwrap().unwrap();
        assert_eq!(
            refreshed_journal.ownership_state,
            WriterOwnershipState::SuccessorActive,
            "background monitor must dynamically read rotated/expanded vault API keys without false split-brain: {:?}",
            refreshed_journal.invalidation_reason
        );

        // 3. Now flip Radarr's download client active to trigger real split-brain via the
        // detached background monitor, and verify live subsystem engines receive the held config!
        mock_radarr_rotated
            .client_enabled
            .store(true, Ordering::SeqCst);
        let hold_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let j = rt.load_writer_fence_journal().await.unwrap().unwrap();
            if j.ownership_state == WriterOwnershipState::UnresolvedHoldBothStopped {
                break;
            }
            assert!(
                tokio::time::Instant::now() < hold_deadline,
                "timed out waiting for detached split-brain hold on expanded Radarr domain"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        assert!(!rt.registry.is_enabled_sync(ModuleId::MediaTv));
        assert!(!rt.registry.is_enabled_sync(ModuleId::MediaMovies));
        #[cfg(feature = "media-library")]
        {
            let held_mcfg = rt.media.media_cfg();
            assert!(
                !held_mcfg.tv_automation_enabled && held_mcfg.tv_automation_dry_run,
                "detached split-brain hold must push held TV state into live MediaManager: {held_mcfg:?}"
            );
            assert!(
                !held_mcfg.movie_automation_enabled && held_mcfg.movie_automation_dry_run,
                "detached split-brain hold must push held Movie state into live MediaManager: {held_mcfg:?}"
            );
        }

        // 4. Also verify crossseed & racer live subsystem propagation under detached split-brain hold.
        #[cfg(all(feature = "crossseed", feature = "racer"))]
        {
            {
                let mut c = rt.config.write().await;
                c.crossseed.enabled_on_complete = true;
                c.racer.listen_only = false;
                rt.crossseed.update_config(c.crossseed.clone()).await;
                rt.racer.set_listen_only(false);
                rt.racer_store.set_listen_only(false).await.unwrap();
            }
            assert!(rt.crossseed.config_snapshot().await.enabled_on_complete);
            assert!(!rt.racer.is_listen_only());

            let mut synth_j = rt.load_writer_fence_journal().await.unwrap().unwrap();
            synth_j.intended_owner = "monarr:cross_seed,racer,tv,movies".into();
            let det_ctx = rt.detached_quiescence_context();
            MonarrRuntime::apply_detached_split_brain_hold(
                &det_ctx,
                &synth_j,
                None,
                synth_j.invalidation_fingerprints.clone(),
                "split-brain crossseed+racer propagation check",
            )
            .await;
            assert!(
                !rt.crossseed.config_snapshot().await.enabled_on_complete,
                "detached hold must push enabled_on_complete=false into live CrossSeedEngine"
            );
            assert!(
                rt.racer.is_listen_only(),
                "detached hold must push listen_only=true into live RacerEngine"
            );
            assert!(
                rt.racer_store.get_listen_only(false).await.unwrap(),
                "detached hold must persist listen_only=true in RacerStore"
            );
        }

        mock_sonarr.stop().await;
        mock_radarr_rotated.stop().await;
        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }
}
